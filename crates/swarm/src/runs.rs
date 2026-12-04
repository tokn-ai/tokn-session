use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, File, OpenOptions, TryLockError};
use std::io::{BufReader, Read};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use uuid::Uuid;

use crate::board::validate_slug;
use crate::managed::Receipt;
use crate::review::ReviewLink;
use crate::worktree::WorktreeTarget;

// JSON may use six encoded bytes for a single byte of captured assistant text.
const MAX_RECORD_BYTES: u64 = 7 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outcome {
  Running,
  Completed,
  Failed,
  Interrupted,
  Dispatching,
  Managed,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ManagedRun {
  pub(crate) request_id: Uuid,
  pub(crate) daemon_request_id: Uuid,
  pub(crate) provider: String,
  pub(crate) target: WorktreeTarget,
  pub(crate) prompt_digest: String,
  pub(crate) receipt: Option<Receipt>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub(crate) review: Option<ReviewLink>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Run {
  pub(crate) task_id: String,
  pub(crate) attempt: u64,
  pub(crate) cwd: PathBuf,
  pub(crate) started_at_ms: u64,
  pub(crate) outcome: Outcome,
  pub(crate) session_id: Option<String>,
  pub(crate) response: Option<String>,
  pub(crate) error: Option<String>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub(crate) managed: Option<ManagedRun>,
}

pub(crate) struct Runs(PathBuf);

#[derive(Deserialize, Serialize)]
struct RunnerIdentity {
  id: Uuid,
  daemon_root: PathBuf,
}

impl Runs {
  pub(crate) fn open(root: &Path, project: Uuid, board: &Path, actor: &str) -> Result<Self> {
    Self::open_impl(root, project, Some(board), actor)
  }

  pub(crate) fn open_project(root: &Path, project: Uuid, member: Uuid) -> Result<Self> {
    Self::open_impl(root, project, None, &member.to_string())
  }

  pub(crate) fn open_existing_project(root: &Path, project: Uuid, member: Uuid) -> Result<Option<Self>> {
    ensure!(root.is_absolute(), "existing project state needs an absolute path");
    let candidate = root.join(project.to_string()).join(member.to_string());
    match candidate.canonicalize() {
      Ok(resolved) => {
        ensure!(resolved == candidate, "local project state must not be redirected");
        ensure!(resolved.is_dir(), "local project state is not a directory");
        ensure!(
          !resolved.ancestors().any(|path| path.join(".git").exists()),
          "local session state must be outside Git checkouts"
        );
        Ok(Some(Self(resolved)))
      }
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
      Err(error) => Err(error).context("could not open existing project state"),
    }
  }

  fn open_impl(root: &Path, project: Uuid, board: Option<&Path>, actor: &str) -> Result<Self> {
    validate_slug(actor)?;
    let root = if root.is_absolute() {
      root.to_path_buf()
    } else {
      std::env::current_dir()?.join(root)
    };
    let actor_root = root.join(project.to_string()).join(actor);
    let candidate = absolute_destination(&actor_root)?;
    ensure!(
      !board.is_some_and(|board| candidate.starts_with(board))
        && !candidate.ancestors().any(|path| path.join(".git").exists()),
      "local session state must be outside the shared board and Git checkouts"
    );
    create_private_dir(&candidate)?;
    Ok(Self(candidate))
  }

  pub(crate) fn lock(&self, task: &str) -> Result<TaskRuns> {
    let directory = self.task_directory(task)?;
    create_private_dir(&directory)?;
    let lock = task_lock(&directory)?;
    match lock.try_lock() {
      Ok(()) => Ok(TaskRuns {
        directory,
        _lock: TaskLock(lock),
      }),
      Err(TryLockError::WouldBlock) => bail!("task {task} already has a local turn running"),
      Err(TryLockError::Error(error)) => Err(error).context("could not lock local task runs"),
    }
  }

  pub(crate) fn managed(&self, task: &str, request_id: Option<Uuid>) -> Result<Option<Run>> {
    let directory = self.task_directory(task)?;
    if !directory.try_exists()? {
      return Ok(None);
    }
    find_managed(&directory, request_id)
  }

  pub(crate) fn inspect_managed(&self, task: &str, request_id: Uuid) -> Result<Option<Run>> {
    let directory = self.task_directory(task)?;
    if !directory.try_exists()? {
      return Ok(None);
    }
    let mut found = None;
    for record in inspection_records(&directory)? {
      let Some(run) = record? else { continue };
      if run
        .managed
        .as_ref()
        .is_some_and(|binding| binding.request_id == request_id)
      {
        ensure!(found.is_none(), "multiple local records claim the same job");
        found = Some(run);
      }
    }
    Ok(found)
  }

  pub(crate) fn managed_checkout_users(&self, checkout: &Path) -> Result<Vec<ManagedRun>> {
    let mut users = Vec::new();
    for entry in fs::read_dir(&self.0)? {
      let entry = entry?;
      if !entry.file_type()?.is_dir() {
        continue;
      }
      let name = entry.file_name();
      let Some(task) = name.to_str().filter(|task| validate_slug(task).is_ok()) else {
        continue;
      };
      let directory = self.task_directory(task)?;
      for record in inspection_records(&directory)? {
        if let Some(binding) = record?.and_then(|run| run.managed)
          && binding.target.worktree == checkout
        {
          users.push(binding);
        }
      }
    }
    Ok(users)
  }

  pub(crate) fn observer_lock(&self, job: Uuid) -> Result<Option<File>> {
    tokn_session_storage::try_acquire_private_lock(&self.0.join(format!("observer-{job}.lock")))
      .map_err(anyhow::Error::msg)
  }

  pub(crate) fn observer_start_path(&self, job: Uuid) -> PathBuf {
    self.0.join(format!("observer-{job}.start.lock"))
  }

  pub(crate) fn observer_ready_path(&self, job: Uuid) -> PathBuf {
    self.0.join(format!("observer-{job}.ready.json"))
  }

  /// Read the stored dispatch IDs without creating task locks. A duplicate ID
  /// has no unambiguous binding and is returned without a task.
  pub(crate) fn managed_job_candidates(&self) -> Result<BTreeMap<Uuid, Option<String>>> {
    let mut jobs = BTreeMap::new();
    for entry in fs::read_dir(&self.0)? {
      let entry = entry?;
      if !entry.file_type()?.is_dir() {
        continue;
      }
      let name = entry.file_name();
      let Some(task) = name.to_str().filter(|task| validate_slug(task).is_ok()) else {
        continue;
      };
      let directory = self.task_directory(task)?;
      for (_, path) in attempts(&directory)? {
        if let Some(binding) = read_record(&path)?.managed {
          jobs
            .entry(binding.request_id)
            .and_modify(|previous| *previous = None)
            .or_insert_with(|| Some(task.to_owned()));
        }
      }
    }
    Ok(jobs)
  }

  pub(crate) fn feedback_lock(&self, job: Uuid) -> Result<TaskLock> {
    tokn_session_storage::try_acquire_private_lock(&self.0.join(format!("feedback-{job}.lock")))
      .map_err(anyhow::Error::msg)?
      .map(TaskLock)
      .context("Another local action is delivering or reconciling this job's feedback")
  }

  pub(crate) fn runner_id(&self) -> Result<Uuid> {
    use tokn_session_storage::update_private_json;

    let path = self.0.join("runner.json");
    let daemon_root = daemon_root()?;
    let identity = match self.runner_identity()? {
      Some(identity) => identity,
      None => update_private_json(&path, 8192, |existing| {
        Ok(existing.unwrap_or_else(|| RunnerIdentity {
          id: Uuid::new_v4(),
          daemon_root: daemon_root.clone(),
        }))
      })
      .map_err(anyhow::Error::msg)?,
    };
    identity.verified_id(&daemon_root)
  }

  pub(crate) fn existing_runner_id(&self) -> Result<Option<Uuid>> {
    self
      .runner_identity()?
      .map(|identity| identity.verified_id(&daemon_root()?))
      .transpose()
  }

  fn runner_identity(&self) -> Result<Option<RunnerIdentity>> {
    tokn_session_storage::read_private_json(&self.0.join("runner.json"), 8192).map_err(anyhow::Error::msg)
  }

  fn task_directory(&self, task: &str) -> Result<PathBuf> {
    validate_slug(task)?;
    let directory = self.0.join(task);
    ensure!(
      absolute_destination(&directory)? == directory,
      "task state directory must not be a symlink"
    );
    Ok(directory)
  }

  pub(crate) fn list(&self) -> Result<Vec<Run>> {
    let mut runs = Vec::new();
    for entry in fs::read_dir(&self.0)? {
      let entry = entry?;
      if !entry.file_type()?.is_dir() {
        continue;
      }
      let directory = entry.path();
      let lock = task_lock(&directory)?;
      let observed_idle = match lock.try_lock() {
        Ok(()) => Some(TaskLock(lock)),
        Err(TryLockError::WouldBlock) => None,
        Err(TryLockError::Error(error)) => return Err(error).context("could not inspect local task runs"),
      };
      for (_, path) in attempts(&directory)? {
        let mut run = read_record(&path)?;
        if run.outcome == Outcome::Running && observed_idle.is_some() {
          run.outcome = Outcome::Interrupted;
        }
        runs.push(run);
      }
    }
    runs.sort_by(|left, right| (&left.task_id, left.attempt).cmp(&(&right.task_id, right.attempt)));
    Ok(runs)
  }
}

impl RunnerIdentity {
  fn verified_id(&self, daemon_root: &Path) -> Result<Uuid> {
    ensure!(
      self.daemon_root == daemon_root && !self.id.is_nil(),
      "This local Swarm state belongs to a different Tokn daemon home"
    );
    Ok(self.id)
  }
}

fn daemon_root() -> Result<PathBuf> {
  absolute_destination(
    &tokn_session_storage::SessionPaths::discover()
      .map_err(anyhow::Error::msg)?
      .root(),
  )
}

pub(crate) struct TaskRuns {
  directory: PathBuf,
  _lock: TaskLock,
}

pub(crate) struct TaskLock(File);

impl Drop for TaskLock {
  fn drop(&mut self) {
    // A concurrently forked child can briefly retain a copy of the file descriptor.
    let _ = self.0.unlock();
  }
}

impl TaskRuns {
  pub(crate) fn latest(&self) -> Result<Option<Run>> {
    attempts(&self.directory)?
      .last()
      .map(|(_, path)| read_record(path))
      .transpose()
  }

  pub(crate) fn begin(&self, task: &str, cwd: PathBuf, previous: Option<&Run>, session: Option<&str>) -> Result<Run> {
    let mut run = self.next_attempt(task, cwd, previous)?;
    run.session_id = session.map(str::to_owned);
    self.save(&run)?;
    Ok(run)
  }

  pub(crate) fn begin_managed(&self, task: &str, previous: Option<&Run>, managed: ManagedRun) -> Result<Run> {
    let mut run = self.next_attempt(task, managed.target.worktree.clone(), previous)?;
    run.outcome = Outcome::Dispatching;
    run.managed = Some(managed);
    self.save(&run)?;
    Ok(run)
  }

  pub(crate) fn managed(&self, request_id: Option<Uuid>) -> Result<Option<Run>> {
    find_managed(&self.directory, request_id)
  }

  fn next_attempt(&self, task: &str, cwd: PathBuf, previous: Option<&Run>) -> Result<Run> {
    if let Some(previous) = previous.filter(|record| record.outcome == Outcome::Running) {
      let mut interrupted = read_record(&self.record_path(previous.attempt))?;
      interrupted.outcome = Outcome::Interrupted;
      self.save(&interrupted)?;
    }
    let attempt = previous
      .map_or(0, |record| record.attempt)
      .checked_add(1)
      .context("too many task attempts")?;
    Ok(Run {
      task_id: task.to_owned(),
      attempt,
      cwd,
      started_at_ms: SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis().try_into()?,
      outcome: Outcome::Running,
      session_id: None,
      response: None,
      error: None,
      managed: None,
    })
  }

  pub(crate) fn save(&self, run: &Run) -> Result<()> {
    let mut temp = NamedTempFile::new_in(&self.directory)?;
    serde_json::to_writer(&mut temp, run)?;
    ensure!(
      temp.as_file().metadata()?.len() <= MAX_RECORD_BYTES,
      "local run record exceeds its size limit"
    );
    temp.as_file().sync_all()?;
    temp
      .persist(self.record_path(run.attempt))
      .context("could not save local run")?;
    Ok(())
  }

  fn record_path(&self, attempt: u64) -> PathBuf {
    self.directory.join(format!("{attempt}.json"))
  }
}

fn find_managed(directory: &Path, request_id: Option<Uuid>) -> Result<Option<Run>> {
  for (_, path) in attempts(directory)?.iter().rev() {
    let record = read_record(path)?;
    if record
      .managed
      .as_ref()
      .is_some_and(|managed| request_id.is_none_or(|id| id == managed.request_id))
    {
      return Ok(Some(record));
    }
  }
  Ok(None)
}

pub(crate) fn absolute_destination(path: &Path) -> Result<PathBuf> {
  for ancestor in path.ancestors() {
    match ancestor.canonicalize() {
      Ok(existing) => {
        let suffix = path.strip_prefix(ancestor)?;
        ensure!(
          suffix
            .components()
            .all(|component| matches!(component, Component::Normal(_))),
          "an uncreated state path cannot contain parent directory components"
        );
        return Ok(existing.join(suffix));
      }
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
        ensure!(!ancestor.is_symlink(), "state path contains a dangling symlink");
      }
      Err(error) => return Err(error).context("could not resolve local state path"),
    }
  }
  bail!("state directory has no existing parent")
}

fn create_private_dir(path: &Path) -> Result<()> {
  let mut builder = DirBuilder::new();
  builder.recursive(true);
  #[cfg(unix)]
  {
    use std::os::unix::fs::DirBuilderExt;
    builder.mode(0o700);
  }
  builder
    .create(path)
    .with_context(|| format!("could not create local state at {}", path.display()))
}

fn task_lock(directory: &Path) -> Result<File> {
  let path = directory.join(".lock");
  ensure!(!path.is_symlink(), "task state lock must not be a symlink");
  OpenOptions::new()
    .read(true)
    .write(true)
    .create(true)
    .truncate(false)
    .open(path)
    .context("could not open local task lock")
}

fn attempts(directory: &Path) -> Result<Vec<(u64, PathBuf)>> {
  let mut attempts = Vec::new();
  for entry in fs::read_dir(directory)? {
    let entry = entry?;
    let path = entry.path();
    if path.extension().is_some_and(|extension| extension == "json") {
      ensure!(entry.file_type()?.is_file(), "local run record must be a regular file");
      let number = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .context("invalid local run filename")?;
      attempts.push((number.parse().context("invalid local run attempt number")?, path));
    }
  }
  attempts.sort_by_key(|(number, _)| *number);
  Ok(attempts)
}

fn read_record(path: &Path) -> Result<Run> {
  let file = File::open(path)?;
  ensure!(
    file.metadata()?.len() <= MAX_RECORD_BYTES,
    "local run record exceeds its size limit"
  );
  serde_json::from_reader(BufReader::new(file.take(MAX_RECORD_BYTES + 1))).context("could not read local run")
}

fn inspection_records(directory: &Path) -> Result<impl Iterator<Item = Result<Option<Run>>>> {
  Ok(
    attempts(directory)?
      .into_iter()
      .map(|(_, path)| tokn_session_storage::read_private_json(&path, MAX_RECORD_BYTES).map_err(anyhow::Error::msg)),
  )
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn an_interrupted_attempt_keeps_its_session_and_a_retry_has_a_new_record() -> Result<()> {
    let root = tempfile::tempdir()?;
    let board = root.path().join("board");
    let cwd = root.path().canonicalize()?;
    let runs = Runs::open(&cwd.join("private"), Uuid::new_v4(), &board, "alex")?;
    let history = runs.lock("first-task")?;
    history.begin("first-task", cwd.clone(), None, Some("existing-session"))?;
    assert_eq!(runs.list()?[0].outcome, Outcome::Running);
    assert!(runs.lock("first-task").is_err());
    #[cfg(unix)]
    let _inherited_descriptor = history._lock.0.try_clone()?;
    drop(history);

    assert_eq!(runs.list()?[0].outcome, Outcome::Interrupted);
    let history = runs.lock("first-task")?;
    let previous = history.latest()?.context("missing first attempt")?;
    let second = history.begin("first-task", cwd, Some(&previous), None)?;
    assert_eq!(second.attempt, 2);
    assert!(second.session_id.is_none());
    let records = runs.list()?;
    assert_eq!(records[0].outcome, Outcome::Interrupted);
    assert_eq!(records[0].session_id.as_deref(), Some("existing-session"));
    Ok(())
  }

  #[test]
  fn recovery_discovers_managed_records_without_claiming_tasks_or_minting_a_runner() -> Result<()> {
    let root = tempfile::tempdir()?;
    let project = Uuid::new_v4();
    let member = Uuid::new_v4();
    let cwd = root.path().canonicalize()?;
    let state_root = cwd.join("project-workers");
    assert!(Runs::open_existing_project(&state_root, project, member)?.is_none());
    assert!(!state_root.exists());
    let runs = Runs::open_project(&state_root, project, member)?;
    let job = Uuid::new_v4();
    let binding = || ManagedRun {
      request_id: job,
      daemon_request_id: Uuid::new_v4(),
      provider: "pi".into(),
      target: WorktreeTarget {
        worktree: cwd.clone(),
        git_common_dir: cwd.join(".git"),
        branch: Some("work".into()),
        head: "1".repeat(40),
        base_ref: "refs/heads/dev".into(),
        base_head: "2".repeat(40),
        dirty: false,
      },
      prompt_digest: "digest".into(),
      receipt: None,
      review: None,
    };
    let history = runs.lock("worker-task")?;
    history.begin_managed("worker-task", None, binding())?;
    drop(history);
    let task_lock = runs.0.join("worker-task/.lock");
    fs::remove_file(&task_lock)?;
    let inspecting = Runs::open_existing_project(&state_root, project, member)?.unwrap();
    let inspected = inspecting.inspect_managed("worker-task", job)?.unwrap();
    assert_eq!(inspected.managed.unwrap().request_id, job);
    assert_eq!(inspecting.managed_checkout_users(&cwd)?.len(), 1);
    assert!(!task_lock.exists());
    assert_eq!(inspecting.existing_runner_id()?, None);
    let legacy = runs.lock("legacy-task")?;
    legacy.begin("legacy-task", cwd.clone(), None, None)?;
    assert_eq!(
      runs.managed_job_candidates()?,
      BTreeMap::from([(job, Some("worker-task".into()))])
    );

    let duplicate = runs.lock("duplicate-task")?;
    duplicate.begin_managed("duplicate-task", None, binding())?;
    assert_eq!(runs.managed_job_candidates()?, BTreeMap::from([(job, None)]));
    assert_eq!(runs.existing_runner_id()?, None);
    assert!(!runs.0.join("runner.json").exists());
    Ok(())
  }

  #[cfg(unix)]
  #[test]
  fn worktree_inspection_rejects_another_profiles_redirected_state() -> Result<()> {
    let root = tempfile::tempdir()?;
    let state = root.path().canonicalize()?;
    let project = Uuid::new_v4();
    let owner = Runs::open_project(&state, project, Uuid::new_v4())?;
    let other = Uuid::new_v4();
    std::os::unix::fs::symlink(owner.0, state.join(project.to_string()).join(other.to_string()))?;
    assert!(Runs::open_existing_project(&state, project, other).is_err());
    Ok(())
  }

  #[cfg(unix)]
  #[test]
  fn task_state_cannot_be_redirected_into_the_board() -> Result<()> {
    let root = tempfile::tempdir()?;
    let root = root.path().canonicalize()?;
    let board = root.join("board");
    fs::create_dir(&board)?;
    let runs = Runs::open(&root.join("private"), Uuid::new_v4(), &board, "alex")?;
    std::os::unix::fs::symlink(&board, runs.0.join("first-task"))?;
    assert!(runs.lock("first-task").is_err());
    assert!(fs::read_dir(board)?.next().is_none());
    Ok(())
  }
}
