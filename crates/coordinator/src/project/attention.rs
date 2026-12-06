use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use serde::Serialize;
use uuid::Uuid;

use crate::{print_json, print_line, terminal_text};

use super::blockers::Blocker;
use super::integration_close::IntegrationPin;
use super::reviews::{CiState, FailureDiagnostics, ReviewEvidence, ReviewSummary};
use super::workspace::{WorkspaceAttentionItem, WorkspaceAttentionKind, WorkspaceReviewPin};
use super::{JobStatus, ProjectSnapshot, SharedJob, WorktreeStatus};

#[derive(Serialize)]
pub(super) struct AttentionView<'a> {
  project_id: Uuid,
  pub(super) revision: u64,
  member_id: Uuid,
  items: Vec<Item<'a>>,
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
  WorkerNeedsInput,
  TaskBlocker,
  PeerRequests,
  WorktreeMissing,
  JobFailed,
  JobStopped,
  JobUnavailable,
  JobReportStale,
  CiFailing,
  FeedbackNeedsConfirmation,
  PendingFeedback,
  IntegrationPending,
  OpenReview,
  ReviewUnobserved,
}

#[derive(Serialize)]
struct Item<'a> {
  kind: Kind,
  #[serde(skip_serializing_if = "Option::is_none")]
  job: Option<JobReference<'a>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pull_request: Option<PullReference<'a>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  blocker: Option<&'a Blocker>,
  #[serde(skip_serializing_if = "Option::is_none")]
  integration: Option<&'a IntegrationPin>,
  #[serde(skip_serializing_if = "Option::is_none")]
  count: Option<usize>,
  next_action: Action,
  #[serde(skip_serializing_if = "Option::is_none")]
  ci_action: Option<Action>,
}

#[derive(Clone, Copy, Serialize)]
struct JobReference<'a> {
  job_id: Uuid,
  task: &'a str,
  owner_id: Uuid,
  #[serde(skip_serializing_if = "Option::is_none")]
  owner: Option<&'a str>,
  #[serde(skip_serializing_if = "Option::is_none")]
  observed_at: Option<u64>,
  #[serde(skip_serializing_if = "std::ops::Not::not")]
  report_stale: bool,
  #[serde(skip)]
  has_observation: bool,
}

#[derive(Clone, Copy, Serialize)]
struct PullReference<'a> {
  repository: &'a str,
  number: u64,
  #[serde(skip)]
  epoch: u64,
  #[serde(skip_serializing_if = "Option::is_none")]
  merge_commit: Option<&'a str>,
  #[serde(flatten)]
  evidence: Option<PullEvidence<'a>>,
}

#[derive(Clone, Copy, Serialize)]
struct PullEvidence<'a> {
  base_sha: &'a str,
  head_sha: &'a str,
  ci: CiState,
  #[serde(skip_serializing_if = "Option::is_none")]
  failure_diagnostics: Option<&'a FailureDiagnostics>,
  draft: bool,
}

#[derive(Serialize)]
struct Action {
  args: Vec<String>,
  runner_only: bool,
}

pub(super) fn project(snapshot: &ProjectSnapshot, member_id: Uuid) -> AttentionView<'_> {
  scoped(snapshot, member_id, None)
}

pub(super) fn workspace_items(snapshot: &ProjectSnapshot, member_id: Uuid) -> Vec<WorkspaceAttentionItem> {
  project(snapshot, member_id)
    .items
    .into_iter()
    .filter_map(Item::into_workspace_item)
    .collect()
}

pub(super) fn task<'a>(snapshot: &'a ProjectSnapshot, member_id: Uuid, task: &str) -> AttentionView<'a> {
  scoped(snapshot, member_id, Some(task))
}

