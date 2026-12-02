use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicI64;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use codex_app_server::{
    AppServerRuntimeOptions, AppServerTransport, PluginStartupTasks, RemoteControlStartupMode,
};
use codex_app_server_client::{
    AppServerClient, DEFAULT_IN_PROCESS_CHANNEL_CAPACITY, RemoteAppServerClient,
    RemoteAppServerConnectArgs, RemoteAppServerEndpoint,
};
use codex_app_server_protocol::{RemoteControlConnectionStatus, RemoteControlPairingStartResponse};
use codex_arg0::Arg0DispatchPaths;
use codex_config::LoaderOverrides;
use codex_protocol::protocol::SessionSource;
use codex_utils_cli::CliConfigOverrides;
use codex_websocket_auth::WebsocketAuthSettings;
use serde_json::{Value, json};

use crate::engine::{UPSTREAM_COMPATIBILITY_VERSION, call};
use crate::project::{Input, Store};

pub const INBOX_NAME: &str = "Quarks Inbox";
pub const SETUP_MESSAGE: &str =
    "Quarks Inbox setup. Briefly tell the user that they can send tasks here.";

pub struct Runtime(tokio::task::JoinHandle<std::io::Result<codex_app_server::AppServerExit>>);

impl Drop for Runtime {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub async fn start(
    paths: Arg0DispatchPaths,
    home: &Path,
    loader: LoaderOverrides,
    windows_sandbox: Option<&str>,
) -> Result<(AppServerClient, Runtime, PathBuf)> {
    codex_app_server::set_embedded_remote_control_host("Quarks", UPSTREAM_COMPATIBILITY_VERSION);
    let directory = std::env::temp_dir().join("quarks-mobile");
    let socket = directory.join(format!("{}.sock", std::process::id()));
    let transport = AppServerTransport::UnixSocket {
        socket_path: socket.clone().try_into()?,
    };
    let raw_overrides = windows_sandbox
        .iter()
        .map(|mode| format!("windows.sandbox={mode}"))
        .collect();
    let mut runtime = Runtime(tokio::spawn(
        codex_app_server::run_main_with_transport_options(
            paths,
            CliConfigOverrides { raw_overrides },
            loader,
            true,
            false,
            transport,
            SessionSource::VSCode,
            WebsocketAuthSettings::default(),
            AppServerRuntimeOptions {
                codex_home: Some(home.to_path_buf().try_into()?),
                remote_control_startup_mode: RemoteControlStartupMode::EnabledEphemeral,
                install_shutdown_signal_handler: false,
                plugin_startup_tasks: PluginStartupTasks::Skip,
                ..Default::default()
            },
        ),
    ));
    let client = tokio::select! {
        outcome = &mut runtime.0 => {
            outcome??;
            bail!("Quarks mobile App Server exited before opening its control socket");
        }
        result = tokio::time::timeout(Duration::from_secs(25), async {
            loop {
                if let Ok(client) = connect(&socket).await {
                    break client;
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        }) => result.context("Quarks mobile control socket did not become ready")?,
    };
    Ok((client, runtime, socket))
}

async fn connect(socket: &Path) -> Result<AppServerClient> {
    let client = RemoteAppServerClient::connect(RemoteAppServerConnectArgs {
        endpoint: RemoteAppServerEndpoint::UnixSocket {
            socket_path: socket.to_path_buf().try_into()?,
        },
        required_human_approval: false,
        client_name: "quarks".into(),
        client_version: env!("CARGO_PKG_VERSION").into(),
        experimental_api: true,
        mcp_server_openai_form_elicitation: false,
        opt_out_notification_methods: vec![],
        channel_capacity: DEFAULT_IN_PROCESS_CHANNEL_CAPACITY,
    })
    .await?;
    Ok(AppServerClient::Remote(client))
}

pub async fn pair(store: &Store) -> Result<RemoteControlPairingStartResponse> {
    let project = store.read().await?;
    let socket = project
        .mobile_socket
        .context("Start Quarks with serve --mobile first")?;
    let client = connect(&socket)
        .await
        .context("Connect to the running Quarks mobile host")?;
    let handle = client.request_handle();
    let counter = AtomicI64::new(0);
    let result = tokio::time::timeout(Duration::from_secs(45), async {
        loop {
            let status = call(&handle, &counter, "remoteControl/status/read", json!(null)).await?;
            match serde_json::from_value(status["status"].clone())? {
                RemoteControlConnectionStatus::Connected => break,
                RemoteControlConnectionStatus::Connecting => {
                    tokio::time::sleep(Duration::from_millis(500)).await
                }
                RemoteControlConnectionStatus::Errored => {
                    bail!("OpenAI remote control enrollment failed. Check the Quarks host log.")
                }
                RemoteControlConnectionStatus::Disabled => {
                    bail!("Remote control is disabled for this host or workspace")
                }
            }
        }
        let response = call(
            &handle,
            &counter,
            "remoteControl/pairing/start",
            json!({"manualCode": true}),
        )
        .await?;
        let pairing: RemoteControlPairingStartResponse = serde_json::from_value(response)?;
        ensure!(
            pairing.manual_pairing_code.is_some(),
            "OpenAI did not issue a manual pairing code"
        );
        Ok(pairing)
    })
    .await
    .context("Waiting for OpenAI remote control enrollment or pairing timed out")?;
    client.shutdown().await?;
    result
}

pub async fn save_item(store: &Store, thread: &str, item: &Value) -> Result<()> {
    if let Some(input) = input_from_item(thread, item) {
        store.update(|state| state.submit(input)).await?;
    }
    Ok(())
}

fn input_from_item(thread: &str, item: &Value) -> Option<Input> {
    if item["type"] != "userMessage" || item["clientId"] == "quarks-mobile-setup" {
        return None;
    }
    let id = item["id"].as_str()?;
    let content = item["content"].as_array()?;
    let text = content
        .iter()
        .map(|part| {
            (part["type"] == "text")
                .then(|| part["text"].as_str())
                .flatten()
        })
        .collect::<Option<Vec<_>>>()?
        .join("\n");
    if text.trim().is_empty() {
        return None;
    }
    if text == SETUP_MESSAGE {
        return None;
    }
    Some(Input {
        id: format!("mobile:{thread}:{id}"),
        text,
        task: None,
        candidate: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn mobile_text_is_idempotent_and_excludes_non_text_items() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path(), dir.path()).await?;
        let item = json!({"type":"userMessage", "id":"message", "content":[{"type":"text", "text":"研究成交量"}]});
        save_item(&store, "inbox", &item).await?;
        save_item(&store, "inbox", &item).await?;
        let mut setup = item.clone();
        setup["clientId"] = "quarks-mobile-setup".into();
        setup["id"] = "setup".into();
        save_item(&store, "inbox", &setup).await?;
        save_item(
            &store,
            "inbox",
            &json!({"type":"userMessage","id":"attachment","content":[{"type":"image"}]}),
        )
        .await?;
        let state = store.read().await?;
        assert_eq!(state.messages.len(), 1);
        assert_eq!(state.messages[0].input.text, "研究成交量");
        Ok(())
    }
}
