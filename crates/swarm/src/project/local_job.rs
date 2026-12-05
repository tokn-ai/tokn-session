use std::{
  io::{self, Write},
  path::{Path, PathBuf},
  time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use serde::{Deserialize, Serialize};
use tokio::time::{Instant, MissedTickBehavior, interval_at, sleep};
use uuid::Uuid;

use crate::dispatch::{self, Submission};
use crate::managed::{FirstInputState, Managed, Receipt, SessionStatus};
use crate::runs::{ManagedRun, Run, Runs, absolute_destination};
use crate::watch;
use crate::worktree::{self, WorktreeTarget};
use crate::{print_json, print_json_line, print_line, target_text};

use super::transport::{Client, retryable_project_read};
use super::{Command, Credential, JobAdmission, ProjectSnapshot, Reply, SharedJob, SharedTarget, prepare};

mod dispatch_status;
#[cfg(test)]
mod preview_tests;

pub(super) use dispatch_status::{ProjectStatus as DispatchProjectStatus, WorkerStatus as DispatchWorkerStatus};

const WATCH_AUTHORIZATION_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Args, Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DispatchArgs {
  /// Task assigned to this project profile.
  pub(super) task: String,
  #[arg(long, value_parser = ["pi", "opencode", "grok", "codex", "zcode", "qoder", "dsh"])]
  pub(super) source: String,
  #[arg(long)]
  pub(super) cwd: PathBuf,
  #[arg(long)]
  pub(super) base: String,
  /// Pin the launch to this inspected checkout commit.
  #[arg(long)]
  pub(super) expect_head: Option<String>,
  /// Use an inspected board revision for a new admission.
  #[arg(long)]
  pub(super) at: Option<u64>,
  /// GitHub remote shared with the project. Defaults to origin when recognized.
  #[arg(long)]
  pub(super) remote: Option<String>,
  /// Start or recover a distinct job. The default keys the first job to this task and runner.
  #[arg(long)]
  pub(super) request_id: Option<Uuid>,
  /// Inspect a new launch without admitting a job or starting a worker.
  #[arg(long)]
  pub(super) preview: bool,
  /// Require the target fingerprint from --preview with its --at and --request-id.
  #[arg(long, requires_all = ["at", "request_id"], conflicts_with = "preview")]
  pub(super) expect_target: Option<String>,
  /// Use this private worktree preparation receipt when previewing and confirming dispatch.
  #[arg(long)]
  pub(super) prepared: Option<Uuid>,
}

#[derive(Serialize)]
pub(super) struct DispatchPreview<'a> {
  pub(super) task: &'a str,
  pub(super) assignee: &'a str,
  pub(super) provider: &'a str,
  pub(super) board_revision: u64,
  pub(super) repository: Option<String>,
  pub(super) target: WorktreeTarget,
  pub(super) request_id: Uuid,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub(super) preparation_revision: Option<u64>,
  pub(super) target_fingerprint: String,
}

impl DispatchArgs {
  pub(super) async fn show_preview(
    &self,
    client: &Client,
    credential: &Credential,
    state_dir: Option<&Path>,
    json: bool,
  ) -> Result<()> {
    let snapshot = super::cli::snapshot(client, credential).await?;
    let preview = self.inspect_preview(credential, &snapshot, state_dir)?;
    if json {
      return print_json(&preview);
    }
    print_line(format_args!(
      "Task {}  assignee {}  provider {}",
      preview.task, preview.assignee, preview.provider
    ))?;
    if let Some(repository) = &preview.repository {
      print_line(format_args!("Shared repository  {repository}"))?;
    }
    if let Some(revision) = preview.preparation_revision {
      print_line(format_args!("Verified worktree publication  {revision}"))?;
    }
    print_line(format_args!("{}", target_text(&preview.target)))?;
    print_line(format_args!(
      "Repeat without --preview and add --request-id {} --at {} --expect-target {}",
      preview.request_id, preview.board_revision, preview.target_fingerprint
    ))
  }

