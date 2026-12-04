use std::{
  collections::HashMap,
  future::Future,
  path::{Path, PathBuf},
  sync::{Arc, Mutex},
};

use serde::{Deserialize, Serialize};
use tauri::{Runtime, State, WebviewWindow};
use tokio_util::sync::CancellationToken;
use tokn_swarm::workspace::{WorkspaceConnection, WorkspaceError, WorkspaceLocalWorktree, WorkspaceSnapshot};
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
  inspection: tokio::sync::Mutex<()>,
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
pub(crate) struct InspectWorktreeRequest {
  connection_id: Uuid,
  job: Uuid,
  state_dir: Option<String>,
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
      inspection: tokio::sync::Mutex::new(()),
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

  async fn read<T>(
    &self,
    window: &str,
    id: Uuid,
    cancel: &CancellationToken,
    request: impl Future<Output = Result<T, WorkspaceError>>,
  ) -> CommandResult<T> {
    let result = tokio::select! {
      biased;
      _ = cancel.cancelled() => return Err("closed"),
      result = request => result.map_err(error_code),
    };
    // A profile switch may have completed in the same scheduler turn as a read.
    self.get(window, id)?;
    result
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
  let result = state
    .read(
      label,
      request.connection_id,
      &connection.cancel,
      connection.connection.watch(request.after),
    )
    .await;
  if matches!(result, Err("access_revoked" | "protocol_error")) {
    state.close(label, Some(request.connection_id));
  }
  result
}

#[tauri::command]
pub(crate) async fn swarm_inspect_worktree<R: Runtime>(
  window: WebviewWindow<R>,
  state: State<'_, SwarmConnections>,
  request: InspectWorktreeRequest,
) -> CommandResult<WorkspaceLocalWorktree> {
  let label = window.label();
  let connection = state.get(label, request.connection_id)?;
  let _inspection = connection.inspection.try_lock().map_err(|_| "busy")?;
  let state_dir = request
    .state_dir
    .as_deref()
    .map(|input| local_directory(input).ok_or("invalid_state_dir"))
    .transpose()?;
  let result = state
    .read(
      label,
      request.connection_id,
      &connection.cancel,
      connection
        .connection
        .inspect_worktree(request.job, state_dir.as_deref()),
    )
    .await;
  if matches!(result, Err("access_revoked")) {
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
  local_directory(input.trim()).ok_or("invalid_profile")
}

fn local_directory(input: &str) -> Option<PathBuf> {
  let path = if let Some(relative) = input.strip_prefix("~/") {
    dirs::home_dir()?.join(relative)
  } else {
    Path::new(input).to_owned()
  };
  if path.is_absolute() { Some(path) } else { None }
}

fn error_code(error: WorkspaceError) -> &'static str {
  match error {
    WorkspaceError::InvalidProfile => "invalid_profile",
    WorkspaceError::AccessRevoked => "access_revoked",
    WorkspaceError::Unavailable => "unavailable",
    WorkspaceError::CursorReset => "cursor_reset",
    WorkspaceError::ProtocolError => "protocol_error",
    WorkspaceError::NotLocalRunner => "not_local_runner",
    WorkspaceError::InvalidStateDir => "invalid_state_dir",
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::{Value, json};
  use tauri::Manager;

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
  fn profile_and_state_folders_accept_only_absolute_or_home_relative_paths() {
    assert_eq!(local_directory("profiles/reviewer"), None);
    assert_eq!(local_directory("  "), None);
    if let Some(home) = dirs::home_dir() {
      assert_eq!(
        profile_directory("  ~/profiles/reviewer  "),
        Ok(home.join("profiles/reviewer"))
      );
      let state = home.join("runner state ");
      assert_eq!(local_directory("~/runner state "), Some(state.clone()));
      assert_eq!(local_directory(state.to_str().unwrap()), Some(state));
    }
  }

  #[tokio::test]
  async fn profile_switch_or_window_close_cancels_an_in_flight_read() {
    for replace in [false, true] {
      let state = SwarmConnections::default();
      let (connection_id, cancel) = state.begin("main").unwrap();
      let (started, ready) = tokio::sync::oneshot::channel();
      let read = state.read("main", connection_id, &cancel, async {
        started.send(()).unwrap();
        std::future::pending::<Result<(), WorkspaceError>>().await
      });
      let disconnect = async {
        ready.await.unwrap();
        if replace {
          state.begin("main").unwrap();
        } else {
          state.close_window("main");
        }
      };
      let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(1), async {
        tokio::join!(read, disconnect)
      })
      .await
      .expect("disconnection cancels a pending read");
      assert_eq!(result, Err("closed"));
    }
  }

  #[tokio::test]
  async fn a_profile_switch_discards_a_result_that_resolves_in_the_same_poll() {
    let state = SwarmConnections::default();
    let (connection_id, cancel) = state.begin("main").unwrap();
    let result = state
      .read("main", connection_id, &cancel, async {
        state.begin("main").unwrap();
        Ok("private result from previous profile")
      })
      .await;
    assert_eq!(result, Err("closed"));
  }

  #[test]
  fn swarm_ipc_uses_typed_requests_and_rejects_unknown_connections() {
    let app = tauri::test::mock_builder()
      .manage(SwarmConnections::default())
      .invoke_handler(tauri::generate_handler![
        swarm_open,
        swarm_watch,
        swarm_inspect_worktree,
        swarm_close
      ])
      .build(tauri::test::mock_context(tauri::test::noop_assets()))
      .unwrap();
    let window = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
      .build()
      .unwrap();
    let peer = tauri::WebviewWindowBuilder::new(&app, "peer", Default::default())
      .build()
      .unwrap();
    let invoke = |window, command: &str, request: Value| {
      tauri::test::get_ipc_response(
        window,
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
    let job = Uuid::new_v4();
    assert_eq!(
      invoke(
        &window,
        "swarm_open",
        json!({ "profile_dir": "relative/name", "port": 7668 })
      ),
      Err(json!("invalid_profile"))
    );
    assert_eq!(
      invoke(&window, "swarm_watch", json!({ "connection_id": unknown, "after": 6 })),
      Err(json!("closed"))
    );
    assert_eq!(
      invoke(
        &window,
        "swarm_inspect_worktree",
        json!({ "connection_id": unknown, "job": job })
      ),
      Err(json!("closed"))
    );
    let invalid_job = invoke(
      &window,
      "swarm_inspect_worktree",
      json!({ "connection_id": unknown, "job": "not a UUID" }),
    );
    assert!(invalid_job.is_err());
    assert_ne!(invalid_job, Err(json!("closed")));

    let state = app.state::<SwarmConnections>();
    let (main_id, main) = state.begin("main").unwrap();
    let (_, peer_cancel) = state.begin("peer").unwrap();
    assert_eq!(
      invoke(
        &peer,
        "swarm_inspect_worktree",
        json!({ "connection_id": main_id, "job": job, "state_dir": "~/runner-state" })
      ),
      Err(json!("closed"))
    );
    assert!(!main.is_cancelled() && !peer_cancel.is_cancelled());
    assert_eq!(
      invoke(&window, "swarm_close", json!({ "connection_id": unknown })),
      Ok(Value::Null)
    );
  }
}
