use std::{
  ffi::OsStr,
  future::Future,
  path::{Path, PathBuf},
};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use tokn_session_storage::find_executable;
use uuid::Uuid;

use crate::forge::{ReviewAuth, validate_commit};
use crate::project::review_history::{ReviewHistoryJobs, ReviewReadError};
use crate::project::reviews::{ReviewEvidence, ReviewRevision, SharedReviewLink};
use crate::project::transport::ProjectFeatureUnavailable;

use super::{
  WorkspaceCiFailure, WorkspaceConnection, WorkspaceError, WorkspaceFailureDiagnostics, WorkspaceReviewEvidence,
  WorkspaceReviewLink,
};

#[derive(Serialize)]
pub struct WorkspaceReviewHistory {
  pub job: Uuid,
  pub link: WorkspaceReviewLink,
  pub current_epoch: u64,
  pub revisions: Vec<WorkspaceReviewRevision>,
}

#[derive(Serialize)]
pub struct WorkspaceReviewRevision {
  pub epoch: u64,
  pub evidence: WorkspaceReviewEvidence,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceReviewPin {
  pub epoch: u64,
  pub base_sha: String,
  pub head_sha: String,
}

/// Local forge content for an explicit, verified read by this workspace member.
#[derive(Serialize)]
pub struct WorkspaceReviewDocument {
  pub job: Uuid,
  pub link: WorkspaceReviewLink,
  pub current_epoch: u64,
  pub revision: WorkspaceReviewRevision,
  pub diff: String,
  pub discussion: WorkspaceInlineDiscussion,
}

#[derive(Serialize)]
pub struct WorkspaceInlineDiscussion {
  pub observed_base_sha: String,
  pub observed_head_sha: String,
  pub diff_source: WorkspaceReviewDiffSource,
  pub comments: Vec<WorkspaceInlineComment>,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceReviewDiffSource {
  PullRequest,
  Compare,
}

#[derive(Serialize)]
pub struct WorkspaceInlineComment {
  pub id: String,
  pub path: String,
  pub author: Option<String>,
  pub body: String,
  pub reply_to: Option<String>,
  pub anchor: WorkspaceInlineAnchor,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkspaceInlineAnchor {
  Current {
    side: WorkspaceReviewSide,
    line: u32,
    start_side: Option<WorkspaceReviewSide>,
    start_line: Option<u32>,
  },
  Historical {
    line: u32,
    start_line: Option<u32>,
  },
  Unavailable,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceReviewSide {
  Left,
  Right,
}

impl WorkspaceConnection {
  /// List the shared review history using only the connection's teammate credential.
  pub async fn review_history(&self, job: Uuid) -> Result<WorkspaceReviewHistory, WorkspaceError> {
    let history = ReviewHistoryJobs::new(&self.client, &self.credential)
      .list(job)
      .await
      .map_err(review_error)?;
    Ok(WorkspaceReviewHistory {
      job,
      link: history.link.into(),
      current_epoch: history.current_epoch,
      revisions: history.revisions.into_iter().map(Into::into).collect(),
    })
  }

  /// Open the selected retained review with the local GitHub CLI account.
  pub async fn inspect_review(
    &self,
    job: Uuid,
    pin: WorkspaceReviewPin,
  ) -> Result<WorkspaceReviewDocument, WorkspaceError> {
    self.inspect_review_with_auth(job, pin, workspace_review_auth()).await
  }

  pub(super) async fn inspect_review_with_auth(
    &self,
    job: Uuid,
    pin: WorkspaceReviewPin,
    auth: impl Future<Output = anyhow::Result<ReviewAuth>>,
  ) -> Result<WorkspaceReviewDocument, WorkspaceError> {
    if pin.epoch == 0 || validate_commit(&pin.base_sha).is_err() || validate_commit(&pin.head_sha).is_err() {
      return Err(WorkspaceError::ReviewChanged);
    }
    let history = ReviewHistoryJobs::new(&self.client, &self.credential)
      .inspect_pinned(job, pin.epoch, (&pin.base_sha, &pin.head_sha), auth)
      .await
      .map_err(review_error)?;
    Ok(WorkspaceReviewDocument {
      job,
      link: history.link.into(),
      current_epoch: history.current_epoch,
      revision: history.revision.into(),
      diff: history.diff.ok_or(WorkspaceError::ProtocolError)?,
      discussion: history.discussion.ok_or(WorkspaceError::ProtocolError)?.into(),
    })
  }
}

pub(in crate::project) async fn workspace_review_auth() -> anyhow::Result<ReviewAuth> {
  let executable = tokio::task::spawn_blocking(|| {
    let path = std::env::var_os("PATH");
    let fallbacks: &[&Path] = if cfg!(target_os = "macos") {
      &[Path::new("/opt/homebrew/bin/gh"), Path::new("/usr/local/bin/gh")]
    } else {
      &[]
    };
    workspace_gh_executable(path.as_deref(), fallbacks)
  })
  .await?
  .context("Could not find the GitHub CLI executable for the local workspace")?;
  ReviewAuth::connect_using(executable.as_os_str()).await
}

pub(super) fn workspace_gh_executable(search_path: Option<&OsStr>, fallbacks: &[&Path]) -> Option<PathBuf> {
  find_executable(Path::new("gh"), search_path)
    .or_else(|| fallbacks.iter().find_map(|path| find_executable(path, None)))
}

pub(super) fn review_error(error: anyhow::Error) -> WorkspaceError {
  match error.downcast_ref::<ReviewReadError>() {
    Some(ReviewReadError::Unavailable) => WorkspaceError::ReviewUnavailable,
    Some(ReviewReadError::Changed) => WorkspaceError::ReviewChanged,
    Some(ReviewReadError::ForgeUnavailable) => WorkspaceError::ForgeUnavailable,
    None if error.is::<ProjectFeatureUnavailable>() => WorkspaceError::ReviewUnavailable,
    None => WorkspaceError::from_read(error),
  }
}

impl From<SharedReviewLink> for WorkspaceReviewLink {
  fn from(link: SharedReviewLink) -> Self {
    Self {
      repository: link.repository,
      number: link.number,
      base_branch: link.base_branch,
      head_branch: link.head_branch,
    }
  }
}

impl From<ReviewRevision> for WorkspaceReviewRevision {
  fn from(revision: ReviewRevision) -> Self {
    Self {
      epoch: revision.epoch,
      evidence: revision.evidence.into(),
    }
  }
}

impl From<ReviewEvidence> for WorkspaceReviewEvidence {
  fn from(evidence: ReviewEvidence) -> Self {
    Self {
      base_sha: evidence.base_sha,
      head_sha: evidence.head_sha,
      ci: evidence.ci.into(),
      failure_diagnostics: evidence
        .failure_diagnostics
        .map(|diagnostics| WorkspaceFailureDiagnostics {
          checks: diagnostics
            .checks
            .into_iter()
            .map(|check| WorkspaceCiFailure {
              source: check.source.as_str(),
              label: check.label,
              conclusion: check.conclusion.as_str(),
            })
            .collect(),
          omitted_count: diagnostics.omitted_count,
        }),
      open: evidence.open,
      draft: evidence.draft,
      merged: evidence.merged,
      merge_commit: evidence.merge_commit,
    }
  }
}
