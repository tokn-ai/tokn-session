use std::{
  collections::HashMap,
  path::{Path, PathBuf},
  sync::{Arc, Mutex},
};

use serde::{Deserialize, Serialize};
use tauri::{Runtime, State, WebviewWindow};
use tokio_util::sync::CancellationToken;
use tokn_swarm::workspace::{WorkspaceConnection, WorkspaceError, WorkspaceSnapshot};
use uuid::Uuid;

type CommandResult<T> = Result<T, &'static str>;

#[derive(Default)]
pub(crate) struct SwarmConnections {
  windows: Mutex<HashMap<String, Slot>>,
}

struct Slot {
  connection_id: Uuid,
  cancel: CancellationToken,
  connected: Option<Arc<Connected>>,
}

struct Connected {
  connection: WorkspaceConnection,
  cancel: CancellationToken,
  watch: tokio::sync::Mutex<()>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OpenRequest {
  profile_dir: String,
  port: u16,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WatchRequest {
  connection_id: Uuid,
  after: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CloseRequest {
  connection_id: Uuid,
}

#[derive(Serialize)]
pub(crate) struct OpenedWorkspace {
  connection_id: Uuid,
  snapshot: WorkspaceSnapshot,
}

impl SwarmConnections {
  fn begin(&self, window: &str) -> CommandResult<(Uuid, CancellationToken)> {
    let connection_id = Uuid::new_v4();
    let cancel = CancellationToken::new();
    let mut windows = self.windows.lock().map_err(|_| "unavailable")?;
    if let Some(previous) = windows.insert(
      window.to_owned(),
      Slot {
        connection_id,
        cancel: cancel.clone(),
        connected: None,
      },
    ) {
      previous.cancel.cancel();
    }
    Ok((connection_id, cancel))
  }

  fn establish(&self, window: &str, id: Uuid, connection: WorkspaceConnection) -> CommandResult<()> {
    let mut windows = self.windows.lock().map_err(|_| "unavailable")?;
    let slot = windows
      .get_mut(window)
      .filter(|slot| slot.connection_id == id)
      .ok_or("closed")?;
    slot.connected = Some(Arc::new(Connected {
      connection,
      cancel: slot.cancel.clone(),
      watch: tokio::sync::Mutex::new(()),
    }));
    Ok(())
  }

  fn get(&self, window: &str, id: Uuid) -> CommandResult<Arc<Connected>> {
    self
      .windows
      .lock()
      .map_err(|_| "unavailable")?
      .get(window)
      .filter(|slot| slot.connection_id == id)
      .and_then(|slot| slot.connected.clone())
      .ok_or("closed")
  }

  fn close(&self, window: &str, id: Option<Uuid>) {
    let Ok(mut windows) = self.windows.lock() else { return };
    if windows
      .get(window)
      .is_some_and(|slot| id.is_none_or(|id| id == slot.connection_id))
      && let Some(slot) = windows.remove(window)
    {
      slot.cancel.cancel();
    }
  }

  pub(crate) fn close_window(&self, window: &str) {
    self.close(window, None);
  }

  pub(crate) fn close_all(&self) {
    if let Ok(mut windows) = self.windows.lock() {
      for (_, slot) in windows.drain() {
        slot.cancel.cancel();
      }
    }
  }
}

#[tauri::command]
pub(crate) async fn swarm_open<R: Runtime>(
  window: WebviewWindow<R>,
  state: State<'_, SwarmConnections>,
  request: OpenRequest,
) -> CommandResult<OpenedWorkspace> {
  let profile = profile_directory(&request.profile_dir)?;
  let label = window.label();
  let (connection_id, cancel) = state.begin(label)?;
  let opened = tokio::select! {
    biased;
    _ = cancel.cancelled() => Err("closed"),
    result = WorkspaceConnection::open(&profile, request.port) => result.map_err(error_code),
  };
  match opened {
    Ok((connection, snapshot)) => {
      state.establish(label, connection_id, connection)?;
      Ok(OpenedWorkspace {
        connection_id,
        snapshot,
      })
    }
    Err(error) => {
      state.close(label, Some(connection_id));
      Err(error)
    }
  }
}

#[tauri::command]
pub(crate) async fn swarm_watch<R: Runtime>(
  window: WebviewWindow<R>,
  state: State<'_, SwarmConnections>,
  request: WatchRequest,
) -> CommandResult<Option<WorkspaceSnapshot>> {
  let label = window.label();
  let connection = state.get(label, request.connection_id)?;
  let _watch = connection.watch.try_lock().map_err(|_| "busy")?;
  let result = tokio::select! {
    biased;
    _ = connection.cancel.cancelled() => Err("closed"),
    update = connection.connection.watch(request.after) => update.map_err(error_code),
  };
  // A profile switch may have completed in the same scheduler turn as a read.
  state.get(label, request.connection_id)?;
  if matches!(result, Err("access_revoked" | "protocol_error")) {
    state.close(label, Some(request.connection_id));
  }
  result
}

#[tauri::command]
pub(crate) async fn swarm_close<R: Runtime>(
  window: WebviewWindow<R>,
  state: State<'_, SwarmConnections>,
  request: CloseRequest,
) -> CommandResult<()> {
  state.close(window.label(), Some(request.connection_id));
  Ok(())
}

fn profile_directory(input: &str) -> CommandResult<PathBuf> {
  let input = input.trim();
  if let Some(relative) = input.strip_prefix("~/") {
    return dirs::home_dir()
      .map(|home| home.join(relative))
      .ok_or("invalid_profile");
  }
  let path = Path::new(input);
  if path.is_absolute() {
    Ok(path.to_owned())
  } else {
    Err("invalid_profile")
  }
}

fn error_code(error: WorkspaceError) -> &'static str {
  match error {
    WorkspaceError::InvalidProfile => "invalid_profile",
    WorkspaceError::AccessRevoked => "access_revoked",
    WorkspaceError::Unavailable => "unavailable",
    WorkspaceError::CursorReset => "cursor_reset",
    WorkspaceError::ProtocolError => "protocol_error",
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::{Value, json};

  #[test]
  fn window_scopes_and_replacement_cancel_only_the_selected_handle() {
    let state = SwarmConnections::default();
    let (main_id, main) = state.begin("main").unwrap();
    let (peer_id, peer) = state.begin("peer").unwrap();
    state.close("peer", Some(main_id));
    assert!(!peer.is_cancelled());

    let (next_id, next) = state.begin("main").unwrap();
    assert!(main.is_cancelled());
    assert!(!next.is_cancelled());
    state.close("main", Some(main_id));
    state.close("main", Some(peer_id));
    assert!(!next.is_cancelled());
    state.close("main", Some(next_id));
    assert!(next.is_cancelled());
    assert!(!peer.is_cancelled());

    state.close_all();
    assert!(peer.is_cancelled());
  }

  #[test]
  fn command_rejects_relative_profile_paths() {
    assert_eq!(profile_directory("profiles/reviewer"), Err("invalid_profile"));
    assert_eq!(profile_directory("  "), Err("invalid_profile"));
    if let Some(home) = dirs::home_dir() {
      assert_eq!(
        profile_directory("~/profiles/reviewer"),
        Ok(home.join("profiles/reviewer"))
      );
    }
  }

  #[test]
  fn swarm_ipc_uses_typed_requests_and_rejects_unknown_connections() {
    let app = tauri::test::mock_builder()
      .manage(SwarmConnections::default())
      .invoke_handler(tauri::generate_handler![swarm_open, swarm_watch, swarm_close])
      .build(tauri::test::mock_context(tauri::test::noop_assets()))
      .unwrap();
    let window = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
      .build()
      .unwrap();
    let invoke = |command: &str, request: Value| {
      tauri::test::get_ipc_response(
        &window,
        tauri::webview::InvokeRequest {
          cmd: command.into(),
          callback: tauri::ipc::CallbackFn(0),
          error: tauri::ipc::CallbackFn(1),
          url: if cfg!(windows) {
            "http://tauri.localhost"
          } else {
            "tauri://localhost"
          }
          .parse()
          .unwrap(),
          body: tauri::ipc::InvokeBody::Json(json!({ "request": request })),
          headers: Default::default(),
          invoke_key: tauri::test::INVOKE_KEY.to_owned(),
        },
      )
      .map(|body| body.deserialize::<Value>().unwrap())
    };
    let unknown = Uuid::new_v4();
    assert_eq!(
      invoke("swarm_open", json!({ "profile_dir": "relative/name", "port": 7668 })),
      Err(json!("invalid_profile"))
    );
    assert_eq!(
      invoke("swarm_watch", json!({ "connection_id": unknown, "after": 6 })),
      Err(json!("closed"))
    );
    assert_eq!(
      invoke("swarm_close", json!({ "connection_id": unknown })),
      Ok(Value::Null)
    );
  }
}
