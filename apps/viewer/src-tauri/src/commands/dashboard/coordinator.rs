use serde::Deserialize;
use tauri::{Runtime, State, WebviewWindow};
use tokn_coordinator::workspace::{
  WorkspaceCoordinator, WorkspaceCoordinatorStartPreview, WorkspaceCoordinatorStartRequest,
  WorkspaceCoordinatorStartSelection, WorkspaceCoordinatorStartStatus, WorkspaceCoordinatorTaskReceipt,
  WorkspaceCoordinatorTaskRequest,
};
use uuid::Uuid;

use super::{CommandResult, DashboardConnections};

pub(crate) mod conversation;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CoordinatorRequest {
  connection_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PreviewCoordinatorStartRequest {
  connection_id: Uuid,
  selection: WorkspaceCoordinatorStartSelection,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConfirmCoordinatorStartRequest {
  connection_id: Uuid,
  start_request: WorkspaceCoordinatorStartRequest,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CoordinatorStartStatusRequest {
  connection_id: Uuid,
  request_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SendCoordinatorTaskRequest {
  connection_id: Uuid,
  task_request: WorkspaceCoordinatorTaskRequest,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CoordinatorTaskStatusRequest {
  connection_id: Uuid,
  coordinator_id: Uuid,
  request_id: Uuid,
}

#[tauri::command]
pub(crate) async fn swarm_private_coordinator<R: Runtime>(
  window: WebviewWindow<R>,
  state: State<'_, DashboardConnections>,
  request: CoordinatorRequest,
) -> CommandResult<Option<WorkspaceCoordinator>> {
  let label = window.label();
  let connection = state.get(label, request.connection_id)?;
  state
    .request_exclusive(
      label,
      request.connection_id,
      &connection,
      &connection.coordinator,
      connection.connection.private_coordinator(None),
    )
    .await
}

#[tauri::command]
pub(crate) async fn swarm_preview_coordinator_start<R: Runtime>(
  window: WebviewWindow<R>,
  state: State<'_, DashboardConnections>,
  request: PreviewCoordinatorStartRequest,
) -> CommandResult<WorkspaceCoordinatorStartPreview> {
  let label = window.label();
  let connection = state.get(label, request.connection_id)?;
  state
    .request_exclusive(
      label,
      request.connection_id,
      &connection,
      &connection.coordinator,
      connection.connection.preview_coordinator_start(request.selection, None),
    )
    .await
}

#[tauri::command]
pub(crate) async fn swarm_confirm_coordinator_start<R: Runtime>(
  window: WebviewWindow<R>,
  state: State<'_, DashboardConnections>,
  request: ConfirmCoordinatorStartRequest,
) -> CommandResult<WorkspaceCoordinatorStartStatus> {
  let label = window.label();
  let connection = state.get(label, request.connection_id)?;
  let executable = std::env::current_exe().map_err(|_| "unavailable")?;
  state
    .request_exclusive(
      label,
      request.connection_id,
      &connection,
      &connection.coordinator,
      connection
        .connection
        .confirm_coordinator_start(request.start_request, None, &executable, &executable),
    )
    .await
}

#[tauri::command]
pub(crate) async fn swarm_coordinator_start_status<R: Runtime>(
  window: WebviewWindow<R>,
  state: State<'_, DashboardConnections>,
  request: CoordinatorStartStatusRequest,
) -> CommandResult<Option<WorkspaceCoordinatorStartStatus>> {
  let label = window.label();
  let connection = state.get(label, request.connection_id)?;
  state
    .request_exclusive(
      label,
      request.connection_id,
      &connection,
      &connection.coordinator,
      connection.connection.coordinator_start_status(request.request_id, None),
    )
    .await
}

#[tauri::command]
pub(crate) async fn swarm_send_coordinator_task<R: Runtime>(
  window: WebviewWindow<R>,
  state: State<'_, DashboardConnections>,
  request: SendCoordinatorTaskRequest,
) -> CommandResult<WorkspaceCoordinatorTaskReceipt> {
  let label = window.label();
  let connection = state.get(label, request.connection_id)?;
  let executable = std::env::current_exe().map_err(|_| "unavailable")?;
  state
    .request_exclusive(
      label,
      request.connection_id,
      &connection,
      &connection.coordinator,
      connection
        .connection
        .send_coordinator_task(request.task_request, None, &executable, &executable),
    )
    .await
}

#[tauri::command]
pub(crate) async fn swarm_coordinator_task_status<R: Runtime>(
  window: WebviewWindow<R>,
  state: State<'_, DashboardConnections>,
  request: CoordinatorTaskStatusRequest,
) -> CommandResult<Option<WorkspaceCoordinatorTaskReceipt>> {
  let label = window.label();
  let connection = state.get(label, request.connection_id)?;
  state
    .request_exclusive(
      label,
      request.connection_id,
      &connection,
      &connection.coordinator,
      connection
        .connection
        .coordinator_task_status(request.coordinator_id, request.request_id, None),
    )
    .await
}