fn scoped<'a>(snapshot: &'a ProjectSnapshot, member_id: Uuid, task: Option<&str>) -> AttentionView<'a> {
  let owners: BTreeMap<_, _> = snapshot
    .members
    .iter()
    .map(|member| (member.id, member.name.as_str()))
    .collect();
  let jobs: BTreeMap<_, _> = snapshot
    .jobs
    .iter()
    .filter(|job| task.is_none_or(|task| job.task == task))
    .map(|job| (job.id, job))
    .collect();
  let closed_tasks: BTreeSet<_> = snapshot
    .tasks
    .iter()
    .filter(|task| task.completion.is_some())
    .map(|task| task.id.as_str())
    .collect();
  let assignee = owners.get(&member_id).copied();
  let assigned_tasks: BTreeSet<_> = snapshot
    .tasks
    .iter()
    .filter(|task| task.completion.is_none() && assignee == Some(task.assignee.as_str()))
    .map(|task| task.id.as_str())
    .collect();
  let mut integration_pins: BTreeMap<_, Vec<_>> = BTreeMap::new();
  for pin in &snapshot.pending_integrations {
    integration_pins.entry(pin.job).or_default().push(pin);
  }
  let reference = |job: &SharedJob| owners.get(&job.owner).copied();
  let mut items = Vec::new();

  if task.is_none() && snapshot.peer_pending.incoming > 0 {
    items.push(Item {
      kind: Kind::PeerRequests,
      job: None,
      pull_request: None,
      blocker: None,
      integration: None,
      count: Some(snapshot.peer_pending.incoming),
      next_action: Action {
        args: vec!["project".into(), "peer".into(), "inbox".into()],
        runner_only: false,
      },
      ci_action: None,
    });
  }

  items.extend(
    snapshot
      .blockers
      .iter()
      .filter(|blocker| blocker.resolution.is_none() && task.is_none_or(|task| blocker.task == task))
      .map(Item::blocker),
  );

  for &job in jobs.values() {
    let report_stale = snapshot.stale_job_reports.contains(&job.id);
    let job_reference = JobReference::new(job, reference(job), report_stale);
    let owns_job = job.owner == member_id;
    let Some(observation) = &job.observation else {
      if report_stale && !closed_tasks.contains(job.task.as_str()) {
        items.push(Item::job(Kind::JobReportStale, job_reference, owns_job));
      }
      continue;
    };
    if !report_stale
      && observation.needs_input
      && matches!(
        observation.status,
        JobStatus::Starting | JobStatus::Running | JobStatus::Idle | JobStatus::Stopping
      )
    {
      // Pi can ask during creation before it has saved a session key.
      let has_answer_target = observation.has_session || job.provider == "pi";
      items.push(Item::worker_input(job_reference, owns_job, has_answer_target));
    }

    let reason = match (observation.status, observation.worktree) {
      (_, WorktreeStatus::Missing) => Kind::WorktreeMissing,
      (JobStatus::Failed, _) => Kind::JobFailed,
      (JobStatus::Stopped, _) => Kind::JobStopped,
      _ if report_stale => Kind::JobReportStale,
      (JobStatus::Unavailable, _) => Kind::JobUnavailable,
      _ => continue,
    };
    if !closed_tasks.contains(job.task.as_str()) && !superseded(job, snapshot) {
      items.push(Item::job(reason, job_reference, owns_job));
    }
  }

  let mut reviews_by_revision = BTreeMap::new();
  let mut unobserved_by_pull = BTreeMap::new();
  let mut observed_pulls = BTreeSet::new();
  for review in &snapshot.reviews {
    let job = jobs
      .get(&review.job)
      .map(|job| JobReference::new(job, reference(job), snapshot.stale_job_reports.contains(&job.id)));
    if task.is_some() && job.is_none() {
      continue;
    }
    let pull = (review.link.repository_id, review.link.number);
    let Some(evidence) = &review.evidence else {
      unobserved_by_pull.entry(pull).or_insert((job, review));
      continue;
    };
    observed_pulls.insert(pull);
    let is_owner = job.is_some_and(|job| job.owner_id == member_id);
    if review.feedback_needs_confirmation > 0 && is_owner {
      items.push(Item::review(
        Kind::FeedbackNeedsConfirmation,
        job,
        review,
        Some(evidence),
        Some(review.feedback_needs_confirmation),
      ));
    }
    if !evidence.open || evidence.merged {
      if let (Some(job), Some(merge_commit)) = (job, evidence.merge_commit.as_deref())
        && evidence.merged
        && !evidence.open
        && assigned_tasks.contains(job.task)
      {
        let mut pins = integration_pins
          .remove(&review.job)
          .into_iter()
          .flatten()
          .filter(|pin| pin.head_sha == evidence.head_sha && pin.merge_commit == merge_commit)
          .peekable();
        if pins.peek().is_none() {
          items.push(Item::integration(job, review, evidence, None, snapshot.board_revision));
        } else {
          items.extend(pins.map(|pin| Item::integration(job, review, evidence, Some(pin), snapshot.board_revision)));
        }
      }
      continue;
    }
    if review.pending_feedback > 0 && is_owner {
      items.push(Item::review(
        Kind::PendingFeedback,
        job,
        review,
        Some(evidence),
        Some(review.pending_feedback),
      ));
    }
    let kind = if evidence.ci == CiState::Failing {
      Kind::CiFailing
    } else if evidence.draft {
      continue;
    } else {
      Kind::OpenReview
    };
    let key = (
      pull,
      evidence.base_sha.as_str(),
      evidence.head_sha.as_str(),
      evidence.draft,
      ci_label(evidence.ci),
    );
    let selected = reviews_by_revision.entry(key).or_insert((kind, job, review, evidence));
    if selected.3.failure_diagnostics.is_none() && evidence.failure_diagnostics.is_some() {
      *selected = (kind, job, review, evidence);
    }
  }
  items.extend(
    reviews_by_revision
      .into_values()
      .map(|(kind, job, review, evidence)| Item::review(kind, job, review, Some(evidence), None)),
  );
  items.extend(
    unobserved_by_pull
      .into_iter()
      .filter(|(pull, _)| !observed_pulls.contains(pull))
      .map(|(_, (job, review))| Item::review(Kind::ReviewUnobserved, job, review, None, None)),
  );

  items.sort_by_key(|item| {
    (
      item.kind,
      item.job.is_some_and(|job| job.owner_id != member_id),
      item.job.map(|job| (job.task, job.job_id)),
    )
  });
  AttentionView {
    project_id: snapshot.project_id,
    revision: snapshot.revision,
    member_id,
    items,
  }
}

fn superseded(job: &SharedJob, snapshot: &ProjectSnapshot) -> bool {
  if job.target.repository.is_none() || job.target.branch.is_none() {
    return false;
  }
  snapshot.jobs.iter().any(|current| {
    current.id != job.id
      && !snapshot.stale_job_reports.contains(&current.id)
      && current.task == job.task
      && current.owner == job.owner
      && current.provider == job.provider
      && current.target == job.target
      && current
        .observed_at
        .zip(job.observed_at)
        .is_some_and(|(current, previous)| current > previous)
      && current.observation.as_ref().is_some_and(|observation| {
        observation.has_session
          && matches!(observation.status, JobStatus::Running | JobStatus::Idle)
          && matches!(observation.worktree, WorktreeStatus::Clean | WorktreeStatus::Dirty)
      })
  })
}

impl<'a> JobReference<'a> {
  fn new(job: &'a SharedJob, owner: Option<&'a str>, report_stale: bool) -> Self {
    Self {
      job_id: job.id,
      task: &job.task,
      owner_id: job.owner,
      owner,
      observed_at: job.observed_at,
      report_stale,
      has_observation: job.observation.is_some(),
    }
  }
}

impl<'a> PullReference<'a> {
  fn new(review: &'a ReviewSummary, evidence: Option<&'a ReviewEvidence>) -> Self {
    Self {
      repository: &review.link.repository,
      number: review.link.number,
      epoch: review.epoch,
      merge_commit: evidence.and_then(|evidence| evidence.merge_commit.as_deref()),
      evidence: evidence.map(|evidence| PullEvidence {
        base_sha: &evidence.base_sha,
        head_sha: &evidence.head_sha,
        ci: evidence.ci,
        failure_diagnostics: evidence.failure_diagnostics.as_ref(),
        draft: evidence.draft,
      }),
    }
  }
}

