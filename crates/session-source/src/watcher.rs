//! Fast wakeups for selected indexed sessions. The sidebar batches changes
//! across a whole tree. Managed feeds already supply their own reader hints.
//! A missed event or unavailable watcher falls back to the version check.
use std::path::{Path, PathBuf};

use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::watch;
use tokn_session_core::Provider;

use super::SourceEntry;

// notify's Kqueue directory watches can open a descriptor on each child. Closing a
// second descriptor on a database can release the process's SQLite locks.
// FSEvents, inotify and ReadDirectoryChangesW can watch names safely.
#[cfg(any(target_os = "linux", target_os = "android", windows))]
use notify as directory;
#[cfg(target_os = "macos")]
use notify_fsevent as directory;

pub enum SourceWatch {
  Native {
    _task: tokio_util::task::AbortOnDropHandle<()>,
  },
  File {
    _watch: RecommendedWatcher,
  },
  #[cfg(any(target_os = "macos", target_os = "linux", target_os = "android", windows))]
  Database {
    _watch: directory::RecommendedWatcher,
    #[cfg(target_os = "macos")]
    _wal: Option<tokio_util::task::AbortOnDropHandle<()>>,
  },
}

impl SourceWatch {
  /// Coalesced version hints only. The reader drains every record from its
  /// own cursor and rechecks ownership when the native channel closes.
  pub fn native(mut revision: watch::Receiver<u64>, wake: watch::Sender<()>) -> Self {
    let task = tokio::spawn(async move {
      loop {
        let closed = revision.changed().await.is_err();
        wake.send_replace(());
        if closed {
          break;
        }
      }
    });
    Self::Native {
      _task: tokio_util::task::AbortOnDropHandle::new(task),
    }
  }

  pub fn start(entry: &SourceEntry, wake: watch::Sender<()>) -> Option<Self> {
    let path = &entry.header.path;
    match entry.provider {
      Provider::OpenCode | Provider::ZCode => Self::database(path, wake),
      _ if path.extension().is_some_and(|ext| ext == "jsonl") => Self::file(path, wake),
      _ => None,
    }
  }

  fn file(path: &Path, wake: watch::Sender<()>) -> Option<Self> {
    if !path.is_file() {
      return None;
    }
    let mut watcher = notify::recommended_watcher(move |result: notify::Result<notify::Event>| {
      if result.is_ok_and(|event| !matches!(event.kind, EventKind::Access(_))) {
        wake.send_replace(());
      }
    })
    .ok()?;
    watcher.watch(path, RecursiveMode::NonRecursive).ok()?;
    Some(Self::File { _watch: watcher })
  }

  #[cfg(any(target_os = "macos", target_os = "linux", target_os = "android", windows))]
  fn database(path: &Path, wake: watch::Sender<()>) -> Option<Self> {
    #[cfg(target_os = "macos")]
    use directory::Watcher as _;
    // The last writer can checkpoint and remove the WAL between updates.
    // Follow both names across recreation. Never react to SHM reader locks.
    let db = path.canonicalize().ok()?;
    let wal = wal_path(&db);
    let parent = db.parent()?.to_owned();
    #[cfg(target_os = "macos")]
    let writes = WalWrites::start(wal.clone(), wake.clone());
    let mut watcher = directory::recommended_watcher(move |result: directory::Result<directory::Event>| {
      if result.is_ok_and(|event| {
        !matches!(event.kind, directory::EventKind::Access(_))
          && event.paths.iter().any(|path| path == &db || path == &wal)
      }) {
        wake.send_replace(());
      }
    })
    .ok()?;
    watcher.watch(&parent, directory::RecursiveMode::NonRecursive).ok()?;
    Some(Self::Database {
      _watch: watcher,
      #[cfg(target_os = "macos")]
      _wal: writes,
    })
  }

  #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "android", windows)))]
  fn database(path: &Path, wake: watch::Sender<()>) -> Option<Self> {
    Self::file(&wal_path(path), wake)
  }
}

// FSEvents can miss a creation during startup or coalesce successive writes.
// Arm a directory-only vnode watch before looking for the WAL. Unlike a
// recursive watcher it never enumerates or opens the database or SHM.
#[cfg(target_os = "macos")]
#[derive(Default)]
struct WalWrites {
  current: Option<((u64, u64), SourceWatch)>,
}

#[cfg(target_os = "macos")]
impl WalWrites {
  fn start(path: PathBuf, wake: watch::Sender<()>) -> Option<tokio_util::task::AbortOnDropHandle<()>> {
    use kqueue::{EventFilter, FilterFlag};
    use tokio::io::{Interest, unix::AsyncFd};
    let mut names = kqueue::Watcher::new().ok()?;
    names
      .add_filename(path.parent()?, EventFilter::EVFILT_VNODE, FilterFlag::NOTE_WRITE)
      .ok()?;
    names.watch().ok()?;
    let names = AsyncFd::with_interest(names, Interest::READABLE).ok()?;
    let mut writes = Self::default();
    writes.attach(&path, &wake);
    Some(tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
      while let Ok(mut ready) = names.readable().await {
        let Some(event) = names.get_ref().poll(None) else {
          ready.clear_ready();
          continue;
        };
        if event.is_err() {
          break;
        }
        if writes.attach(&path, &wake) {
          wake.send_replace(());
        }
      }
    })))
  }

  fn attach(&mut self, path: &Path, wake: &watch::Sender<()>) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Some(file) = path
      .symlink_metadata()
      .ok()
      .filter(|file| file.is_file() && file.nlink() == 1)
    else {
      return self.current.take().is_some();
    };
    let identity = (file.dev(), file.ino());
    if self.current.as_ref().is_none_or(|(current, _)| *current != identity) {
      self.current = SourceWatch::file(path, wake.clone()).map(|watch| (identity, watch));
      return true;
    }
    false
  }
}

fn wal_path(path: &Path) -> PathBuf {
  let mut wal = path.as_os_str().to_owned();
  wal.push("-wal");
  wal.into()
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux", target_os = "android", windows)))]
mod tests {
  use super::*;
  use std::time::Duration;

  #[tokio::test]
  async fn database_wakes_after_each_writer_recreates_the_wal() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("session.db");
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
      .execute_batch("pragma journal_mode=wal; create table part(data text);")
      .unwrap();
    drop(connection);
    let (wake, mut events) = watch::channel(());
    let _watch = SourceWatch::database(&path, wake).unwrap();
    for _ in 0..3 {
      assert!(!wal_path(&path).exists());
      events.borrow_and_update();
      let writer = rusqlite::Connection::open(&path).unwrap();
      writer.execute("insert into part values('message')", []).unwrap();
      tokio::time::timeout(Duration::from_secs(3), events.changed())
        .await
        .expect("a new WAL should wake the reader")
        .unwrap();
      events.borrow_and_update();
      writer.execute("update part set data='next'", []).unwrap();
      tokio::time::timeout(Duration::from_secs(3), events.changed())
        .await
        .expect("later writes to an open WAL should wake the reader")
        .unwrap();
      drop(writer);
    }
  }
}