  pub(super) fn inspect_preview<'a>(
    &'a self,
    credential: &Credential,
    snapshot: &'a ProjectSnapshot,
    state_dir: Option<&Path>,
  ) -> Result<DispatchPreview<'a>> {
    let task = assigned_task(snapshot, credential, &self.task)?;
    let board_revision = snapshot.board_revision;
    ensure!(
      self.at.is_none_or(|revision| revision == board_revision),
      DispatchRejection::Changed("Project board changed since preview")
    );
    let target = worktree::inspect(&self.cwd, &self.base)?;
    self.verify_expected_head(&target)?;
    let repository = repository(&target, self.remote.as_deref())?;
    let preparation_revision =
      self.preparation_revision(state_dir, credential, &target, repository.as_deref(), snapshot)?;
    let request_id = self.request_id.unwrap_or_else(Uuid::new_v4);
    ensure!(!request_id.is_nil(), "A dispatch request ID cannot be nil");
    let target_fingerprint = self.fingerprint(
      credential,
      board_revision,
      request_id,
      &target,
      repository.as_deref(),
      preparation_revision,
    )?;
    Ok(DispatchPreview {
      task: &task.id,
      assignee: &task.assignee,
      provider: &self.source,
      board_revision,
      repository,
      target,
      request_id,
      preparation_revision,
      target_fingerprint,
    })
  }

  fn verify_expected_head(&self, target: &WorktreeTarget) -> Result<()> {
    ensure!(
      self
        .expect_head
        .as_ref()
        .is_none_or(|expected| *expected == target.head),
      DispatchRejection::Changed("This dispatch target does not match the expected checkout commit")
    );
    Ok(())
  }

  fn fingerprint(
    &self,
    credential: &Credential,
    board_revision: u64,
    request_id: Uuid,
    target: &WorktreeTarget,
    repository: Option<&str>,
    preparation_revision: Option<u64>,
  ) -> Result<String> {
    let intent = serde_json::to_vec(&(
      credential.project_id,
      credential.member_id,
      &self.task,
      &self.source,
      board_revision,
      request_id,
      self.remote.as_deref().unwrap_or("origin"),
      repository,
      target,
    ))?;
    let mut hasher = blake3::Hasher::new_derive_key("tokn swarm project dispatch preview v1");
    hasher.update(&intent);
    if let Some((receipt, revision)) = self.prepared.zip(preparation_revision) {
      hasher.update(&serde_json::to_vec(&(receipt, revision))?);
    }
    Ok(hasher.finalize().to_hex().to_string())
  }

  fn preparation_revision(
    &self,
    state_dir: Option<&Path>,
    credential: &Credential,
    target: &WorktreeTarget,
    repository: Option<&str>,
    snapshot: &ProjectSnapshot,
  ) -> Result<Option<u64>> {
    let Some(request_id) = self.prepared else {
      return Ok(None);
    };
    self.verify_preparation(state_dir, credential, target, repository, request_id)?;
    let publication_id = prepare::publication_id(credential, request_id);
    let published = snapshot
      .prepared_worktrees
      .iter()
      .find(|item| {
        item.task == self.task && item.owner == credential.member_id && item.publication_id == publication_id
      })
      .context("Share this verified worktree with the project before dispatch")?;
    ensure!(
      published.linked_job.is_none() && published.target == shared_target(target, repository.map(str::to_owned)),
      "The current worktree publication is already linked or describes another checkout"
    );
    Ok(Some(published.revision))
  }

  fn verify_preparation(
    &self,
    state_dir: Option<&Path>,
    credential: &Credential,
    target: &WorktreeTarget,
    repository: Option<&str>,
    request_id: Uuid,
  ) -> Result<()> {
    let root = super::cli::private_path(&super::cli::local_state_dir(state_dir)?)?;
    let receipt = prepare::verified_target(&root, credential, &self.task, request_id)?;
    let expected_remote = self.remote.as_deref().or(repository.map(|_| "origin"));
    ensure!(
      &receipt.target == target
        && receipt.repository.as_deref() == repository
        && expected_remote.is_none_or(|remote| receipt.remote.as_deref() == Some(remote)),
      "The selected checkout does not match this private worktree preparation"
    );
    Ok(())
  }
}

#[derive(Debug)]
pub(super) enum DispatchRejection {
  Changed(&'static str),
  Unassigned(String),
  ObserverUnavailable,
}

impl std::fmt::Display for DispatchRejection {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::Changed(message) => formatter.write_str(message),
      Self::Unassigned(message) => formatter.write_str(message),
      Self::ObserverUnavailable => formatter.write_str("Could not start the project job observer"),
    }
  }
}

impl std::error::Error for DispatchRejection {}

