//! A managed thread can change without a write to its rollout. Include its
//! activation and notification revision in the indexer's existing source
//! precondition, so closing or replacing an owner invalidates its activity.
use super::*;
use std::time::{Duration, Instant};
use tokn_session_source::reader::managed_codex::{ActivityReader, Thread};

#[derive(Default)]
pub(super) struct Sources {
  revisions: Mutex<HashMap<PathBuf, String>>,
  readers: Mutex<HashMap<SessionLocator, (Instant, ActivityReader)>>,
}

impl Sources {
  pub(super) fn activity(
    &self,
    locator: &SessionLocator,
    header: &SessionHeader,
    thread: Arc<dyn Thread>,
  ) -> Result<tokn_session_engine::Activity, String> {
    let previous = self.readers.lock().unwrap().remove(locator);
    let mut reader = match previous {
      Some((_, reader)) if reader.same_owner(thread.as_ref()) => reader,
      _ => ActivityReader::new(&locator.session_id, thread),
    };
    // Never hold either index lock during a native page read.
    let activity = reader.read(header)?;
    let mut readers = self.readers.lock().unwrap();
    if readers.len() >= 32
      && let Some(oldest) = readers
        .iter()
        .min_by_key(|(_, (used, _))| *used)
        .map(|(id, _)| id.clone())
    {
      readers.remove(&oldest);
    }
    readers.insert(locator.clone(), (Instant::now(), reader));
    Ok(activity)
  }

  fn update(&self, next: HashMap<PathBuf, String>) -> BTreeSet<PathBuf> {
    let mut revisions = self.revisions.lock().unwrap();
    let changed = revisions
      .keys()
      .chain(next.keys())
      .filter(|key| revisions.get(*key) != next.get(*key))
      .cloned()
      .collect();
    self
      .readers
      .lock()
      .unwrap()
      .retain(|locator, _| next.contains_key(&locator.source_path));
    *revisions = next;
    changed
  }
}

impl ViewerService {
  pub(super) fn index_cursor(&self, provider: ViewerProvider, path: &Path) -> Result<String, String> {
    let mut version = source_cursor(provider, path)?;
    if provider == ViewerProvider::Codex
      && let Some(revision) = self.codex_sources.revisions.lock().unwrap().get(path)
    {
      version.push_str(revision);
    }
    Ok(version)
  }

  pub(crate) async fn follow_codex_sources(self, sender: mpsc::UnboundedSender<SessionIndexWake>) {
    let mut owners = self.sessions.runtimes.subscribe();
    let mut sources = self.sessions.runtimes.codex_sources();
    loop {
      let revisions = sources
        .iter()
        .filter_map(|(locator, history)| {
          let changes = history.changes();
          if changes.has_changed().is_err() {
            return None;
          }
          let version = format!(".managed.{}.{}", history.stream_id(), *changes.borrow());
          Some((locator.source_path.clone(), version))
        })
        .collect();
      let changed = self.codex_sources.update(revisions);
      if !changed.is_empty() {
        let wake = SessionIndexWake::ChangedFiles(BTreeMap::from([(ViewerProvider::Codex, changed)]));
        if sender.send(wake).is_err() {
          return;
        }
      }
      tokio::select! {
        result = owners.recv() => {
          if matches!(result, Err(tokio::sync::broadcast::error::RecvError::Closed)) { return; }
          tokio::time::sleep(Duration::from_millis(100)).await;
          while owners.try_recv().is_ok() {}
          sources = self.sessions.runtimes.codex_sources();
        }
        // The timeline receives every native wake directly. Coalesce the
        // lower-priority SQLite activity work across all owned threads.
        _ = tokio::time::sleep(Duration::from_millis(350)), if !sources.is_empty() => {}
      }
    }
  }
}
