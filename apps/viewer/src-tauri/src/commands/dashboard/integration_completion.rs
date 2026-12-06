use serde::Deserialize;
use tauri::{Runtime, State, WebviewWindow};
use tokn_coordinator::workspace::{
  WorkspaceIntegrationCompletion, WorkspaceIntegrationConfirmRequest, WorkspaceIntegrationPreview,
  WorkspaceIntegrationSelection,
};
use uuid::Uuid;

use super::{CommandResult, DashboardConnections};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IntegrationSelectionRequest {
  connection_id: Uuid,
  selection: WorkspaceIntegrationSelection,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConfirmIntegrationRequest {
  connection_id: Uuid,
  completion_request: WorkspaceIntegrationConfirmRequest,
}

#[tauri::command]
pub(crate) async fn swarm_preview_integration_completion<R: Runtime>(
  window: WebviewWindow<R>,
  state: State<'_, DashboardConnections>,
  request: IntegrationSelectionRequest,
) -> CommandResult<WorkspaceIntegrationPreview> {
  let label = window.label();
  let connection = state.get(label, request.connection_id)?;
  state
    .request_exclusive(
      label,
      request.connection_id,
      &connection,
      &connection.integration_reads,
      connection.connection.preview_integration_completion(request.selection),
    )
    .await
}

#[tauri::command]
pub(crate) async fn swarm_confirm_integration_completion<R: Runtime>(
  window: WebviewWindow<R>,
  state: State<'_, DashboardConnections>,
  request: ConfirmIntegrationRequest,
) -> CommandResult<WorkspaceIntegrationCompletion> {
  let label = window.label();
  let connection = state.get(label, request.connection_id)?;
  state
    .request_exclusive(
      label,
      request.connection_id,
      &connection,
      &connection.integration_mutations,
      connection
        .connection
        .confirm_integration_completion(request.completion_request),
    )
    .await
}

#[tauri::command]
pub(crate) async fn swarm_integration_completion_status<R: Runtime>(
  window: WebviewWindow<R>,
  state: State<'_, DashboardConnections>,
  request: IntegrationSelectionRequest,
) -> CommandResult<Option<WorkspaceIntegrationCompletion>> {
  let label = window.label();
  let connection = state.get(label, request.connection_id)?;
  state
    .request_exclusive(
      label,
      request.connection_id,
      &connection,
      &connection.integration_reads,
      connection.connection.integration_completion_status(request.selection),
    )
    .await
}
