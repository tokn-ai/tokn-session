use std::{
  fmt,
  path::{Path, PathBuf},
  sync::Mutex,
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::artifacts::DecisionOutcome;
use super::cli::{load, local_state_dir, private_path, profile_path, snapshot};
use super::local_job::NotLocalRunner;
use super::publisher::WorkspaceObserver;
use super::reviews::CiState;
use super::transport::{Client, ProjectHttpError, retryable_project_read};
use super::worktree_job::{self, PrivateWorktreeStatus};
use super::{Credential, JobStatus, ProjectSnapshot, SharedTarget, WorktreeStatus};

mod coordinator;
mod dispatch;
mod feedback;
mod integration;
mod review;
mod review_action;
#[cfg(test)]
mod tests;

pub(super) use review::workspace_review_auth;

pub use super::coordinator::{
  WorkspaceCoordinator, WorkspaceCoordinatorLaunchState, WorkspaceCoordinatorProvider,
  WorkspaceCoordinatorStartPreview, WorkspaceCoordinatorStartRequest, WorkspaceCoordinatorStartSelection,
  WorkspaceCoordinatorStartStatus, WorkspaceCoordinatorStatus,
};
pub use super::review_job::{
  FeedbackReceipt as WorkspaceFeedbackReceipt, FeedbackReceiptDelivery as WorkspaceFeedbackDelivery,
};

pub use coordinator::{
  WorkspaceCoordinatorConversation, WorkspaceCoordinatorDelivery, WorkspaceCoordinatorTaskReceipt,
  WorkspaceCoordinatorTaskRequest,
};
pub use dispatch::{
  WorkspaceDispatchCheckout, WorkspaceDispatchPreview, WorkspaceDispatchProject, WorkspaceDispatchProvider,
  WorkspaceDispatchSelection, WorkspaceDispatchStatus, WorkspaceDispatchWorker,
};
pub use integration::{
  WorkspaceIntegrationCompletion, WorkspaceIntegrationConfirmRequest, WorkspaceIntegrationPin,
  WorkspaceIntegrationPreview, WorkspaceIntegrationSelection, WorkspaceIntegrationWorktree,
};
pub use review::{
  WorkspaceInlineAnchor, WorkspaceInlineComment, WorkspaceInlineDiscussion, WorkspaceReviewDiffSource,
  WorkspaceReviewDocument, WorkspaceReviewHistory, WorkspaceReviewPin, WorkspaceReviewRevision, WorkspaceReviewSide,
};
pub use review_action::{
  WorkspaceReviewActionKind, WorkspaceReviewActionPreview, WorkspaceReviewActionReceipt, WorkspaceReviewActionRequest,
  WorkspaceReviewActionState, WorkspaceReviewActionStatusRequest,
};

/// Access to a live project through a saved local teammate profile.
pub struct WorkspaceConnection {
  client: Client,
  credential: Credential,
  observer: WorkspaceObserver,
  coordinator_profile: coordinator::CoordinatorProfile,
  coordinator_start_preview: Mutex<Option<super::coordinator::StartupPlan>>,
  dispatch_preview: Mutex<Option<dispatch::PendingDispatch>>,
  review_action_preview: Mutex<Option<review_action::PendingReviewAction>>,
  integration_preview: Mutex<Option<integration::PendingIntegration>>,
}

impl WorkspaceConnection {
  /// Open the fixed profile file and authenticate before returning shared data.
  pub async fn open(profile_dir: &Path, port: u16) -> Result<(Self, WorkspaceSnapshot), WorkspaceError> {
    if !profile_dir.is_absolute() || port == 0 {
      return Err(WorkspaceError::InvalidProfile);
    }
    let directory = profile_dir.to_path_buf();
    let (profile_path, profile) = tokio::task::spawn_blocking(move || {
      let path = profile_path(Some(&directory))?;
      let profile = load(&path)?;
      Ok::<_, anyhow::Error>((path, profile))
    })
    .await
    .map_err(|_| WorkspaceError::InvalidProfile)?
    .map_err(|_| WorkspaceError::InvalidProfile)?;
    let connection = Self {
      client: Client::new(port, &profile.certificate_der).map_err(|_| WorkspaceError::InvalidProfile)?,
      observer: WorkspaceObserver::new(
        profile_path.clone(),
        port,
        &profile.credential,
        &profile.certificate_der,
      ),
      coordinator_profile: coordinator::CoordinatorProfile::new(profile_path, port, &profile),
      coordinator_start_preview: Mutex::new(None),
      credential: profile.credential,
      dispatch_preview: Mutex::new(None),
      review_action_preview: Mutex::new(None),
      integration_preview: Mutex::new(None),
    };
    let snapshot = connection.snapshot().await?;
    Ok((connection, snapshot))
  }

  /// Read the current view using the connection's original profile and pin.
  pub async fn snapshot(&self) -> Result<WorkspaceSnapshot, WorkspaceError> {
    let current = snapshot(&self.client, &self.credential)
      .await
      .map_err(WorkspaceError::from_read)?;
    self.shared_view(current)
  }

  /// Wait for a newer revision within the project server's watch window.
  pub async fn watch(&self, after: u64) -> Result<Option<WorkspaceSnapshot>, WorkspaceError> {
    let update = self
      .client
      .watch(&self.credential, after)
      .await
      .map_err(WorkspaceError::from_read)?;
    update
      .map(|current| {
        if current.revision <= after {
          return Err(WorkspaceError::ProtocolError);
        }
        self.shared_view(current)
      })
      .transpose()
  }

  /// Inspect an admitted job only where its original local runner is available.
  pub async fn inspect_worktree(
    &self,
    job: Uuid,
    state_dir: Option<&Path>,
  ) -> Result<WorkspaceLocalWorktree, WorkspaceError> {
    let state_root = workspace_state_root(state_dir).await?;
    let report = worktree_job::inspect_private(&self.client, &self.credential, &state_root, job)
      .await
      .map_err(|error| {
        if error.is::<NotLocalRunner>() {
          WorkspaceError::NotLocalRunner
        } else {
          WorkspaceError::from_read(error)
        }
      })?;
    if report.job != job {
      return Err(WorkspaceError::ProtocolError);
    }
    Ok(WorkspaceLocalWorktree {
      job: report.job,
      task: report.task,
      checkout_path: report
        .path
        .into_os_string()
        .into_string()
        .map_err(|_| WorkspaceError::ProtocolError)?,
      status: report.status.into(),
      checkout_branch: report.branch,
      checkout_head: report.head,
      cleanup_reason: report.cleanup_reason,
      safe_to_clean_up: report.safe_to_clean_up,
    })
  }

  fn shared_view(&self, current: ProjectSnapshot) -> Result<WorkspaceSnapshot, WorkspaceError> {
    if current.project_id != self.credential.project_id
      || !current
        .members
        .iter()
        .any(|member| member.id == self.credential.member_id)
    {
      return Err(WorkspaceError::ProtocolError);
    }
    Ok(WorkspaceSnapshot::from_project(current, self.credential.member_id))
  }
}

async fn workspace_state_root(state_dir: Option<&Path>) -> Result<PathBuf, WorkspaceError> {
  let state_dir = state_dir.map(Path::to_owned).or_else(|| {
    std::env::var_os(crate::preferred_env_name(
      crate::STATE_DIR_ENV,
      crate::LEGACY_STATE_DIR_ENV,
    ))
    .map(PathBuf::from)
  });
  if state_dir.as_ref().is_some_and(|path| !path.is_absolute()) {
    return Err(WorkspaceError::InvalidStateDir);
  }
  tokio::task::spawn_blocking(move || private_path(&local_state_dir(state_dir.as_deref())?))
    .await
    .map_err(|_| WorkspaceError::InvalidStateDir)?
    .map_err(|_| WorkspaceError::InvalidStateDir)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceError {
  InvalidProfile,
  AccessRevoked,
  Unavailable,
  CursorReset,
  ProtocolError,
  InvalidStateDir,
  NotLocalRunner,
  ReviewUnavailable,
  ReviewChanged,
  ReviewActionAccountChanged,
  ReviewActionUnavailable,
  ReviewActionUnconfirmed,
  IntegrationChanged,
  IntegrationNotAssignee,
  IntegrationUnavailable,
  IntegrationUnconfirmed,
  IntegrationWrongParent,
  ForgeUnavailable,
  InvalidFeedback,
  FeedbackRejected,
  DispatchChanged,
  DispatchUnassigned,
  DispatchTargetUnavailable,
  DispatchRequestUnavailable,
  DispatchUnconfirmed,
  DispatchObserverUnavailable,
  CoordinatorUnavailable,
  CoordinatorIncompatible,
  CoordinatorChanged,
  CoordinatorTaskChanged,
  InvalidCoordinatorOutcome,
  CoordinatorRequestUnavailable,
  CoordinatorUnconfirmed,
  CoordinatorStartConflict,
  CoordinatorStartChanged,
  CoordinatorStartTargetUnavailable,
}

impl WorkspaceError {
  fn from_read(error: anyhow::Error) -> Self {
    use reqwest::StatusCode;

    match error.downcast_ref::<ProjectHttpError>().map(|response| response.status) {
      Some(StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) => Self::AccessRevoked,
      Some(StatusCode::CONFLICT) => Self::CursorReset,
      _ if retryable_project_read(&error) => Self::Unavailable,
      _ => Self::ProtocolError,
    }
  }
}

impl fmt::Display for WorkspaceError {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter.write_str(match self {
      Self::InvalidProfile => "Choose a valid local project profile and port.",
      Self::AccessRevoked => "This profile no longer has access to the project.",
      Self::Unavailable => "The project is temporarily unavailable.",
      Self::CursorReset => "The project revision changed. Read the current snapshot.",
      Self::ProtocolError => "Could not verify the project response.",
      Self::InvalidStateDir => "Choose the absolute local state folder.",
      Self::NotLocalRunner => "The original runner for this job is unavailable on this client.",
      Self::ReviewUnavailable => "This job has no available pull request review history.",
      Self::ReviewChanged => "The selected review changed. Refresh the review history and try again.",
      Self::ReviewActionAccountChanged => "Use the original GitHub account for this review action.",
      Self::ReviewActionUnavailable => "The original review action is unavailable for this profile and revision.",
      Self::ReviewActionUnconfirmed => {
        "The review action is unconfirmed. Check its original request before continuing."
      }
      Self::IntegrationChanged => "The selected task or integration changed. Open its current details.",
      Self::IntegrationNotAssignee => "Only the current task assignee can record verified integration.",
      Self::IntegrationUnavailable => "The selected task integration is unavailable.",
      Self::IntegrationUnconfirmed => "The task completion is unconfirmed. Check its status before trying again.",
      Self::IntegrationWrongParent => "The merge parent differs from the reviewed base.",
      Self::ForgeUnavailable => "Could not access the linked pull request through the local GitHub CLI account.",
      Self::InvalidFeedback => "Enter valid review feedback before sending.",
      Self::FeedbackRejected => "The project rejected this review feedback.",
      Self::DispatchChanged => "The dispatch target or task changed. Preview the launch again.",
      Self::DispatchUnassigned => "Only the current assignee of an open task may launch a worker.",
      Self::DispatchTargetUnavailable => "Could not verify the selected worktree and base on this runner.",
      Self::DispatchRequestUnavailable => {
        "This launch request is unavailable on the original local profile and runner."
      }
      Self::DispatchUnconfirmed => "The launch outcome is unconfirmed. Check the original request before retrying.",
      Self::DispatchObserverUnavailable => "Could not start the detached observer. Check the original launch request.",
      Self::CoordinatorUnavailable => {
        "The private coordinator is unavailable on this client. Check the local coordinator."
      }
      Self::CoordinatorIncompatible => "The local Tokn daemon uses an incompatible Viewer API version.",
      Self::CoordinatorChanged => "The selected private coordinator changed. Refresh its status before sending.",
      Self::CoordinatorTaskChanged => {
        "The selected task or board revision changed. Select the current task before sending."
      }
      Self::InvalidCoordinatorOutcome => {
        "Enter a private outcome that fits with the selected task and uses supported characters."
      }
      Self::CoordinatorRequestUnavailable => {
        "This intake request is unavailable for the original task and coordinator."
      }
      Self::CoordinatorUnconfirmed => {
        "The coordinator request is unconfirmed. Check the original request before trying again."
      }
      Self::CoordinatorStartConflict => "A different private coordinator start is already reserved for this profile.",
      Self::CoordinatorStartChanged => "The local checkout or project board changed since preview.",
      Self::CoordinatorStartTargetUnavailable => "Could not inspect the selected local Git worktree, base, or remote.",
    })
  }
}

impl std::error::Error for WorkspaceError {}

/// Private job data returned only by the original runner's explicit inspection.
#[derive(Serialize)]
pub struct WorkspaceLocalWorktree {
  pub job: Uuid,
  pub task: String,
  pub checkout_path: String,
  pub status: WorkspaceInspectionStatus,
  pub checkout_branch: Option<String>,
  pub checkout_head: Option<String>,
  pub cleanup_reason: &'static str,
  pub safe_to_clean_up: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceInspectionStatus {
  Missing,
  Unavailable,
  Detached,
  Changed,
  Active,
  Dirty,
  Ready,
  SafeToCleanUp,
}

impl From<PrivateWorktreeStatus> for WorkspaceInspectionStatus {
  fn from(status: PrivateWorktreeStatus) -> Self {
    match status {
      PrivateWorktreeStatus::Missing => Self::Missing,
      PrivateWorktreeStatus::Unavailable => Self::Unavailable,
      PrivateWorktreeStatus::Detached => Self::Detached,
      PrivateWorktreeStatus::Changed => Self::Changed,
      PrivateWorktreeStatus::Active => Self::Active,
      PrivateWorktreeStatus::Dirty => Self::Dirty,
      PrivateWorktreeStatus::Ready => Self::Ready,
      PrivateWorktreeStatus::SafeToCleanUp => Self::SafeToCleanUp,
    }
  }
}

/// Explicit IPC view of data shared with all active project members.
#[derive(Serialize)]
pub struct WorkspaceSnapshot {
  pub project_id: Uuid,
  pub member_id: Uuid,
  pub revision: u64,
  pub board_revision: u64,
  pub brief: String,
  pub members: Vec<WorkspaceMember>,
  pub tasks: Vec<WorkspaceTask>,
  pub prepared_worktrees: Vec<WorkspacePreparedWorktree>,
  pub jobs: Vec<WorkspaceJob>,
  pub reviews: Vec<WorkspaceReview>,
  pub integration_completions: Vec<WorkspaceIntegrationCompletion>,
  pub artifacts: Vec<WorkspaceArtifact>,
  pub attention: Vec<WorkspaceAttentionItem>,
}

/// Shared attention references into the same authenticated workspace snapshot.
#[derive(Serialize)]
pub struct WorkspaceAttentionItem {
  pub kind: WorkspaceAttentionKind,
  pub task: String,
  pub job: Option<Uuid>,
  pub blocker: Option<Uuid>,
  pub review: Option<WorkspaceReviewPin>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub integration: Option<WorkspaceIntegrationPin>,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceAttentionKind {
  WorkerNeedsInput,
  TaskBlocker,
  WorktreeMissing,
  JobFailed,
  JobStopped,
  JobUnavailable,
  JobReportStale,
  CiFailing,
  IntegrationPending,
  OpenReview,
  ReviewUnobserved,
}

#[derive(Serialize)]
pub struct WorkspaceMember {
  pub id: Uuid,
  pub name: String,
  pub owner: bool,
}

#[derive(Serialize)]
pub struct WorkspaceTask {
  pub id: String,
  pub assignee: String,
  pub prompt: String,
  pub completed: bool,
}

#[derive(Serialize)]
pub struct WorkspacePreparedWorktree {
  pub task: String,
  pub owner: Uuid,
  pub target: WorkspaceTarget,
  pub revision: u64,
  /// Host timestamp of the last verified preparation report, in Unix seconds.
  pub verified_at: u64,
  pub linked_job: Option<Uuid>,
}

#[derive(Serialize)]
pub struct WorkspaceJob {
  pub id: Uuid,
  pub task: String,
  pub owner: Uuid,
  pub provider: String,
  pub target: WorkspaceTarget,
  pub preparation_revision: Option<u64>,
  pub observation: Option<WorkspaceObservation>,
  /// Host timestamp of the last accepted worker report, in Unix seconds.
  pub observed_at: Option<u64>,
  pub report_stale: bool,
}

#[derive(Serialize)]
pub struct WorkspaceTarget {
  pub repository: Option<String>,
  pub branch: Option<String>,
  pub head: String,
  pub base_ref: String,
  pub base_head: String,
  pub dirty: bool,
}

impl From<SharedTarget> for WorkspaceTarget {
  fn from(target: SharedTarget) -> Self {
    Self {
      repository: target.repository,
      branch: target.branch,
      head: target.head,
      base_ref: target.base_ref,
      base_head: target.base_head,
      dirty: target.dirty,
    }
  }
}

#[derive(Serialize)]
pub struct WorkspaceObservation {
  pub status: WorkspaceJobStatus,
  pub worktree: WorkspaceWorktreeStatus,
  pub needs_input: bool,
  pub has_session: bool,
  pub head: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceJobStatus {
  Starting,
  Running,
  Idle,
  Stopping,
  Stopped,
  Failed,
  Unavailable,
}

impl From<JobStatus> for WorkspaceJobStatus {
  fn from(status: JobStatus) -> Self {
    match status {
      JobStatus::Starting => Self::Starting,
      JobStatus::Running => Self::Running,
      JobStatus::Idle => Self::Idle,
      JobStatus::Stopping => Self::Stopping,
      JobStatus::Stopped => Self::Stopped,
      JobStatus::Failed => Self::Failed,
      JobStatus::Unavailable => Self::Unavailable,
    }
  }
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceWorktreeStatus {
  Clean,
  Dirty,
  Changed,
  Missing,
  Unavailable,
}

impl From<WorktreeStatus> for WorkspaceWorktreeStatus {
  fn from(status: WorktreeStatus) -> Self {
    match status {
      WorktreeStatus::Clean => Self::Clean,
      WorktreeStatus::Dirty => Self::Dirty,
      WorktreeStatus::Changed => Self::Changed,
      WorktreeStatus::Missing => Self::Missing,
      WorktreeStatus::Unavailable => Self::Unavailable,
    }
  }
}

#[derive(Serialize)]
pub struct WorkspaceReview {
  pub job: Uuid,
  pub link: WorkspaceReviewLink,
  pub epoch: u64,
  pub evidence: Option<WorkspaceReviewEvidence>,
  pub pending_feedback: usize,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceReviewLink {
  pub repository: String,
  pub number: u64,
  pub base_branch: String,
  pub head_branch: String,
}

#[derive(Serialize)]
pub struct WorkspaceReviewEvidence {
  pub base_sha: String,
  pub head_sha: String,
  pub ci: WorkspaceCiState,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub failure_diagnostics: Option<WorkspaceFailureDiagnostics>,
  pub open: bool,
  pub draft: bool,
  pub merged: bool,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub merge_commit: Option<String>,
}

#[derive(Serialize)]
pub struct WorkspaceFailureDiagnostics {
  pub checks: Vec<WorkspaceCiFailure>,
  pub omitted_count: usize,
}

#[derive(Serialize)]
pub struct WorkspaceCiFailure {
  pub source: &'static str,
  pub label: String,
  pub conclusion: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceCiState {
  Pending,
  Failing,
  Passing,
  None,
  Unknown,
}

impl From<CiState> for WorkspaceCiState {
  fn from(status: CiState) -> Self {
    match status {
      CiState::Pending => Self::Pending,
      CiState::Failing => Self::Failing,
      CiState::Passing => Self::Passing,
      CiState::None => Self::None,
      CiState::Unknown => Self::Unknown,
    }
  }
}

#[derive(Serialize)]
pub struct WorkspaceArtifact {
  pub id: Uuid,
  pub task: String,
  pub title: String,
  pub author: Uuid,
  pub revision: u64,
  pub latest_decision: Option<WorkspaceArtifactDecision>,
}

#[derive(Serialize)]
pub struct WorkspaceArtifactDecision {
  pub outcome: WorkspaceDecisionOutcome,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceDecisionOutcome {
  Accepted,
  Superseded,
}

impl From<DecisionOutcome> for WorkspaceDecisionOutcome {
  fn from(outcome: DecisionOutcome) -> Self {
    match outcome {
      DecisionOutcome::Accepted => Self::Accepted,
      DecisionOutcome::Superseded => Self::Superseded,
    }
  }
}

impl WorkspaceSnapshot {
  fn from_project(snapshot: ProjectSnapshot, member_id: Uuid) -> Self {
    let attention = super::attention::workspace_items(&snapshot, member_id);
    let stale_job_reports = snapshot.stale_job_reports;
    Self {
      project_id: snapshot.project_id,
      member_id,
      revision: snapshot.revision,
      board_revision: snapshot.board_revision,
      brief: snapshot.brief,
      members: snapshot
        .members
        .into_iter()
        .map(|member| WorkspaceMember {
          id: member.id,
          name: member.name,
          owner: member.owner,
        })
        .collect(),
      tasks: snapshot
        .tasks
        .into_iter()
        .map(|task| WorkspaceTask {
          id: task.id,
          assignee: task.assignee,
          prompt: task.prompt,
          completed: task.completion.is_some(),
        })
        .collect(),
      prepared_worktrees: snapshot
        .prepared_worktrees
        .into_iter()
        .map(|prepared| WorkspacePreparedWorktree {
          task: prepared.task,
          owner: prepared.owner,
          target: prepared.target.into(),
          revision: prepared.revision,
          verified_at: prepared.verified_at,
          linked_job: prepared.linked_job,
        })
        .collect(),
      jobs: snapshot
        .jobs
        .into_iter()
        .map(|job| WorkspaceJob {
          id: job.id,
          task: job.task,
          owner: job.owner,
          provider: job.provider,
          target: job.target.into(),
          preparation_revision: job.preparation_revision,
          observation: job.observation.map(|observation| WorkspaceObservation {
            status: observation.status.into(),
            worktree: observation.worktree.into(),
            needs_input: observation.needs_input,
            has_session: observation.has_session,
            head: observation.head,
          }),
          observed_at: job.observed_at,
          report_stale: stale_job_reports.contains(&job.id),
        })
        .collect(),
      reviews: snapshot
        .reviews
        .into_iter()
        .map(|review| WorkspaceReview {
          job: review.job,
          link: review.link.into(),
          epoch: review.epoch,
          evidence: review.evidence.map(Into::into),
          pending_feedback: review.pending_feedback,
        })
        .collect(),
      integration_completions: snapshot.integration_completions.into_iter().map(Into::into).collect(),
      artifacts: snapshot
        .artifacts
        .into_iter()
        .map(|artifact| WorkspaceArtifact {
          id: artifact.id,
          task: artifact.task,
          title: artifact.title,
          author: artifact.author,
          revision: artifact.revision,
          latest_decision: artifact.latest_decision.map(|decision| WorkspaceArtifactDecision {
            outcome: decision.outcome.into(),
          }),
        })
        .collect(),
      attention,
    }
  }
}