impl<'a> Item<'a> {
  fn into_workspace_item(self) -> Option<WorkspaceAttentionItem> {
    let kind = match self.kind {
      Kind::WorkerNeedsInput => WorkspaceAttentionKind::WorkerNeedsInput,
      Kind::TaskBlocker => WorkspaceAttentionKind::TaskBlocker,
      Kind::WorktreeMissing => WorkspaceAttentionKind::WorktreeMissing,
      Kind::JobFailed => WorkspaceAttentionKind::JobFailed,
      Kind::JobStopped => WorkspaceAttentionKind::JobStopped,
      Kind::JobUnavailable => WorkspaceAttentionKind::JobUnavailable,
      Kind::JobReportStale => WorkspaceAttentionKind::JobReportStale,
      Kind::CiFailing => WorkspaceAttentionKind::CiFailing,
      Kind::OpenReview => WorkspaceAttentionKind::OpenReview,
      Kind::ReviewUnobserved => WorkspaceAttentionKind::ReviewUnobserved,
      Kind::IntegrationPending => WorkspaceAttentionKind::IntegrationPending,
      Kind::PeerRequests | Kind::FeedbackNeedsConfirmation | Kind::PendingFeedback => {
        return None;
      }
    };
    if let Some(blocker) = self.blocker {
      return Some(WorkspaceAttentionItem {
        kind,
        task: blocker.task.clone(),
        job: None,
        blocker: Some(blocker.id),
        review: None,
        integration: None,
      });
    }
    let job = self.job?;
    let review = self
      .pull_request
      .filter(|_| self.kind != Kind::IntegrationPending)
      .and_then(|pull| {
        let evidence = pull.evidence?;
        Some(WorkspaceReviewPin {
          epoch: pull.epoch,
          base_sha: evidence.base_sha.into(),
          head_sha: evidence.head_sha.into(),
        })
      });
    Some(WorkspaceAttentionItem {
      kind,
      task: job.task.into(),
      job: Some(job.job_id),
      blocker: None,
      review,
      integration: self.integration.cloned().map(Into::into),
    })
  }

  fn blocker(blocker: &'a Blocker) -> Self {
    Self {
      kind: Kind::TaskBlocker,
      job: None,
      pull_request: None,
      blocker: Some(blocker),
      integration: None,
      count: None,
      next_action: Action {
        args: vec!["project".into(), "task".into(), blocker.task.clone()],
        runner_only: false,
      },
      ci_action: None,
    }
  }

  fn job(kind: Kind, job: JobReference<'a>, runner_only: bool) -> Self {
    let reconnect = runner_only && kind == Kind::JobReportStale && !job.has_observation;
    let command = if reconnect { "observe" } else { "job" };
    let mut args = vec!["project".into(), command.into(), job.job_id.to_string()];
    if runner_only && !reconnect {
      args.push("--local".into());
    }
    Self::job_with_action(kind, job, Action { args, runner_only })
  }

  fn worker_input(job: JobReference<'a>, owns_job: bool, has_answer_target: bool) -> Self {
    if owns_job && has_answer_target {
      Self::job_with_action(
        Kind::WorkerNeedsInput,
        job,
        Action {
          args: vec![
            "project".into(),
            "answer".into(),
            job.job_id.to_string(),
            "--interactive".into(),
          ],
          runner_only: true,
        },
      )
    } else {
      Self::job(Kind::WorkerNeedsInput, job, owns_job)
    }
  }

  fn job_with_action(kind: Kind, job: JobReference<'a>, next_action: Action) -> Self {
    Self {
      kind,
      job: Some(job),
      pull_request: None,
      blocker: None,
      integration: None,
      count: None,
      next_action,
      ci_action: None,
    }
  }

  fn review(
    kind: Kind,
    job: Option<JobReference<'a>>,
    review: &'a ReviewSummary,
    evidence: Option<&'a ReviewEvidence>,
    count: Option<usize>,
  ) -> Self {
    let mut args = vec!["project".into(), "review".into(), review.job.to_string()];
    if let Some(evidence) = evidence {
      args.extend([
        "--expect-base".into(),
        evidence.base_sha.clone(),
        "--expect-head".into(),
        evidence.head_sha.clone(),
      ]);
      if !matches!(kind, Kind::PendingFeedback | Kind::FeedbackNeedsConfirmation) {
        args.push("--diff".into());
      }
    }
    Self {
      kind,
      job,
      pull_request: Some(PullReference::new(review, evidence)),
      blocker: None,
      integration: None,
      count,
      next_action: Action {
        args,
        runner_only: false,
      },
      ci_action: evidence
        .filter(|_| kind == Kind::CiFailing && review.epoch > 0)
        .map(|evidence| Action {
          args: vec![
            "project".into(),
            "ci".into(),
            "inspect".into(),
            review.job.to_string(),
            "--epoch".into(),
            review.epoch.to_string(),
            "--expect-base".into(),
            evidence.base_sha.clone(),
            "--expect-head".into(),
            evidence.head_sha.clone(),
          ],
          runner_only: false,
        }),
    }
  }

  fn integration(
    job: JobReference<'a>,
    review: &'a ReviewSummary,
    evidence: &'a ReviewEvidence,
    pin: Option<&'a IntegrationPin>,
    board_revision: u64,
  ) -> Self {
    let args = match pin {
      Some(pin) => vec![
        "project".into(),
        "complete-integrated".into(),
        job.task.into(),
        "--job".into(),
        job.job_id.to_string(),
        "--epoch".into(),
        pin.epoch.to_string(),
        "--expect-base".into(),
        pin.base_sha.clone(),
        "--expect-head".into(),
        pin.head_sha.clone(),
        "--expect-merge".into(),
        pin.merge_commit.clone(),
        "--at".into(),
        board_revision.to_string(),
      ],
      None => vec!["project".into(), "review-history".into(), job.job_id.to_string()],
    };
    Self {
      kind: Kind::IntegrationPending,
      job: Some(job),
      pull_request: Some(PullReference::new(review, Some(evidence))),
      blocker: None,
      integration: pin,
      count: None,
      next_action: Action {
        args,
        runner_only: false,
      },
      ci_action: None,
    }
  }

