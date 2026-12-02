use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use codex_app_server_client::{
    AppServerClient, AppServerEvent, AppServerRequestHandle, DEFAULT_IN_PROCESS_CHANNEL_CAPACITY,
    EmbeddedNetworkPolicy, EnvironmentManager, ExecServerRuntimeOptions, InProcessAppServerClient,
    InProcessClientStartArgs,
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

use crate::mobile;
use crate::project::Store;

pub const DEFAULT_MODEL: &str = "gpt-5.6-luna";
// Keep source builds on the catalog protocol of the compatible upstream release.
pub(crate) const UPSTREAM_COMPATIBILITY_VERSION: &str = "0.171.0";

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
    client: AppServerClient,
    mobile: Option<(mobile::Runtime, PathBuf)>,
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
        mobile_enabled: bool,
    ) -> Result<Self> {
        codex_models_manager::set_source_build_compatibility_version(
            UPSTREAM_COMPATIBILITY_VERSION,
        );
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
        ensure!(
            !mobile_enabled || home.is_some(),
            "Mobile access requires a dedicated --engine-home"
        );
        let default_home = find_codex_home()?.to_path_buf();
        let home = match home {
            Some(home) => std::path::absolute(home)?,
            None => default_home.clone(),
        };
        if mobile_enabled {
            ensure!(
                home.canonicalize()? != default_home.canonicalize()?,
                "Mobile access requires an engine home separate from the default Codex profile"
            );
        }
        let cli_overrides: Vec<(String, codex_config::TomlValue)> = windows_sandbox
            .iter()
            .map(|mode| ("windows.sandbox".into(), mode.clone().into()))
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
        let worktrees = WorktreeManager::new(WorktreeSettings::for_cli(
            &config.codex_home.join("quarks"),
            None,
        )?);
        let (client, mobile) = if mobile_enabled {
            let (client, runtime, socket) = mobile::start(
                paths,
                &config.codex_home,
                loader,
                windows_sandbox.as_deref(),
            )
            .await?;
            (client, Some((runtime, socket)))
        } else {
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
            (AppServerClient::InProcess(client), None)
        };
        let mut engine = Self {
            client,
            mobile,
            request: Arc::new(AtomicI64::new(0)),
            model,
            worktrees,
        };
        let mut cursor = Value::Null;
        let mut available = Vec::new();
        loop {
            let page = engine.call("model/list", json!({"cursor": cursor})).await?;
            available.extend(
                page["data"]
                    .as_array()
                    .context("Invalid model catalog page")?
                    .iter()
                    .filter_map(|item| item["model"].as_str().map(str::to_owned)),
            );
            if available.contains(&engine.model) {
                return Ok(engine);
            }
            cursor = page["nextCursor"].clone();
            ensure!(
                !cursor.is_null(),
                "{} is unavailable in this engine's model catalog. Available models: {}",
                engine.model,
                available.join(", ")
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

    pub async fn prepare_mobile(&mut self, store: &Store, repo: &Path) -> Result<Option<String>> {
        let Some((_, socket)) = &self.mobile else {
            return Ok(None);
        };
        let socket = socket.clone();
        let previous = store.read().await?.mobile_thread;
        let setup = "Quarks Inbox records messages for the Quarks scheduler. Acknowledge briefly in the user's language. Do not use tools or carry out requests in this read-only conversation.";
        let thread = if let Some(thread) = previous {
            self.call(
                "thread/resume",
                json!({"threadId":thread, "cwd":repo,
                "model":self.model, "sandbox":"read-only", "approvalPolicy":"never",
                "developerInstructions":setup, "excludeTurns":true}),
            )
            .await?;
            thread
        } else {
            let result = self
                .call(
                    "thread/start",
                    json!({"cwd":repo, "model":self.model,
                "sandbox":"read-only", "approvalPolicy":"never", "developerInstructions":setup}),
                )
                .await?;
            ensure!(
                result["sandbox"]["type"] == "readOnly",
                "Expected a read-only Quarks Inbox"
            );
            let thread = string(&result["thread"]["id"])?;
            self.call(
                "turn/start",
                json!({"threadId":thread, "model":self.model, "effort":"low",
                "clientUserMessageId":"quarks-mobile-setup",
                "input":[{"type":"text", "text":mobile::SETUP_MESSAGE}]}),
            )
            .await?;
            thread
        };
        self.call(
            "thread/name/set",
            json!({"threadId":thread, "name":mobile::INBOX_NAME}),
        )
        .await?;
        store
            .update(|project| {
                project.mobile_thread = Some(thread.clone());
                project.mobile_socket = Some(socket);
                Ok(())
            })
            .await?;
        Ok(Some(thread))
    }

    pub async fn forward_events(
        &mut self,
        events: &broadcast::Sender<Value>,
        store: &Store,
        mobile_thread: Option<&str>,
    ) -> Result<()> {
        loop {
            match self
                .client
                .next_event()
                .await
                .context("Embedded App Server disconnected")?
            {
                AppServerEvent::ServerNotification(notice) => {
                    let event = serde_json::to_value(notice)?;
                    if let Some(thread) = mobile_thread
                        && event["method"] == "item/completed"
                        && event["params"]["threadId"] == thread
                    {
                        mobile::save_item(store, thread, &event["params"]["item"]).await?;
                    }
                    if event["method"] == "turn/completed"
                        || (event["method"] == "item/completed"
                            && event["params"]["item"]["type"] == "agentMessage")
                    {
                        let _ = events.send(event);
                    }
                }
                AppServerEvent::ServerRequest(request) => {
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
                AppServerEvent::Lagged { skipped } => {
                    bail!("Embedded App Server dropped {skipped} events");
                }
                AppServerEvent::Disconnected { message } => {
                    bail!("Quarks App Server disconnected: {message}")
                }
                _ => {}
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

pub(crate) async fn call(
    handle: &AppServerRequestHandle,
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
    handle: AppServerRequestHandle,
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
