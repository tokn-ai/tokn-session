use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
  fs::{self, File, FileType},
  io::{ErrorKind, Read, Write},
  path::{Path, PathBuf},
};
use tempfile::NamedTempFile;
use uuid::Uuid;

const PROJECT_FILE: &str = "project.json";
const BRIEF_FILE: &str = "brief.md";
const TASKS_DIR: &str = "tasks";
const LOCAL_DIR: &str = ".swarm-local";
const VERSION: u32 = 1;
pub(crate) const MAX_BRIEF_BYTES: usize = 32 * 1024;
const MAX_PROMPT_BYTES: usize = 16 * 1024;
const MAX_NOTE_BYTES: usize = 1024;
const MAX_TASK_BYTES: usize = 320 * 1024;
const MAX_HANDOFFS: usize = 32;
const MAX_TASKS: usize = 1024;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Project {
  version: u32,
  project_id: Uuid,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Task {
  pub(crate) id: String,
  pub(crate) assignee: String,
  pub(crate) prompt: String,
  #[serde(default)]
  pub(crate) handoffs: Vec<Handoff>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub(crate) completion: Option<Completion>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Handoff {
  pub(crate) from: String,
  pub(crate) to: String,
  pub(crate) note: String,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub(crate) by: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Completion {
  pub(crate) by: String,
  pub(crate) note: String,
}

impl Task {
  pub(crate) fn new(id: &str, assignee: &str, prompt: &str) -> Result<Self> {
    validate_slug(id).context("Invalid task ID")?;
    validate_slug(assignee).context("Invalid task assignee")?;
    validate_text(prompt, "Task prompt", MAX_PROMPT_BYTES)?;
    Ok(Self {
      id: id.into(),
      assignee: assignee.into(),
      prompt: prompt.into(),
      handoffs: Vec::new(),
      completion: None,
    })
  }

  pub(crate) fn handoff(&mut self, actor: &str, to: &str, note: &str) -> Result<()> {
    validate_slug(actor).context("Invalid handoff actor")?;
    validate_slug(to).context("Invalid new assignee")?;
    ensure!(self.assignee != to, "Choose a different assignee for the handoff");
    validate_text(note, "Handoff note", MAX_NOTE_BYTES)?;
    ensure!(self.completion.is_none(), "Task {} is already complete", self.id);
    ensure!(
      self.handoffs.len() < MAX_HANDOFFS,
      "Task {} has reached its handoff limit",
      self.id
    );
    let from = std::mem::replace(&mut self.assignee, to.into());
    self.handoffs.push(Handoff {
      by: (actor != from).then(|| actor.to_owned()),
      from,
      to: to.into(),
      note: note.into(),
    });
    Ok(())
  }

  pub(crate) fn complete(&mut self, actor: &str, note: &str) -> Result<()> {
    validate_slug(actor).context("Invalid completing assignee")?;
    validate_text(note, "Completion note", MAX_NOTE_BYTES)?;
    ensure!(
      self.assignee == actor,
      "Task {} is assigned to {}",
      self.id,
      self.assignee
    );
    ensure!(self.completion.is_none(), "Task {} is already complete", self.id);
    self.completion = Some(Completion {
      by: actor.into(),
      note: note.into(),
    });
    Ok(())
  }
}

pub(crate) struct Board {
  root: PathBuf,
  project_id: Uuid,
}

impl Board {
  pub(crate) fn init(root: &Path, brief: &str) -> Result<Self> {
    validate_text(brief, "Project brief", MAX_BRIEF_BYTES)?;
    fs::create_dir_all(root).context("Could not create the project board directory")?;
    let root = root
      .canonicalize()
      .context("Could not resolve the project board directory")?;
    let _lock = lock_board(&root)?;
    let project_path = root.join(PROJECT_FILE);
    ensure!(entry_type(&project_path)?.is_none(), "Project board already exists");
    ensure_directory(&root.join(TASKS_DIR))?;
    let brief_path = root.join(BRIEF_FILE);
    match entry_type(&brief_path)? {
      Some(_) => ensure!(
        read_limited(&brief_path, MAX_BRIEF_BYTES)? == brief.as_bytes(),
        "An existing brief.md differs from the supplied project brief"
      ),
      None => save_file(&root, &brief_path, brief.as_bytes(), false)?,
    }
    let project = Project {
      version: VERSION,
      project_id: Uuid::new_v4(),
    };
    // Publish the project marker last so an interrupted init can be retried.
    save_json(&root, &project_path, &project, false)?;
    Ok(Self {
      root,
      project_id: project.project_id,
    })
  }

  pub(crate) fn open(root: &Path) -> Result<Self> {
    let root = root
      .canonicalize()
      .context("Could not resolve the project board directory")?;
    let project: Project = read_json(&root.join(PROJECT_FILE), 1024)?;
    ensure!(
      project.version == VERSION,
      "Unsupported project board version: {}",
      project.version
    );
    ensure!(!project.project_id.is_nil(), "Invalid project board ID");
    Ok(Self {
      root,
      project_id: project.project_id,
    })
  }

  pub(crate) fn add_task(&self, id: &str, assignee: &str, prompt: &str) -> Result<Task> {
    let task = Task::new(id, assignee, prompt)?;
    let _lock = lock_board(&self.root)?;
    ensure!(
      self.task_ids()?.len() < MAX_TASKS,
      "Project board has reached its task limit"
    );
    ensure_directory(&self.root.join(TASKS_DIR))?;
    let path = self.task_path(id);
    ensure!(entry_type(&path)?.is_none(), "Task {id} already exists");
    save_json(&self.root, &path, &task, false)?;
    Ok(task)
  }

  pub(crate) fn handoff(&self, id: &str, from: &str, to: &str, note: &str) -> Result<Task> {
    validate_slug(id).context("Invalid task ID")?;
    let _lock = lock_board(&self.root)?;
    let mut task = self.task(id)?;
    ensure!(task.assignee == from, "Task {id} is assigned to {}", task.assignee);
    task.handoff(from, to, note)?;
    save_json(&self.root, &self.task_path(id), &task, true)?;
    Ok(task)
  }

  pub(crate) fn complete(&self, id: &str, actor: &str, note: &str) -> Result<Task> {
    validate_slug(id).context("Invalid task ID")?;
    let _lock = lock_board(&self.root)?;
    let mut task = self.task(id)?;
    task.complete(actor, note)?;
    save_json(&self.root, &self.task_path(id), &task, true)?;
    Ok(task)
  }

  pub(crate) fn task(&self, id: &str) -> Result<Task> {
    validate_slug(id).context("Invalid task ID")?;
    match entry_type(&self.root.join(TASKS_DIR))? {
      None => bail!("No task {id}"),
      Some(kind) => ensure!(kind.is_dir(), "Invalid task directory"),
    }
    let task: Task = read_json(&self.task_path(id), MAX_TASK_BYTES)?;
    ensure!(task.id == id, "Task ID in the file does not match its filename");
    validate_task(&task).with_context(|| format!("Invalid task {id}"))?;
    Ok(task)
  }

  pub(crate) fn tasks(&self) -> Result<Vec<Task>> {
    self.task_ids()?.iter().map(|id| self.task(id)).collect()
  }

  pub(crate) fn brief(&self) -> Result<String> {
    let bytes = read_limited(&self.root.join(BRIEF_FILE), MAX_BRIEF_BYTES)?;
    let brief = String::from_utf8(bytes).context("Project brief is not UTF-8")?;
    validate_text(&brief, "Project brief", MAX_BRIEF_BYTES)?;
    Ok(brief)
  }

  pub(crate) fn project_id(&self) -> Uuid {
    self.project_id
  }

  fn task_path(&self, id: &str) -> PathBuf {
    self.root.join(TASKS_DIR).join(format!("{id}.json"))
  }

  fn task_ids(&self) -> Result<Vec<String>> {
    let directory = self.root.join(TASKS_DIR);
    match entry_type(&directory)? {
      // Git does not carry an empty tasks directory between checkouts.
      None => return Ok(Vec::new()),
      Some(kind) => ensure!(kind.is_dir(), "Invalid task directory"),
    }
    let mut ids = Vec::new();
    for entry in fs::read_dir(&directory).context("Could not read the project task directory")? {
      let path = entry?.path();
      if path.extension().is_none_or(|extension| extension != "json") {
        continue;
      }
      let id = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .context("Invalid task filename")?;
      validate_slug(id).context("Invalid task filename")?;
      ensure!(ids.len() < MAX_TASKS, "Project board has too many task files");
      ids.push(id.to_owned());
    }
    ids.sort_unstable();
    Ok(ids)
  }
}

pub(crate) fn validate_slug(value: &str) -> Result<()> {
  ensure!(
    (1..=64).contains(&value.len())
      && !value.starts_with('-')
      && !value.ends_with('-')
      && value
        .bytes()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'),
    "Use 1–64 lowercase ASCII letters or digits, with optional internal hyphens"
  );
  Ok(())
}

pub(crate) fn validate_text(text: &str, field: &str, max: usize) -> Result<()> {
  ensure!(text.len() <= max, "{field} exceeds its {max}-byte limit");
  ensure!(!text.trim().is_empty(), "{field} must be nonempty");
  ensure!(!text.contains('\0'), "{field} contains a NUL character");
  Ok(())
}

fn validate_task(task: &Task) -> Result<()> {
  validate_slug(&task.assignee).context("Invalid task assignee")?;
  validate_text(&task.prompt, "Task prompt", MAX_PROMPT_BYTES)?;
  if let Some(completion) = &task.completion {
    ensure!(
      completion.by == task.assignee,
      "Completion was recorded by a different assignee"
    );
    validate_text(&completion.note, "Completion note", MAX_NOTE_BYTES)?;
  }
  ensure!(task.handoffs.len() <= MAX_HANDOFFS, "Too many handoffs");
  let mut assignee = task.assignee.as_str();
  for handoff in task.handoffs.iter().rev() {
    validate_slug(&handoff.from).context("Invalid handoff sender")?;
    if let Some(actor) = &handoff.by {
      validate_slug(actor).context("Invalid handoff actor")?;
    }
    ensure!(
      handoff.to == assignee && handoff.from != assignee,
      "Invalid handoff sequence"
    );
    validate_text(&handoff.note, "Handoff note", MAX_NOTE_BYTES)?;
    assignee = &handoff.from;
  }
  Ok(())
}

struct BoardLock(File);

impl Drop for BoardLock {
  fn drop(&mut self) {
    let _ = self.0.unlock();
  }
}

fn lock_board(root: &Path) -> Result<BoardLock> {
  let directory = root.join(LOCAL_DIR);
  ensure_directory(&directory)?;
  let path = directory.join("board.lock");
  if let Some(kind) = entry_type(&path)? {
    ensure!(kind.is_file(), "Invalid project board lock");
  }
  let file = File::options().write(true).create(true).truncate(false).open(&path)?;
  file.lock().context("Could not lock the project board")?;
  let lock = BoardLock(file);
  let ignore = directory.join(".gitignore");
  match entry_type(&ignore)? {
    Some(_) => ensure!(
      read_limited(&ignore, 2)? == b"*\n",
      "Invalid project board local ignore file"
    ),
    None => save_file(root, &ignore, b"*\n", false)?,
  }
  Ok(lock)
}

fn ensure_directory(path: &Path) -> Result<()> {
  match fs::create_dir(path) {
    Ok(()) => Ok(()),
    Err(error) if error.kind() == ErrorKind::AlreadyExists => {
      ensure!(
        entry_type(path)?.is_some_and(|kind| kind.is_dir()),
        "Expected a directory at {}",
        path.display()
      );
      Ok(())
    }
    Err(error) => Err(error).with_context(|| format!("Could not create {}", path.display())),
  }
}

fn entry_type(path: &Path) -> Result<Option<FileType>> {
  match path.symlink_metadata() {
    Ok(metadata) => Ok(Some(metadata.file_type())),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
    Err(error) => Err(error).with_context(|| format!("Could not inspect {}", path.display())),
  }
}

fn read_limited(path: &Path, max: usize) -> Result<Vec<u8>> {
  match entry_type(path)? {
    None => bail!("Missing {}", path.display()),
    Some(kind) => ensure!(kind.is_file(), "Expected a regular file at {}", path.display()),
  }
  let mut bytes = Vec::new();
  File::open(path)
    .and_then(|file| file.take(max as u64 + 1).read_to_end(&mut bytes))
    .with_context(|| format!("Could not read {}", path.display()))?;
  ensure!(bytes.len() <= max, "{} exceeds its {max}-byte limit", path.display());
  Ok(bytes)
}

fn read_json<T: DeserializeOwned>(path: &Path, max: usize) -> Result<T> {
  serde_json::from_slice(&read_limited(path, max)?).with_context(|| format!("Invalid JSON in {}", path.display()))
}

fn save_json(root: &Path, path: &Path, value: &impl Serialize, replace: bool) -> Result<()> {
  let mut bytes = serde_json::to_vec_pretty(value)?;
  bytes.push(b'\n');
  save_file(root, path, &bytes, replace)
}

fn save_file(root: &Path, path: &Path, bytes: &[u8], replace: bool) -> Result<()> {
  let mut temporary = NamedTempFile::new_in(root.join(LOCAL_DIR)).context("Could not stage project board data")?;
  temporary.write_all(bytes)?;
  temporary.as_file().sync_all()?;
  let result = if replace {
    temporary.persist(path)
  } else {
    temporary.persist_noclobber(path)
  };
  result
    .map_err(|error| error.error)
    .with_context(|| format!("Could not save {}", path.display()))?;
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::sync::Barrier;

  #[test]
  fn concurrent_handoffs_preserve_a_single_assignment() {
    let directory = tempfile::tempdir().unwrap();
    let board = Board::init(directory.path(), "Shared brief").unwrap();
    board.add_task("task", "first", "Task prompt").unwrap();
    let barrier = Barrier::new(2);

    let results = std::thread::scope(|threads| {
      ["second", "third"]
        .map(|assignee| {
          let barrier = &barrier;
          let path = directory.path();
          threads.spawn(move || {
            let board = Board::open(path).unwrap();
            barrier.wait();
            board.handoff("task", "first", assignee, "Shared handoff note")
          })
        })
        .map(|thread| thread.join().unwrap())
    });

    let accepted = match &results {
      [Ok(accepted), Err(_)] | [Err(_), Ok(accepted)] => accepted,
      _ => panic!("Expected one accepted handoff, got {results:?}"),
    };
    let saved = board.task("task").unwrap();
    assert_eq!(saved.assignee, accepted.assignee);
    assert_eq!(saved.prompt, "Task prompt");
    let [handoff] = saved.handoffs.as_slice() else {
      panic!("Expected a single saved handoff");
    };
    assert_eq!(handoff.from, "first");
    assert_eq!(handoff.to, accepted.assignee);
    assert_eq!(handoff.note, "Shared handoff note");
  }

  #[test]
  fn empty_project_can_be_shared_without_local_files() {
    let source = tempfile::tempdir().unwrap();
    let original = Board::init(source.path(), "Shared brief").unwrap();
    let destination = tempfile::tempdir().unwrap();
    for file in [PROJECT_FILE, BRIEF_FILE] {
      fs::copy(source.path().join(file), destination.path().join(file)).unwrap();
    }

    let board = Board::open(destination.path()).unwrap();
    assert_eq!(board.project_id(), original.project_id());
    assert_eq!(board.brief().unwrap(), "Shared brief");
    assert!(board.tasks().unwrap().is_empty());
    assert!(!destination.path().join(LOCAL_DIR).exists());
    board.add_task("first-task", "engineer", "Write a prototype").unwrap();
    assert_eq!(board.tasks().unwrap().len(), 1);
  }

  #[test]
  fn shared_completion_survives_checkout_and_prevents_a_handoff() {
    let source = tempfile::tempdir().unwrap();
    let board = Board::init(source.path(), "Shared brief").unwrap();
    board.add_task("task", "engineer", "Write a prototype").unwrap();
    assert!(board.complete("task", "reviewer", "Reviewed").is_err());
    board.complete("task", "engineer", "Verified the prototype").unwrap();

    let destination = tempfile::tempdir().unwrap();
    fs::create_dir(destination.path().join(TASKS_DIR)).unwrap();
    for file in [PROJECT_FILE, BRIEF_FILE, "tasks/task.json"] {
      fs::copy(source.path().join(file), destination.path().join(file)).unwrap();
    }
    let reopened = Board::open(destination.path()).unwrap();
    let completion = reopened.task("task").unwrap().completion.unwrap();
    assert_eq!(completion.by, "engineer");
    assert_eq!(completion.note, "Verified the prototype");
    let error = reopened
      .handoff("task", "engineer", "reviewer", "Take a look")
      .unwrap_err();
    assert_eq!(error.to_string(), "Task task is already complete");
  }
}
