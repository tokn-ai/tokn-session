use std::path::Path;

use anyhow::Result;
use serde::Serialize;
use uuid::Uuid;

use crate::{print_json, print_line};

use super::{ci_watch, local_job::LocalJobs, publisher};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Disposition {
  Restored,
  AlreadyRunning,
  Stopped,
  Finished,
  AccessRevoked,
  Obsolete,
  Unavailable,
  InvalidBinding,
  LaunchFailed,
}

impl Disposition {
  fn label(self) -> &'static str {
    match self {
      Self::Restored => "restored",
      Self::AlreadyRunning => "already running",
      Self::Stopped => "stopped",
      Self::Finished => "finished",
      Self::AccessRevoked => "project access revoked",
      Self::Obsolete => "job or PR binding is obsolete",
      Self::Unavailable => "temporarily unavailable",
      Self::InvalidBinding => "invalid local binding",
      Self::LaunchFailed => "could not launch",
    }
  }
}

#[derive(Debug, Serialize)]
pub(super) struct Recovery {
  pub(super) job: Uuid,
  pub(super) disposition: Disposition,
}

#[derive(Serialize)]
struct Report {
  job_observers: Vec<Recovery>,
  ci_watchers: Vec<Recovery>,
}

pub(super) async fn run(local: &LocalJobs<'_>, context: ci_watch::Context<'_>, tokn_session: &Path) -> Result<()> {
  let (job_observers, ci_watchers) = tokio::join!(
    publisher::recover(
      local,
      context.profile_dir,
      context.port,
      context.state_root,
      tokn_session
    ),
    ci_watch::recover(&context),
  );
  let report = Report {
    job_observers: job_observers?,
    ci_watchers: ci_watchers?,
  };
  if context.json {
    return print_json(&report);
  }
  if report.job_observers.is_empty() && report.ci_watchers.is_empty() {
    return print_line(format_args!("This client has no saved project watchers."));
  }
  for (label, recovery) in [("Job observer", report.job_observers), ("CI watch", report.ci_watchers)] {
    for entry in recovery {
      print_line(format_args!("{label} {}  {}", entry.job, entry.disposition.label()))?;
    }
  }
  Ok(())
}
