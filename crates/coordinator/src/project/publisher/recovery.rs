use std::path::Path;
use std::time::Duration;

use anyhow::{Result, anyhow};
use reqwest::StatusCode;
use tokn_session_storage::{read_private_json, update_private_json};
use uuid::Uuid;

use super::super::local_job::LocalJobs;
use super::super::transport::{ProjectHttpError, retryable_project_read};
use super::super::watch_process::{spawn_detached, wait_for_lease};
use super::super::watcher_recovery::{Disposition, Recovery};
use super::{JobAdmission, JobStatus, ObserverLease, Runs, local_run, process};

pub(super) const START_WINDOW: Duration = Duration::from_secs(20);
const MAX_READY_BYTES: u64 = 256;
pub(super) const START_NONCE_ENV: &str = "TOKN_SWARM_OBSERVER_START_NONCE";

pub(in crate::project) async fn recover(
  local: &LocalJobs<'_>,
  profile: &Path,
  port: u16,
  state_dir: &Path,
  tokn_session: &Path,
) -> Result<Vec<Recovery>> {
  let candidates = local
    .runs
    .managed_job_candidates()
    .map_err(|_| anyhow!("Could not read the private project job history"))?;
  if candidates.is_empty() {
    return Ok(Vec::new());
  }
  let runner = local.runs.existing_runner_id().ok().flatten();
  let mut report = Vec::with_capacity(candidates.len());
  let mut project_unavailable = None;
  for (job, task) in candidates {
    let disposition = match (task, runner) {
      (Some(task), Some(runner)) if !job.is_nil() => {
        if let Some(disposition) = project_unavailable {
          disposition
        } else {
          match verified_admission(local, job, &task, runner).await {
            Ok(admission) => {
              if let Some(disposition) = terminal(&admission) {
                disposition
              } else {
                start(local, &admission, profile, port, state_dir, tokn_session).await
              }
            }
            Err(disposition) => {
              if matches!(disposition, Disposition::AccessRevoked | Disposition::Unavailable) {
                project_unavailable = Some(disposition);
              }
              disposition
            }
          }
        }
      }
      _ => Disposition::InvalidBinding,
    };
    report.push(Recovery { job, disposition });
  }
  Ok(report)
}

async fn verified_admission(
  local: &LocalJobs<'_>,
  job: Uuid,
  task: &str,
  runner: Uuid,
) -> Result<JobAdmission, Disposition> {
  let admission = local
    .admission(job)
    .await
    .map_err(|error| project_error(&error))?
    .ok_or(Disposition::Obsolete)?;
  if admission.job.id != job
    || admission.job.owner != local.profile_ids().1
    || admission.runner_id != runner
    || admission.job.task != task
    || admission.task.id != task
    || local_run(&local.runs, &admission.job).is_err()
  {
    return Err(Disposition::InvalidBinding);
  }
  Ok(admission)
}

fn project_error(error: &anyhow::Error) -> Disposition {
  match error.downcast_ref::<ProjectHttpError>().map(|error| error.status) {
    Some(StatusCode::UNAUTHORIZED) => Disposition::AccessRevoked,
    _ if retryable_project_read(error) => Disposition::Unavailable,
    _ => Disposition::InvalidBinding,
  }
}

fn terminal(admission: &JobAdmission) -> Option<Disposition> {
  match admission.job.observation.as_ref()?.status {
    JobStatus::Stopped => Some(Disposition::Stopped),
    JobStatus::Failed => Some(Disposition::Finished),
    JobStatus::Idle if admission.task_closed => Some(Disposition::Finished),
    _ => None,
  }
}

async fn start(
  local: &LocalJobs<'_>,
  admission: &JobAdmission,
  profile: &Path,
  port: u16,
  state_dir: &Path,
  tokn_session: &Path,
) -> Disposition {
  let job = admission.job.id;
  let Ok(_start) = wait_for_lease(&local.runs.observer_start_path(job), START_WINDOW).await else {
    return Disposition::Unavailable;
  };
  match observer_held(&local.runs, job) {
    Ok(true) => return Disposition::AlreadyRunning,
    Ok(false) => {}
    Err(_) => return Disposition::InvalidBinding,
  }
  // The previous observer may have published a terminal sample before
  // releasing its lease, or the profile may have been revoked during startup.
  let latest = match verified_admission(local, job, &admission.job.task, admission.runner_id).await {
    Ok(latest) => latest,
    Err(disposition) => return disposition,
  };
  if latest.job.target != admission.job.target || latest.job.provider != admission.job.provider {
    return Disposition::InvalidBinding;
  }
  if let Some(disposition) = terminal(&latest) {
    return disposition;
  }
  let Ok(command) = process(profile, port, state_dir, tokn_session, job) else {
    return Disposition::LaunchFailed;
  };
  if launch(&local.runs, command, job).await.is_ok() {
    return Disposition::Restored;
  }
  // A final native sample can complete before the launcher sees its lease.
  match verified_admission(local, job, &admission.job.task, admission.runner_id).await {
    Ok(latest) if latest.job.target == admission.job.target && latest.job.provider == admission.job.provider => {
      terminal(&latest).unwrap_or_else(|| {
        if matches!(observer_held(&local.runs, job), Ok(true)) {
          Disposition::AlreadyRunning
        } else {
          Disposition::LaunchFailed
        }
      })
    }
    Ok(_) => Disposition::InvalidBinding,
    Err(disposition) => disposition,
  }
}

pub(super) async fn launch(runs: &Runs, mut command: std::process::Command, job: Uuid) -> Result<()> {
  let nonce = Uuid::new_v4();
  command.env(START_NONCE_ENV, nonce.to_string());
  let path = runs.observer_ready_path(job);
  spawn_detached(command, START_WINDOW, || {
    let acknowledged: Option<Uuid> = read_private_json(&path, MAX_READY_BYTES).map_err(anyhow::Error::msg)?;
    Ok(acknowledged == Some(nonce))
  })
  .await
}

// The child acknowledges its own startup after validating the binding and
// taking the observer lease. The launcher never probes that lease while the
// child is trying to acquire it.
pub(super) fn mark_ready(runs: &Runs, job: Uuid) -> Result<()> {
  let Some(nonce) = std::env::var_os(START_NONCE_ENV) else {
    return Ok(());
  };
  let nonce = Uuid::parse_str(&nonce.to_string_lossy())?;
  update_private_json(&runs.observer_ready_path(job), MAX_READY_BYTES, |_| Ok(nonce)).map_err(anyhow::Error::msg)?;
  Ok(())
}

pub(super) fn observer_held(runs: &Runs, job: Uuid) -> Result<bool> {
  let lease = runs.observer_lock(job)?.map(ObserverLease);
  Ok(lease.is_none())
}
