use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::board::validate_slug;
use crate::forge::validate_commit;
use crate::{print_json, print_line};

use super::review_history::ReviewHistoryJobs;
use super::review_job::ReviewJobs;
use super::reviews::{ReviewHistory, SharedReviewLink};
use super::transport::Client;
use super::{Change, Command, Credential, ProjectError, ProjectResult, Reply, State, cli, invalid, unknown_task};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IntegrationPin {
  pub(crate) job: Uuid,
  pub(crate) epoch: u64,
  pub(crate) base_sha: String,
  pub(crate) head_sha: String,
  pub(crate) merge_commit: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IntegrationCompletion {
  pub(crate) task: String,
  pub(crate) completed_by: Uuid,
  pub(crate) completed_by_name: String,
  pub(crate) link: SharedReviewLink,
  pub(crate) integration: IntegrationPin,
}

#[derive(Args)]
pub(super) struct CloseIntegratedArgs {
  task: String,
  /// Worker job linked to the pull request that integrated this task.
  #[arg(long)]
  job: Uuid,
  /// Retained review epoch for the selected base and head.
  #[arg(long)]
  epoch: u64,
  #[arg(long)]
  expect_base: String,
  #[arg(long)]
  expect_head: String,
  #[arg(long)]
  expect_merge: String,
  /// Board revision from the task view.
  #[arg(long)]
  at: u64,
}

impl IntegrationPin {
  fn normalized(mut self) -> Result<Self> {
    ensure!(
      !self.job.is_nil() && self.epoch > 0,
      "Select a worker job and review epoch"
    );
    for sha in [&mut self.base_sha, &mut self.head_sha, &mut self.merge_commit] {
      validate_commit(sha).context("Use full Git commit IDs for the base, head, and merge")?;
      sha.make_ascii_lowercase();
    }
    Ok(self)
  }

  fn verify_shared_review(&self, history: &ReviewHistory) -> Result<()> {
    ensure!(
      history.revisions.iter().any(|revision| {
        revision.epoch == self.epoch
          && revision.evidence.base_sha == self.base_sha
          && revision.evidence.head_sha == self.head_sha
      }),
      "The selected review epoch and commit pair are no longer retained"
    );
    ensure!(
      history.revisions.first().is_some_and(|revision| {
        let observed = &revision.evidence;
        revision.epoch == history.current_epoch
          && observed.merged
          && !observed.open
          && observed.head_sha == self.head_sha
          && observed.merge_commit.as_deref() == Some(self.merge_commit.as_str())
      }),
      "The shared PR has yet to confirm this merge commit and head. Refresh the project review"
    );
    Ok(())
  }
}

impl State {
  pub(super) fn complete_integrated(
    &mut self,
    task: String,
    member: Uuid,
    actor: &str,
    expected_board_revision: u64,
    integration: IntegrationPin,
  ) -> ProjectResult<IntegrationCompletion> {
    let assigned = self.tasks.get(&task).ok_or_else(unknown_task)?;
    if assigned.assignee != actor {
      return Err(ProjectError::Forbidden);
    }
    let integration = integration.normalized().map_err(invalid)?;
    if let Some(completion) = self.integration_completions.get(&task) {
      if completion.completed_by == member && completion.integration == integration {
        return Ok(completion.clone());
      }
      return Err(ProjectError::Conflict(
        "Task already has a different verified completion".into(),
      ));
    }
    if assigned.completion.is_some() {
      return Err(ProjectError::Conflict("Task is already complete".into()));
    }
    if !self
      .jobs
      .get(&integration.job)
      .is_some_and(|job| job.admission.job.task == task)
    {
      return Err(ProjectError::Invalid(
        "The selected job does not belong to this task".into(),
      ));
    }
    let history = self
      .review_history(integration.job)?
      .ok_or_else(|| ProjectError::Invalid("The selected job has no linked pull request".into()))?;
    integration
      .verify_shared_review(&history)
      .map_err(|error| ProjectError::Conflict(error.to_string()))?;
    let completion = IntegrationCompletion {
      task: task.clone(),
      completed_by: member,
      completed_by_name: actor.into(),
      link: history.link,
      integration,
    };
    let note = format!(
      "Verified integration of {}#{} at {}",
      completion.link.repository, completion.link.number, completion.integration.merge_commit,
    );
    self.change(
      expected_board_revision,
      actor,
      false,
      Change::Complete {
        task: task.clone(),
        note,
      },
    )?;
    self.integration_completions.insert(task, completion.clone());
    Ok(completion)
  }
}

impl CloseIntegratedArgs {
  pub(super) async fn run(self, client: &Client, credential: &Credential, json: bool) -> Result<()> {
    validate_slug(&self.task).context("Invalid task ID")?;
    let integration = IntegrationPin {
      job: self.job,
      epoch: self.epoch,
      base_sha: self.expect_base,
      head_sha: self.expect_head,
      merge_commit: self.expect_merge,
    }
    .normalized()?;
    let snapshot = cli::snapshot(client, credential).await?;
    ensure!(
      snapshot.project_id == credential.project_id,
      "The project response does not match this profile"
    );
    let assignee = snapshot
      .members
      .iter()
      .find(|member| member.id == credential.member_id)
      .context("The project response does not contain this teammate")?;
    let task = snapshot
      .tasks
      .iter()
      .find(|task| task.id == self.task)
      .context("The project has no task with that ID")?;
    ensure!(
      task.assignee == assignee.name,
      "Only the current task assignee can record verified integration"
    );
    let link = if let Some(saved) = snapshot
      .integration_completions
      .iter()
      .find(|completion| completion.task == self.task)
    {
      ensure!(
        saved.completed_by == credential.member_id && saved.integration == integration,
        "Task already has a different verified completion"
      );
      saved.link.clone()
    } else {
      ensure!(task.completion.is_none(), "Task is already complete");
      ensure!(
        snapshot.board_revision == self.at,
        "Project board changed. Read the current board revision and retry"
      );
      ensure!(
        snapshot
          .jobs
          .iter()
          .any(|job| job.task == self.task && job.id == integration.job),
        "The selected job does not belong to this task"
      );
      let history = ReviewHistoryJobs::new(client, credential).list(integration.job).await?;
      integration.verify_shared_review(&history)?;
      ReviewJobs::verify_integration(&history.link, &integration).await?;
      history.link
    };
    let reply = client
      .command(
        Some(credential),
        Command::CompleteIntegrated {
          task: self.task.clone(),
          expected_board_revision: self.at,
          integration: integration.clone(),
        },
      )
      .await?;
    let Reply::IntegratedCompletion(completion) = reply else {
      bail!("Unexpected verified completion response from the Swarm project host");
    };
    ensure!(
      completion.task == self.task
        && completion.completed_by == credential.member_id
        && completion.completed_by_name == assignee.name
        && completion.link == link
        && completion.integration == integration,
      "The project host returned a different verified completion"
    );
    if json {
      print_json(&completion)
    } else {
      display(&completion)
    }
  }
}

pub(super) fn display(completion: &IntegrationCompletion) -> Result<()> {
  let pin = &completion.integration;
  print_line(format_args!(
    "{} completed {} with verified integration  PR {} #{}  job {}  epoch {}  base {}  HEAD {}  merge {}",
    crate::terminal_text(&completion.completed_by_name),
    crate::terminal_text(&completion.task),
    crate::terminal_text(&completion.link.repository),
    completion.link.number,
    pin.job,
    pin.epoch,
    pin.base_sha,
    pin.head_sha,
    pin.merge_commit,
  ))
}
