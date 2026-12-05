use std::future::Future;

use uuid::Uuid;

use crate::forge::{ReviewAuth, validate_commit};
use crate::project::review_job::{FeedbackIdConflict, FeedbackRequest, ReviewJobs};
use crate::project::reviews::validate_feedback_note;
use crate::project::transport::ProjectHttpError;

use super::review::{review_error, workspace_review_auth};
use super::{WorkspaceConnection, WorkspaceError, WorkspaceFeedbackReceipt, WorkspaceReviewPin};

impl WorkspaceConnection {
  /// Submit an explicitly approved note or recover the same request.
  pub async fn send_review_feedback(
    &self,
    job: Uuid,
    id: Uuid,
    pin: WorkspaceReviewPin,
    note: String,
    route_to_worker: bool,
  ) -> Result<WorkspaceFeedbackReceipt, WorkspaceError> {
    self
      .send_review_feedback_with_auth(job, id, pin, note, route_to_worker, workspace_review_auth())
      .await
  }

  pub(super) async fn send_review_feedback_with_auth(
    &self,
    job: Uuid,
    id: Uuid,
    pin: WorkspaceReviewPin,
    note: String,
    route_to_worker: bool,
    auth: impl Future<Output = anyhow::Result<ReviewAuth>>,
  ) -> Result<WorkspaceFeedbackReceipt, WorkspaceError> {
    validate_selection(job, id, &pin)?;
    validate_feedback_note(&note).map_err(|_| WorkspaceError::InvalidFeedback)?;
    let reviews = self.feedback_jobs();
    reviews
      .feedback_with_auth(
        job,
        FeedbackRequest {
          id,
          expected_epoch: Some(pin.epoch),
          base_sha: pin.base_sha.clone(),
          head_sha: pin.head_sha.clone(),
          note,
          route_to_worker,
        },
        auth,
      )
      .await
      .map_err(feedback_error)?;
    // Reauthenticate and project the current receipt, including historical
    // status when the original submission was acknowledged after a revision.
    self
      .review_feedback_status(job, id, pin)
      .await?
      .filter(|receipt| receipt.route_to_worker == route_to_worker)
      .ok_or(WorkspaceError::ProtocolError)
  }

  /// Read only this member's receipt for the supplied pin using project access.
  pub async fn review_feedback_status(
    &self,
    job: Uuid,
    id: Uuid,
    pin: WorkspaceReviewPin,
  ) -> Result<Option<WorkspaceFeedbackReceipt>, WorkspaceError> {
    validate_selection(job, id, &pin)?;
    let receipt = self
      .feedback_jobs()
      .feedback_status(job, id)
      .await
      .map_err(feedback_error)?;
    Ok(receipt.filter(|receipt| {
      receipt.job == job
        && receipt.id == id
        && receipt.epoch == pin.epoch
        && receipt.base_sha == pin.base_sha
        && receipt.head_sha == pin.head_sha
    }))
  }

  fn feedback_jobs(&self) -> ReviewJobs<'_> {
    ReviewJobs::new(&self.client, &self.credential)
  }
}

fn validate_selection(job: Uuid, id: Uuid, pin: &WorkspaceReviewPin) -> Result<(), WorkspaceError> {
  if job.is_nil() || id.is_nil() {
    return Err(WorkspaceError::InvalidFeedback);
  }
  if pin.epoch == 0 || validate_commit(&pin.base_sha).is_err() || validate_commit(&pin.head_sha).is_err() {
    return Err(WorkspaceError::ReviewChanged);
  }
  Ok(())
}

fn feedback_error(error: anyhow::Error) -> WorkspaceError {
  use reqwest::StatusCode;

  if error.is::<FeedbackIdConflict>() {
    return WorkspaceError::FeedbackRejected;
  }
  match error.downcast_ref::<ProjectHttpError>().map(|response| response.status) {
    Some(StatusCode::CONFLICT | StatusCode::BAD_REQUEST) => WorkspaceError::FeedbackRejected,
    _ => review_error(error),
  }
}