pub(super) struct LocalJobs<'a> {
  client: &'a Client,
  credential: &'a Credential,
  executable: &'a Path,
  pub(super) runs: Runs,
}

pub(super) struct LocalJobReader<'a> {
  client: &'a Client,
  credential: &'a Credential,
  pub(super) runs: &'a Runs,
}

#[derive(Debug)]
pub(super) struct NotLocalRunner;

impl std::fmt::Display for NotLocalRunner {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    formatter.write_str("This job belongs to another local runner. Open it on the client that admitted it")
  }
}

impl std::error::Error for NotLocalRunner {}

impl<'a> LocalJobReader<'a> {
  pub(super) fn new(client: &'a Client, credential: &'a Credential, runs: &'a Runs) -> Self {
    Self {
      client,
      credential,
      runs,
    }
  }

  pub(super) async fn load(&self, job: Uuid) -> Result<(JobAdmission, Run)> {
    let admission = worktree_admission(self.client, self.credential, job).await?;
    let run = self.bound_run(&admission)?;
    Ok((admission, run))
  }

  pub(super) fn bound_run(&self, admission: &JobAdmission) -> Result<Run> {
    if admission.job.owner != self.credential.member_id
      || self.runs.existing_runner_id().context(NotLocalRunner)? != Some(admission.runner_id)
    {
      return Err(NotLocalRunner.into());
    }
    let run = self
      .runs
      .inspect_managed(&admission.job.task, admission.job.id)
      .context(NotLocalRunner)?
      .ok_or(NotLocalRunner)?;
    verify_run(admission, &run, admission.job.id).context(NotLocalRunner)?;
    Ok(run)
  }

  pub(super) async fn recheck(&self, previous: &Run) -> Result<()> {
    let previous = previous.managed.as_ref().ok_or(NotLocalRunner)?;
    let (_, run) = self.load(previous.request_id).await?;
    let current = run.managed.as_ref().ok_or(NotLocalRunner)?;
    if current.daemon_request_id != previous.daemon_request_id
      || current.provider != previous.provider
      || current.target != previous.target
    {
      return Err(NotLocalRunner.into());
    }
    Ok(())
  }

  pub(super) async fn existing_session(run: &Run) -> Result<(Managed, Receipt)> {
    let binding = run.managed.as_ref().context(NotLocalRunner)?;
    let daemon = Managed::existing().await?.context("The local Tokn daemon is offline")?;
    let receipt = dispatch::current_receipt(&daemon, binding)
      .await?
      .context("The local daemon has no verified receipt for this worker")?;
    if let Some(saved) = &binding.receipt {
      crate::managed::verify_receipt(saved, &receipt)?;
    }
    Ok((daemon, receipt))
  }
}

pub(super) async fn worktree_admission(client: &Client, credential: &Credential, job: Uuid) -> Result<JobAdmission> {
  use super::transport::ProjectHttpError;
  use reqwest::StatusCode;

  match client.command(Some(credential), Command::Job { id: job }).await {
    Ok(Reply::Job(Some(admission))) if admission.job.id == job && admission.job.owner == credential.member_id => {
      Ok(admission)
    }
    Ok(Reply::Job(_)) => Err(NotLocalRunner.into()),
    Ok(_) => bail!("Unexpected job response from the Swarm project host"),
    Err(error)
      if error
        .downcast_ref::<ProjectHttpError>()
        .is_some_and(|reply| reply.status == StatusCode::FORBIDDEN) =>
    {
      Err(error.context(NotLocalRunner))
    }
    Err(error) => Err(error),
  }
}