  fn label(&self) -> String {
    match self.kind {
      Kind::WorkerNeedsInput => "Worker reported a question or permission request".into(),
      Kind::TaskBlocker => "Task blocker".into(),
      Kind::PeerRequests => format!("Incoming peer requests ({})", self.count.unwrap_or_default()),
      Kind::WorktreeMissing if self.job.is_some_and(|job| job.report_stale) => {
        "Last worker report showed a missing worktree".into()
      }
      Kind::WorktreeMissing => "Missing worktree".into(),
      Kind::JobFailed => "Job failed".into(),
      Kind::JobStopped => "Job stopped".into(),
      Kind::JobUnavailable => "Worker reported unavailable".into(),
      Kind::JobReportStale if self.job.is_some_and(|job| !job.has_observation) => "First worker report overdue".into(),
      Kind::JobReportStale => "Worker report stale".into(),
      Kind::CiFailing => "CI failing".into(),
      Kind::FeedbackNeedsConfirmation => format!(
        "Feedback delivery needs confirmation ({})",
        self.count.unwrap_or_default()
      ),
      Kind::PendingFeedback => format!("Feedback ready to deliver ({})", self.count.unwrap_or_default()),
      Kind::IntegrationPending => "Merged PR needs verification".into(),
      Kind::OpenReview => "Open pull request".into(),
      Kind::ReviewUnobserved => "Pull request awaiting review evidence".into(),
    }
  }
}

pub(super) fn display(view: &AttentionView<'_>, json: bool) -> Result<()> {
  if json {
    return print_json(view);
  }
  if !view.items.is_empty() {
    print_line(format_args!("Project attention at revision {}", view.revision))?;
  }
  display_items(view, true)
}

pub(super) fn display_items(view: &AttentionView<'_>, show_blockers: bool) -> Result<()> {
  if view.items.is_empty() {
    return print_line(format_args!("Nothing needs attention"));
  }
  for item in view.items.iter().filter(|item| show_blockers || item.blocker.is_none()) {
    let label = item.label();
    if let Some(blocker) = item.blocker {
      super::blocker_cli::display(blocker)?;
    } else if let (Kind::IntegrationPending, Some(job), Some(pull)) = (item.kind, item.job, item.pull_request) {
      let head = pull.evidence.map_or("unobserved", |evidence| evidence.head_sha);
      let merge = pull.merge_commit.unwrap_or("unobserved");
      print_line(format_args!(
        "{label}  {}  {} #{}  HEAD {}  merge {}",
        terminal_text(job.task),
        terminal_text(pull.repository),
        pull.number,
        terminal_text(head),
        terminal_text(merge),
      ))?;
      if let Some(pin) = item.integration {
        print_line(format_args!(
          "  Review epoch {}  reviewed base {}",
          pin.epoch,
          terminal_text(&pin.base_sha)
        ))?;
      } else {
        print_line(format_args!("  Select the reviewed commit pair from history"))?;
      }
    } else if let Some(pull) = item.pull_request {
      if let Some(evidence) = pull.evidence {
        let draft = if evidence.draft { "  draft" } else { "" };
        let status = if item.kind == Kind::CiFailing {
          ""
        } else {
          ci_label(evidence.ci)
        };
        print_line(format_args!(
          "{label}  {} #{}  base {}  HEAD {}{draft}{}{}",
          terminal_text(pull.repository),
          pull.number,
          terminal_text(evidence.base_sha),
          terminal_text(evidence.head_sha),
          if status.is_empty() { "" } else { "  " },
          status,
        ))?;
        if item.kind == Kind::CiFailing {
          super::cli::display_failure_diagnostics(evidence.failure_diagnostics)?;
        }
      } else {
        print_line(format_args!(
          "{label}  {} #{}  CI unobserved",
          terminal_text(pull.repository),
          pull.number,
        ))?;
      }
    } else if let Some(job) = item.job {
      let owner = job.owner.map(terminal_text).unwrap_or_else(|| job.owner_id.to_string());
      print_line(format_args!(
        "{label}  {}  job {}  {owner}",
        terminal_text(job.task),
        job.job_id
      ))?;
    } else {
      print_line(format_args!("{label}"))?;
    }
    if let Some(action) = &item.ci_action {
      print_line(format_args!(
        "  Inspect check attempts with `tokn-coordinator {}` and this project profile and port",
        terminal_text(&action.args.join(" ")),
      ))?;
    }
    let scope = if item.next_action.runner_only {
      "On the job runner, use"
    } else {
      "Use"
    };
    let command = item.next_action.args.join(" ");
    print_line(format_args!(
      "  {scope} `tokn-coordinator {}` with this project profile and port",
      terminal_text(&command)
    ))?;
  }
  Ok(())
}

fn ci_label(ci: CiState) -> &'static str {
  match ci {
    CiState::None => "no CI checks reported",
    CiState::Unknown => "CI status unknown",
    CiState::Pending => "CI pending",
    CiState::Passing => "CI passing",
    CiState::Failing => "CI failing",
  }
}

#[cfg(test)]
mod tests {
  use super::super::{JobObservation, SharedTarget, peer_exchange::PeerPending, reviews::SharedReviewLink};
  use super::*;
  use crate::board::Task;
  use crate::project::reviews::{CiFailure, CiFailureConclusion, CiFailureSource};
  use serde_json::json;

  fn job(id: u128, status: JobStatus, worktree: WorktreeStatus, observed_at: u64) -> SharedJob {
    SharedJob {
      id: Uuid::from_u128(id),
      task: "export".into(),
      owner: Uuid::from_u128(100),
      provider: "grok".into(),
      preparation_revision: None,
      target: SharedTarget {
        repository: Some("example/repo".into()),
        branch: Some("export".into()),
        base_ref: "refs/heads/dev".into(),
        head: "a".repeat(40),
        base_head: "b".repeat(40),
        dirty: false,
      },
      revision: 2,
      observed_at: Some(observed_at),
      observation: Some(JobObservation {
        status,
        worktree,
        needs_input: status == JobStatus::Running,
        has_session: status != JobStatus::Failed,
        head: None,
      }),
    }
  }

  fn snapshot(task: Task, jobs: Vec<SharedJob>, reviews: Vec<ReviewSummary>) -> ProjectSnapshot {
    ProjectSnapshot {
      project_id: Uuid::from_u128(200),
      revision: 42,
      board_revision: 1,
      brief: "Fixture project brief".into(),
      members: Vec::new(),
      tasks: vec![task],
      integration_completions: Vec::new(),
      pending_integrations: Vec::new(),
      jobs,
      prepared_worktrees: Vec::new(),
      stale_job_reports: Default::default(),
      reviews,
      peer_pending: PeerPending::default(),
      artifacts: Vec::new(),
      blockers: Vec::new(),
    }
  }

