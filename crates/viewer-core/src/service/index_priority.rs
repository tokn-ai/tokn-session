//! The database owns eligibility and the backlog. These bounded hints only
//! change ordering, so a restart, a duplicate wake or an evicted hint cannot
//! lose work or replay a completed revision.
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use super::{
  BodyJobState, PendingBodyJob, SessionLocator, SourceKey, SourceState, ViewerProvider, ViewerService,
  index_session_key, indexed_session_header, locator_for_header, session_body_priority,
};

const MAX_SELECTED: usize = 32;
const MAX_CHANGED: usize = 128;
const PRIORITY_BURST: usize = 3;

#[derive(Default)]
pub(crate) struct IndexPriorities {
  queues: Mutex<Queues>,
  waiting: Mutex<HashMap<SourceKey, (i64, Instant)>>,
  headers_pending: AtomicBool,
}

#[derive(Default)]
struct Queues {
  selected: VecDeque<SessionLocator>,
  changed: VecDeque<SessionLocator>,
  consecutive: usize,
}

impl IndexPriorities {
  /// Hold just the observed generation. A watcher commit makes its new
  /// revision eligible immediately, even if the delay hasn't elapsed.
  pub(super) fn wait_for_file(&self, source: &SourceState) {
    let until = Instant::now() + super::INDEX_PENDING_BODY_REFRESH_INTERVAL;
    self
      .waiting
      .lock()
      .unwrap_or_else(|e| e.into_inner())
      .insert(source.key.clone(), (source.generation, until));
  }

  pub(super) fn release_files(&self, manual: bool) {
    let now = Instant::now();
    self
      .waiting
      .lock()
      .unwrap_or_else(|e| e.into_inner())
      .retain(|_, (_, deadline)| !manual && *deadline > now);
  }

  pub(super) fn waiting_for_file(&self, source: &SourceState) -> bool {
    self
      .waiting
      .lock()
      .unwrap_or_else(|e| e.into_inner())
      .get(&source.key)
      .is_some_and(|(generation, _)| *generation == source.generation)
  }

  pub(super) fn selected(&self, locator: SessionLocator) {
    let mut queues = self.queues.lock().unwrap_or_else(|e| e.into_inner());
    queues.changed.retain(|key| key != &locator);
    queues.selected.retain(|key| key != &locator);
    queues.selected.push_front(locator);
    queues.selected.truncate(MAX_SELECTED);
  }

  pub(super) fn changed(&self, locators: impl IntoIterator<Item = SessionLocator>) {
    let mut queues = self.queues.lock().unwrap_or_else(|e| e.into_inner());
    for locator in locators {
      if !queues.selected.contains(&locator) && !queues.changed.contains(&locator) {
        queues.changed.push_back(locator);
        if queues.changed.len() > MAX_CHANGED {
          queues.changed.pop_front();
        }
      }
    }
  }

  // A watcher wake shortens a publication interval at the next transaction
  // boundary. It must never cancel a read or an in-flight SQLite commit.
  pub(crate) fn set_headers_pending(&self, pending: bool) {
    self.headers_pending.store(pending, Ordering::Relaxed);
  }

  pub(super) fn headers_pending(&self) -> bool {
    self.headers_pending.load(Ordering::Relaxed)
  }

  fn next(&self) -> Option<SessionLocator> {
    let mut queues = self.queues.lock().unwrap_or_else(|e| e.into_inner());
    if queues.consecutive < PRIORITY_BURST {
      if let Some(locator) = queues.selected.pop_front().or_else(|| queues.changed.pop_front()) {
        queues.consecutive += 1;
        return Some(locator);
      }
    }
    queues.consecutive = 0;
    None
  }
}

impl ViewerService {
  /// Reconsider priority before every read. Newly opened sessions can be far
  /// outside the newest page. Never hold the queue lock across disk I/O.
  pub(super) fn next_body_job(
    &self,
    jobs: &mut Vec<PendingBodyJob>,
    unavailable: &HashSet<ViewerProvider>,
    retry_failed: bool,
  ) -> Result<Option<PendingBodyJob>, String> {
    while let Some(locator) = self.index_priorities.next() {
      if let Some(index) = jobs.iter().position(|job| job.locator == locator) {
        if jobs[index].state.runnable(retry_failed) {
          return Ok(Some(jobs.remove(index)));
        }
        continue;
      }
      let provider = locator.provider;
      if unavailable.contains(&provider) || self.relay.external_catalog_covers(provider) {
        continue;
      }
      let key = index_session_key(&locator)?;
      let Some((session, source)) = self.session_index.pending_session(&key).map_err(|e| e.to_string())? else {
        continue;
      };
      if self.index_priorities.waiting_for_file(&source)
        || locator_for_header(provider, &indexed_session_header(&session)?) != locator
      {
        continue;
      }
      // A selection can race an error in this same slice. Don't replay a
      // rejected revision just because another window opened it.
      if self.failed_body_jobs.lock().is_ok_and(|failed| {
        failed
          .get(&(source.key.clone(), locator.session_id.clone()))
          .is_some_and(|failure| failure.cursor == source.cursor && failure.source_generation == source.generation)
      }) {
        continue;
      }
      return Ok(Some(PendingBodyJob {
        provider,
        locator,
        source,
        priority: session_body_priority(&session),
        state: BodyJobState::Ready,
      }));
    }
    Ok(
      jobs
        .first()
        .is_some_and(|job| job.state.runnable(retry_failed))
        .then(|| jobs.remove(0)),
    )
  }
}
