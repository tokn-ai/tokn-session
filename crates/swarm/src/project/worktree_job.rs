use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Serialize;
use uuid::Uuid;

use super::local_job::{LocalJobReader, LocalJobs, NotLocalRunner, worktree_admission};
use super::review_job::{PrIntegration, ReviewJobs};
use super::transport::Client;
use super::{Credential, JobAdmission};
use crate::dispatch::{self, Observation};
use crate::managed::{CreationPhase, FirstInputState, Managed, Receipt, SessionStatus, verify_receipt};
use crate::runs::{Run, Runs};
use crate::worktree::{self, Registration, WorktreeTarget};
use crate::{print_json, print_line, terminal_text};

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
  Missing,
  Unavailable,
  Changed,
  Active,
  Dirty,
  Ready,
  SafeToCleanUp,
}

#[derive(Serialize)]
struct Report<'a> {
  job: Uuid,
  task: &'a str,
  owner: Uuid,
  target: &'a WorktreeTarget,
  checkout: Option<&'a WorktreeTarget>,
  status: Status,
  cleanup: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum PrivateWorktreeStatus {
  Missing,
  Unavailable,
  Changed,
  Detached,
  Active,
  Dirty,
  Ready,
  SafeToCleanUp,
}

impl From<Status> for PrivateWorktreeStatus {
  fn from(status: Status) -> Self {
    match status {
      Status::Missing => Self::Missing,
      Status::Unavailable => Self::Unavailable,
      Status::Changed => Self::Changed,
      Status::Active => Self::Active,
      Status::Dirty => Self::Dirty,
      Status::Ready => Self::Ready,
      Status::SafeToCleanUp => Self::SafeToCleanUp,
    }
  }
}

#[derive(Serialize)]
pub(super) struct PrivateWorktreeReport {
  pub(super) job: Uuid,
  pub(super) task: String,
  pub(super) path: PathBuf,
  pub(super) status: PrivateWorktreeStatus,
  pub(super) head: Option<String>,
  pub(super) branch: Option<String>,
  pub(super) cleanup_reason: &'static str,
  pub(super) safe_to_clean_up: bool,
}

struct Assessment {
  observed: Observation,
  status: Status,
  cleanup: &'static str,
}

pub(super) async fn inspect_private(
  client: &Client,
  credential: &Credential,
  state_root: &Path,
  job: Uuid,
) -> Result<PrivateWorktreeReport> {
  let admission = worktree_admission(client, credential, job).await?;
  let runs = Runs::open_existing_project(
    &state_root.join("project-workers"),
    credential.project_id,
    credential.member_id,
  )
  .context(NotLocalRunner)?
  .ok_or(NotLocalRunner)?;
  let local = LocalJobReader::new(client, credential, &runs);
  let run = local.bound_run(&admission)?;
  let reviews = ReviewJobs::new(client, credential);
  let assessment = assess(&local, &reviews, &admission, run).await?;
  local.recheck(&assessment.observed.run).await?;
  private_report(admission, assessment)
}

fn private_report(admission: JobAdmission, assessment: Assessment) -> Result<PrivateWorktreeReport> {
  let Assessment {
    observed,
    status,
    cleanup,
  } = assessment;
  let binding = observed.run.managed.ok_or(NotLocalRunner)?;
  let (status, cleanup_reason) = if observed
    .worktree
    .as_ref()
    .is_some_and(|current| current.branch.is_none())
  {
    (
      PrivateWorktreeStatus::Detached,
      "The linked worktree has a detached HEAD",
    )
  } else {
    (status.into(), cleanup)
  };
  Ok(PrivateWorktreeReport {
    job: admission.job.id,
    task: admission.job.task,
    path: binding.target.worktree,
    status,
    head: observed.worktree.as_ref().map(|current| current.head.clone()),
    branch: observed.worktree.and_then(|current| current.branch),
    cleanup_reason,
    safe_to_clean_up: status == PrivateWorktreeStatus::SafeToCleanUp,
  })
}

