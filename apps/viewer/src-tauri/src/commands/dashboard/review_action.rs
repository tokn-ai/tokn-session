use serde::Deserialize;
use tauri::{Runtime, State, WebviewWindow};
use tokn_coordinator::workspace::{
  WorkspaceReviewActionKind, WorkspaceReviewActionPreview, WorkspaceReviewActionReceipt, WorkspaceReviewActionRequest,
  WorkspaceReviewActionStatusRequest, WorkspaceReviewLink, WorkspaceReviewPin,
};
use uuid::Uuid;

use super::{CommandResult, DashboardConnections};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PreviewReviewActionRequest {
  connection_id: Uuid,
  job: Uuid,
  pin: WorkspaceReviewPin,
  action: WorkspaceReviewActionKind,
  link: WorkspaceReviewLink,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConfirmReviewActionRequest {
  connection_id: Uuid,
  action_request: WorkspaceReviewActionRequest,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReviewActionStatusRequest {
  connection_id: Uuid,
  action_request: WorkspaceReviewActionStatusRequest,
}

#[tauri::command]
pub(crate) async fn swarm_preview_review_action<R: Runtime>(
  window: WebviewWindow<R>,
  state: State<'_, DashboardConnections>,
  request: PreviewReviewActionRequest,
) -> CommandResult<WorkspaceReviewActionPreview> {
  let label = window.label();
  let connection = state.get(label, request.connection_id)?;
  state
    .request_exclusive(
      label,
      request.connection_id,
      &connection,
      &connection.review_action_reads,
      connection
        .connection
        .preview_review_action(request.job, request.pin, request.action, request.link, None),
    )
    .await
}

#[tauri::command]
pub(crate) async fn swarm_confirm_review_action<R: Runtime>(
  window: WebviewWindow<R>,
  state: State<'_, DashboardConnections>,
  request: ConfirmReviewActionRequest,
) -> CommandResult<WorkspaceReviewActionReceipt> {
  let label = window.label();
  let connection = state.get(label, request.connection_id)?;
  state
    .request_exclusive(
      label,
      request.connection_id,
      &connection,
      &connection.review_action_mutations,
      connection
        .connection
        .confirm_review_action(request.action_request, None),
    )
    .await
}

#[tauri::command]
pub(crate) async fn swarm_review_action_status<R: Runtime>(
  window: WebviewWindow<R>,
  state: State<'_, DashboardConnections>,
  request: ReviewActionStatusRequest,
) -> CommandResult<Option<WorkspaceReviewActionReceipt>> {
  let label = window.label();
  let connection = state.get(label, request.connection_id)?;
  state
    .request_exclusive(
      label,
      request.connection_id,
      &connection,
      &connection.review_action_reads,
      connection.connection.review_action_status(request.action_request, None),
    )
    .await
}