  fn failing_review(job: Uuid) -> ReviewSummary {
    ReviewSummary {
      job,
      link: SharedReviewLink {
        repository_id: 1,
        repository: "example/repo".into(),
        number: 42,
        base_branch: "dev".into(),
        head_branch: "export".into(),
      },
      revision: 1,
      epoch: 1,
      pending_feedback: 0,
      feedback_needs_confirmation: 0,
      reported_decisions: Vec::new(),
      evidence: Some(ReviewEvidence {
        base_sha: "b".repeat(40),
        head_sha: "c".repeat(40),
        ci: CiState::Failing,
        failure_diagnostics: None,
        open: true,
        draft: false,
        merged: false,
        merge_commit: None,
      }),
    }
  }

  fn merged_review(job: Uuid) -> ReviewSummary {
    let mut review = failing_review(job);
    let evidence = review.evidence.as_mut().unwrap();
    evidence.base_sha = "d".repeat(40);
    evidence.open = false;
    evidence.merged = true;
    evidence.merge_commit = Some("d".repeat(40));
    review
  }

  #[test]
  fn integration_uses_the_assignee_and_the_retained_base_even_after_handoff() -> Result<()> {
    let worker = job(1, JobStatus::Idle, WorktreeStatus::Clean, 3);
    let river = Uuid::from_u128(101);
    let ash = Uuid::from_u128(102);
    let mut snapshot = snapshot(
      Task::new("export", "river", "Fixture task prompt")?,
      vec![worker.clone()],
      vec![merged_review(worker.id)],
    );
    snapshot.members = [(worker.owner, "pilot"), (river, "river"), (ash, "ash")]
      .into_iter()
      .map(|(id, name)| super::super::MemberView {
        id,
        name: name.into(),
        owner: id == worker.owner,
      })
      .collect();
    let pin = IntegrationPin {
      job: worker.id,
      epoch: 3,
      base_sha: "b".repeat(40),
      head_sha: "c".repeat(40),
      merge_commit: "d".repeat(40),
    };
    snapshot.pending_integrations.push(pin.clone());

    let view = serde_json::to_value(task(&snapshot, river, "export"))?;
    let item = &view["items"][0];
    assert_eq!(item["kind"], "integration_pending");
    assert_eq!(item["integration"], json!(pin));
    assert_eq!(item["pull_request"]["merge_commit"], pin.merge_commit);
    assert_eq!(item["pull_request"]["base_sha"], pin.merge_commit);
    assert_eq!(
      item["next_action"],
      json!({
        "args": ["project", "complete-integrated", "export", "--job", worker.id, "--epoch", "3",
          "--expect-base", pin.base_sha, "--expect-head", pin.head_sha, "--expect-merge", pin.merge_commit, "--at", "1"],
        "runner_only": false,
      })
    );
    assert!(project(&snapshot, worker.owner).items.is_empty());
    assert!(project(&snapshot, ash).items.is_empty());

    snapshot.tasks[0].handoff("river", "ash", "Please verify the merge")?;
    snapshot.board_revision = 2;
    assert!(project(&snapshot, river).items.is_empty());
    let view = project(&snapshot, ash);
    assert_eq!(view.items[0].integration, Some(&pin));
    assert_eq!(view.items[0].next_action.args.last().unwrap(), "2");
    snapshot.tasks[0].complete("ash", "Fixture completed")?;
    assert!(project(&snapshot, ash).items.is_empty());
    Ok(())
  }

  #[test]
  fn integration_keeps_review_pins_separate_and_uses_history_for_a_job_without_a_pin() -> Result<()> {
    let first = job(1, JobStatus::Idle, WorktreeStatus::Clean, 3);
    let second = job(2, JobStatus::Idle, WorktreeStatus::Clean, 4);
    let mut snapshot = snapshot(
      Task::new("export", "pilot", "Fixture task prompt")?,
      vec![first.clone(), second.clone()],
      vec![merged_review(first.id), merged_review(second.id)],
    );
    snapshot.members = vec![super::super::MemberView {
      id: first.owner,
      name: "pilot".into(),
      owner: true,
    }];
    let pin = IntegrationPin {
      job: first.id,
      epoch: 2,
      base_sha: "b".repeat(40),
      head_sha: "c".repeat(40),
      merge_commit: "d".repeat(40),
    };
    let other = IntegrationPin {
      epoch: 1,
      base_sha: "a".repeat(40),
      ..pin.clone()
    };
    let stale = IntegrationPin {
      job: second.id,
      merge_commit: "e".repeat(40),
      ..pin.clone()
    };
    snapshot.pending_integrations = vec![pin.clone(), other.clone(), stale];

    let view = project(&snapshot, first.owner);
    assert_eq!(view.items.len(), 3);
    assert_eq!(view.items[0].integration, Some(&pin));
    assert_eq!(view.items[1].integration, Some(&other));
    assert_eq!(view.items[2].integration, None);
    assert_eq!(
      view.items[2].next_action.args,
      ["project", "review-history", &second.id.to_string()]
    );
    Ok(())
  }

