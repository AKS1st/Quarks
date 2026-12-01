use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use codex_app_server_client::{
    DEFAULT_IN_PROCESS_CHANNEL_CAPACITY, EmbeddedNetworkPolicy, EnvironmentManager,
    ExecServerRuntimeOptions, InProcessAppServerClient, InProcessClientStartArgs,
    InProcessServerEvent,
};
use codex_app_server_protocol::{ClientRequest, JSONRPCErrorError};
use codex_arg0::Arg0DispatchPaths;
use codex_cloud_config::managed_config_bundle_loader_for_storage;
use codex_config::{CloudConfigBundleLoader, ConfigLoadOptions, LoaderOverrides};
use codex_core::config::{
    ConfigBuilder, bootstrap_auth_config, find_codex_home, load_config_toml_with_layer_stack,
};
use codex_feedback::CodexFeedback;
use codex_protocol::protocol::SessionSource;
use codex_protocol::sandbox::SandboxType;
use codex_worktree::{WorktreeManager, WorktreeSettings};
use serde_json::{Value, json};

pub const DEFAULT_MODEL: &str = "gpt-5.6-luna";

pub(crate) trait Execution {
    async fn thread(&mut self, cwd: &Path, routing: bool) -> Result<String>;
    async fn dispatch(
        &mut self,
        thread: &str,
        prompt: String,
        schema: Option<Value>,
    ) -> Result<String>;
    async fn history(&mut self, thread: &str) -> Result<(bool, Vec<Value>)>;
    async fn wait(&mut self, thread: &str, turn: &str) -> Result<(Value, String)>;
}

pub struct Engine {
    client: InProcessAppServerClient,
    request: i64,
    model: String,
    pub worktrees: WorktreeManager,
}

impl Engine {
    pub async fn start(
        paths: Arg0DispatchPaths,
        repo: &Path,
        home: Option<PathBuf>,
        windows_sandbox: Option<String>,
        model: String,
    ) -> Result<Self> {
        ensure!(
            cfg!(windows) || windows_sandbox.is_none(),
            "--windows-sandbox requires Windows"
        );
        if cfg!(windows)
            && std::env::var_os("CODEX_WINDOWS_REGISTERED_CORE").is_some_and(|v| v == "1")
        {
            bail!(
                "Start quarks.exe from a regular terminal with standalone Codex sandbox configuration. This terminal requests the desktop package's registered sandbox."
            );
        }
        let loader = LoaderOverrides {
            default_cwd: Some(repo.to_path_buf().try_into()?),
            ..Default::default()
        };
        let home = match home {
            Some(home) => std::path::absolute(home)?,
            None => find_codex_home()?.to_path_buf(),
        };
        let cli_overrides: Vec<(String, codex_config::TomlValue)> = windows_sandbox
            .into_iter()
            .map(|mode| ("windows.sandbox".into(), mode.into()))
            .collect();
        let network = EmbeddedNetworkPolicy::load(&loader).await;
        let bootstrap = load_config_toml_with_layer_stack(
            &home,
            loader.default_cwd.as_ref(),
            cli_overrides.clone(),
            ConfigLoadOptions {
                loader_overrides: loader.clone(),
                strict_config: false,
                cloud_config_bundle: CloudConfigBundleLoader::default(),
            },
        )
        .await?;
        let auth = network.bind_bootstrap_auth(bootstrap_auth_config(&home, &bootstrap)?);
        let cloud = managed_config_bundle_loader_for_storage(
            auth,
            bootstrap.config_layer_stack.requirements_toml(),
            false,
            None,
        )
        .await?;
        let mut config = ConfigBuilder::default()
            .codex_home(home)
            .cli_overrides(cli_overrides.clone())
            .loader_overrides(loader.clone())
            .cloud_config_bundle(cloud.clone())
            .build()
            .await?;
        if cfg!(windows) {
            ensure!(
                config.permissions.windows_sandbox_type != SandboxType::None,
                "Configure the standalone Windows sandbox before running Quarks."
            );
        }
        network.activate(&mut config);
        let runtime = ExecServerRuntimeOptions::from_optional_paths(
            paths.codex_self_exe.clone(),
            paths.codex_linux_sandbox_exe.clone(),
        )?;
        let manager = EnvironmentManager::from_codex_home(
            config.codex_home.clone(),
            Some(runtime),
            network.bind(config.http_client_factory()),
        )
        .await?;
        let state_db = codex_core::init_state_db(&config).await;
        let worktrees = WorktreeManager::new(WorktreeSettings::for_cli(
            &config.codex_home.join("quarks"),
            None,
        )?);
        let client = InProcessAppServerClient::start(InProcessClientStartArgs {
            required_human_approval: false,
            arg0_paths: paths,
            config: Arc::new(config),
            cli_overrides,
            loader_overrides: loader,
            strict_config: false,
            cloud_config_bundle: cloud,
            embedded_network_policy: network,
            feedback: CodexFeedback::new(),
            log_db: None,
            state_db,
            environment_manager: Arc::new(manager),
            config_warnings: vec![],
            session_source: SessionSource::Exec,
            enable_codex_api_key_env: true,
            client_name: "quarks".into(),
            client_version: env!("CARGO_PKG_VERSION").into(),
            experimental_api: false,
            mcp_server_openai_form_elicitation: false,
            opt_out_notification_methods: vec![],
            channel_capacity: DEFAULT_IN_PROCESS_CHANNEL_CAPACITY,
        })
        .await?;
        let mut engine = Self {
            client,
            request: 0,
            model,
            worktrees,
        };
        let mut cursor = Value::Null;
        loop {
            let page = engine.call("model/list", json!({"cursor": cursor})).await?;
            if page["data"]
                .as_array()
                .is_some_and(|models| models.iter().any(|item| item["model"] == engine.model))
            {
                return Ok(engine);
            }
            cursor = page["nextCursor"].clone();
            ensure!(
                !cursor.is_null(),
                "{} is unavailable in this engine's model catalog",
                engine.model
            );
        }
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.request += 1;
        let request: ClientRequest = serde_json::from_value(json!({
            "id": self.request, "method": method, "params": params,
        }))?;
        self.client
            .request_typed(request)
            .await
            .with_context(|| method.to_owned())
    }

