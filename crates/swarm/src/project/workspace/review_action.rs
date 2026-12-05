use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::forge::validate_commit;
use crate::project::review_job::{
  ReviewActionAccountChanged, ReviewActionSelection, ReviewActionUnconfirmed, ReviewJobs, WorkspaceApprovalStatus,
  WorkspaceMergeResult,
};
use crate::project::reviews::{ProjectReview, SharedReviewLink};

use super::review::{review_error, workspace_review_auth};
use super::{WorkspaceConnection, WorkspaceError, WorkspaceReviewLink, WorkspaceReviewPin, workspace_state_root};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceReviewActionKind {
  Approve,
  SquashMerge,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceReviewActionRequest {
  pub job: Uuid,
  pub request_id: Uuid,
  pub pin: WorkspaceReviewPin,
  pub action: WorkspaceReviewActionKind,
  pub link: WorkspaceReviewLink,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceReviewActionStatusRequest {
  pub job: Uuid,
  pub request_id: Option<Uuid>,
  pub pin: WorkspaceReviewPin,
  pub action: WorkspaceReviewActionKind,
  pub link: WorkspaceReviewLink,
}

#[derive(Debug, Serialize)]
pub struct WorkspaceReviewActionPreview {
  #[serde(flatten)]
  pub request: WorkspaceReviewActionRequest,
  pub github_account: String,
}

#[derive(Debug, Serialize)]
pub struct WorkspaceReviewActionReceipt {
  #[serde(flatten)]
  pub request: WorkspaceReviewActionRequest,
  pub status: WorkspaceReviewActionState,
  pub review_id: Option<u64>,
  pub merge_commit: Option<String>,
  pub merge_parent: Option<String>,
  pub shared_review_published: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceReviewActionState {
  Unknown,
  NotSent,
  Approved,
  Merged,
  Pending,
  Queued,
  WrongParent,
}

pub(super) struct PendingReviewAction {
  request: WorkspaceReviewActionRequest,
  link: SharedReviewLink,
  root: PathBuf,
  author: u64,
}

impl WorkspaceConnection {
  /// Preview the exact open PR and the GitHub account that would perform the action.
  pub async fn preview_review_action(
    &self,
    job: Uuid,
    pin: WorkspaceReviewPin,
    action: WorkspaceReviewActionKind,
    link: WorkspaceReviewLink,
    state_dir: Option<&Path>,
  ) -> Result<WorkspaceReviewActionPreview, WorkspaceError> {
    validate_pin(job, &pin)?;
    let profile_scope = self.coordinator_profile.review_action_scope().await?;
    let root = workspace_state_root(state_dir).await?;
    let reviews = ReviewJobs::new(&self.client, &self.credential);
    let current = reviews.current(job).await.map_err(action_error)?;
    verify_link(&link, &current)?;
    let auth = workspace_review_auth()
      .await
      .map_err(|_| WorkspaceError::ForgeUnavailable)?;
    reviews
      .verify_action_preview(
        selection(job, &pin, &current.link, profile_scope),
        &auth,
        action == WorkspaceReviewActionKind::SquashMerge,
      )
      .await
      .map_err(action_error)?;
    self.coordinator_profile.review_action_scope().await?;
    let request = WorkspaceReviewActionRequest {
      job,
      request_id: Uuid::new_v4(),
      pin,
      action,
      link,
    };
    *self
      .review_action_preview
      .lock()
      .map_err(|_| WorkspaceError::ProtocolError)? = Some(PendingReviewAction {
      request: request.clone(),
      link: current.link,
      root,
      author: auth.author_id(),
    });
    Ok(WorkspaceReviewActionPreview {
      request,
      github_account: auth.account_label(),
    })
  }

  /// Confirm a single preview. Repeating an already consumed request only checks its status.
  pub async fn confirm_review_action(
    &self,
    request: WorkspaceReviewActionRequest,
    state_dir: Option<&Path>,
  ) -> Result<WorkspaceReviewActionReceipt, WorkspaceError> {
    validate_pin(request.job, &request.pin)?;
    if request.request_id.is_nil() {
      return Err(WorkspaceError::ReviewActionUnavailable);
    }
    let profile_scope = self.coordinator_profile.review_action_scope().await?;
    let root = workspace_state_root(state_dir).await?;
    let approved = {
      let mut pending = self
        .review_action_preview
        .lock()
        .map_err(|_| WorkspaceError::ProtocolError)?;
      if let Some(preview) = pending
        .as_ref()
        .filter(|preview| preview.request.request_id == request.request_id)
      {
        if preview.request != request || preview.root != root {
          return Err(WorkspaceError::ReviewChanged);
        }
        pending.take()
      } else {
        None
      }
    };
    let status_request = WorkspaceReviewActionStatusRequest::from(&request);
    let Some(approved) = approved else {
      return self
        .review_action_status(status_request, state_dir)
        .await?
        .ok_or(WorkspaceError::ReviewActionUnavailable);
    };
    let auth = workspace_review_auth()
      .await
      .map_err(|_| WorkspaceError::ForgeUnavailable)?;
    if auth.author_id() != approved.author {
      return Err(WorkspaceError::ReviewActionAccountChanged);
    }
    self.coordinator_profile.review_action_scope().await?;
    let reviews = ReviewJobs::new(&self.client, &self.credential);
    let exact = selection(request.job, &request.pin, &approved.link, profile_scope);
    let result = match request.action {
      WorkspaceReviewActionKind::Approve => reviews
        .submit_pinned_approval(&root, exact, request.request_id, &auth)
        .await
        .map(|(id, shared)| {
          WorkspaceReviewActionReceipt::approval(request.clone(), WorkspaceApprovalStatus::Approved(id), shared)
        }),
      WorkspaceReviewActionKind::SquashMerge => reviews
        .merge_pinned(&root, exact, request.request_id, &auth)
        .await
        .map(|receipt| {
          WorkspaceReviewActionReceipt::merge(
            request.clone(),
            WorkspaceMergeResult::Merged {
              commit: receipt.merge_commit,
              parent: receipt.merge_parent,
            },
            receipt.shared_review_published,
          )
        }),
    };
    match result {
      Ok(receipt) => {
        self.verify_review_action_link(request.job, &request.link).await?;
        Ok(receipt)
      }
      Err(error) => {
        let failure = action_error(error);
        match self.review_action_status(status_request, state_dir).await {
          Ok(Some(receipt)) => Ok(receipt),
          Ok(None) => Err(failure),
          Err(
            status_error @ (WorkspaceError::AccessRevoked
            | WorkspaceError::InvalidProfile
            | WorkspaceError::ReviewActionAccountChanged),
          ) => Err(status_error),
          Err(_) if failure == WorkspaceError::ReviewActionUnavailable => Err(WorkspaceError::ReviewActionUnconfirmed),
          Err(_) => Err(failure),
        }
      }
    }
  }

  /// Read the exact original receipt, or the newest one on this profile, pin and account.
  pub async fn review_action_status(
    &self,
    request: WorkspaceReviewActionStatusRequest,
    state_dir: Option<&Path>,
  ) -> Result<Option<WorkspaceReviewActionReceipt>, WorkspaceError> {
    validate_pin(request.job, &request.pin)?;
    if request.request_id.is_some_and(|id| id.is_nil()) {
      return Err(WorkspaceError::ReviewActionUnavailable);
    }
    let profile_scope = self.coordinator_profile.review_action_scope().await?;
    let root = workspace_state_root(state_dir).await?;
    let current = self.verify_review_action_link(request.job, &request.link).await?;
    let reviews = ReviewJobs::new(&self.client, &self.credential);
    let exact = selection(request.job, &request.pin, &current.link, profile_scope);
    let receipt = match request.action {
      WorkspaceReviewActionKind::Approve => reviews
        .pinned_approval_status(&root, exact, request.request_id)
        .await
        .map(|status| {
          status.map(|(id, status)| WorkspaceReviewActionReceipt::approval(request.with_id(id), status, false))
        }),
      WorkspaceReviewActionKind::SquashMerge => reviews
        .pinned_merge_status(&root, exact, request.request_id)
        .await
        .map(|status| {
          status.map(|(id, status)| WorkspaceReviewActionReceipt::merge(request.with_id(id), status, false))
        }),
    }
    .map_err(action_error)?;
    if let Some(receipt) = &receipt
      && self
        .verify_review_action_link(receipt.request.job, &receipt.request.link)
        .await?
        .link
        != current.link
    {
      return Err(WorkspaceError::ReviewChanged);
    }
    Ok(receipt)
  }

  async fn verify_review_action_link(
    &self,
    job: Uuid,
    link: &WorkspaceReviewLink,
  ) -> Result<ProjectReview, WorkspaceError> {
    let current = ReviewJobs::new(&self.client, &self.credential)
      .current(job)
      .await
      .map_err(action_error)?;
    self.coordinator_profile.review_action_scope().await?;
    verify_link(link, &current)?;
    Ok(current)
  }
}

impl From<&WorkspaceReviewActionRequest> for WorkspaceReviewActionStatusRequest {
  fn from(request: &WorkspaceReviewActionRequest) -> Self {
    Self {
      job: request.job,
      request_id: Some(request.request_id),
      pin: request.pin.clone(),
      action: request.action,
      link: request.link.clone(),
    }
  }
}

impl WorkspaceReviewActionStatusRequest {
  fn with_id(self, request_id: Uuid) -> WorkspaceReviewActionRequest {
    WorkspaceReviewActionRequest {
      job: self.job,
      request_id,
      pin: self.pin,
      action: self.action,
      link: self.link,
    }
  }
}

impl WorkspaceReviewActionReceipt {
  fn approval(
    request: WorkspaceReviewActionRequest,
    outcome: WorkspaceApprovalStatus,
    shared_review_published: bool,
  ) -> Self {
    let (status, review_id) = match outcome {
      WorkspaceApprovalStatus::Unknown => (WorkspaceReviewActionState::Unknown, None),
      WorkspaceApprovalStatus::NotSent => (WorkspaceReviewActionState::NotSent, None),
      WorkspaceApprovalStatus::Approved(id) => (WorkspaceReviewActionState::Approved, Some(id)),
    };
    Self {
      request,
      status,
      review_id,
      merge_commit: None,
      merge_parent: None,
      shared_review_published,
    }
  }

  fn merge(
    request: WorkspaceReviewActionRequest,
    outcome: WorkspaceMergeResult,
    shared_review_published: bool,
  ) -> Self {
    use WorkspaceReviewActionState as State;
    let (status, merge_commit, merge_parent) = match outcome {
      WorkspaceMergeResult::Unknown => (State::Unknown, None, None),
      WorkspaceMergeResult::NotSent => (State::NotSent, None, None),
      WorkspaceMergeResult::Pending => (State::Pending, None, None),
      WorkspaceMergeResult::Queued => (State::Queued, None, None),
      WorkspaceMergeResult::Merged { commit, parent } => (State::Merged, Some(commit), Some(parent)),
      WorkspaceMergeResult::WrongParent { commit, parent } => (State::WrongParent, Some(commit), parent),
    };
    Self {
      request,
      status,
      review_id: None,
      merge_commit,
      merge_parent,
      shared_review_published,
    }
  }
}

fn selection<'a>(
  job: Uuid,
  pin: &'a WorkspaceReviewPin,
  link: &'a SharedReviewLink,
  profile_scope: [u8; 32],
) -> ReviewActionSelection<'a> {
  ReviewActionSelection {
    job,
    epoch: pin.epoch,
    base: &pin.base_sha,
    head: &pin.head_sha,
    link,
    profile_scope,
  }
}

fn validate_pin(job: Uuid, pin: &WorkspaceReviewPin) -> Result<(), WorkspaceError> {
  if job.is_nil()
    || pin.epoch == 0
    || validate_commit(&pin.base_sha).is_err()
    || validate_commit(&pin.head_sha).is_err()
  {
    return Err(WorkspaceError::ReviewChanged);
  }
  Ok(())
}

fn verify_link(link: &WorkspaceReviewLink, current: &ProjectReview) -> Result<(), WorkspaceError> {
  if *link != WorkspaceReviewLink::from(current.link.clone()) {
    return Err(WorkspaceError::ReviewChanged);
  }
  Ok(())
}

fn action_error(error: anyhow::Error) -> WorkspaceError {
  if error.is::<ReviewActionAccountChanged>() {
    return WorkspaceError::ReviewActionAccountChanged;
  }
  if error.is::<ReviewActionUnconfirmed>() {
    return WorkspaceError::ReviewActionUnconfirmed;
  }
  match review_error(error) {
    WorkspaceError::ProtocolError => WorkspaceError::ReviewActionUnavailable,
    code => code,
  }
}
