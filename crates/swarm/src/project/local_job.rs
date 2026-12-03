use std::{
  io::{self, Write},
  path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use uuid::Uuid;

use crate::dispatch::{self, Submission};
use crate::managed::{Managed, Receipt};
use crate::runs::{Run, Runs, absolute_destination};
use crate::worktree::{self, WorktreeTarget};

use super::transport::Client;
use super::{Command, Credential, JobAdmission, ProjectSnapshot, Reply, SharedJob, SharedTarget};

#[derive(Args)]
pub(super) struct DispatchArgs {
  /// Task assigned to this project profile.
  task: String,
  #[arg(long, value_parser = ["pi", "opencode", "grok", "codex", "zcode", "qoder", "dsh"])]
  source: String,
  #[arg(long)]
  cwd: PathBuf,
  #[arg(long)]
  base: String,
  /// Pin the launch to this inspected checkout commit.
  #[arg(long)]
  expect_head: Option<String>,
  /// Use an inspected board revision for a new admission.
  #[arg(long)]
  at: Option<u64>,
  /// GitHub remote shared with the project. Defaults to origin when recognized.
  #[arg(long)]
  remote: Option<String>,
  /// Start or recover a distinct job. The default keys the first job to this task and runner.
  #[arg(long)]
  request_id: Option<Uuid>,
}

pub(super) struct LocalJobs<'a> {
  client: &'a Client,
  credential: &'a Credential,
  executable: &'a Path,
  pub(super) runs: Runs,
}

impl<'a> LocalJobs<'a> {
  pub(super) fn new(client: &'a Client, credential: &'a Credential, executable: &'a Path, root: &Path) -> Result<Self> {
    Ok(Self {
      client,
      credential,
      executable,
      runs: Runs::open_project(root, credential.project_id, credential.member_id)?,
    })
  }

  pub(super) async fn dispatch(
    &self,
    args: DispatchArgs,
    json: bool,
    start_observer: impl FnOnce(Uuid) -> Result<()>,
  ) -> Result<SharedJob> {
    let runner = self.runs.runner_id()?;
    let id = args.request_id.unwrap_or_else(|| first_job_id(runner, &args.task));
    let history = self.runs.lock(&args.task)?;
    let saved = history.managed(Some(id))?;
    let known = self.admission(id).await?;
    let target = match &saved {
      Some(run) => recover_target(run, &args)?,
      None if known.is_some() => bail!("The project's admitted job is missing its private local dispatch record"),
      None => worktree::inspect(&args.cwd, &args.base)?,
    };
    ensure!(
      args
        .expect_head
        .as_ref()
        .is_none_or(|expected| *expected == target.head),
      "This dispatch target does not match the expected checkout commit"
    );
    let shared = match &known {
      Some(admission) => shared_target(&target, admission.job.target.repository.clone()),
      None => shared_target(&target, repository(&target, args.remote.as_deref())?),
    };
    if !json {
      writeln!(
        io::stderr().lock(),
        "Task {}  {}  job {}\n{}",
        args.task,
        args.source,
        id,
        crate::target_text(&target),
      )?;
    }

    let admission = match known {
      Some(admission) => admission,
      None => {
        let snapshot = super::cli::snapshot(self.client, self.credential).await?;
        let task = assigned_task(&snapshot, self.credential, &args.task)?;
        let revision = args.at.unwrap_or(snapshot.board_revision);
        ensure!(
          revision == snapshot.board_revision,
          "Project board changed since preview"
        );
        let prompt = crate::compose_prompt(&snapshot.brief, task, None)?;
        // Persist the exact local checkout and daemon request ID before the host admits it.
        dispatch::prepare(
          &history,
          &Submission {
            task: &args.task,
            request_id: id,
            provider: &args.source,
            target: target.clone(),
            prompt: &prompt,
          },
        )?;
        self
          .command(Command::AdmitJob {
            id,
            runner_id: runner,
            task: args.task.clone(),
            expected_revision: revision,
            provider: args.source.clone(),
            target: shared.clone(),
          })
          .await?
          .context("The project host did not confirm the shared job admission")?
      }
    };
    ensure!(
      admission.job.id == id
        && admission.job.task == args.task
        && admission.task.id == args.task
        && admission.job.provider == args.source
        && admission.job.target == shared,
      "The project host returned a different dispatch intent"
    );
    self.verify_runner(&admission, runner)?;
    let prompt = crate::compose_prompt(&admission.brief, &admission.task, None)?;
    let submission = Submission {
      task: &args.task,
      request_id: id,
      provider: &args.source,
      target,
      prompt: &prompt,
    };
    dispatch::prepare(&history, &submission)?;
    // Start observation before invoking the daemon so a lost launch response remains observable.
    if let Err(error) = start_observer(id) {
      writeln!(
        io::stderr().lock(),
        "Could not start the project observer. Run `project observe {id}` to share this job's progress. {}",
        crate::terminal_text(&error.to_string()),
      )?;
    }
    dispatch::submit(self.executable, &history, submission).await?;
    Ok(admission.job)
  }