    pub async fn shutdown(self) -> Result<()> {
        self.client
            .shutdown()
            .await
            .context("Stop embedded App Server")
    }
}

impl Execution for Engine {
    async fn thread(&mut self, cwd: &Path, routing: bool) -> Result<String> {
        let result = self
            .call(
                "thread/start",
                json!({
                    "cwd": cwd, "model": self.model, "approvalPolicy": "never", "ephemeral": routing,
                    "sandbox": if routing { "read-only" } else { "workspace-write" },
                }),
            )
            .await?;
        ensure!(
            result["model"] == self.model,
            "Unexpected model: {}",
            result["model"]
        );
        let expected = if routing {
            "readOnly"
        } else {
            "workspaceWrite"
        };
        ensure!(
            result["sandbox"]["type"] == expected,
            "Unexpected thread sandbox: {}",
            result["sandbox"]["type"]
        );
        string(&result["thread"]["id"])
    }

    async fn dispatch(
        &mut self,
        thread: &str,
        prompt: String,
        schema: Option<Value>,
    ) -> Result<String> {
        let result = self
            .call(
                "turn/start",
                json!({
                    "threadId": thread, "model": self.model, "effort": "low", "outputSchema": schema,
                    "input": [{"type":"text", "text": prompt}],
                }),
            )
            .await?;
        string(&result["turn"]["id"])
    }

    async fn history(&mut self, thread: &str) -> Result<(bool, Vec<Value>)> {
        let result = self
            .call(
                "thread/read",
                json!({"threadId": thread, "includeTurns": true}),
            )
            .await?;
        let active = result["thread"]["status"]["type"] == "active";
        let turns = serde_json::from_value(result["thread"]["turns"].clone())
            .context("Read turn history")?;
        Ok((active, turns))
    }

    async fn wait(&mut self, thread: &str, turn: &str) -> Result<(Value, String)> {
        let mut answer = String::new();
        loop {
            let event = tokio::time::timeout(Duration::from_secs(180), self.client.next_event())
                .await?
                .context("Embedded App Server disconnected")?;
            let event = match event {
                InProcessServerEvent::ServerNotification(notice) => serde_json::to_value(notice)?,
                InProcessServerEvent::ServerRequest(request) => {
                    self.client
                        .reject_server_request(
                            request.id().clone(),
                            JSONRPCErrorError {
                                code: -32601,
                                message: "Interactive requests need operator intervention".into(),
                                data: None,
                            },
                        )
                        .await?;
                    continue;
                }
                InProcessServerEvent::Lagged { skipped } => {
                    bail!("Embedded App Server dropped {skipped} events");
                }
            };
            let params = &event["params"];
            if params["threadId"] != thread {
                continue;
            }
            if event["method"] == "item/completed"
                && params["turnId"] == turn
                && params["item"]["type"] == "agentMessage"
            {
                answer = string(&params["item"]["text"])?;
            }
            if event["method"] == "turn/completed" && params["turn"]["id"] == turn {
                return Ok((params["turn"].clone(), answer));
            }
        }
    }
}

fn string(value: &Value) -> Result<String> {
    Ok(value
        .as_str()
        .context("Expected App Server string")?
        .to_owned())
}
