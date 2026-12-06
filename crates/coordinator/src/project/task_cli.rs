use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, ensure};
use clap::Args;
use serde::Serialize;
use uuid::Uuid;

use crate::board::{Task, validate_slug};
use crate::{print_json, print_json_line, print_line};

use super::artifacts::ArtifactSummary;
use super::attention::{self, AttentionView};
use super::blockers::Blocker;
use super::cli::{self, display_job, display_review_summary};
use super::integration_close::{self, IntegrationCompletion};
use super::transport::Client;
use super::{
  Credential, PreparedWorktree, ProjectSnapshot, ReviewSummary, SharedJob, artifact_cli, blocker_cli, prepare_cli,
};

#[derive(Args)]
pub(super) struct TaskArgs {
  task: String,
  /// Follow the latest task view as the shared project changes.
  #[arg(long)]
  watch: bool,
  /// Resume after an activity revision printed by this command.
  #[arg(long, requires = "watch")]
  after: Option<u64>,
}

#[derive(Serialize)]
struct TaskView<'a> {
  project_id: Uuid,
  member_id: Uuid,
  revision: u64,
  board_revision: u64,
  task: &'a Task,
  #[serde(skip_serializing_if = "Option::is_none")]
  integration_completion: Option<&'a IntegrationCompletion>,
  #[serde(skip_serializing_if = "Vec::is_empty")]
  prepared_worktrees: Vec<&'a PreparedWorktree>,
  jobs: Vec<&'a SharedJob>,
  #[serde(skip_serializing_if = "BTreeSet::is_empty")]
  stale_job_reports: BTreeSet<Uuid>,
  job_owners: BTreeMap<Uuid, &'a str>,
  reviews: Vec<&'a ReviewSummary>,
  artifacts: Vec<&'a ArtifactSummary>,
  blockers: Vec<&'a Blocker>,
  attention: AttentionView<'a>,
}

impl TaskArgs {
  pub(super) async fn run(self, client: &Client, credential: &Credential, json: bool) -> Result<()> {
    validate_slug(&self.task).context("Invalid task ID")?;
    if !self.watch {
      let snapshot = cli::snapshot(client, credential).await?;
      return self.emit(&snapshot, credential, json);
    }

    // Validate the selected task and cursor from the current snapshot even
    // when the host has no newer revision to send to a resumed watch.
    tokio::select! {
      result = cli::watch(client, credential, None, |snapshot| self.emit(snapshot, credential, json)) => result,
      result = tokio::signal::ctrl_c() => result.context("Cannot listen for interrupt"),
    }
  }

  fn emit(&self, snapshot: &ProjectSnapshot, credential: &Credential, json: bool) -> Result<()> {
    let view = TaskView::new(snapshot, credential, &self.task)?;
    if let Some(cursor) = self.after {
      ensure!(
        view.revision >= cursor,
        "Project revision moved backwards. Read the current task before resuming"
      );
      if view.revision == cursor {
        return Ok(());
      }
    }
    if !json {
      return view.display(snapshot);
    }
    if self.watch {
      print_json_line(&view)
    } else {
      print_json(&view)
    }
  }
}

impl<'a> TaskView<'a> {
  fn new(snapshot: &'a ProjectSnapshot, credential: &Credential, task: &str) -> Result<Self> {
    ensure!(
      snapshot.project_id == credential.project_id
        && snapshot.members.iter().any(|member| member.id == credential.member_id),
      "The project response does not match this teammate profile"
    );
    let task = snapshot
      .tasks
      .iter()
      .find(|candidate| candidate.id == task)
      .context("The project has no task with that ID")?;
    let jobs: Vec<_> = snapshot.jobs.iter().filter(|job| job.task == task.id).collect();
    let job_ids: BTreeSet<_> = jobs.iter().map(|job| job.id).collect();
    let owner_ids: BTreeSet<_> = jobs.iter().map(|job| job.owner).collect();
    Ok(Self {
      project_id: snapshot.project_id,
      member_id: credential.member_id,
      revision: snapshot.revision,
      board_revision: snapshot.board_revision,
      task,
      integration_completion: snapshot
        .integration_completions
        .iter()
        .find(|completion| completion.task == task.id),
      prepared_worktrees: snapshot
        .prepared_worktrees
        .iter()
        .filter(|prepared| prepared.task == task.id)
        .collect(),
      jobs,
      stale_job_reports: snapshot.stale_job_reports.intersection(&job_ids).copied().collect(),
      job_owners: snapshot
        .members
        .iter()
        .filter(|member| owner_ids.contains(&member.id))
        .map(|member| (member.id, member.name.as_str()))
        .collect(),
      reviews: snapshot
        .reviews
        .iter()
        .filter(|review| job_ids.contains(&review.job))
        .collect(),
      artifacts: snapshot
        .artifacts
        .iter()
        .filter(|artifact| artifact.task == task.id)
        .collect(),
      blockers: snapshot
        .blockers
        .iter()
        .filter(|blocker| blocker.task == task.id)
        .collect(),
      attention: attention::task(snapshot, credential.member_id, &task.id),
    })
  }

  fn display(&self, snapshot: &ProjectSnapshot) -> Result<()> {
    print_line(format_args!(
      "Task activity revision {}  board revision {}",
      self.revision, self.board_revision
    ))?;
    crate::print_task(self.task, false)?;
    if let Some(completion) = self.integration_completion {
      integration_close::display(completion)?;
    }
    for blocker in &self.blockers {
      blocker_cli::display(blocker)?;
    }
    for prepared in &self.prepared_worktrees {
      prepare_cli::display(prepared, snapshot)?;
    }
    if self.jobs.is_empty() {
      print_line(format_args!("No workers dispatched for this task"))?;
    }
    for job in &self.jobs {
      display_job(job, Some(snapshot))?;
      for review in self.reviews.iter().filter(|review| review.job == job.id) {
        display_review_summary(review)?;
      }
    }
    for artifact in &self.artifacts {
      artifact_cli::display_summary(artifact)?;
    }
    attention::display_items(&self.attention, false)
  }
}
