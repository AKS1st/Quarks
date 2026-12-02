use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use codex_app_server_client::{
    DEFAULT_IN_PROCESS_CHANNEL_CAPACITY, EmbeddedNetworkPolicy, EnvironmentManager,
    ExecServerRuntimeOptions, InProcessAppServerClient, InProcessAppServerRequestHandle,
    InProcessClientStartArgs, InProcessServerEvent,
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
use tokio::sync::broadcast;

pub const DEFAULT_MODEL: &str = "gpt-5.6-luna";

pub(crate) trait Execution {
    async fn thread(&mut self, cwd: &Path, routing: bool) -> Result<String>;
    async fn manager_thread(&mut self, cwd: &Path, _saved: Option<&str>) -> Result<String> {
        self.thread(cwd, true).await
    }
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
    request: Arc<AtomicI64>,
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
            request: Arc::new(AtomicI64::new(0)),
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
        call(&self.client.request_handle(), &self.request, method, params).await
    }

    pub fn execution(&self, events: broadcast::Receiver<Value>) -> EngineExecution {
        EngineExecution {
            handle: self.client.request_handle(),
            request: self.request.clone(),
            model: self.model.clone(),
            events,
            manager: None,
        }
    }

    pub async fn forward_events(&mut self, events: &broadcast::Sender<Value>) -> Result<()> {
        loop {
            match self
                .client
                .next_event()
                .await
                .context("Embedded App Server disconnected")?
            {
                InProcessServerEvent::ServerNotification(notice) => {
                    let event = serde_json::to_value(notice)?;
                    if event["method"] == "turn/completed"
                        || (event["method"] == "item/completed"
                            && event["params"]["item"]["type"] == "agentMessage")
                    {
                        let _ = events.send(event);
                    }
                }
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
                }
                InProcessServerEvent::Lagged { skipped } => {
                    bail!("Embedded App Server dropped {skipped} events");
                }
            }
        }
    }

    pub async fn shutdown(self) -> Result<()> {
        self.client
            .shutdown()
            .await
            .context("Stop embedded App Server")
    }
}

async fn call(
    handle: &InProcessAppServerRequestHandle,
    counter: &AtomicI64,
    method: &str,
    params: Value,
) -> Result<Value> {
    let request: ClientRequest = serde_json::from_value(json!({
        "id": counter.fetch_add(1, Ordering::Relaxed) + 1, "method": method, "params": params,
    }))?;
    handle
        .request_typed(request)
        .await
        .with_context(|| method.to_owned())
}

pub struct EngineExecution {
    handle: InProcessAppServerRequestHandle,
    request: Arc<AtomicI64>,
    model: String,
    events: broadcast::Receiver<Value>,
    manager: Option<String>,
}

impl EngineExecution {
    async fn call(&self, method: &str, params: Value) -> Result<Value> {
        call(&self.handle, &self.request, method, params).await
    }

    async fn start_thread(&self, cwd: &Path, read_only: bool, ephemeral: bool) -> Result<String> {
        let sandbox = if read_only {
            "read-only"
        } else {
            "workspace-write"
        };
        let result = self
            .call(
                "thread/start",
                json!({
                    "cwd": cwd, "model": self.model, "approvalPolicy": "never",
                    "ephemeral": ephemeral, "sandbox": sandbox,
                }),
            )
            .await?;
        self.checked_thread(&result, read_only)
    }

    fn checked_thread(&self, result: &Value, read_only: bool) -> Result<String> {
        ensure!(
            result["model"] == self.model,
            "Unexpected model: {}",
            result["model"]
        );
        let expected = if read_only {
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
}

impl Execution for EngineExecution {
    async fn thread(&mut self, cwd: &Path, routing: bool) -> Result<String> {
        self.start_thread(cwd, routing, routing).await
    }

    async fn manager_thread(&mut self, cwd: &Path, saved: Option<&str>) -> Result<String> {
        if let Some(thread) = &self.manager {
            return Ok(thread.clone());
        }
        let thread =
            if let Some(thread) = saved {
                let result = self.call("thread/resume", json!({
                "threadId": thread, "cwd": cwd, "excludeTurns": true, "model": self.model,
                "approvalPolicy": "never", "sandbox": "read-only",
            })).await?;
                self.checked_thread(&result, true)?
            } else {
                self.start_thread(cwd, true, false).await?
            };
        self.manager = Some(thread.clone());
        Ok(thread)
    }

    async fn dispatch(
        &mut self,
        thread: &str,
        prompt: String,
        schema: Option<Value>,
    ) -> Result<String> {
        self.events = self.events.resubscribe();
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
            let event =
                tokio::time::timeout(Duration::from_secs(180), self.events.recv()).await??;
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
