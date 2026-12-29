//! Ask the user's CLI to locate or start its own local daemon. The launcher
//! is short-lived. Closing our WebSocket must leave the server and its other
//! clients alone.
use super::*;
use serde::Deserialize;
use std::process::Stdio;
use tokio::io::AsyncReadExt;

const MAX_REPLY: usize = 32 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DaemonReply {
  status: DaemonStatus,
  socket_path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum DaemonStatus {
  Started,
  AlreadyRunning,
}

fn endpoint(reply: &[u8]) -> Result<String, InteractionError> {
  let invalid = || InteractionError::unavailable("Codex did not confirm a local daemon socket");
  let DaemonReply {
    status: DaemonStatus::Started | DaemonStatus::AlreadyRunning,
    socket_path,
  } = serde_json::from_slice(reply).map_err(|_| invalid())?;
  let endpoint = format!("unix://{socket_path}");
  unix_socket_path(&endpoint).ok_or_else(invalid)?;
  Ok(endpoint)
}

async fn start(executable: &Path, cwd: &Path) -> Result<String, InteractionError> {
  let failed = || {
    InteractionError::unavailable(
      "Could not start the shared Codex daemon. Check `codex app-server daemon start` or select a private managed Codex profile.",
    )
  };
  // The native CLI serializes concurrent starts, probes the existing server
  // first and returns its actual rendezvous path for this CODEX_HOME.
  let mut launcher = tokio::process::Command::new(executable)
    .args(["app-server", "daemon", "start"])
    .current_dir(cwd)
    .stdin(Stdio::null())
    .stderr(Stdio::null())
    .stdout(Stdio::piped())
    .kill_on_drop(true)
    .spawn()
    .map_err(|_| failed())?;
  let mut output = Vec::new();
  launcher
    .stdout
    .take()
    .ok_or_else(failed)?
    .take(MAX_REPLY as u64 + 1)
    .read_to_end(&mut output)
    .await
    .map_err(|_| failed())?;
  if output.len() > MAX_REPLY || !launcher.wait().await.map_err(|_| failed())?.success() {
    return Err(failed());
  }
  endpoint(&output)
}

impl CodexAdapter {
  /// Connect as a local client, inheriting tools, plugins, roles and policies
  /// from Codex. No process handle, arguments or overrides are retained.
  pub async fn connect_cli_daemon(
    options: EndpointOptions,
    executable: &Path,
    cwd: &Path,
  ) -> Result<Self, InteractionError> {
    validate_options(&options)?;
    if !executable.is_absolute() || !cwd.is_absolute() {
      return Err(InteractionError::invalid(
        "Codex needs an absolute CLI path and working directory",
      ));
    }
    let endpoint = tokio::time::timeout(options.request_timeout, start(executable, cwd))
      .await
      .map_err(|_| InteractionError::unavailable("Timed out waiting for the Codex CLI daemon"))??;
    let (transport, incoming) = Transport::websocket(&endpoint, None, options.request_timeout).await?;
    Self::initialize(options, Connection::CliDaemon, transport, incoming, None).await
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn accepts_only_a_successful_local_daemon_start() {
    for status in ["started", "alreadyRunning"] {
      let reply = json!({"status":status, "socketPath":"/tmp/a b.sock","managedCodexPath":"/unused"});
      assert_eq!(
        endpoint(&serde_json::to_vec(&reply).unwrap()).unwrap(),
        "unix:///tmp/a b.sock"
      );
    }
    for reply in [
      json!({"status":"stopped","socketPath":"/tmp/rejected.sock"}),
      json!({"status":"started","socketPath":"ws://127.0.0.1:8228"}),
      json!({"status":"started","socketPath":"relative.sock"}),
      json!({"status":"started","socketPath":"//host/share"}),
      json!({"status":"started","socketPath":"/tmp/sock\n"}),
      json!({"socketPath":"/tmp/rejected.sock"}),
    ] {
      assert!(endpoint(&serde_json::to_vec(&reply).unwrap()).is_err());
    }
  }
}