  #[test]
  fn superseded_failure_stays_hidden_but_the_current_worker_and_other_missing_checkout_are_actionable() -> Result<()> {
    let older = job(1, JobStatus::Failed, WorktreeStatus::Clean, 3);
    let current = job(2, JobStatus::Running, WorktreeStatus::Dirty, 4);
    let mut missing = job(3, JobStatus::Stopped, WorktreeStatus::Missing, 3);
    missing.target.branch = Some("another-export".into());
    let task = Task::new("export", "river", "Fixture task prompt")?;
    let snapshot = snapshot(task, vec![older, current.clone(), missing.clone()], Vec::new());
    let view = project(&snapshot, current.owner);
    let view = serde_json::to_value(view)?;
    assert_eq!(view["revision"], 42);
    let items = view["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["kind"], "worker_needs_input");
    assert_eq!(
      items[0]["next_action"],
      json!({"args": ["project", "answer", current.id, "--interactive"], "runner_only": true})
    );
    assert_eq!(items[1]["kind"], "worktree_missing");
    assert_eq!(items[1]["job"]["job_id"], json!(missing.id));
    assert!(!view.to_string().contains("Fixture task prompt"));
    Ok(())
  }

  #[test]
  fn task_offers_interactive_answer_to_owner_and_shared_inspection_to_teammate() -> Result<()> {
    let mut starting_pi = job(1, JobStatus::Starting, WorktreeStatus::Clean, 3);
    starting_pi.provider = "pi".into();
    let observation = starting_pi.observation.as_mut().unwrap();
    observation.has_session = false;
    observation.needs_input = true;
    let mut starting_rpc = job(2, JobStatus::Starting, WorktreeStatus::Clean, 3);
    let observation = starting_rpc.observation.as_mut().unwrap();
    observation.has_session = false;
    observation.needs_input = true;
    let snapshot = snapshot(
      Task::new("export", "river", "Fixture task prompt")?,
      vec![starting_pi.clone(), starting_rpc.clone()],
      Vec::new(),
    );

    let owner = serde_json::to_value(task(&snapshot, starting_pi.owner, "export"))?;
    let items = owner["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(
      items[0]["next_action"],
      json!({"args": ["project", "answer", starting_pi.id, "--interactive"], "runner_only": true})
    );
    assert_eq!(
      items[1]["next_action"],
      json!({"args": ["project", "job", starting_rpc.id, "--local"], "runner_only": true})
    );
    let teammate = serde_json::to_value(task(&snapshot, Uuid::from_u128(101), "export"))?;
    let items = teammate["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    for (item, job) in items.iter().zip([starting_pi, starting_rpc]) {
      assert_eq!(item["kind"], "worker_needs_input");
      assert_eq!(
        item["next_action"],
        json!({"args": ["project", "job", job.id], "runner_only": false})
      );
    }
    Ok(())
  }

  #[test]
  fn distinguishes_confirmed_unavailability_from_a_stale_report_and_suppresses_stale_input() -> Result<()> {
    let mut unavailable = job(1, JobStatus::Unavailable, WorktreeStatus::Clean, 3);
    unavailable.observation.as_mut().unwrap().needs_input = true;
    let stale_unavailable = job(2, JobStatus::Unavailable, WorktreeStatus::Clean, 3);
    let stale_running = job(3, JobStatus::Running, WorktreeStatus::Clean, 3);
    let mut snapshot = snapshot(
      Task::new("export", "river", "Fixture task prompt")?,
      vec![unavailable.clone(), stale_unavailable.clone(), stale_running.clone()],
      Vec::new(),
    );
    snapshot
      .stale_job_reports
      .extend([stale_unavailable.id, stale_running.id]);

    let other = Uuid::from_u128(101);
    let view = serde_json::to_value(task(&snapshot, other, "export"))?;
    let items = view["items"].as_array().unwrap();
    assert_eq!(items.len(), 3);
    assert_eq!(items[0]["kind"], "job_unavailable");
    assert_eq!(items[0]["job"]["job_id"], json!(unavailable.id));
    for (item, id) in items[1..].iter().zip([stale_unavailable.id, stale_running.id]) {
      assert_eq!(item["kind"], "job_report_stale");
      assert_eq!(item["job"]["job_id"], json!(id));
      assert_eq!(
        item["next_action"],
        json!({"args": ["project", "job", id], "runner_only": false})
      );
    }
    let owner = serde_json::to_value(project(&snapshot, unavailable.owner))?;
    assert_eq!(
      owner["items"][1]["next_action"],
      json!({"args": ["project", "job", stale_unavailable.id, "--local"], "runner_only": true})
    );

    snapshot.stale_job_reports.remove(&stale_running.id);
    let observation = snapshot.jobs[2].observation.as_mut().unwrap();
    observation.status = JobStatus::Idle;
    observation.needs_input = false;
    let recovered = project(&snapshot, other);
    assert_eq!(recovered.items.len(), 2);
    Ok(())
  }

  #[test]
  fn overdue_first_report_guides_the_original_runner_without_inventing_an_observation() -> Result<()> {
    let reported = job(1, JobStatus::Idle, WorktreeStatus::Clean, 3);
    let admitted = SharedJob {
      observation: None,
      observed_at: None,
      ..reported.clone()
    };
    let fresh = SharedJob {
      id: Uuid::from_u128(2),
      ..admitted.clone()
    };
    let mut snapshot = snapshot(
      Task::new("export", "river", "Fixture task prompt")?,
      vec![admitted.clone(), fresh],
      Vec::new(),
    );
    assert!(project(&snapshot, admitted.owner).items.is_empty());

    snapshot.stale_job_reports.insert(admitted.id);
    let owner = task(&snapshot, admitted.owner, "export");
    assert_eq!(owner.items.len(), 1);
    assert_eq!(owner.items[0].label(), "First worker report overdue");
    let owner = serde_json::to_value(owner)?;
    let item = &owner["items"][0];
    assert_eq!(item["kind"], "job_report_stale");
    assert_eq!(item["job"]["job_id"], json!(admitted.id));
    assert_eq!(item["job"]["report_stale"], true);
    assert!(item["job"].get("observed_at").is_none());
    assert!(item["job"].get("observation").is_none());
    assert!(item["job"].get("worktree").is_none());
    assert_eq!(
      item["next_action"],
      json!({"args": ["project", "observe", admitted.id], "runner_only": true})
    );

    let teammate = serde_json::to_value(project(&snapshot, Uuid::from_u128(101)))?;
    assert_eq!(
      teammate["items"][0]["next_action"],
      json!({"args": ["project", "job", admitted.id], "runner_only": false})
    );

    snapshot.jobs[0] = reported;
    snapshot.stale_job_reports.remove(&admitted.id);
    assert!(project(&snapshot, admitted.owner).items.is_empty());

    snapshot.jobs[0] = admitted.clone();
    snapshot.stale_job_reports.insert(admitted.id);
    snapshot.tasks[0].complete("river", "Fixture completed")?;
    assert!(project(&snapshot, admitted.owner).items.is_empty());
    Ok(())
  }

  #[test]
  fn stale_attention_preserves_missing_worktree_priority_and_requires_a_healthy_replacement() -> Result<()> {
    let missing = job(1, JobStatus::Unavailable, WorktreeStatus::Missing, 3);
    let replacement = job(2, JobStatus::Idle, WorktreeStatus::Clean, 4);
    let mut snapshot = snapshot(
      Task::new("export", "river", "Fixture task prompt")?,
      vec![missing.clone(), replacement.clone()],
      Vec::new(),
    );
    snapshot.stale_job_reports.extend([missing.id, replacement.id]);

    let view = project(&snapshot, missing.owner);
    assert_eq!(view.items.len(), 2);
    assert!(view.items[0].kind == Kind::WorktreeMissing);
    assert_eq!(view.items[0].label(), "Last worker report showed a missing worktree");
    assert!(view.items[1].kind == Kind::JobReportStale);
    snapshot.stale_job_reports.remove(&replacement.id);
    assert!(project(&snapshot, missing.owner).items.is_empty());

    snapshot.stale_job_reports.insert(replacement.id);
    snapshot.tasks[0].complete("river", "Fixture completed")?;
    assert!(project(&snapshot, missing.owner).items.is_empty());
    Ok(())
  }

  #[test]
  fn an_open_review_survives_task_completion_and_feedback_follows_the_original_job_owner() -> Result<()> {
    let stopped = job(1, JobStatus::Stopped, WorktreeStatus::Missing, 3);
    let mut task = Task::new("export", "river", "Fixture task prompt")?;
    task.complete("river", "Fixture completed")?;
    let mut review = failing_review(stopped.id);
    review.pending_feedback = 2;
    let mut snapshot = snapshot(task, vec![stopped.clone()], vec![review]);
    snapshot.peer_pending = PeerPending {
      incoming: 1,
      outgoing: 3,
    };
    let owner = serde_json::to_value(project(&snapshot, stopped.owner))?;
    let items = owner["items"].as_array().unwrap();
    assert_eq!(items.len(), 3);
    assert_eq!(items[0]["kind"], "peer_requests");
    assert_eq!(items[0]["count"], 1);
    assert_eq!(items[1]["kind"], "ci_failing");
    assert_eq!(items[1]["pull_request"]["head_sha"], json!("c".repeat(40)));
    assert_eq!(items[1]["next_action"]["args"][6], json!("c".repeat(40)));
    assert_eq!(items[2]["kind"], "pending_feedback");
    assert_eq!(items[2]["count"], 2);

    snapshot.peer_pending = PeerPending {
      incoming: 0,
      outgoing: 1,
    };
    snapshot.reviews[0].evidence.as_mut().unwrap().ci = CiState::Passing;
    let other = serde_json::to_value(project(&snapshot, Uuid::from_u128(101)))?;
    let items = other["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["kind"], "open_review");
    assert_eq!(items[0]["pull_request"]["ci"], "passing");
    assert!(items[0].get("ci_action").is_none());

    snapshot.reviews[0].feedback_needs_confirmation = 1;
    snapshot.reviews[0].evidence.as_mut().unwrap().open = false;
    let owner = serde_json::to_value(project(&snapshot, stopped.owner))?;
    assert_eq!(owner["items"][0]["kind"], "feedback_needs_confirmation");
    assert_eq!(owner["items"][0]["count"], 1);
    let other = serde_json::to_value(project(&snapshot, Uuid::from_u128(101)))?;
    assert!(other["items"].as_array().unwrap().is_empty());
    Ok(())
  }

  #[test]
  fn duplicate_failure_uses_the_evidence_with_named_checks() -> Result<()> {
    let first = job(1, JobStatus::Idle, WorktreeStatus::Clean, 3);
    let second = job(2, JobStatus::Idle, WorktreeStatus::Clean, 4);
    let legacy = failing_review(first.id);
    let mut enriched = legacy.clone();
    enriched.job = second.id;
    enriched.epoch = 7;
    enriched.evidence.as_mut().unwrap().failure_diagnostics = Some(FailureDiagnostics {
      checks: vec![CiFailure {
        source: CiFailureSource::CheckRun,
        label: "Export checks".into(),
        conclusion: CiFailureConclusion::Failure,
      }],
      omitted_count: 0,
    });
    let snapshot = snapshot(
      Task::new("export", "river", "Fixture task prompt")?,
      vec![first, second.clone()],
      vec![legacy, enriched],
    );
    let view = serde_json::to_value(project(&snapshot, second.owner))?;
    let items = view["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["job"]["job_id"], json!(second.id));
    assert_eq!(items[0]["pull_request"]["base_sha"], "b".repeat(40));
    assert_eq!(
      items[0]["ci_action"],
      json!({
        "args": ["project", "ci", "inspect", second.id, "--epoch", "7", "--expect-base", "b".repeat(40),
          "--expect-head", "c".repeat(40)],
        "runner_only": false,
      })
    );
    assert_eq!(items[0]["next_action"]["args"][1], "review");
    assert_eq!(
      items[0]["pull_request"]["failure_diagnostics"]["checks"][0]["label"],
      "Export checks"
    );
    Ok(())
  }

  #[test]
  fn linked_review_enters_attention_before_sampling_and_then_uses_exact_commits() -> Result<()> {
    let worker = job(1, JobStatus::Idle, WorktreeStatus::Clean, 3);
    let sample = failing_review(worker.id);
    let linked = ReviewSummary {
      epoch: 0,
      evidence: None,
      ..sample.clone()
    };
    let mut snapshot = snapshot(
      Task::new("export", "river", "Fixture task prompt")?,
      vec![worker.clone()],
      vec![linked],
    );

    let awaiting = serde_json::to_value(project(&snapshot, worker.owner))?;
    let items = awaiting["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["kind"], "review_unobserved");
    assert_eq!(items[0]["job"]["job_id"], json!(worker.id));
    assert_eq!(
      items[0]["pull_request"],
      json!({"repository": "example/repo", "number": 42})
    );
    assert_eq!(
      items[0]["next_action"],
      json!({"args": ["project", "review", worker.id.to_string()], "runner_only": false})
    );
    let task_view = serde_json::to_value(task(&snapshot, worker.owner, "export"))?;
    assert_eq!(task_view["items"], awaiting["items"]);

    snapshot.reviews[0] = sample;
    let sampled = serde_json::to_value(project(&snapshot, worker.owner))?;
    let items = sampled["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["kind"], "ci_failing");
    assert_eq!(
      items[0]["pull_request"],
      json!({"repository": "example/repo", "number": 42, "base_sha": "b".repeat(40),
        "head_sha": "c".repeat(40), "ci": "failing", "draft": false})
    );
    assert_eq!(
      items[0]["next_action"]["args"],
      json!([
        "project",
        "review",
        worker.id.to_string(),
        "--expect-base",
        "b".repeat(40),
        "--expect-head",
        "c".repeat(40),
        "--diff"
      ])
    );
    Ok(())
  }

  #[test]
  fn unobserved_links_deduplicate_by_pull_after_scoping_and_yield_to_sampled_evidence() -> Result<()> {
    let first = job(1, JobStatus::Idle, WorktreeStatus::Clean, 3);
    let second = job(2, JobStatus::Idle, WorktreeStatus::Clean, 4);
    let mut other_task = job(3, JobStatus::Idle, WorktreeStatus::Clean, 5);
    other_task.task = "audit".into();
    let linked = |job| ReviewSummary {
      epoch: 0,
      evidence: None,
      ..failing_review(job)
    };
    let mut snapshot = snapshot(
      Task::new("export", "river", "Fixture task prompt")?,
      vec![first.clone(), second.clone(), other_task.clone()],
      vec![linked(first.id), failing_review(other_task.id), linked(second.id)],
    );
    snapshot.tasks.push(Task::new("audit", "river", "Check older exports")?);

    let scoped = task(&snapshot, first.owner, "export");
    assert_eq!(scoped.items.len(), 1);
    assert!(scoped.items[0].kind == Kind::ReviewUnobserved);
    assert_eq!(scoped.items[0].job.unwrap().job_id, first.id);
    let shared = project(&snapshot, first.owner);
    assert_eq!(shared.items.len(), 1);
    assert!(shared.items[0].kind == Kind::CiFailing);
    assert_eq!(shared.items[0].job.unwrap().job_id, other_task.id);

    snapshot.reviews[1].evidence.as_mut().unwrap().open = false;
    assert!(project(&snapshot, first.owner).items.is_empty());
    let scoped = task(&snapshot, first.owner, "export");
    assert_eq!(scoped.items.len(), 1);
    assert!(scoped.items[0].kind == Kind::ReviewUnobserved);
    Ok(())
  }

  #[test]
  fn task_attention_filters_before_deduplicating_reviews() -> Result<()> {
    let mut unrelated = job(1, JobStatus::Stopped, WorktreeStatus::Missing, 3);
    unrelated.task = "audit".into();
    let selected = job(2, JobStatus::Running, WorktreeStatus::Dirty, 4);
    let mut review = failing_review(selected.id);
    review.pending_feedback = 1;
    let mut snapshot = snapshot(
      Task::new("export", "river", "Fixture task prompt")?,
      vec![unrelated.clone(), selected.clone()],
      vec![failing_review(unrelated.id), review],
    );
    snapshot.tasks.push(Task::new("audit", "river", "Check older exports")?);
    snapshot.peer_pending.incoming = 1;

    let project = project(&snapshot, selected.owner);
    assert!(project.items.iter().any(|item| item.kind == Kind::PeerRequests));
    assert!(project.items.iter().any(|item| item.kind == Kind::WorktreeMissing));
    assert_eq!(
      project
        .items
        .iter()
        .find(|item| item.kind == Kind::CiFailing)
        .and_then(|item| item.job)
        .unwrap()
        .job_id,
      unrelated.id
    );

    let scoped = serde_json::to_value(task(&snapshot, selected.owner, "export"))?;
    let items = scoped["items"].as_array().unwrap();
    assert_eq!(
      items
        .iter()
        .map(|item| item["kind"].as_str().unwrap())
        .collect::<Vec<_>>(),
      ["worker_needs_input", "ci_failing", "pending_feedback"]
    );
    assert!(
      items
        .iter()
        .all(|item| { item["job"]["task"] == "export" && item["job"]["job_id"] == json!(selected.id) })
    );
    assert_eq!(items[1]["next_action"]["args"][2], json!(selected.id));
    Ok(())
  }

  #[test]
  fn unresolved_blockers_remain_actionable_for_completed_tasks() -> Result<()> {
    use super::super::blockers::BlockerResolution;

    let owner = Uuid::from_u128(100);
    let mut export = Task::new("export", "river", "Prepare the export")?;
    export.complete("river", "Export created")?;
    let mut snapshot = snapshot(export, Vec::new(), Vec::new());
    snapshot.tasks.push(Task::new("audit", "river", "Inspect the export")?);
    snapshot.blockers = vec![
      Blocker {
        id: Uuid::from_u128(1),
        task: "export".into(),
        note: "Waiting for shared approval".into(),
        reported_by: owner,
        reporter: "river".into(),
        reported_at: 1,
        resolution: None,
      },
      Blocker {
        id: Uuid::from_u128(2),
        task: "export".into(),
        note: "The export fixture was missing".into(),
        reported_by: owner,
        reporter: "river".into(),
        reported_at: 2,
        resolution: Some(BlockerResolution {
          by: owner,
          resolver: "river".into(),
          note: "Restored the fixture".into(),
          resolved_at: 3,
        }),
      },
      Blocker {
        id: Uuid::from_u128(3),
        task: "audit".into(),
        note: "Waiting for an audit".into(),
        reported_by: owner,
        reporter: "river".into(),
        reported_at: 4,
        resolution: None,
      },
    ];

    assert_eq!(project(&snapshot, owner).items.len(), 2);
    let scoped = serde_json::to_value(task(&snapshot, owner, "export"))?;
    assert_eq!(
      scoped["items"],
      json!([{
        "kind": "task_blocker",
        "blocker": &snapshot.blockers[0],
        "next_action": {"args": ["project", "task", "export"], "runner_only": false},
      }])
    );
    Ok(())
  }
}
