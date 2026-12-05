use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use uuid::Uuid;

use crate::dispatch;
use crate::managed::{CreationPhase, FirstInputState, Managed, ReceiptMismatch, SessionStatus};
use crate::runs::ManagedRun;
use crate::{print_json, print_line, target_text};

use super::{
  Command, LocalJobReader, NotLocalRunner, Reply, SharedTarget, retryable_project_read, shared_target, verify_run,
};

#[derive(Serialize)]
struct DispatchStatus<'a> {
  task: &'a str,
  request_id: Uuid,
  provider: &'a str,
  target: SavedTarget<'a>,
  project: ProjectStatus,
  worker: WorkerStatus,
}

#[derive(Serialize)]
struct SavedTarget<'a> {
  worktree: &'a Path,
  #[serde(flatten)]
  git: SharedTarget,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum ProjectStatus {
  NotAdmitted,
  Admitted,
  Unavailable,
}

#[derive(Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum WorkerStatus {
  NotChecked,
  Unavailable,
  NotFound,
  Confirmed {
    session_status: SessionStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    creation_phase: Option<CreationPhase>,
    creation_input_state: Option<FirstInputState>,
  },
}

impl LocalJobReader<'_> {
  pub(in crate::project) async fn dispatch_status(&self, task: &str, request_id: Uuid, json: bool) -> Result<()> {
    ensure!(!request_id.is_nil(), "A dispatch request ID cannot be nil");
    let runner = self
      .runs
      .existing_runner_id()
      .context(NotLocalRunner)?
      .context(NotLocalRunner)?;
    let run = self
      .runs
      .inspect_managed(task, request_id)?
      .context("No saved dispatch matches this task and request on this runner")?;
    let binding = run.managed.as_ref().context(NotLocalRunner)?;
    ensure!(
      run.task_id == task && run.cwd == binding.target.worktree && !binding.daemon_request_id.is_nil(),
      "The saved local dispatch does not match this request"
    );

    let admission = match self
      .client
      .command(Some(self.credential), Command::Job { id: request_id })
      .await
    {
      Ok(Reply::Job(admission)) => Ok(admission),
      Ok(_) => bail!("Unexpected job response from the Swarm project host"),
      Err(error) => Err(error),
    };
    let (project, repository, worker) = match admission {
      Ok(Some(admission)) => {
        ensure!(
          admission.job.owner == self.credential.member_id && admission.runner_id == runner,
          NotLocalRunner
        );
        verify_run(&admission, &run, request_id)?;
        let prompt = crate::compose_prompt(&admission.brief, &admission.task, None)?;
        ensure!(
          binding.prompt_digest == blake3::hash(prompt.as_bytes()).to_hex().as_str(),
          "The saved dispatch prompt does not match the admitted project job"
        );
        let worker = worker_status(binding).await?;
        match self.recheck(&run).await {
          Ok(()) => (ProjectStatus::Admitted, admission.job.target.repository, worker),
          Err(error) if retryable_project_read(&error) => (ProjectStatus::Unavailable, None, WorkerStatus::NotChecked),
          Err(error) => return Err(error),
        }
      }
      Ok(None) => (ProjectStatus::NotAdmitted, None, WorkerStatus::NotChecked),
      Err(error) if retryable_project_read(&error) => (ProjectStatus::Unavailable, None, WorkerStatus::NotChecked),
      Err(error) => return Err(error),
    };
    let status = DispatchStatus {
      task,
      request_id,
      provider: &binding.provider,
      target: SavedTarget {
        worktree: &binding.target.worktree,
        git: shared_target(&binding.target, repository),
      },
      project,
      worker,
    };
    if json {
      return print_json(&status);
    }
    print_line(format_args!(
      "Saved dispatch {}  task {}  {}",
      request_id, task, binding.provider
    ))?;
    if let Some(repository) = status.target.git.repository.as_deref() {
      print_line(format_args!("Shared repository  {repository}"))?;
    }
    print_line(format_args!("{}", target_text(&binding.target)))?;
    let project = match status.project {
      ProjectStatus::Admitted => "Project admission confirmed",
      ProjectStatus::NotAdmitted => "Project host reports no admission for this request",
      ProjectStatus::Unavailable => "Project host unavailable. Admission could not be checked",
    };
    print_line(format_args!("{project}"))?;
    match status.worker {
      WorkerStatus::NotChecked => Ok(()),
      WorkerStatus::Unavailable => print_line(format_args!("Local daemon receipt unavailable")),
      WorkerStatus::NotFound => print_line(format_args!("Local daemon reports no receipt for this request")),
      WorkerStatus::Confirmed {
        session_status,
        session_id,
        ..
      } => {
        print_line(format_args!("Local daemon receipt confirmed  {session_status:?}"))?;
        if let Some(session_id) = session_id {
          print_line(format_args!("Native session  {}", crate::terminal_text(&session_id)))?;
        }
        Ok(())
      }
    }
  }
}

async fn worker_status(binding: &ManagedRun) -> Result<WorkerStatus> {
  let Ok(Some(daemon)) = Managed::existing().await else {
    return Ok(WorkerStatus::Unavailable);
  };
  let receipt = match dispatch::current_receipt(&daemon, binding).await {
    Ok(Some(receipt)) => receipt,
    Ok(None) => return Ok(WorkerStatus::NotFound),
    Err(error) if error.is::<ReceiptMismatch>() => return Err(error),
    Err(_) => return Ok(WorkerStatus::Unavailable),
  };
  if let Some(saved) = &binding.receipt {
    crate::managed::verify_receipt(saved, &receipt)?;
  }
  Ok(WorkerStatus::Confirmed {
    session_status: receipt.status,
    session_id: receipt.session_id.filter(|_| receipt.session_key.is_some()),
    creation_phase: receipt.creation_phase,
    creation_input_state: receipt.creation_input_state,
  })
}