  pub(super) async fn load(&self, id: Uuid) -> Result<(JobAdmission, Run)> {
    let admission = self
      .admission(id)
      .await?
      .context("The project has no job with that ID")?;
    self.verify_runner(&admission, self.runs.runner_id()?)?;
    let run = self
      .runs
      .managed(&admission.job.task, Some(id))?
      .context("The project's admitted job is missing its private local dispatch record")?;
    let binding = run
      .managed
      .as_ref()
      .context("Local job has no daemon request binding")?;
    ensure!(
      admission.job.id == id
        && admission.task.id == run.task_id
        && admission.job.provider == binding.provider
        && admission.job.target == shared_target(&binding.target, admission.job.target.repository.clone()),
      "The local record does not match the admitted project job"
    );
    Ok((admission, run))
  }

  pub(super) async fn active(&self, id: Uuid) -> Result<(Managed, Receipt)> {
    let (_, run) = self.load(id).await?;
    let binding = run.managed.context("Local job has no daemon request binding")?;
    let daemon = Managed::existing()
      .await?
      .context("The local Tokn daemon is unavailable")?;
    let receipt = dispatch::current_receipt(&daemon, &binding)
      .await?
      .context("The daemon has no receipt for this project job")?;
    Ok((daemon, receipt))
  }

  async fn admission(&self, id: Uuid) -> Result<Option<JobAdmission>> {
    self.command(Command::Job { id }).await
  }

  async fn command(&self, command: Command) -> Result<Option<JobAdmission>> {
    match self.client.command(Some(self.credential), command).await? {
      Reply::Job(admission) => Ok(admission),
      _ => bail!("Unexpected job response from the Swarm project host"),
    }
  }

  fn verify_runner(&self, admission: &JobAdmission, runner: Uuid) -> Result<()> {
    ensure!(
      admission.job.owner == self.credential.member_id && admission.runner_id == runner,
      "This job belongs to another local runner. Open it on the client that admitted it"
    );
    Ok(())
  }
}

fn assigned_task<'a>(
  snapshot: &'a ProjectSnapshot,
  credential: &Credential,
  id: &str,
) -> Result<&'a crate::board::Task> {
  ensure!(
    snapshot.project_id == credential.project_id,
    "Project does not match the local profile"
  );
  let member = snapshot
    .members
    .iter()
    .find(|member| member.id == credential.member_id)
    .context("The project host did not confirm this profile's membership")?;
  let task = snapshot
    .tasks
    .iter()
    .find(|task| task.id == id)
    .context("The project has no task with that name")?;
  ensure!(
    task.assignee == member.name,
    "Task {id} is assigned to {}",
    task.assignee
  );
  ensure!(task.completion.is_none(), "Task {id} is already complete");
  Ok(task)
}

fn recover_target(run: &Run, args: &DispatchArgs) -> Result<WorktreeTarget> {
  let binding = run
    .managed
    .as_ref()
    .context("Local job has no daemon request binding")?;
  let path = absolute_destination(&std::env::current_dir()?.join(&args.cwd))?;
  ensure!(
    run.task_id == args.task
      && binding.provider == args.source
      && binding.target.worktree == path
      && binding.target.matches_base(&args.base)?,
    "This job ID is bound to a different task, provider, worktree, or base"
  );
  Ok(binding.target.clone())
}

fn repository(target: &WorktreeTarget, remote: Option<&str>) -> Result<Option<String>> {
  match remote {
    Some(name) => worktree::github_remote(target, name).map(Some),
    None => Ok(worktree::github_remote(target, "origin").ok()),
  }
}

fn shared_target(target: &WorktreeTarget, repository: Option<String>) -> SharedTarget {
  SharedTarget {
    repository,
    branch: target.branch.clone(),
    head: target.head.clone(),
    base_ref: target.base_ref.clone(),
    base_head: target.base_head.clone(),
    dirty: target.dirty,
  }
}

fn first_job_id(runner: Uuid, task: &str) -> Uuid {
  let mut key = blake3::Hasher::new_derive_key("tokn swarm first local project job v1");
  key.update(runner.as_bytes());
  key.update(task.as_bytes());
  let mut id = [0; 16];
  id.copy_from_slice(&key.finalize().as_bytes()[..16]);
  uuid::Builder::from_custom_bytes(id).into_uuid()
}
