//! Resolve saved conversations on demand. A catalog scan must never send
//! one RPC per file. Cache only the verified identity and weak page handle
//! for the lifetime of this particular shared daemon connection.
use super::*;
use crate::model::{SessionLocator, ViewerProvider, encode_session_key};
use std::{
  os::unix::fs::MetadataExt,
  path::Path,
  time::{Duration, Instant},
};
use tokn_codex_adapter::{CliHistoryReader, ThreadHistory};

const CAPACITY: usize = 256;
const RETRY: Duration = Duration::from_secs(15);

pub(super) struct SavedHistory {
  roots: [PathBuf; 2],
  reader: CliHistoryReader,
  entries: Mutex<BTreeMap<String, Entry>>,
}

struct Entry {
  stamp: Stamp,
  accessed: Instant,
  verified: Option<Verified>,
  retry: Instant,
}

struct Verified {
  history: ThreadHistory,
  // Closing the cache or replacing the file retires the reader channel.
  _lifetime: watch::Sender<u64>,
}

#[derive(PartialEq, Eq)]
struct Stamp {
  device: u64,
  inode: u64,
  size: u64,
  modified: (i64, i64),
}

impl Stamp {
  fn read(path: &Path) -> Option<Self> {
    let stat = path.symlink_metadata().ok()?;
    stat.is_file().then(|| Self {
      device: stat.dev(),
      inode: stat.ino(),
      size: stat.len(),
      modified: (stat.mtime(), stat.mtime_nsec()),
    })
  }
}

impl SavedHistory {
  pub(super) fn new(home: &Path, reader: CliHistoryReader) -> Self {
    Self {
      roots: [home.join("sessions"), home.join("archived_sessions")],
      reader,
      entries: Mutex::default(),
    }
  }

  pub(super) fn get(&self, key: &str) -> Option<ThreadHistory> {
    let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
    Some(entries.get(key)?.verified.as_ref()?.history.clone())
  }

  pub(super) fn retire_observed(&self, observed: &BTreeMap<String, ThreadHistory>) {
    self
      .entries
      .lock()
      .unwrap_or_else(|e| e.into_inner())
      .retain(|key, _| !observed.contains_key(key));
  }

  // Called on a blocking worker, like page reads. Never hold the cache or
  // runtime locks across a filesystem inspection or a provider request.
  fn prepare(&self, locator: &SessionLocator, key: String) {
    let path = &locator.source_path;
    let Some(root) = self.roots.iter().find(|root| path.starts_with(root)) else {
      return;
    };
    if path.extension().is_none_or(|ext| ext != "jsonl")
      || path.components().any(|part| part == std::path::Component::ParentDir)
    {
      return;
    }
    let Some(stamp) = Stamp::read(path) else {
      self.entries.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
      return;
    };
    let now = Instant::now();
    {
      let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
      if let Some(entry) = entries.get_mut(&key)
        && entry.stamp == stamp
        && (entry.verified.is_some() || entry.retry > now)
      {
        entry.accessed = now;
        return;
      }
      // Expire the old handle before doing any I/O. Even a second
      // replacement during verification must leave no stale reader.
      entries.remove(&key);
    }
    let verified = self.verify(root, locator, &key);
    if Stamp::read(path).as_ref() != Some(&stamp) {
      return;
    }
    let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
    if entries
      .get(&key)
      .is_some_and(|old| old.stamp == stamp && old.verified.is_some())
    {
      return;
    }
    if entries.len() >= CAPACITY
      && !entries.contains_key(&key)
      && let Some(oldest) = entries
        .iter()
        .min_by_key(|(_, entry)| entry.accessed)
        .map(|(key, _)| key.clone())
    {
      entries.remove(&oldest);
    }
    entries.insert(
      key,
      Entry {
        stamp,
        accessed: now,
        verified,
        retry: now + RETRY,
      },
    );
  }

  fn verify(&self, root: &Path, locator: &SessionLocator, key: &str) -> Option<Verified> {
    if super::codex_observer::verified_key(root, &locator.source_path, &locator.session_id)? != key {
      return None;
    }
    let (lifetime, changes) = watch::channel(0);
    let history = tokio::runtime::Handle::try_current().ok()?.block_on(self.reader.saved(
      &locator.session_id,
      &locator.source_path,
      changes,
    ))?;
    Some(Verified {
      history,
      _lifetime: lifetime,
    })
  }
}

impl RpcRuntimeManager {
  pub(super) fn prepare_saved(&self, locator: &SessionLocator) {
    if locator.provider != ViewerProvider::Codex {
      return;
    }
    let saved = self.0.saved.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let Some(saved) = saved else { return };
    let Ok(key) = encode_session_key(locator) else { return };
    if !self.0.observed.borrow().contains_key(&key) && self.can_observe(&key, &locator.session_id) {
      saved.prepare(locator, key);
    }
  }
}
