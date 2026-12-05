use std::future::Future;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command as Process;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, ensure};
use clap::Subcommand;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use tokio::time::sleep;
use tokn_session_storage::{read_private_json, update_private_json};
use uuid::Uuid;

use crate::{print_json, print_line};

use super::ci_inspect::InspectArgs;
use super::review_job::{ReviewJobs, forge_link};
use super::reviews::SharedReviewLink;
use super::transport::{Client, ProjectHttpError};
use super::watch_process::{spawn_detached, try_lease, wait_for_lease};
use super::watcher_recovery::{Disposition, Recovery};
use super::{Credential, cli, unix_time};

const MAX_STATE_BYTES: u64 = 8192;
const START_WINDOW: Duration = Duration::from_secs(5);
const EDIT_WINDOW: Duration = Duration::from_secs(2);
const STOP_CHECK: Duration = Duration::from_secs(1);
const OPEN_INTERVAL: Duration = Duration::from_secs(30);
const CLOSED_INTERVAL: Duration = Duration::from_secs(120);
const FIRST_RETRY: Duration = Duration::from_secs(15);
const MAX_RETRY: Duration = Duration::from_secs(300);

#[derive(Subcommand)]
pub(super) enum CiCommand {
  /// Read check attempts or one attempt's details for an exact PR review.
  Inspect(InspectArgs),
  #[command(flatten)]
  Watch(WatchCommand),
}

#[derive(Subcommand)]
pub(super) enum WatchCommand {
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
  Obsolete,
  LaunchFailed,
}

impl Phase {
  fn active(self) -> bool {
    matches!(self, Self::Starting | Self::Watching)
  }