async fn assess(
  local: &LocalJobReader<'_>,
  reviews: &ReviewJobs<'_>,
  admission: &JobAdmission,
  run: Run,
) -> Result<Assessment> {
  let observed = dispatch::observe_existing(run).await?;
  let binding = observed
    .run
    .managed
    .as_ref()
    .context("The worker has no local dispatch binding")?;
  let (status, cleanup) = match observed.worktree.as_ref() {
    None if matches!(binding.target.worktree.try_exists(), Ok(false)) => (Status::Missing, "Worktree path is missing"),
    None => (Status::Unavailable, "The saved checkout could not be verified"),
    Some(current) if current.branch != binding.target.branch => {
      (Status::Changed, "The checkout is on a different branch")
    }
    Some(_) if active(&observed) => (Status::Active, "The worker is active"),
    Some(current) if current.dirty => (Status::Dirty, "The checkout has local changes"),
    Some(current) => match eligible(local, reviews, admission, &observed, current).await {
      Ok(None) => (
        Status::SafeToCleanUp,
        "The linked checkout is clean and its work is on the base",
      ),
      Ok(Some(reason)) => (Status::Ready, reason),
      Err(_) => (Status::Ready, "Could not verify cleanup eligibility"),
    },
  };
  Ok(Assessment {
    observed,
    status,
    cleanup,
  })
}

pub(super) async fn inspect(local: &LocalJobs<'_>, reviews: &ReviewJobs<'_>, job: Uuid, json: bool) -> Result<()> {
  let local = local.reader();
  let (admission, run) = local.load(job).await?;
  let Assessment {
    observed,
    status,
    cleanup,
  } = assess(&local, reviews, &admission, run).await?;
  let binding = observed
    .run
    .managed
    .as_ref()
    .context("The worker has no local dispatch binding")?;
  let report = Report {
    job,
    task: &admission.job.task,
    owner: admission.job.owner,
    target: &binding.target,
    checkout: observed.worktree.as_ref(),
    status,
    cleanup,
  };
  if json {
    return print_json(&report);
  }
  print_line(format_args!(
    "Job {}  task {}  owner {}",
    report.job, report.task, report.owner
  ))?;
  print_line(format_args!(
    "{}",
    terminal_text(&crate::target_text(report.checkout.unwrap_or(report.target)))
  ))?;
  let label = match report.status {
    Status::Missing => "Missing",
    Status::Unavailable => "Unavailable",
    Status::Changed => "Changed",
    Status::Active => "Active",
    Status::Dirty => "Dirty",
    Status::Ready => "Ready",
    Status::SafeToCleanUp => "Safe to clean up",
  };
  print_line(format_args!("{label}  {}", report.cleanup))
}

fn active(observed: &Observation) -> bool {
  observed.receipt.as_ref().is_some_and(|receipt| {
    matches!(
      receipt.status,
      SessionStatus::Starting | SessionStatus::Running | SessionStatus::Stopping
    )
  }) || observed.live.as_ref().is_some_and(|live| live.is_running == Some(true))
    || observed
      .attention
      .as_ref()
      .is_some_and(|attention| attention.pi_dialog.is_some() || !attention.interactions.is_empty())
}

