use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::board::validate_slug;
use crate::project::integration_close::{
  IntegrationClose, IntegrationCloseError, IntegrationCompletion, IntegrationPin, IntegrationSelection,
};
use crate::project::review_job::ReviewJobs;
use crate::project::reviews::SharedReviewLink;
use crate::project::transport::{ProjectFeatureUnavailable, ProjectHttpError, retryable_project_read};
use crate::project::{ProjectSnapshot, SharedJob};

use super::review::{review_error, workspace_review_auth};
use super::{WorkspaceConnection, WorkspaceError, WorkspaceReviewLink, WorkspaceTarget, WorkspaceWorktreeStatus};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceIntegrationPin {
  pub job: Uuid,
  pub epoch: u64,
  pub base_sha: String,
  pub head_sha: String,
  pub merge_commit: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceIntegrationSelection {
  pub task: String,
  pub board_revision: u64,
  pub pin: WorkspaceIntegrationPin,
  pub link: WorkspaceReviewLink,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceIntegrationConfirmRequest {
  pub request_id: Uuid,
  pub selection: WorkspaceIntegrationSelection,
}

#[derive(Serialize)]
pub struct WorkspaceIntegrationPreview {
  pub request: WorkspaceIntegrationConfirmRequest,
  pub worktree: WorkspaceIntegrationWorktree,
}

#[derive(Serialize)]
pub struct WorkspaceIntegrationWorktree {
  pub owner: Uuid,
  pub provider: String,
  pub target: WorkspaceTarget,
  pub preparation_revision: Option<u64>,
  pub observed_head: Option<String>,
  pub status: Option<WorkspaceWorktreeStatus>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct WorkspaceIntegrationCompletion {
  pub task: String,
  pub completed_by: Uuid,
  pub completed_by_name: String,
  pub link: WorkspaceReviewLink,
  pub integration: WorkspaceIntegrationPin,
}

pub(super) struct PendingIntegration {
  request: WorkspaceIntegrationConfirmRequest,
  link: SharedReviewLink,
}

impl WorkspaceConnection {
  /// Verify the selected integration and preview its shared worker checkout for confirmation.
  pub async fn preview_integration_completion(
    &self,
    selection: WorkspaceIntegrationSelection,
  ) -> Result<WorkspaceIntegrationPreview, WorkspaceError> {
    let (selection, pin) = selection.normalize()?;
    self.coordinator_profile.verify_saved().await?;
    let close = self.integration_close();
    let exact = selection.with_pin(&pin);
    let snapshot = close.snapshot().await.map_err(integration_error)?;
    let checked = close.pending(&snapshot, exact).await.map_err(integration_error)?;
    require_pending(&snapshot, &pin, &selection.link, &checked.link)?;
    let auth = workspace_review_auth()
      .await
      .map_err(|_| WorkspaceError::ForgeUnavailable)?;
    ReviewJobs::verify_integration_with_auth(&checked.link, &pin, &auth)
      .await
      .map_err(integration_error)?;
    // Publish a preview only while the same task, candidate, and profile still apply.
    let latest = close.snapshot().await.map_err(integration_error)?;
    close
      .require_assignee(&latest, &selection.task)
      .map_err(integration_error)?;
    if latest.board_revision != selection.board_revision {
      return Err(WorkspaceError::IntegrationChanged);
    }
    require_pending(&latest, &pin, &selection.link, &checked.link)?;
    self.coordinator_profile.verify_saved().await?;
    let request = WorkspaceIntegrationConfirmRequest {
      request_id: Uuid::new_v4(),
      selection,
    };
    let job = latest
      .jobs
      .iter()
      .find(|job| job.id == pin.job && job.task == request.selection.task)
      .ok_or(WorkspaceError::IntegrationChanged)?;
    let worktree = WorkspaceIntegrationWorktree::from(job);
    *self
      .integration_preview
      .lock()
      .map_err(|_| WorkspaceError::ProtocolError)? = Some(PendingIntegration {
      request: request.clone(),
      link: checked.link,
    });
    Ok(WorkspaceIntegrationPreview { request, worktree })
  }

  /// Revalidate and publish a confirmed completion, or recover the exact existing record.
  pub async fn confirm_integration_completion(
    &self,
    request: WorkspaceIntegrationConfirmRequest,
  ) -> Result<WorkspaceIntegrationCompletion, WorkspaceError> {
    if request.request_id.is_nil() {
      return Err(WorkspaceError::IntegrationUnavailable);
    }
    let WorkspaceIntegrationConfirmRequest { request_id, selection } = request;
    let (selection, pin) = selection.normalize()?;
    self.coordinator_profile.verify_saved().await?;
    let close = self.integration_close();
    let exact = selection.with_pin(&pin);
    let snapshot = close.snapshot().await.map_err(integration_error)?;
    close
      .require_assignee(&snapshot, &selection.task)
      .map_err(integration_error)?;
    if let Some(saved) = saved_completion(&close, &snapshot, exact, &selection.link)? {
      if saved.completed_by != self.credential.member_id {
        return Err(WorkspaceError::IntegrationChanged);
      }
      self.coordinator_profile.verify_saved().await?;
      return Ok(saved);
    }
    let approved = {
      let mut pending = self
        .integration_preview
        .lock()
        .map_err(|_| WorkspaceError::ProtocolError)?;
      let prepared = pending
        .as_ref()
        .filter(|preview| preview.request.request_id == request_id)
        .ok_or(WorkspaceError::IntegrationUnavailable)?;
      if prepared.request.selection != selection {
        return Err(WorkspaceError::IntegrationChanged);
      }
      pending.take().ok_or(WorkspaceError::IntegrationUnavailable)?
    };
    let checked = close.pending(&snapshot, exact).await.map_err(integration_error)?;
    require_pending(&snapshot, &pin, &selection.link, &checked.link)?;
    if checked.link != approved.link {
      return Err(WorkspaceError::IntegrationChanged);
    }
    let auth = workspace_review_auth()
      .await
      .map_err(|_| WorkspaceError::ForgeUnavailable)?;
    ReviewJobs::verify_integration_with_auth(&checked.link, &pin, &auth)
      .await
      .map_err(integration_error)?;
    self.coordinator_profile.verify_saved().await?;
    match close.publish(exact, &checked).await {
      Ok(saved) => {
        self.coordinator_profile.verify_saved().await?;
        Ok(saved.into())
      }
      Err(error) if retryable_project_read(&error) => match self.integration_completion_status(selection).await {
        Ok(Some(saved)) if saved.completed_by == self.credential.member_id => Ok(saved),
        Err(
          error @ (WorkspaceError::AccessRevoked | WorkspaceError::InvalidProfile | WorkspaceError::IntegrationChanged),
        ) => Err(error),
        _ => Err(WorkspaceError::IntegrationUnconfirmed),
      },
      Err(error)
        if error
          .downcast_ref::<ProjectHttpError>()
          .is_some_and(|error| error.status == reqwest::StatusCode::FORBIDDEN) =>
      {
        Err(WorkspaceError::IntegrationNotAssignee)
      }
      Err(error) => Err(integration_error(error)),
    }
  }

  /// Read a matching shared completion without contacting GitHub or modifying the task.
  pub async fn integration_completion_status(
    &self,
    selection: WorkspaceIntegrationSelection,
  ) -> Result<Option<WorkspaceIntegrationCompletion>, WorkspaceError> {
    let (selection, pin) = selection.normalize()?;
    self.coordinator_profile.verify_saved().await?;
    let close = self.integration_close();
    let snapshot = close.snapshot().await.map_err(integration_error)?;
    self.coordinator_profile.verify_saved().await?;
    saved_completion(&close, &snapshot, selection.with_pin(&pin), &selection.link)
  }

  fn integration_close(&self) -> IntegrationClose<'_> {
    IntegrationClose {
      client: &self.client,
      credential: &self.credential,
    }
  }
}

impl WorkspaceIntegrationSelection {
  fn normalize(mut self) -> Result<(Self, IntegrationPin), WorkspaceError> {
    validate_slug(&self.task).map_err(|_| WorkspaceError::IntegrationChanged)?;
    let pin = IntegrationPin {
      job: self.pin.job,
      epoch: self.pin.epoch,
      base_sha: self.pin.base_sha.clone(),
      head_sha: self.pin.head_sha.clone(),
      merge_commit: self.pin.merge_commit.clone(),
    }
    .normalized()
    .map_err(|_| WorkspaceError::IntegrationChanged)?;
    self.pin = pin.clone().into();
    Ok((self, pin))
  }

  fn with_pin<'a>(&'a self, pin: &'a IntegrationPin) -> IntegrationSelection<'a> {
    IntegrationSelection {
      task: &self.task,
      board_revision: self.board_revision,
      pin,
    }
  }
}

impl From<IntegrationPin> for WorkspaceIntegrationPin {
  fn from(pin: IntegrationPin) -> Self {
    Self {
      job: pin.job,
      epoch: pin.epoch,
      base_sha: pin.base_sha,
      head_sha: pin.head_sha,
      merge_commit: pin.merge_commit,
    }
  }
}

impl From<IntegrationCompletion> for WorkspaceIntegrationCompletion {
  fn from(saved: IntegrationCompletion) -> Self {
    Self {
      task: saved.task,
      completed_by: saved.completed_by,
      completed_by_name: saved.completed_by_name,
      link: saved.link.into(),
      integration: saved.integration.into(),
    }
  }
}

impl From<&SharedJob> for WorkspaceIntegrationWorktree {
  fn from(job: &SharedJob) -> Self {
    Self {
      owner: job.owner,
      provider: job.provider.clone(),
      target: job.target.clone().into(),
      preparation_revision: job.preparation_revision,
      observed_head: job
        .observation
        .as_ref()
        .and_then(|observation| observation.head.clone()),
      status: job.observation.as_ref().map(|observation| observation.worktree.into()),
    }
  }
}

fn require_pending(
  snapshot: &ProjectSnapshot,
  pin: &IntegrationPin,
  link: &WorkspaceReviewLink,
  expected_link: &SharedReviewLink,
) -> Result<(), WorkspaceError> {
  if !snapshot.pending_integrations.contains(pin) || WorkspaceReviewLink::from(expected_link.clone()) != *link {
    return Err(WorkspaceError::IntegrationChanged);
  }
  Ok(())
}

fn saved_completion(
  close: &IntegrationClose<'_>,
  snapshot: &ProjectSnapshot,
  exact: IntegrationSelection<'_>,
  link: &WorkspaceReviewLink,
) -> Result<Option<WorkspaceIntegrationCompletion>, WorkspaceError> {
  let Some(saved) = close.saved(snapshot, exact).map_err(integration_error)? else {
    return Ok(None);
  };
  if WorkspaceReviewLink::from(saved.link.clone()) != *link {
    return Err(WorkspaceError::IntegrationChanged);
  }
  Ok(Some(saved.clone().into()))
}

fn integration_error(error: anyhow::Error) -> WorkspaceError {
  match error.downcast_ref::<IntegrationCloseError>() {
    Some(IntegrationCloseError::Changed) => return WorkspaceError::IntegrationChanged,
    Some(IntegrationCloseError::NotAssignee) => return WorkspaceError::IntegrationNotAssignee,
    Some(IntegrationCloseError::Unavailable) => return WorkspaceError::IntegrationUnavailable,
    Some(IntegrationCloseError::WrongParent) => return WorkspaceError::IntegrationWrongParent,
    None => {}
  }
  if error.is::<ProjectFeatureUnavailable>() {
    return WorkspaceError::IntegrationUnavailable;
  }
  if error
    .downcast_ref::<ProjectHttpError>()
    .is_some_and(|error| error.status == reqwest::StatusCode::CONFLICT)
  {
    return WorkspaceError::IntegrationChanged;
  }
  match review_error(error) {
    WorkspaceError::ReviewChanged => WorkspaceError::IntegrationChanged,
    WorkspaceError::ReviewUnavailable => WorkspaceError::IntegrationUnavailable,
    other => other,
  }
}