  fn settled(self) -> Option<Disposition> {
    match self {
      Self::Starting | Self::Watching => None,
      Self::Stopped => Some(Disposition::Stopped),
      Self::Merged => Some(Disposition::Finished),
      Self::AccessRevoked => Some(Disposition::AccessRevoked),
      Self::Obsolete => Some(Disposition::Obsolete),
      Self::LaunchFailed => Some(Disposition::LaunchFailed),
    }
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
  Obsolete,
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
      Self::Obsolete => "linked pull request changed",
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

enum RecoveryAction {
  Launch(Uuid),
  Report(Disposition),
}

pub(super) async fn run(command: WatchCommand, context: Context<'_>) -> Result<()> {
  let job = match command {
    WatchCommand::Start { job }
    | WatchCommand::Status { job }
    | WatchCommand::Stop { job }
    | WatchCommand::Observe { job, .. } => job,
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
    WatchCommand::Start { .. } => start(&files, &reviews, &context).await?,
    WatchCommand::Status { .. } => files.status()?,
    WatchCommand::Stop { .. } => {
      files.stop().await?;
      files.status()?
    }
    WatchCommand::Observe { generation, .. } => return observe(&files, &reviews, generation).await,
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

  async fn prepare_recovery(&self, expected: Uuid, check: Result<(), Disposition>) -> Result<RecoveryAction> {
    let _edit = wait_for_lease(&self.directory.join("state.lock"), EDIT_WINDOW).await?;
    let Some(mut binding) = self.read()? else {
      return Ok(RecoveryAction::Report(Disposition::InvalidBinding));
    };
    if let Some(disposition) = binding.phase.settled() {
      return Ok(RecoveryAction::Report(disposition));
    }
    if binding.generation != expected {
      return Ok(RecoveryAction::Report(Disposition::Unavailable));
    }
    let action = match check {
      Ok(()) => {
        binding.generation = Uuid::new_v4();
        binding.phase = Phase::Starting;
        binding.last_error = None;
        RecoveryAction::Launch(binding.generation)
      }
      Err(disposition) => {
        (binding.phase, binding.last_error) = match disposition {
          Disposition::Finished => (Phase::Merged, None),
          Disposition::Obsolete => (Phase::Obsolete, None),
          Disposition::AccessRevoked => (Phase::AccessRevoked, Some(WatchError::ProjectAccessDenied)),
          Disposition::Unavailable => (binding.phase, Some(WatchError::Unavailable)),
          _ => return Ok(RecoveryAction::Report(disposition)),
        };
        RecoveryAction::Report(disposition)
      }
    };
    self.save(binding)?;
    Ok(action)
  }

  async fn recovery_launch_failed(&self, generation: Uuid) -> Result<Disposition> {
    let _edit = wait_for_lease(&self.directory.join("state.lock"), EDIT_WINDOW).await?;
    let Some(mut binding) = self.read()? else {
      return Ok(Disposition::InvalidBinding);
    };
    if let Some(disposition) = binding.phase.settled() {
      return Ok(disposition);
    }
    if binding.generation == generation && binding.phase == Phase::Starting {
      // Retire an unconfirmed child while retaining the teammate's opt-in.
      binding.generation = Uuid::new_v4();
      binding.last_error = Some(WatchError::LaunchFailed);
      self.save(binding)?;
      return Ok(Disposition::LaunchFailed);
    }
    self.recovery_status(generation)
  }

  fn recovery_status(&self, generation: Uuid) -> Result<Disposition> {
    let Some(binding) = self.read()? else {
      return Ok(Disposition::InvalidBinding);
    };
    if let Some(disposition) = binding.phase.settled() {
      return Ok(disposition);
    }
    if binding.generation != generation && self.lease_held("start.lock")? {
      return Ok(Disposition::AlreadyRunning);
    }
    if !self.lease_held("observer.lock")? {
      return Ok(Disposition::Unavailable);
    }
    Ok(if binding.generation == generation {
      Disposition::Restored
    } else {
      Disposition::AlreadyRunning
    })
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
      Some(Phase::Obsolete) => Status::Obsolete,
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

pub(super) async fn recover(context: &Context<'_>) -> Result<Vec<Recovery>> {
  let credential = context.credential;
  let reviews = ReviewJobs::new(context.client, credential);
  let mut results = Vec::new();
  for files in saved_watches(context.state_root, credential.project_id, credential.member_id)? {
    let disposition = match files.read() {
      Ok(Some(binding)) => recover_watch(&files, context, &reviews, &binding)
        .await
        .unwrap_or(Disposition::Unavailable),
      Ok(None) => continue,
      Err(_) => Disposition::InvalidBinding,
    };
    results.push(Recovery {
      job: files.scope.job,
      disposition,
    });
  }
  Ok(results)
}

fn saved_watches(root: &Path, project_id: Uuid, member_id: Uuid) -> Result<Vec<Files>> {
  let mut directory = root.to_path_buf();
  for component in ["ci-watches".to_owned(), project_id.to_string(), member_id.to_string()] {
    directory.push(component);
    match std::fs::symlink_metadata(&directory) {
      Ok(metadata) => ensure!(metadata.is_dir(), "Invalid saved CI watch directory"),
      Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
      Err(error) => return Err(error).context("Could not inspect saved CI watches"),
    }
  }
  let mut files = Vec::new();
  for entry in std::fs::read_dir(directory).context("Could not list saved CI watches")? {
    let entry = entry?;
    let name = entry.file_name();
    let Some(job) = name.to_str().and_then(|name| name.parse::<Uuid>().ok()) else {
      continue;
    };
    if job.is_nil() || name != job.to_string().as_str() || !entry.file_type()?.is_dir() {
      continue;
    }
    files.push(Files {
      directory: entry.path(),
      scope: Scope {
        project_id,
        member_id,
        job,
      },
    });
  }
  files.sort_unstable_by_key(|files| files.scope.job);
  Ok(files)
}

async fn recover_watch(
  files: &Files,
  context: &Context<'_>,
  reviews: &ReviewJobs<'_>,
  binding: &Binding,
) -> Result<Disposition> {
  if let Some(disposition) = binding.phase.settled() {
    return Ok(disposition);
  }
  if files.lease_held("start.lock")? || files.lease_held("observer.lock")? {
    return Ok(Disposition::AlreadyRunning);
  }
  let Some(check) = while_current(files, binding.generation, verify_recovery(reviews, binding)).await? else {
    return files.recovery_status(binding.generation);
  };
  let Some(_start) = try_lease(&files.directory.join("start.lock"))? else {
    return Ok(Disposition::AlreadyRunning);
  };
  let Some(observer) = try_lease(&files.directory.join("observer.lock"))? else {
    return Ok(Disposition::AlreadyRunning);
  };
  let action = files.prepare_recovery(binding.generation, check).await?;
  drop(observer);
  match action {
    RecoveryAction::Report(disposition) => Ok(disposition),
    RecoveryAction::Launch(generation) => {
      if launch(files, context, generation).await.is_err() {
        return files.recovery_launch_failed(generation).await;
      }
      files.recovery_status(generation)
    }
  }
}

async fn verify_recovery(reviews: &ReviewJobs<'_>, binding: &Binding) -> Result<(), Disposition> {
  let review = match reviews.linked(binding.scope.job).await {
    Ok(Some(review)) if review.link == binding.link => review,
    Ok(_) => return Err(Disposition::Obsolete),
    Err(error) if access_denied(&error) => return Err(Disposition::AccessRevoked),
    Err(_) => return Err(Disposition::Unavailable),
  };
  if review.evidence.is_some_and(|evidence| evidence.merged) {
    return Err(Disposition::Finished);
  }
  forge_link(&binding.link)
    .current()
    .await
    .map(|_| ())
    .map_err(|_| Disposition::Unavailable)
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
    .current_dir(&files.directory);
  spawn_detached(command, START_WINDOW, || {
    // A concurrent Stop or a terminal first sample can replace Starting.
    Ok(
      files
        .read()?
        .is_none_or(|binding| binding.generation != generation || binding.phase != Phase::Starting),
    )
  })
  .await
  .context("Could not start the local CI watch")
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
  use crate::board::Task;
  use crate::project::transport::{TlsListener, router};
  use crate::project::{Command, SharedTarget, Store};
  use std::net::Ipv4Addr;
  use tokio::net::TcpListener;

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

  #[tokio::test]
  async fn discovery_stays_within_canonical_bindings_for_this_profile() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let (files, link) = fixture(&root)?;
    let Scope {
      project_id, member_id, ..
    } = files.scope;
    assert!(saved_watches(&root, project_id, member_id)?.is_empty());
    assert!(!root.join("ci-watches").exists());
    files.prepare(link.clone()).await?;

    let foreign = Files::new(
      &root,
      Scope {
        member_id: Uuid::new_v4(),
        ..files.scope
      },
    )?;
    foreign.prepare(link).await?;
    let profile = files.directory.parent().unwrap();
    std::fs::create_dir(profile.join(Uuid::new_v4().simple().to_string()))?;
    std::fs::create_dir(profile.join(Uuid::nil().to_string()))?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(&foreign.directory, profile.join(Uuid::new_v4().to_string()))?;

    let watches = saved_watches(&root, project_id, member_id)?;
    assert_eq!(watches.len(), 1);
    assert_eq!(watches[0].directory, files.directory);
    let mut binding = files.read()?.unwrap();
    binding.scope = foreign.scope;
    files.save(binding)?;
    assert!(watches[0].read().is_err());
    Ok(())
  }

  #[tokio::test]
  async fn stopped_generation_cannot_be_recovered_and_replaced_start_counts_as_running() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (files, link) = fixture(temp.path())?;
    let original = files.prepare(link.clone()).await?;
    files.stop().await?;
    assert!(matches!(
      files.prepare_recovery(original, Ok(())).await?,
      RecoveryAction::Report(Disposition::Stopped)
    ));

    let _start = try_lease(&files.directory.join("start.lock"))?.unwrap();
    let replacement = files.prepare(link).await?;
    assert_eq!(files.recovery_status(original)?, Disposition::AlreadyRunning);
    assert_eq!(
      files.recovery_launch_failed(replacement).await?,
      Disposition::LaunchFailed
    );
    assert!(!files.active(replacement)?);
    let updated = files.read()?.unwrap();
    assert!(updated.phase.active());
    assert!(matches!(
      files.prepare_recovery(updated.generation, Ok(())).await?,
      RecoveryAction::Launch(_)
    ));
    Ok(())
  }

  #[tokio::test]
  async fn recovery_marks_mismatched_project_link_obsolete_without_rebinding() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (files, saved_link) = fixture(temp.path())?;
    let generation = files.prepare(saved_link.clone()).await?;
    files
      .update_active(generation, |binding| binding.last_success_at = Some(42))
      .await?;
    let credential = Credential::generate(files.scope.project_id, files.scope.member_id);
    let store = Store::new(temp.path().join("project.json"));
    store.init(
      &credential,
      "lead",
      "Fixture".into(),
      vec![Task::new("demo", "lead", "Review the fixture")?],
    )?;
    store
      .command(
        Some(&credential),
        Command::AdmitJob {
          id: files.scope.job,
          runner_id: Uuid::new_v4(),
          task: "demo".into(),
          provider: "pi".into(),
          expected_revision: 1,
          preparation_revision: None,
          target: SharedTarget {
            repository: Some(saved_link.repository.clone()),
            branch: Some(saved_link.head_branch.clone()),
            head: "a".repeat(40),
            base_ref: format!("refs/heads/{}", saved_link.base_branch),
            base_head: "b".repeat(40),
            dirty: false,
          },
        },
      )
      .unwrap();
    let mut current_link = saved_link.clone();
    current_link.number += 1;
    store
      .command(
        Some(&credential),
        Command::LinkReview {
          job: files.scope.job,
          link: current_link.clone(),
        },
      )
      .unwrap();

    let identity = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()])?;
    let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let port = socket.local_addr()?.port();
    let client = Client::new(port, identity.cert.der())?;
    let listener = TlsListener::new(socket, identity.cert.der().to_vec(), identity.key_pair.serialize_der())?;
    let host = tokio::spawn(async move { axum::serve(listener, router(store, port)).await });
    let context = Context {
      client: &client,
      credential: &credential,
      profile_dir: temp.path(),
      state_root: temp.path(),
      port,
      json: true,
    };
    let report = recover(&context).await?;
    assert_eq!(report.len(), 1);
    assert_eq!(report[0].job, files.scope.job);
    assert_eq!(report[0].disposition, Disposition::Obsolete);
    let binding = files.read()?.unwrap();
    assert_eq!(binding.phase, Phase::Obsolete);
    assert_eq!(binding.link, saved_link);
    assert_eq!(binding.last_success_at, Some(42));
    let shared = ReviewJobs::new(&client, &credential).current(files.scope.job).await?;
    assert_eq!(shared.link, current_link);
    assert_eq!(shared.revision, 1);
    host.abort();
    Ok(())
  }
}