pub(super) struct DispatchGrant<'a> {
  pub(super) task: &'a str,
  pub(super) source: &'a str,
  pub(super) id: Uuid,
  pub(super) revision: u64,
  pub(super) target: &'a WorktreeTarget,
  pub(super) remote: Option<&'a str>,
  pub(super) repository: Option<&'a str>,
  pub(super) record_attempt: &'a (dyn Fn() -> Result<()> + Sync),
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
    state_dir: Option<&Path>,
    json: bool,
    start_observer: impl FnOnce(Uuid) -> Result<()>,
  ) -> Result<SharedJob> {
    self
      .dispatch_with_grant(args, None, state_dir, json, has_dispatch_receipt, async |id| {
        report_observer_start(id, start_observer(id))
      })
      .await
  }

  pub(super) async fn dispatch_workspace(
    &self,
    args: DispatchArgs,
    state_dir: &Path,
    start_observer: impl AsyncFnOnce(Uuid) -> Result<()>,
  ) -> Result<SharedJob> {
    self
      .dispatch_with_grant(args, None, Some(state_dir), true, has_dispatch_receipt, async |id| {
        start_observer(id).await.context(DispatchRejection::ObserverUnavailable)
      })
      .await
  }

  pub(super) fn profile_ids(&self) -> (Uuid, Uuid) {
    (self.credential.project_id, self.credential.member_id)
  }

  pub(super) fn reader(&self) -> LocalJobReader<'_> {
    LocalJobReader::new(self.client, self.credential, &self.runs)
  }

  pub(super) async fn dispatch_granted(
    &self,
    grant: DispatchGrant<'_>,
    start_observer: impl FnOnce(Uuid) -> Result<()>,
  ) -> Result<SharedJob> {
    let args = DispatchArgs {
      task: grant.task.to_owned(),
      source: grant.source.to_owned(),
      cwd: grant.target.worktree.clone(),
      base: grant.target.base_ref.clone(),
      expect_head: Some(grant.target.head.clone()),
      at: Some(grant.revision),
      remote: grant.remote.map(str::to_owned),
      request_id: Some(grant.id),
      preview: false,
      expect_target: None,
      prepared: None,
    };
    self
      .dispatch_with_grant(args, Some(grant), None, true, has_dispatch_receipt, async |id| {
        report_observer_start(id, start_observer(id))
      })
      .await
  }

  async fn dispatch_with_grant(
    &self,
    args: DispatchArgs,
    grant: Option<DispatchGrant<'_>>,
    state_dir: Option<&Path>,
    json: bool,
    receipt_exists: impl AsyncFnOnce(&Run) -> Result<bool>,
    start_observer: impl AsyncFnOnce(Uuid) -> Result<()>,
  ) -> Result<SharedJob> {
    ensure!(
      args.prepared.is_none() || args.expect_target.is_some(),
      "Preview the prepared worktree dispatch and confirm it with --expect-target"
    );
    let runner = self.runs.runner_id()?;
    let id = args.request_id.unwrap_or_else(|| first_job_id(runner, &args.task));
    let history = self.runs.lock(&args.task)?;
    let saved = history.managed(Some(id))?;
    let known = self.admission(id).await?;
    let target = match (&saved, &grant) {
      (Some(run), Some(grant)) => {
        let binding = run
          .managed
          .as_ref()
          .context("Local worker has no daemon request binding")?;
        ensure!(
          run.task_id == grant.task && binding.provider == grant.source && &binding.target == grant.target,
          "The saved worker does not match its authorized checkout"
        );
        binding.target.clone()
      }
      (Some(run), None) => recover_target(run, &args)?,
      (None, _) if known.is_some() => bail!("The project's admitted job is missing its private local dispatch record"),
      (None, Some(grant)) => grant.target.clone(),
      (None, None) => worktree::inspect(&args.cwd, &args.base).context(DispatchRejection::Changed(
        "The checkout or base could not be reverified",
      ))?,
    };
    args.verify_expected_head(&target)?;
    let shared = match (&known, &grant) {
      (_, Some(grant)) => {
        ensure!(
          &target == grant.target,
          "The saved worker does not match its authorized checkout"
        );
        shared_target(&target, grant.repository.map(str::to_owned))
      }
      (Some(admission), None) => shared_target(&target, admission.job.target.repository.clone()),
      (None, None) => shared_target(
        &target,
        repository(&target, args.remote.as_deref())
          .context(DispatchRejection::Changed("The repository could not be reverified"))?,
      ),
    };
    let snapshot = if known.is_none() {
      Some(super::cli::snapshot(self.client, self.credential).await?)
    } else {
      None
    };
    let preparation_revision = if let Some(admission) = &known {
      ensure!(
        args.prepared.is_some() == admission.job.preparation_revision.is_some(),
        DispatchRejection::Changed("This job ID is bound to a different worktree preparation")
      );
      admission.job.preparation_revision
    } else if let Some(snapshot) = &snapshot {
      args
        .preparation_revision(
          state_dir,
          self.credential,
          &target,
          shared.repository.as_deref(),
          snapshot,
        )
        .context(DispatchRejection::Changed(
          "The prepared worktree no longer matches the preview",
        ))?
    } else {
      None
    };
    let pinned_revision = if let Some(expected) = &args.expect_target {
      let revision = args.at.context("A pinned dispatch needs its preview board revision")?;
      ensure!(
        args.request_id == Some(id)
          && args.fingerprint(
            self.credential,
            revision,
            id,
            &target,
            shared.repository.as_deref(),
            preparation_revision,
          )? == *expected,
        DispatchRejection::Changed(
          "The dispatch target no longer matches this preview; inspect the current target again"
        )
      );
      Some(revision)
    } else {
      None
    };
    let recovered = if let (Some(admission), Some(run)) = (&known, &saved) {
      ensure!(
        admission.job.target == shared,
        "The admitted worker does not match the approved dispatch target"
      );
      self.verify_runner(admission, runner)?;
      verify_run(admission, run, id)?;
      receipt_exists(run).await?
    } else {
      false
    };
    if !recovered && let Some(grant) = &grant {
      grant.verify_current()?;
    }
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
        let snapshot = snapshot.context("Missing project state for dispatch admission")?;
        let task = assigned_task(&snapshot, self.credential, &args.task)?;
        let revision = args.at.unwrap_or(snapshot.board_revision);
        ensure!(
          revision == snapshot.board_revision,
          DispatchRejection::Changed("Project board changed since preview")
        );
        if pinned_revision.is_some() {
          let current = worktree::inspect(&args.cwd, &args.base).context(DispatchRejection::Changed(
            "The checkout or base could not be reverified",
          ))?;
          ensure!(
            current.same_anchors(&target),
            DispatchRejection::Changed("The checkout or base changed since preview; inspect the current target again")
          );
          verify_preview_checkout(
            &current,
            target.dirty,
            args.remote.as_deref(),
            shared.repository.as_deref(),
          )?;
        }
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
            preparation_revision,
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
        && admission.job.target == shared
        && admission.job.preparation_revision == preparation_revision,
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
    if !recovered {
      let snapshot = super::cli::snapshot(self.client, self.credential).await?;
      // Admission survives a handoff. A new native launch still needs the
      // current open assignment, regardless of how dispatch was confirmed.
      assigned_task(&snapshot, self.credential, &args.task)?;
      if let Some(grant) = &grant {
        ensure!(
          snapshot.board_revision == grant.revision,
          "The project board changed after the worker was authorized"
        );
        grant.verify_current()?;
        (grant.record_attempt)()?;
      }
      if let Some(revision) = pinned_revision {
        ensure!(
          snapshot.board_revision == revision,
          DispatchRejection::Changed("Project board changed since preview")
        );
      }
    }
    // Start observation before invoking the daemon so a lost launch response remains observable.
    start_observer(id).await?;
    if recovered {
      return Ok(admission.job);
    }
    if let Some(revision) = pinned_revision {
      let dirty = submission.target.dirty;
      dispatch::submit_checked(self.executable, &history, submission, async |current| {
        let latest = super::cli::snapshot(self.client, self.credential).await?;
        assigned_task(&latest, self.credential, &args.task)?;
        ensure!(
          latest.board_revision == revision,
          DispatchRejection::Changed("Project board changed since preview")
        );
        verify_preview_checkout(current, dirty, args.remote.as_deref(), shared.repository.as_deref())?;
        if let Some(request_id) = args.prepared {
          args
            .verify_preparation(
              state_dir,
              self.credential,
              current,
              shared.repository.as_deref(),
              request_id,
            )
            .context(DispatchRejection::Changed(
              "The prepared worktree no longer matches the preview",
            ))?;
        }
        Ok(())
      })
      .await?;
    } else {
      dispatch::submit(self.executable, &history, submission).await?;
    }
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
    verify_run(&admission, &run, id)?;
    Ok((admission, run))
  }

  pub(super) async fn follow_up_session(&self, id: Uuid) -> Result<(Managed, Receipt)> {
    self
      .runs
      .existing_runner_id()?
      .context("This job has no saved local runner identity")?;
    let (daemon, receipt, saved_session_key) = self.control_session(id).await?;
    ensure!(
      saved_session_key
        .as_ref()
        .is_none_or(|expected| receipt.session_key.as_ref() == Some(expected)),
      "The daemon receipt belongs to a different native worker session"
    );
    Ok((daemon, receipt))
  }

  async fn control_session(&self, id: Uuid) -> Result<(Managed, Receipt, Option<String>)> {
    let (_, run) = self.load(id).await?;
    let binding = run.managed.context("Local job has no daemon request binding")?;
    let daemon = Managed::existing()
      .await?
      .context("The local Tokn daemon is unavailable")?;
    let receipt = dispatch::current_receipt(&daemon, &binding)
      .await?
      .context("The daemon has no receipt for this project job")?;
    let saved_session_key = binding.receipt.and_then(|saved| saved.session_key);
    Ok((daemon, receipt, saved_session_key))
  }

  pub(super) async fn watch(&self, id: Uuid, json: bool) -> Result<()> {
    let (_, run) = self.load(id).await?;
    let binding = run.managed.context("Local job has no daemon request binding")?;
    let mut observed = None;
    loop {
      {
        let mut authorization = interval_at(
          Instant::now() + WATCH_AUTHORIZATION_INTERVAL,
          WATCH_AUTHORIZATION_INTERVAL,
        );
        authorization.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let watcher = watch::watch(&binding, &mut observed, |update| crate::print_watch(update, json));
        tokio::pin!(watcher);
        loop {
          tokio::select! {
            biased;
            _ = authorization.tick() => match self.recheck_watch(&binding).await {
              Ok(_) => {},
              Err(error) if retryable_project_read(&error) => break,
              Err(error) => return Err(error).context("Could not verify access to the private job watch"),
            },
            result = &mut watcher => return result,
          }
        }
      }
      if json {
        print_json_line(&serde_json::json!({"type": "project_disconnected"}))?;
      } else {
        print_line(format_args!(
          "Project host disconnected. Private job watch paused while reconnecting."
        ))?;
      }
      loop {
        sleep(WATCH_AUTHORIZATION_INTERVAL).await;
        match self.recheck_watch(&binding).await {
          Ok(()) => break,
          Err(error) if retryable_project_read(&error) => {}
          Err(error) => return Err(error).context("Could not verify access to the private job watch"),
        }
      }
    }
  }

  async fn recheck_watch(&self, binding: &ManagedRun) -> Result<()> {
    let (_, run) = self.load(binding.request_id).await?;
    let current = run.managed.context("Local job has no daemon request binding")?;
    ensure!(
      current.daemon_request_id == binding.daemon_request_id
        && current.provider == binding.provider
        && current.target == binding.target,
      "The private job binding changed"
    );
    Ok(())
  }

  pub(super) async fn can_release_checkout(&self, id: Uuid, task: &str, target: &WorktreeTarget) -> Result<bool> {
    let _history = self.runs.lock(task)?;
    let (admission, run) = self.load(id).await?;
    let binding = run.managed.context("Local worker has no daemon request binding")?;
    ensure!(
      admission.job.task == task && &binding.target == target,
      "The saved worker belongs to a different authorization"
    );
    let Some(daemon) = Managed::existing().await? else {
      return Ok(false);
    };
    let Some(receipt) = dispatch::current_receipt(&daemon, &binding).await? else {
      return Ok(false);
    };
    ensure!(
      binding
        .receipt
        .as_ref()
        .and_then(|saved| saved.session_key.as_ref())
        .is_none_or(|saved| receipt.session_key.as_ref() == Some(saved)),
      "The worker's verified session changed"
    );
    let live = daemon.live(&receipt).await?;
    Ok(reclaimable(
      &receipt,
      admission.task_closed,
      live.as_ref().and_then(|live| live.is_running),
    ))
  }

  pub(super) async fn admission(&self, id: Uuid) -> Result<Option<JobAdmission>> {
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

fn verify_run(admission: &JobAdmission, run: &Run, id: Uuid) -> Result<()> {
  let binding = run
    .managed
    .as_ref()
    .context("Local job has no daemon request binding")?;
  ensure!(
    admission.job.id == id
      && binding.request_id == id
      && !binding.daemon_request_id.is_nil()
      && admission.job.task == run.task_id
      && admission.task.id == run.task_id
      && run.cwd == binding.target.worktree
      && admission.job.provider == binding.provider
      && admission.job.target == shared_target(&binding.target, admission.job.target.repository.clone()),
    "The local record does not match the admitted project job"
  );
  Ok(())
}

fn reclaimable(receipt: &Receipt, task_closed: bool, running: Option<bool>) -> bool {
  match receipt.status {
    SessionStatus::Stopped => running != Some(true),
    SessionStatus::Failed => {
      running == Some(false)
        || (receipt.session_key.is_none()
          && matches!(
            receipt.creation_input_state,
            Some(FirstInputState::NotAttempted | FirstInputState::Rejected)
          ))
    }
    SessionStatus::Idle => task_closed && running == Some(false),
    SessionStatus::Starting | SessionStatus::Running | SessionStatus::Stopping => false,
  }
}

async fn has_dispatch_receipt(run: &Run) -> Result<bool> {
  let binding = run
    .managed
    .as_ref()
    .context("Local worker has no daemon request binding")?;
  if binding.receipt.is_some() {
    return Ok(true);
  }
  let Some(daemon) = Managed::existing().await? else {
    return Ok(false);
  };
  Ok(dispatch::current_receipt(&daemon, binding).await?.is_some())
}

fn report_observer_start(id: Uuid, result: Result<()>) -> Result<()> {
  if let Err(error) = result {
    writeln!(
      io::stderr().lock(),
      "Could not start the project observer. Run `project observe {id}` to share this job's progress. {}",
      crate::terminal_text(&error.to_string()),
    )?;
  }
  Ok(())
}

fn verify_preview_checkout(
  current: &WorktreeTarget,
  dirty: bool,
  remote: Option<&str>,
  expected_repository: Option<&str>,
) -> Result<()> {
  ensure!(
    current.dirty == dirty,
    DispatchRejection::Changed("Worktree cleanliness changed since preview")
  );
  ensure!(
    repository(current, remote)
      .context(DispatchRejection::Changed("The repository could not be reverified"))?
      .as_deref()
      == expected_repository,
    DispatchRejection::Changed("The repository changed since preview")
  );
  Ok(())
}

impl DispatchGrant<'_> {
  fn verify_current(&self) -> Result<()> {
    let current = worktree::inspect(&self.target.worktree, &self.target.base_ref)
      .map_err(|_| anyhow::anyhow!("The authorized worker checkout is unavailable"))?;
    ensure!(
      &current == self.target,
      "The authorized worker checkout changed. Ask the operator to authorize the current target"
    );
    let repo =
      repository(&current, self.remote).map_err(|_| anyhow::anyhow!("The authorized worker remote is unavailable"))?;
    ensure!(
      repo.as_deref() == self.repository,
      "The authorized worker repository changed"
    );
    Ok(())
  }
}

