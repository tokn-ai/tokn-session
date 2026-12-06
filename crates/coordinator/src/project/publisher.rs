use std::fs::File;
use std::path::Path;
use std::process::{Command as Process, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use reqwest::StatusCode;
use tokio::time::{Instant, sleep, sleep_until, timeout};
use tokn_session_sdk::{Event, Events};
use uuid::Uuid;

use crate::dispatch::{self, Observation};
use crate::managed::{Managed, SessionStatus};
use crate::runs::{Outcome, Run, Runs};
use crate::watch::relevant;

use super::transport::{Client, ProjectHttpError};
use super::{Command, Credential, JobAdmission, JobObservation, JobStatus, Reply, SharedJob, WorktreeStatus};

mod recovery;
mod workspace;
pub(super) use recovery::recover;
pub(super) use workspace::WorkspaceObserver;
pub use workspace::run_workspace_observer_if_requested;

const HEARTBEAT: Duration = Duration::from_secs(15);
const ACTIVE_POLL: Duration = Duration::from_secs(2);
const IDLE_POLL: Duration = Duration::from_secs(15);
const UNAVAILABLE_POLL: Duration = Duration::from_secs(5);
const OPEN_EVENTS_TIMEOUT: Duration = Duration::from_secs(1);
const GLOBAL_EVENT_INTERVAL: Duration = Duration::from_secs(1);
const FIRST_RETRY: Duration = Duration::from_millis(250);
const MAX_RETRY: Duration = Duration::from_secs(5);

struct ObserverLease(File);

impl Drop for ObserverLease {
  fn drop(&mut self) {
    // A concurrently forked child can briefly retain a copy of the descriptor.
    let _ = self.0.unlock();
  }
}

pub(super) async fn publish(
  client: &Client,
  credential: &Credential,
  runs: &Runs,
  admission: JobAdmission,
) -> Result<()> {
  let mut job = admission.job;
  let mut task_closed = admission.task_closed;
  ensure!(
    job.owner == credential.member_id && runs.existing_runner_id()? == Some(admission.runner_id),
    "Only the job's original local runner can publish progress"
  );
  let id = job.id;
  local_run(runs, &job)?;
  let Some(lease) = runs.observer_lock(id)? else {
    return Ok(());
  };
  let _lease = ObserverLease(lease);
  recovery::mark_ready(runs, id)?;

  let mut delay = FIRST_RETRY;
  let mut refresh = false;
  let mut last_sent: Option<Instant> = None;
  let mut events = None;
  let mut next_global_sample = Instant::now();
  loop {
    if refresh {
      match client.command(Some(credential), Command::Job { id }).await {
        Ok(Reply::Job(Some(latest))) => {
          ensure!(
            latest.runner_id == admission.runner_id
              && latest.job.id == id
              && latest.job.owner == job.owner
              && latest.job.task == job.task
              && latest.job.provider == job.provider
              && latest.job.target == job.target
              && latest.job.revision >= job.revision,
            "The project host returned a different job binding"
          );
          job = latest.job;
          task_closed = latest.task_closed;
          refresh = false;
        }
        Ok(Reply::Job(None)) => bail!("The project job is no longer available"),
        Ok(_) => bail!("Unexpected response from the project host"),
        Err(error) => {
          wait_to_retry(error, &mut delay).await?;
          continue;
        }
      }
    }

    let run = local_run(runs, &job)?;
    let daemon_request_id = run
      .managed
      .as_ref()
      .context("The local job has no daemon binding")?
      .daemon_request_id;
    if events.is_none() {
      // Subscribe before reading the snapshot so a concurrent control change
      // can wake the next observation.
      events = open_events().await;
    }
    let native = dispatch::observe_existing(run).await?;
    let session_key = native.receipt.as_ref().and_then(|receipt| receipt.session_key.clone());
    let observation = summarize(native, job.observation.as_ref());
    let status = observation.status;
    if job.observation.as_ref() != Some(&observation) || last_sent.is_none_or(|last| last.elapsed() >= HEARTBEAT) {
      let expected_revision = job.revision;
      match client
        .command(
          Some(credential),
          Command::ObserveJob {
            id,
            expected_revision,
            observation: observation.clone(),
          },
        )
        .await
      {
        Ok(Reply::Observed {
          revision,
          task_closed: closed,
        }) => {
          ensure!(
            revision > expected_revision,
            "The project host returned a stale observation revision"
          );
          job.revision = revision;
          job.observation = Some(observation);
          task_closed = closed;
          last_sent = Some(Instant::now());
          delay = FIRST_RETRY;
        }
        Ok(_) => bail!("Unexpected response from the project host"),
        Err(error) => {
          // An interrupted request might have advanced the revision. Re-read
          // the binding and take a fresh native observation before another write.
          refresh = true;
          wait_to_retry(error, &mut delay).await?;
          continue;
        }
      }
    }

    let interval = match status {
      JobStatus::Stopped | JobStatus::Failed => return Ok(()),
      JobStatus::Idle if task_closed => return Ok(()),
      JobStatus::Idle => IDLE_POLL,
      JobStatus::Unavailable => UNAVAILABLE_POLL,
      JobStatus::Starting | JobStatus::Running | JobStatus::Stopping => ACTIVE_POLL,
    };
    wait_for_update(
      &mut events,
      interval,
      daemon_request_id,
      session_key.as_deref(),
      &mut next_global_sample,
    )
    .await;
  }
}

async fn open_events() -> Option<Events> {
  timeout(OPEN_EVENTS_TIMEOUT, async {
    let daemon = Managed::existing().await.ok()??;
    daemon.events().await.ok()
  })
  .await
  .ok()
  .flatten()
}

async fn wait_for_update(
  events: &mut Option<Events>,
  interval: Duration,
  daemon_request_id: Uuid,
  session_key: Option<&str>,
  next_global_sample: &mut Instant,
) {
  let Some(stream) = events else {
    sleep(interval).await;
    return;
  };
  let invalidated = timeout(interval, async {
    let global_ready = sleep_until(*next_global_sample);
    tokio::pin!(global_ready);
    let mut pending_global = false;
    loop {
      tokio::select! {
        _ = &mut global_ready, if pending_global => {
          *next_global_sample = Instant::now() + GLOBAL_EVENT_INTERVAL;
          return true;
        }
        event = stream.next() => match event {
          Ok(Some(event)) if relevant(&event, daemon_request_id, session_key) => {
            if !matches!(event, Event::RuntimesChanged | Event::InteractionsChanged { session_key: None }) {
              return true;
            }
            // Coalesce global hints while continuing to receive exact events.
            pending_global = true;
          }
          Ok(Some(_)) => tokio::task::consume_budget().await,
          Ok(None) | Err(_) => return false,
        },
      }
    }
  })
  .await;
  if matches!(invalidated, Ok(false)) {
    *events = None;
    sleep(FIRST_RETRY).await;
  }
}

fn local_run(runs: &Runs, job: &SharedJob) -> Result<Run> {
  let run = runs
    .managed(&job.task, Some(job.id))?
    .context("No local dispatch record belongs to this project job")?;
  let binding = run.managed.as_ref().context("The local job has no daemon binding")?;
  ensure!(
    run.task_id == job.task
      && binding.request_id == job.id
      && !binding.daemon_request_id.is_nil()
      && binding.provider == job.provider
      && run.cwd == binding.target.worktree
      && binding.target.worktree.is_absolute()
      && binding.target.git_common_dir.is_absolute()
      && binding.receipt.as_ref().is_none_or(|receipt| {
        receipt.request_id == binding.daemon_request_id && receipt.provider == binding.provider
      })
      && binding.target.branch == job.target.branch
      && binding.target.head == job.target.head
      && binding.target.base_ref == job.target.base_ref
      && binding.target.base_head == job.target.base_head
      && binding.target.dirty == job.target.dirty,
    "The local dispatch record does not match the project job"
  );
  Ok(run)
}

fn summarize(native: Observation, previous: Option<&JobObservation>) -> JobObservation {
  let binding = native.run.managed.as_ref();
  let saved_receipt = binding.and_then(|binding| binding.receipt.as_ref());
  let running = native.live.as_ref().is_some_and(|live| live.is_running == Some(true));
  let status = match native.receipt.as_ref().map(|receipt| receipt.status) {
    Some(SessionStatus::Starting | SessionStatus::Idle) if running => JobStatus::Running,
    Some(SessionStatus::Starting) => JobStatus::Starting,
    Some(SessionStatus::Running) => JobStatus::Running,
    Some(SessionStatus::Idle) => JobStatus::Idle,
    Some(SessionStatus::Stopping) => JobStatus::Stopping,
    Some(SessionStatus::Stopped) => JobStatus::Stopped,
    Some(SessionStatus::Failed) => JobStatus::Failed,
    None
      if native.run.outcome == Outcome::Dispatching
        && native.run.error.is_none()
        && saved_receipt.is_none()
        && previous.is_none_or(|prior| prior.status == JobStatus::Starting && !prior.has_session) =>
    {
      JobStatus::Starting
    }
    None => JobStatus::Unavailable,
  };
  let has_session = previous.is_some_and(|prior| prior.has_session)
    || native
      .receipt
      .as_ref()
      .is_some_and(|receipt| receipt.session_key.is_some())
    || saved_receipt.is_some_and(|receipt| receipt.session_key.is_some());
  let worktree = match native.worktree.as_ref() {
    Some(worktree) if binding.is_some_and(|binding| worktree.branch != binding.target.branch) => {
      WorktreeStatus::Changed
    }
    Some(worktree) if worktree.dirty => WorktreeStatus::Dirty,
    Some(_) => WorktreeStatus::Clean,
    None if binding.is_some_and(|binding| matches!(binding.target.worktree.try_exists(), Ok(false))) => {
      WorktreeStatus::Missing
    }
    None => WorktreeStatus::Unavailable,
  };
  let needs_input = !matches!(status, JobStatus::Stopped | JobStatus::Failed)
    && native.attention.is_some_and(|attention| {
      attention.pi_dialog.is_some()
        || attention
          .interactions
          .iter()
          .any(|interaction| !interaction.response_pending)
    });
  JobObservation {
    status,
    worktree,
    needs_input,
    has_session,
    head: native.worktree.map(|worktree| worktree.head),
  }
}

async fn wait_to_retry(error: anyhow::Error, delay: &mut Duration) -> Result<()> {
  if let Some(status) = error.downcast_ref::<ProjectHttpError>().map(|error| error.status)
    && !status.is_server_error()
    && !matches!(
      status,
      StatusCode::CONFLICT | StatusCode::TOO_MANY_REQUESTS | StatusCode::REQUEST_TIMEOUT
    )
  {
    return Err(error).context("Project job progress is no longer accepted");
  }
  sleep(*delay).await;
  *delay = (*delay * 2).min(MAX_RETRY);
  Ok(())
}

pub(super) fn spawn(profile: &Path, port: u16, state_dir: &Path, tokn_session: &Path, job_id: Uuid) -> Result<()> {
  let mut command = process(profile, port, state_dir, tokn_session, job_id)?;
  command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
  tokn_session_daemon::configure_background_process(&mut command).map_err(anyhow::Error::msg)?;
  let mut child = command.spawn().context("Could not start the project job observer")?;
  std::thread::spawn(move || {
    let _ = child.wait();
  });
  Ok(())
}

fn process(profile: &Path, port: u16, state_dir: &Path, tokn_session: &Path, job_id: Uuid) -> Result<Process> {
  let profile = std::path::absolute(profile)?;
  let state_dir = std::path::absolute(state_dir)?;
  let tokn_session = if tokn_session.components().count() == 1 && !tokn_session.is_absolute() {
    tokn_session.to_path_buf()
  } else {
    std::path::absolute(tokn_session)?
  };
  let mut command = Process::new(std::env::current_exe()?);
  command
    .env_remove(recovery::START_NONCE_ENV)
    .arg("--state-dir")
    .arg(&state_dir)
    .arg("--tokn-session")
    .arg(tokn_session)
    .args(["project", "--port", &port.to_string(), "--profile"])
    .arg(profile)
    .args(["observe", &job_id.to_string()])
    .current_dir(state_dir);
  Ok(command)
}