async fn eligible(
  local: &LocalJobReader<'_>,
  reviews: &ReviewJobs<'_>,
  admission: &JobAdmission,
  observed: &Observation,
  checkout: &WorktreeTarget,
) -> Result<Option<&'static str>> {
  match worktree::registration(checkout)? {
    Registration::Primary => return Ok(Some("This is the primary checkout")),
    Registration::Locked => return Ok(Some("Git has locked the linked worktree")),
    Registration::Prunable => return Ok(Some("Git reports that the worktree registration needs attention")),
    Registration::Linked => {}
  }
  if !admission.task_closed {
    return Ok(Some("The project task is open"));
  }
  if checkout.branch.is_none() {
    return Ok(Some("The linked worktree has a detached HEAD"));
  }
  if !native_observed(observed) {
    return Ok(Some("The worker's current native state could not be verified"));
  }
  let integrated = match reviews.integration(admission.job.id, checkout).await? {
    PrIntegration::Merged(merge) => worktree::is_ancestor(checkout, &merge, &checkout.base_head)?,
    PrIntegration::Unlinked => {
      let previous_head = admission
        .job
        .observation
        .as_ref()
        .and_then(|state| state.head.as_deref());
      let preserved = match previous_head {
        Some(head) => worktree::is_ancestor(checkout, head, &checkout.head)?,
        None => true,
      };
      preserved
        && worktree::is_ancestor(checkout, &admission.job.target.head, &checkout.head)?
        && worktree::is_ancestor(checkout, &checkout.head, &checkout.base_head)?
    }
    PrIntegration::Unverified => false,
  };
  if !integrated {
    return Ok(Some(
      "The inspected base has no verified integration of this checkout's HEAD",
    ));
  }
  let daemon = Managed::existing()
    .await?
    .context("The local Tokn daemon is unavailable")?;
  let daemon_request = observed
    .run
    .managed
    .as_ref()
    .context("The worker has no local dispatch binding")?
    .daemon_request_id;
  for other in local.runs.managed_checkout_users(&checkout.worktree)? {
    if other.request_id == admission.job.id && other.daemon_request_id == daemon_request {
      continue;
    }
    let receipt = dispatch::current_receipt(&daemon, &other).await?;
    if !receipt.as_ref().is_some_and(|receipt| {
      verified_terminal(receipt)
        && other
          .receipt
          .as_ref()
          .is_none_or(|saved| verify_receipt(saved, receipt).is_ok())
    }) {
      return Ok(Some("Another local project job still uses this checkout"));
    }
  }
  let (latest, current_run) = local.load(admission.job.id).await?;
  if !latest.task_closed {
    return Ok(Some("The project task changed during cleanup inspection"));
  }
  let latest_observation = dispatch::observe_existing(current_run).await?;
  if active(&latest_observation)
    || !native_observed(&latest_observation)
    || observed
      .receipt
      .as_ref()
      .zip(latest_observation.receipt.as_ref())
      .is_none_or(|(previous, current)| verify_receipt(previous, current).is_err())
  {
    return Ok(Some("The worker changed during cleanup inspection"));
  }
  let Some(current) = latest_observation.worktree.as_ref() else {
    return Ok(Some("The worktree changed during cleanup inspection"));
  };
  if current.dirty
    || !checkout.same_anchors(current)
    || !matches!(worktree::registration(current)?, Registration::Linked)
  {
    return Ok(Some("The worktree changed during cleanup inspection"));
  }
  if worktree::cleanup_obstruction(current)?.is_some() {
    return Ok(Some("Local files, submodules, or a Git operation require attention"));
  }
  Ok(None)
}

fn native_observed(observed: &Observation) -> bool {
  let Some(receipt) = observed.receipt.as_ref() else {
    return false;
  };
  if observed
    .run
    .managed
    .as_ref()
    .and_then(|binding| binding.receipt.as_ref())
    .is_some_and(|saved| verify_receipt(saved, receipt).is_err())
  {
    return false;
  }
  if verified_terminal(receipt) {
    return true;
  }
  observed.daemon_error.is_none()
    && observed.live_error.is_none()
    && observed.attention_error.is_none()
    && receipt.session_key.is_some()
    && receipt.creation_input_state == Some(FirstInputState::Accepted)
    && receipt.status == SessionStatus::Idle
    && if receipt.provider == "pi" {
      observed.attention.is_some()
    } else {
      observed
        .live
        .as_ref()
        .is_some_and(|live| live.transport == "rpc" && live.available && live.is_running == Some(false))
    }
}

fn verified_terminal(receipt: &Receipt) -> bool {
  match receipt.status {
    // Pi can report a recovered session as stopped when another process holds its lease.
    SessionStatus::Stopped => {
      receipt.provider != "pi"
        && !matches!(
          receipt.creation_phase,
          Some(CreationPhase::NativeCreateUncertain | CreationPhase::FirstInputUncertain)
        )
    }
    SessionStatus::Failed => {
      receipt.session_id.is_none()
        && receipt.session_key.is_none()
        && receipt.creation_phase == Some(CreationPhase::Failed)
        && matches!(
          receipt.creation_input_state,
          Some(FirstInputState::NotAttempted | FirstInputState::Rejected)
        )
    }
    _ => false,
  }
}
