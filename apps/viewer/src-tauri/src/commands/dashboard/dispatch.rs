use std::path::PathBuf;

use serde::Deserialize;
use tauri::{Runtime, State, WebviewWindow};
use tokn_coordinator::workspace::{WorkspaceDispatchPreview, WorkspaceDispatchSelection, WorkspaceDispatchStatus};
use uuid::Uuid;

use super::{CommandResult, DashboardConnections};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PreviewDispatchRequest {
  connection_id: Uuid,
  selection: WorkspaceDispatchSelection,
  state_dir: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DispatchRequest {
  connection_id: Uuid,
  task: String,
  request_id: Uuid,
  state_dir: Option<PathBuf>,
}

#[tauri::command]
pub(crate) async fn swarm_preview_dispatch<R: Runtime>(
  window: WebviewWindow<R>,
  state: State<'_, DashboardConnections>,
  request: PreviewDispatchRequest,
) -> CommandResult<WorkspaceDispatchPreview> {
  let label = window.label();
  let connection = state.get(label, request.connection_id)?;
  state
    .request_exclusive(
      label,
      request.connection_id,
      &connection,
      &connection.dispatch,
      connection
        .connection
        .preview_dispatch(request.selection, request.state_dir.as_deref()),
    )
    .await
}

#[tauri::command]
pub(crate) async fn swarm_confirm_dispatch<R: Runtime>(
  window: WebviewWindow<R>,
  state: State<'_, DashboardConnections>,
  request: DispatchRequest,
) -> CommandResult<WorkspaceDispatchStatus> {
  let label = window.label();
  let connection = state.get(label, request.connection_id)?;
  let executable = std::env::current_exe().map_err(|_| "unavailable")?;
  state
    .request_exclusive(
      label,
      request.connection_id,
      &connection,
      &connection.dispatch,
      connection.connection.confirm_dispatch(
        &request.task,
        request.request_id,
        request.state_dir.as_deref(),
        &executable,
        &executable,
      ),
    )
    .await
}

#[tauri::command]
pub(crate) async fn swarm_dispatch_status<R: Runtime>(
  window: WebviewWindow<R>,
  state: State<'_, DashboardConnections>,
  request: DispatchRequest,
) -> CommandResult<WorkspaceDispatchStatus> {
  let label = window.label();
  let connection = state.get(label, request.connection_id)?;
  state
    .request_exclusive(
      label,
      request.connection_id,
      &connection,
      &connection.dispatch,
      connection
        .connection
        .dispatch_status(&request.task, request.request_id, request.state_dir.as_deref()),
    )
    .await
}
