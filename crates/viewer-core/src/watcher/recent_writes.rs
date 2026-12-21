//! FSEvents can start successfully yet deliver no writes. Keep an independent
//! kqueue for a few recent JSONL files and their names. Never recursively
//! register a directory or open unrelated files such as a provider database.
use super::{Event, EventKind, ModifyKind, WatchRoot, is_session_file, notify};
use kqueue::{EventData, EventFilter, FilterFlag, Ident, Vnode, Watcher};
use notify::event::{CreateKind, DataChange, RemoveKind};
use std::{
  collections::{BTreeSet, HashMap},
  path::{Path, PathBuf},
  sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
  },
};
use tokio::{
  io::{Interest, unix::AsyncFd},
  sync::mpsc,
};
use tokio_util::task::AbortOnDropHandle;

const MAX_FILES: usize = 32;
const MAX_DIRS: usize = 6;
const MAX_NAMES: usize = 256;

type Wake = mpsc::Sender<Result<Event, String>>;

pub(super) struct RecentWrites {
  tx: Wake,
  overflow: Arc<AtomicBool>,
  task: Option<AbortOnDropHandle<()>>,
}

impl RecentWrites {
  pub(super) fn new(tx: Wake, overflow: Arc<AtomicBool>) -> Self {
    Self {
      tx,
      overflow,
      task: None,
    }
  }

  pub(super) fn refresh(&mut self, roots: &[WatchRoot], recent: &[PathBuf]) {
    // Arm the replacement before retiring the previous set of descriptors.
    if let Some(task) = self.start(roots, recent) {
      self.task = Some(task);
    }
  }

  fn start(&self, roots: &[WatchRoot], recent: &[PathBuf]) -> Option<AbortOnDropHandle<()>> {
    let mut watcher = Watcher::new().ok()?;
    let mut dirs = BTreeSet::new();
    let mut files = BTreeSet::new();
    for root in roots.iter().take(MAX_DIRS) {
      if root.watched_root.is_dir() {
        dirs.insert(root.watched_root.clone());
      }
    }
    for path in recent.iter().filter(|p| is_session_file(p)).take(MAX_FILES) {
      let Ok(path) = path.canonicalize() else { continue };
      if !roots.iter().any(|r| path.starts_with(&r.watched_root)) || !regular_rollout(&path) {
        continue;
      }
      if dirs.len() < MAX_DIRS
        && let Some(parent) = path.parent()
      {
        dirs.insert(parent.to_owned());
      }
      files.insert(path);
    }
    if dirs.is_empty() {
      return None;
    }

    let flags = FilterFlag::NOTE_WRITE | FilterFlag::NOTE_RENAME | FilterFlag::NOTE_DELETE;
    for path in &dirs {
      watcher.add_filename(path, EventFilter::EVFILT_VNODE, flags).ok()?;
    }
    // Register directories before sampling their immediate children. Even
    // when the native database is absent, small flat exports get live writes.
    watcher.watch().ok()?;
    let mut names = HashMap::new();
    for dir in dirs {
      let entries = children(&dir);
      if let Some(entries) = &entries {
        for path in entries.iter().rev() {
          if files.len() >= MAX_FILES {
            break;
          }
          if regular_rollout(path) {
            files.insert(path.clone());
          }
        }
      }
      names.insert(dir, entries);
    }
    for path in &files {
      let _ = watcher.add_filename(path, EventFilter::EVFILT_VNODE, flags);
    }
    watcher.watch().ok()?;
    let queue = AsyncFd::with_interest(watcher, Interest::READABLE).ok()?;
    let tx = self.tx.clone();
    let overflow = self.overflow.clone();
    Some(AbortOnDropHandle::new(tokio::spawn(async move {
      while let Ok(mut ready) = queue.readable().await {
        let Some(event) = queue.get_ref().poll(None) else {
          ready.clear_ready();
          continue;
        };
        if event.is_err() {
          break;
        }
        let Ident::Filename(_, name) = event.ident else {
          continue;
        };
        let path = PathBuf::from(name);
        let change = if !matches!(event.data, EventData::Vnode(Vnode::Write)) {
          Event::new(EventKind::Remove(RemoveKind::Any)).add_path(path)
        } else if let Some(previous) = names.get_mut(&path) {
          let old = std::mem::replace(previous, children(&path));
          directory_change(path, old.as_ref(), previous.as_ref())
        } else {
          Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Any))).add_path(path)
        };
        if let Err(error) = tx.try_send(Ok(change)) {
          match error {
            mpsc::error::TrySendError::Closed(_) => break,
            mpsc::error::TrySendError::Full(_) => overflow.store(true, Ordering::Release),
          }
        }
      }
    })))
  }
}

fn regular_rollout(path: &Path) -> bool {
  use std::os::unix::fs::MetadataExt;
  is_session_file(path)
    && path
      .symlink_metadata()
      .is_ok_and(|file| file.is_file() && file.nlink() == 1)
}

fn children(path: &Path) -> Option<BTreeSet<PathBuf>> {
  let mut names = BTreeSet::new();
  for entry in path.read_dir().ok()? {
    if names.len() == MAX_NAMES {
      return None;
    }
    names.insert(entry.ok()?.path());
  }
  Some(names)
}

fn directory_change(path: PathBuf, old: Option<&BTreeSet<PathBuf>>, new: Option<&BTreeSet<PathBuf>>) -> Event {
  // A new name is targeted and identity-checked by the normal indexer.
  // Missing names, an atomic replacement or an oversized directory require
  // the existing topology recovery path.
  let mut event = Event::new(EventKind::Create(CreateKind::Any));
  if let (Some(old), Some(new)) = (old, new)
    && old.is_subset(new)
    && old.len() < new.len()
  {
    event.paths.extend(new.difference(old).cloned());
    return event;
  }
  event.add_path(path)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::model::ViewerProvider;
  use std::{fs, io::Write, time::Duration};

  #[tokio::test]
  async fn catches_a_nested_recent_write_even_when_the_directory_exceeds_the_name_budget() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("sessions");
    let leaf = dir.join("recent");
    fs::create_dir_all(&leaf).unwrap();
    let active = leaf.join("active.jsonl");
    let outside = home.path().join("other.jsonl");
    fs::write(&active, "{}\n").unwrap();
    fs::write(&outside, "{}\n").unwrap();
    for i in 0..MAX_NAMES {
      fs::write(leaf.join(format!("{i}.jsonl")), []).unwrap();
    }
    assert!(children(&leaf).is_none());
    let (tx, mut rx) = mpsc::channel(8);
    let mut writes = RecentWrites::new(tx, Arc::new(AtomicBool::new(false)));
    let root = WatchRoot::new(ViewerProvider::Codex, dir);
    writes.refresh(&[root], &[outside.clone(), active.clone()]);
    for path in [&outside, &active] {
      writeln!(fs::OpenOptions::new().append(true).open(path).unwrap(), "{{}}").unwrap();
    }
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
      .await
      .unwrap()
      .unwrap()
      .unwrap();
    assert_eq!(event.paths, vec![active.canonicalize().unwrap()]);
    assert!(matches!(event.kind, EventKind::Modify(ModifyKind::Data(_))));
  }
}
