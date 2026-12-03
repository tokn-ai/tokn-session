use std::fs::File;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, Stdio};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use clap::Subcommand;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use tokio::time::{Instant, sleep};
use tokn_session_storage::{read_private_json, try_acquire_private_lock, update_private_json};
use uuid::Uuid;

use crate::{print_json, print_line};

use super::review_job::ReviewJobs;
use super::reviews::SharedReviewLink;
use super::transport::{Client, ProjectHttpError};
use super::{Credential, cli, unix_time};

const MAX_STATE_BYTES: u64 = 8192;
const START_WINDOW: Duration = Duration::from_secs(5);
const EDIT_WINDOW: Duration = Duration::from_secs(2);
const START_CHECK: Duration = Duration::from_millis(50);
const STOP_CHECK: Duration = Duration::from_secs(1);
const OPEN_INTERVAL: Duration = Duration::from_secs(30);
const CLOSED_INTERVAL: Duration = Duration::from_secs(120);
const FIRST_RETRY: Duration = Duration::from_secs(15);
const MAX_RETRY: Duration = Duration::from_secs(300);

#[derive(Subcommand)]
pub(super) enum CiCommand {
  /// Start watching the linked pull request with this client's GitHub access.
  Start { job: Uuid },
  /// Show the local watch state and last successful check.
  Status { job: Uuid },
  /// Stop this client's watch for the linked pull request.
  Stop { job: Uuid },
  #[command(hide = true)]
  Observe { job: Uuid, generation: Uuid },
}