pub(super) fn assigned_task<'a>(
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
    .context(DispatchRejection::Unassigned(
      "The project has no task with that name".into(),
    ))?;
  ensure!(
    task.assignee == member.name,
    DispatchRejection::Unassigned(format!("Task {id} is assigned to {}", task.assignee))
  );
  ensure!(
    task.completion.is_none(),
    DispatchRejection::Unassigned(format!("Task {id} is already complete"))
  );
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

pub(super) fn repository(target: &WorktreeTarget, remote: Option<&str>) -> Result<Option<String>> {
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

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn checkout_reuse_requires_authoritative_terminal_or_closed_idle_evidence() {
    let mut receipt = Receipt {
      revision: 3,
      request_id: Uuid::new_v4(),
      project_id: "fixture-project".into(),
      provider: "grok".into(),
      status: SessionStatus::Idle,
      session_id: Some("fixture-worker".into()),
      session_key: Some("fixture-native-key".into()),
      creation_phase: None,
      creation_input_state: Some(FirstInputState::Accepted),
      message: None,
      last_turn_error: None,
    };
    assert!(reclaimable(&receipt, true, Some(false)));
    assert!(!reclaimable(&receipt, true, None));
    assert!(!reclaimable(&receipt, false, Some(false)));
    receipt.status = SessionStatus::Stopped;
    assert!(reclaimable(&receipt, false, None));
    assert!(!reclaimable(&receipt, true, Some(true)));
    receipt.status = SessionStatus::Failed;
    assert!(!reclaimable(&receipt, true, None));
    receipt.session_key = None;
    receipt.creation_input_state = Some(FirstInputState::Uncertain);
    assert!(!reclaimable(&receipt, true, None));
    receipt.creation_input_state = Some(FirstInputState::Rejected);
    assert!(reclaimable(&receipt, false, None));
  }
}