pub(super) struct Context<'a> {
  pub(super) client: &'a Client,
  pub(super) credential: &'a Credential,
  pub(super) profile_dir: &'a Path,
  pub(super) state_root: &'a Path,
  pub(super) port: u16,
  pub(super) json: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Scope {
  project_id: Uuid,
  member_id: Uuid,
  job: Uuid,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Binding {
  scope: Scope,
  generation: Uuid,
  link: SharedReviewLink,
  phase: Phase,
  last_success_at: Option<u64>,
  last_error: Option<WatchError>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
  Starting,
  Watching,
  Stopped,
  Merged,
  AccessRevoked,
  LaunchFailed,
}

impl Phase {
  fn active(self) -> bool {
    matches!(self, Self::Starting | Self::Watching)
  }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum WatchError {
  Unavailable,
  ProjectAccessDenied,
  LaunchFailed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
  Starting,
  Watching,
  Inactive,
  Stopped,
  Merged,
  AccessRevoked,
  LaunchFailed,
}

impl Status {
  fn label(self) -> &'static str {
    match self {
      Self::Starting => "starting",
      Self::Watching => "watching",
      Self::Inactive => "inactive",
      Self::Stopped => "stopped",
      Self::Merged => "merged",
      Self::AccessRevoked => "project access revoked",
      Self::LaunchFailed => "launch failed",
    }
  }
}

#[derive(Debug, Serialize)]
struct StatusView {
  job: Uuid,
  status: Status,
  last_success_at: Option<u64>,
  last_error: Option<WatchError>,
}

struct Files {
  directory: PathBuf,
  scope: Scope,
}

struct Lease(File);

impl Drop for Lease {
  fn drop(&mut self) {
    // Release explicitly if a child briefly inherited the descriptor before exec.
    let _ = self.0.unlock();
  }
}

pub(super) async fn run(command: CiCommand, context: Context<'_>) -> Result<()> {
  let job = match command {
    CiCommand::Start { job } | CiCommand::Status { job } | CiCommand::Stop { job } | CiCommand::Observe { job, .. } => {
      job
    }
  };
  ensure!(!job.is_nil(), "Choose a valid linked job ID");
  let files = Files::new(
    context.state_root,
    Scope {
      project_id: context.credential.project_id,
      member_id: context.credential.member_id,
      job,
    },
  )?;
  let reviews = ReviewJobs::new(context.client, context.credential);
  let view = match command {
    CiCommand::Start { .. } => start(&files, &reviews, &context).await?,
    CiCommand::Status { .. } => files.status()?,
    CiCommand::Stop { .. } => {
      files.stop().await?;
      files.status()?
    }
    CiCommand::Observe { generation, .. } => return observe(&files, &reviews, generation).await,
  };
  if context.json {
    return print_json(&view);
  }
  print_line(format_args!("CI watch for {} is {}", view.job, view.status.label()))?;
  if let Some(seconds) = view.last_success_at {
    print_line(format_args!("Last successful check at Unix time {seconds}"))?;
  }
  if let Some(WatchError::Unavailable) = view.last_error {
    if view.status == Status::Watching {
      print_line(format_args!(
        "The latest check could not be confirmed. The watch will retry."
      ))?;
    } else {
      print_line(format_args!("The latest check could not be confirmed."))?;
    }
  }
  Ok(())
}

impl Files {
  fn new(root: &Path, scope: Scope) -> Result<Self> {
    let directory = cli::private_path(
      &root
        .join("ci-watches")
        .join(scope.project_id.to_string())
        .join(scope.member_id.to_string())
        .join(scope.job.to_string()),
    )?;
    Ok(Self { directory, scope })
  }

  fn read(&self) -> Result<Option<Binding>> {
    let binding: Option<Binding> =
      read_private_json(&self.directory.join("watch.json"), MAX_STATE_BYTES).map_err(anyhow::Error::msg)?;
    if let Some(binding) = &binding {
      ensure!(
        binding.scope == self.scope && !binding.generation.is_nil(),
        "This CI watch belongs to a different project, profile, or job"
      );
    }
    Ok(binding)
  }

  fn save(&self, binding: Binding) -> Result<()> {
    update_private_json(&self.directory.join("watch.json"), MAX_STATE_BYTES, |_| Ok(binding))
      .map_err(anyhow::Error::msg)?;
    Ok(())
  }

  async fn prepare(&self, link: SharedReviewLink) -> Result<Uuid> {
    let _edit = wait_for_lease(&self.directory.join("state.lock"), EDIT_WINDOW).await?;
    let previous = self.read()?;
    ensure!(
      previous.as_ref().is_none_or(|previous| previous.link == link),
      "The linked pull request differs from this client's saved CI watch"
    );
    let generation = Uuid::new_v4();
    self.save(Binding {
      scope: self.scope,
      generation,
      link,
      phase: Phase::Starting,
      last_success_at: previous.and_then(|previous| previous.last_success_at),
      last_error: None,
    })?;
    Ok(generation)
  }

  async fn update_active(&self, generation: Uuid, update: impl FnOnce(&mut Binding)) -> Result<bool> {
    let _edit = wait_for_lease(&self.directory.join("state.lock"), EDIT_WINDOW).await?;
    let Some(mut binding) = self
      .read()?
      .filter(|binding| binding.generation == generation && binding.phase.active())
    else {
      return Ok(false);
    };
    update(&mut binding);
    self.save(binding)?;
    Ok(true)
  }

  async fn stop(&self) -> Result<()> {
    if self.read()?.is_none() {
      return Ok(());
    }
    let _edit = wait_for_lease(&self.directory.join("state.lock"), EDIT_WINDOW).await?;
    if let Some(mut binding) = self.read()?.filter(|binding| binding.phase.active()) {
      binding.phase = Phase::Stopped;
      binding.last_error = None;
      self.save(binding)?;
    }
    Ok(())
  }

  fn active(&self, generation: Uuid) -> Result<bool> {
    Ok(
      self
        .read()?
        .is_some_and(|binding| binding.generation == generation && binding.phase.active()),
    )
  }

  fn status(&self) -> Result<StatusView> {
    let binding = self.read()?;
    let status = match binding.as_ref().map(|binding| binding.phase) {
      None | Some(Phase::Stopped) => Status::Stopped,
      Some(Phase::Starting) if self.lease_held("start.lock")? => Status::Starting,
      Some(Phase::Watching) if self.lease_held("observer.lock")? => Status::Watching,
      Some(Phase::Starting | Phase::Watching) => Status::Inactive,
      Some(Phase::Merged) => Status::Merged,
      Some(Phase::AccessRevoked) => Status::AccessRevoked,
      Some(Phase::LaunchFailed) => Status::LaunchFailed,
    };
    Ok(StatusView {
      job: self.scope.job,
      status,
      last_success_at: binding.as_ref().and_then(|binding| binding.last_success_at),
      last_error: binding.and_then(|binding| binding.last_error),
    })
  }

  fn lease_held(&self, name: &str) -> Result<bool> {
    Ok(try_lease(&self.directory.join(name))?.is_none())
  }
}

fn try_lease(path: &Path) -> Result<Option<Lease>> {
  try_acquire_private_lock(path)
    .map(|lease| lease.map(Lease))
    .map_err(anyhow::Error::msg)
}

async fn wait_for_lease(path: &Path, duration: Duration) -> Result<Lease> {
  let deadline = Instant::now() + duration;
  loop {
    if let Some(lease) = try_lease(path)? {
      return Ok(lease);
    }
    ensure!(Instant::now() < deadline, "The CI watch is busy; retry the command");
    sleep(START_CHECK).await;
  }
}

async fn start(files: &Files, reviews: &ReviewJobs<'_>, context: &Context<'_>) -> Result<StatusView> {
  let status = files.status()?;
  if status.status == Status::Watching {
    return Ok(status);
  }
  let review = reviews.current(files.scope.job).await?;
  let _start = wait_for_lease(&files.directory.join("start.lock"), START_WINDOW).await?;
  let status = files.status()?;
  if status.status == Status::Watching {
    return Ok(status);
  }

  let generation = files.prepare(review.link).await?;
  if let Err(error) = launch(files, context, generation).await {
    files
      .update_active(generation, |binding| {
        binding.phase = Phase::LaunchFailed;
        binding.last_error = Some(WatchError::LaunchFailed);
      })
      .await?;
    return Err(error);
  }
  files.status()
}

async fn launch(files: &Files, context: &Context<'_>, generation: Uuid) -> Result<()> {
  let mut command = Process::new(std::env::current_exe()?);
  command
    .arg("--state-dir")
    .arg(std::path::absolute(context.state_root)?)
    .args(["project", "--port", &context.port.to_string(), "--profile"])
    .arg(std::path::absolute(context.profile_dir)?)
    .args(["ci", "observe", &files.scope.job.to_string(), &generation.to_string()])
    .current_dir(&files.directory)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
  tokn_session_daemon::configure_background_process(&mut command).map_err(anyhow::Error::msg)?;
  let mut child = command.spawn().context("Could not start the local CI watch")?;
  let result = wait_until_started(files, generation, &mut child).await;
  std::thread::spawn(move || {
    let _ = child.wait();
  });
  result
}

async fn wait_until_started(files: &Files, generation: Uuid, child: &mut Child) -> Result<()> {
  let deadline = Instant::now() + START_WINDOW;
  loop {
    // A concurrent Stop or a terminal first sample can replace Starting.
    if files
      .read()?
      .is_none_or(|binding| binding.generation != generation || binding.phase != Phase::Starting)
    {
      return Ok(());
    }
    if child.try_wait()?.is_some() {
      bail!("The local CI watch exited before reporting readiness");
    }
    ensure!(Instant::now() < deadline, "The local CI watch did not report readiness");
    sleep(START_CHECK).await;
  }
}

async fn observe(files: &Files, reviews: &ReviewJobs<'_>, generation: Uuid) -> Result<()> {
  let Some(lease) = while_current(
    files,
    generation,
    wait_for_lease(&files.directory.join("observer.lock"), START_WINDOW),
  )
  .await?
  else {
    return Ok(());
  };
  let _observer = lease?;
  let Some(binding) = files
    .read()?
    .filter(|binding| binding.generation == generation && binding.phase.active())
  else {
    return Ok(());
  };
  if !files
    .update_active(generation, |binding| binding.phase = Phase::Watching)
    .await?
  {
    return Ok(());
  }

  let mut retry = FIRST_RETRY;
  loop {
    let sample = reviews.observe_ci(files.scope.job, &binding.link, || {
      ensure!(
        files.active(generation)?,
        "The local CI watch stopped before publication"
      );
      Ok(())
    });
    let Some(sample) = while_current(files, generation, sample).await? else {
      return Ok(());
    };
    let interval = match sample {
      Ok(review) => {
        let evidence = review
          .evidence
          .context("The CI sample did not report review evidence")?;
        let now = unix_time().map_err(|_| anyhow!("Could not read the local clock"))?;
        let active = files
          .update_active(generation, |binding| {
            binding.last_success_at = Some(now);
            binding.last_error = None;
            if evidence.merged {
              binding.phase = Phase::Merged;
            }
          })
          .await?;
        if !active || evidence.merged {
          return Ok(());
        }
        retry = FIRST_RETRY;
        if evidence.open { OPEN_INTERVAL } else { CLOSED_INTERVAL }
      }
      Err(error) if access_denied(&error) => {
        files
          .update_active(generation, |binding| {
            binding.phase = Phase::AccessRevoked;
            binding.last_error = Some(WatchError::ProjectAccessDenied);
          })
          .await?;
        return Ok(());
      }
      Err(_) => {
        if !files
          .update_active(generation, |binding| binding.last_error = Some(WatchError::Unavailable))
          .await?
        {
          return Ok(());
        }
        let interval = retry;
        retry = (retry * 2).min(MAX_RETRY);
        interval
      }
    };
    let jitter = Duration::from_millis((Uuid::new_v4().as_u128() % 2001) as u64);
    if while_current(files, generation, sleep(interval + jitter))
      .await?
      .is_none()
    {
      return Ok(());
    }
  }
}

fn access_denied(error: &anyhow::Error) -> bool {
  error
    .downcast_ref::<ProjectHttpError>()
    .is_some_and(|error| matches!(error.status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN))
}

async fn while_current<T>(files: &Files, generation: Uuid, work: impl Future<Output = T>) -> Result<Option<T>> {
  tokio::pin!(work);
  loop {
    if !files.active(generation)? {
      return Ok(None);
    }
    tokio::select! {
      _ = sleep(STOP_CHECK) => {}
      result = &mut work => return Ok(files.active(generation)?.then_some(result)),
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn fixture(root: &Path) -> Result<(Files, SharedReviewLink)> {
    let files = Files::new(
      root,
      Scope {
        project_id: Uuid::new_v4(),
        member_id: Uuid::new_v4(),
        job: Uuid::new_v4(),
      },
    )?;
    let link = SharedReviewLink {
      repository_id: 7,
      repository: "fixture-org/fixture-repo".into(),
      number: 13,
      base_branch: "dev".into(),
      head_branch: "feature".into(),
    };
    Ok((files, link))
  }

  #[tokio::test]
  async fn leases_distinguish_starting_watching_and_crashed_processes() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (files, link) = fixture(temp.path())?;
    assert_eq!(files.status()?.status, Status::Stopped);
    let start = try_lease(&files.directory.join("start.lock"))?.unwrap();
    let generation = files.prepare(link).await?;
    assert_eq!(files.status()?.status, Status::Starting);
    let observer = try_lease(&files.directory.join("observer.lock"))?.unwrap();
    assert!(try_lease(&files.directory.join("observer.lock"))?.is_none());
    assert!(
      files
        .update_active(generation, |binding| binding.phase = Phase::Watching)
        .await?
    );
    drop(start);
    assert_eq!(files.status()?.status, Status::Watching);
    drop(observer);
    assert_eq!(files.status()?.status, Status::Inactive);
    Ok(())
  }

  #[tokio::test]
  async fn stop_and_restart_cancel_old_work_and_keep_the_original_link() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (files, link) = fixture(temp.path())?;
    let first = files.prepare(link.clone()).await?;
    assert!(
      files
        .update_active(first, |binding| binding.last_success_at = Some(42))
        .await?
    );
    let in_flight = while_current(&files, first, std::future::pending::<()>());
    let restart = async {
      // Let the old future start, then replace its desired generation.
      sleep(Duration::from_millis(20)).await;
      files.stop().await?;
      assert_eq!(files.status()?.status, Status::Stopped);
      let second = files.prepare(link.clone()).await?;
      assert_ne!(second, first);
      assert!(
        !files
          .update_active(first, |binding| binding.phase = Phase::Merged)
          .await?
      );
      let mut changed = link;
      changed.number += 1;
      assert!(files.prepare(changed).await.is_err());
      assert_eq!(files.status()?.last_success_at, Some(42));
      Ok::<_, anyhow::Error>(second)
    };
    let (old, new) = tokio::time::timeout(Duration::from_secs(2), async { tokio::join!(in_flight, restart) }).await?;
    assert!(old?.is_none());
    assert!(files.active(new?)?);
    Ok(())
  }
}
