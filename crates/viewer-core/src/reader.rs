//! Index-backed session windows shared by the host's clients.
mod cache;
#[cfg(test)]
mod runtime_tests;
mod runtimes;
pub use crate::reader_settings::ReaderSettings;
use std::{
  collections::HashMap,
  sync::{
    Arc, Condvar, Mutex, Weak,
    atomic::{AtomicBool, Ordering},
  },
  time::{Duration, Instant},
};

#[cfg(test)]
use crate::model::ViewerProvider;
use crate::model::{SessionLocator, encode_session_key};
use cache::{CachePolicy, SessionPriority};
use serde::Serialize;
use tokio::sync::{Notify, broadcast};
use tokio_util::sync::CancellationToken;
#[cfg(test)]
use tokn_session_service::reading::Seek;
use tokn_session_service::reading::SessionWindow;
pub(crate) use tokn_session_service::reading::WindowInfo;
use tokn_session_service::{
  server::HistoryServer,
  subscription::{Connection, SessionSubscription},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReaderPhase {
  Starting,
  Live,
  Failed,
  Stopped,
}

impl ReaderPhase {
  fn as_str(self) -> &'static str {
    match self {
      Self::Starting => "starting",
      Self::Live => "live",
      Self::Failed => "failed",
      Self::Stopped => "stopped",
    }
  }
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, Serialize)]
pub struct ReaderStatus {
  pub settings: ReaderSettings,
  pub phase: ReaderPhase,
  pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct HistoryChange {
  pub session_key: Option<String>,
  pub reset: bool,
}

struct SnapshotIdentity {
  loaded: Weak<SessionWindow>,
  window: WindowInfo,
  reading: bool,
}

struct CachedSession {
  loaded: Option<Arc<SessionWindow>>,
  displayed: Option<Arc<SessionWindow>>,
  error: Option<String>,
  generation: String,
  window: WindowInfo,
  estimated_bytes: usize,
  displayed_bytes: usize,
  identities: Vec<SnapshotIdentity>,
  cancel: CancellationToken,
  priority: SessionPriority,
  accessed: Instant,
  last_activity: Instant,
}

struct State {
  settings: ReaderSettings,
  phase: ReaderPhase,
  error: Option<String>,
  epoch: u64,
  cancel: CancellationToken,
  history: Option<Arc<HistoryServer>>,
  sessions: HashMap<SessionLocator, CachedSession>,
  cache: CachePolicy,
  instance_id: String,
  started_at_ms: Option<i64>,
}

pub struct ViewerReader {
  owner: crate::runtimes::RuntimeOwnership,
  index: Arc<tokn_session_index::SessionIndex>,
  history_resolver: Option<tokn_session_service::HistoryResolver>,
  pub configure_lock: tokio::sync::Mutex<()>,
  state: Mutex<State>,
  ready: Condvar,
  prefetch_wake: Notify,
  pub changes: broadcast::Sender<HistoryChange>,
  closed: AtomicBool,
}

impl ViewerReader {
  #[cfg(test)]
  pub(crate) fn new() -> Arc<Self> {
    Self::with_index(Arc::new(tokn_session_index::SessionIndex::open_in_memory().unwrap()))
  }

  #[cfg(test)]
  pub(crate) fn with_index(index: Arc<tokn_session_index::SessionIndex>) -> Arc<Self> {
    Self::with_host(index, crate::runtimes::RuntimeOwnership::Viewer, None)
  }

  pub(crate) fn with_host(
    index: Arc<tokn_session_index::SessionIndex>,
    owner: crate::runtimes::RuntimeOwnership,
    history_resolver: Option<tokn_session_service::HistoryResolver>,
  ) -> Arc<Self> {
    Arc::new(Self {
      owner,
      index,
      history_resolver,
      configure_lock: tokio::sync::Mutex::new(()),
      state: Mutex::new(State {
        settings: ReaderSettings::default(),
        phase: ReaderPhase::Starting,
        error: None,
        epoch: 0,
        cancel: CancellationToken::new(),
        history: None,
        sessions: HashMap::new(),
        cache: CachePolicy::default(),
        instance_id: uuid::Uuid::new_v4().to_string(),
        started_at_ms: None,
      }),
      ready: Condvar::new(),
      prefetch_wake: Notify::new(),
      changes: broadcast::channel(128).0,
      closed: AtomicBool::new(false),
    })
  }

  pub async fn shutdown(&self) {
    self.closed.store(true, Ordering::Release);
    let mut state = self.state.lock().unwrap();
    state.epoch += 1;
    state.cancel.cancel();
    state.history = None;
    state.sessions.clear();
    state.started_at_ms = None;
    state.phase = ReaderPhase::Stopped;
    self.ready.notify_all();
  }

  pub fn status(&self) -> ReaderStatus {
    let state = self.state.lock().unwrap();
    ReaderStatus {
      settings: state.settings.clone(),
      phase: state.phase,
      error: state.error.clone(),
    }
  }

  pub fn configure(self: &Arc<Self>, settings: ReaderSettings) -> Result<(), String> {
    self.configure_inner(settings, false, None)
  }

  fn configure_inner(
    self: &Arc<Self>,
    settings: ReaderSettings,
    preserve_sessions: bool,
    expected_instance_id: Option<&str>,
  ) -> Result<(), String> {
    if self.closed.load(Ordering::Acquire) {
      return Err("The session reader is shutting down".into());
    }
    let mut config = tokn_session_source::default_config(settings.include_native)?;
    config.poll_interval = Duration::from_millis(500);
    let history = HistoryServer::from_index(config, self.index.clone(), self.history_resolver.clone())?;
    let (epoch, cancel, reset) = {
      let mut state = self.state.lock().unwrap();
      if self.closed.load(Ordering::Acquire) {
        return Err("The session reader is shutting down".into());
      }
      if expected_instance_id.is_some_and(|expected| state.instance_id != expected)
        || (preserve_sessions && state.settings != settings)
      {
        return Err("The session reader changed. Refresh runtimes before restarting it.".into());
      }
      state.cancel.cancel();
      // A settings change retires all pinned windows. Restarting the same
      // reader keeps the last good displays until the replacement catches up.
      if !preserve_sessions {
        state.sessions.clear();
      }
      state.epoch += 1;
      state.instance_id = uuid::Uuid::new_v4().to_string();
      state.started_at_ms = Some(crate::runtimes::now_ms());
      state.cancel = CancellationToken::new();
      state.history = Some(history);
      state.settings = settings;
      state.phase = ReaderPhase::Live;
      state.error = None;
      self.ready.notify_all();
      (state.epoch, state.cancel.clone(), !preserve_sessions)
    };
    self.notify(None, reset);
    tokio::spawn(self.clone().cache_loop(epoch, cancel));
    if preserve_sessions {
      let retained: Vec<_> = self
        .state
        .lock()
        .unwrap()
        .sessions
        .iter()
        .map(|(locator, session)| (locator.clone(), session.priority))
        .collect();
      for (locator, priority) in retained {
        let manager = self.clone();
        tokio::task::spawn_blocking(move || {
          let _ = manager.ensure_session(&locator, priority);
        });
      }
    }
    Ok(())
  }

  /// File and database changes affect only readers of that storage.
  pub(crate) async fn wake_sources(&self, wake: &crate::service::SessionIndexWake) {
    use crate::service::SessionIndexWake;
    let Some(service) = self.state.lock().unwrap().history.clone() else {
      return;
    };
    match wake {
      SessionIndexWake::FullCatalog => service.invalidate().await,
      SessionIndexWake::ProviderCatalog(providers) => {
        service.wake_matching(|entry| providers.contains(&entry.provider)).await
      }
      SessionIndexWake::ChangedFiles(paths) => {
        service
          .wake_matching(|entry| {
            paths
              .get(&entry.provider)
              .is_some_and(|changed| changed.contains(&entry.header.path))
          })
          .await
      }
    }
  }

  pub fn configuration_failed(&self, error: String) {
    {
      let mut state = self.state.lock().unwrap();
      state.phase = ReaderPhase::Failed;
      state.error = Some(error);
    }
    self.notify(None, false);
  }

  /// A failed or stopped reader must never bypass the index via repository reads.
  pub(crate) fn configured(&self) -> bool {
    self.state.lock().unwrap().phase != ReaderPhase::Starting
  }

  #[cfg(test)]
  pub(crate) fn configure_fixture(self: &Arc<Self>, locator: &SessionLocator, include_native: bool) {
    use tokn_session_index::{SessionMetadata, SourceReplacement, SourceState};
    use tokn_session_service::index::{index_catalog_source_key, index_session_key};
    let key = index_session_key(locator).unwrap();
    self
      .index
      .replace_sources(&[
        SourceReplacement::baseline(
          SourceState::new(key.source_key(), "fixture", 0),
          vec![SessionMetadata::new(key, locator.source_path.to_str().unwrap())],
        ),
        SourceReplacement::baseline(
          SourceState::new(index_catalog_source_key(locator.provider), "fixture", 0),
          vec![],
        ),
      ])
      .unwrap();
    self.configure(ReaderSettings { include_native }).unwrap();
  }

  fn ensure_session(self: &Arc<Self>, locator: &SessionLocator, priority: SessionPriority) -> Result<(), String> {
    let mut state = self.state.lock().unwrap();
    state.expire_views(Instant::now());
    if priority == SessionPriority::Explicit
      && let Some(session) = state.sessions.get_mut(locator)
    {
      session.priority = priority;
      session.accessed = Instant::now();
    }
    let Some(history) = state.history.clone() else {
      return Ok(());
    };
    let should_start = state.sessions.get(locator).is_none_or(|s| s.cancel.is_cancelled());
    if !should_start {
      return Ok(());
    }
    if priority == SessionPriority::Background
      && (!state.cache.eligible(locator)
        || (!state.sessions.contains_key(locator) && !state.cache.can_prefetch(locator, Instant::now())))
    {
      return Ok(());
    }
    let entry =
      tokn_session_service::index::snapshot_entry(&self.index, locator)?.ok_or("Session is no longer in the index")?;
    if !state.sessions.contains_key(locator) && !state.admit(locator, priority) {
      return if priority == SessionPriority::Background {
        Ok(())
      } else {
        Err("All cached sessions are currently open; close a viewer before opening another session".into())
      };
    }
    let cancel = state.cancel.child_token();
    let old = state.sessions.remove(locator);
    let mut session = old.unwrap_or_else(|| CachedSession {
      loaded: None,
      displayed: None,
      error: None,
      generation: String::new(),
      window: WindowInfo::default(),
      estimated_bytes: 0,
      displayed_bytes: 0,
      identities: Vec::new(),
      cancel: cancel.clone(),
      priority,
      accessed: Instant::now(),
      last_activity: Instant::now(),
    });
    session.cancel = cancel.clone();
    session.error = None;
    if priority == SessionPriority::Explicit {
      session.priority = priority;
      session.accessed = Instant::now();
    }
    state.sessions.insert(locator.clone(), session);
    if priority == SessionPriority::Background {
      state.cache.record_prefetch(locator, Instant::now());
    }
    let manager = self.clone();
    let epoch = state.epoch;
    let locator = locator.clone();
    tokio::task::spawn(async move {
      manager
        .session_loop(Connection::Embedded(history), entry.key, locator, epoch, cancel)
        .await;
    });
    Ok(())
  }

  pub(crate) fn load(self: &Arc<Self>, locator: &SessionLocator) -> Result<Arc<SessionWindow>, String> {
    self.ensure_session(locator, SessionPriority::Explicit)?;
    self.wait_for_snapshot(locator)
  }

  fn wait_for_snapshot(&self, locator: &SessionLocator) -> Result<Arc<SessionWindow>, String> {
    let mut state = self.state.lock().unwrap();
    let deadline = Instant::now() + Duration::from_secs(12);
    let epoch = state.epoch;
    loop {
      if state.epoch != epoch {
        return Err("Session reader changed. Reload the session.".into());
      }
      let unavailable = state
        .error
        .clone()
        .unwrap_or_else(|| "Session reader unavailable".into());
      let session = state.sessions.get_mut(locator).ok_or_else(|| unavailable.clone())?;
      if session.displayed.is_none() {
        session.displayed = session.loaded.clone();
        session.displayed_bytes = session.estimated_bytes;
      }
      if let Some(loaded) = &session.displayed {
        return Ok(loaded.clone());
      }
      if let Some(error) = &session.error {
        return Err(error.clone());
      }
      if session.cancel.is_cancelled() {
        return Err(unavailable);
      }
      let remaining = deadline.saturating_duration_since(Instant::now());
      if remaining.is_zero() {
        return Err("Timed out waiting for the session snapshot".into());
      }
      state = self.ready.wait_timeout(state, remaining).unwrap().0;
    }
  }

  pub(crate) fn window_info(&self, locator: &SessionLocator, loaded: &Arc<SessionWindow>) -> Option<WindowInfo> {
    let state = self.state.lock().ok()?;
    let session = state.sessions.get(locator)?;
    session.identities.iter().find_map(|identity| {
      identity
        .loaded
        .upgrade()
        .filter(|image| Arc::ptr_eq(image, loaded))
        .map(|_| identity.window.clone())
    })
  }

  /// Subscriptions own their reading windows. The reader keeps weak lookup
  /// entries only, so scrolling never moves another client's live follower.
  pub(crate) fn remember_window(
    &self,
    locator: &SessionLocator,
    loaded: &Arc<SessionWindow>,
    window: WindowInfo,
  ) -> Result<(), String> {
    let mut state = self.state.lock().map_err(|_| "Session cache lock poisoned")?;
    let session = state
      .sessions
      .get_mut(locator)
      .filter(|session| session.window.generation == window.generation)
      .ok_or("History changed while paging")?;
    session.identities.retain(|identity| identity.loaded.strong_count() > 0);
    session.identities.push(SnapshotIdentity {
      loaded: Arc::downgrade(loaded),
      window,
      reading: true,
    });
    Ok(())
  }

  pub(crate) fn reading_at(&self, locator: &SessionLocator, position: usize) -> Option<Arc<SessionWindow>> {
    let state = self.state.lock().ok()?;
    let session = state.sessions.get(locator)?;
    // The same slot may also occur on a paused tab's last page. The
    // displayed live revision owns any later changes to overlapping tools.
    if let Some(latest) = &session.displayed
      && session.identities.iter().any(|id| {
        !id.reading
          && std::ptr::eq(id.loaded.as_ptr(), latest.as_ref())
          && position
            .checked_sub(id.window.event_offset)
            .is_some_and(|i| i < latest.events.len())
      })
    {
      return None;
    }
    session.identities.iter().rev().find_map(|id| {
      if !id.reading || id.window.generation != session.window.generation {
        return None;
      }
      let local = position.checked_sub(id.window.event_offset)?;
      id.loaded.upgrade().filter(|display| local < display.events.len())
    })
  }

  /// A duplicate wake can arrive after open has already advanced the display.
  /// Only the exact immutable image is reusable, and only while healthy.
  pub(crate) fn is_current_display(&self, locator: &SessionLocator, image: &Weak<SessionWindow>) -> bool {
    let Some(image) = image.upgrade() else { return false };
    let Ok(state) = self.state.lock() else { return false };
    state.sessions.get(locator).is_some_and(|session| {
      !session.cancel.is_cancelled()
        && session.error.is_none()
        && session
          .loaded
          .as_ref()
          .is_some_and(|current| Arc::ptr_eq(current, &image))
        && session
          .displayed
          .as_ref()
          .is_some_and(|current| Arc::ptr_eq(current, &image))
    })
  }

  /// The last successful snapshot remains readable while its follower retries.
  /// Expose the current failure with that page so reconnects cannot miss it.
  pub(crate) fn follow_error(&self, locator: &SessionLocator) -> Option<String> {
    self.state.lock().ok()?.sessions.get(locator)?.error.clone()
  }

  async fn session_loop(
    self: Arc<Self>,
    connection: Connection,
    key: String,
    locator: SessionLocator,
    epoch: u64,
    cancel: CancellationToken,
  ) {
    loop {
      let result = tokio::select! {
        _ = cancel.cancelled() => return,
        result = self.consume_session(&connection, &key, &locator, epoch, &cancel) => result,
      };
      if let Err(error) = result {
        let mut state = self.state.lock().unwrap();
        if state.epoch != epoch || cancel.is_cancelled() {
          return;
        }
        if state
          .sessions
          .get(&locator)
          .is_some_and(|session| session.priority == SessionPriority::Background)
        {
          // Advisory preloads must not turn a corrupt background file into a
          // retry loop or a global connection error. A changed source may retry.
          state.sessions.remove(&locator);
          cancel.cancel();
          self.ready.notify_all();
          return;
        }
        let changed = if let Some(session) = state.sessions.get_mut(&locator) {
          let changed = session.error.as_deref() != Some(error.as_str());
          session.error = Some(error);
          changed
        } else {
          false
        };
        drop(state);
        self.ready.notify_all();
        if changed {
          self.notify(Some(&locator), false);
        }
      }
      tokio::select! { _ = cancel.cancelled() => return, _ = tokio::time::sleep(Duration::from_secs(2)) => {} }
    }
  }

  async fn consume_session(
    &self,
    connection: &Connection,
    key: &str,
    locator: &SessionLocator,
    epoch: u64,
    cancel: &CancellationToken,
  ) -> Result<(), String> {
    let mut subscription = SessionSubscription::follow(connection, key).await?;
    loop {
      let snapshot = subscription.next_window().await?;
      let reset = {
        let mut state = self.state.lock().unwrap();
        if state.epoch != epoch || cancel.is_cancelled() {
          return Ok(());
        }
        let Some(session) = state.sessions.get_mut(locator) else {
          return Ok(());
        };
        let reset = !session.generation.is_empty() && session.generation != snapshot.info.generation;
        let first_explicit = session.loaded.is_none() && session.priority == SessionPriority::Explicit;
        session.generation = snapshot.info.generation.clone();
        session.window = snapshot.info;
        session.estimated_bytes = snapshot.estimated_bytes;
        let loaded = snapshot.display;
        session.identities.retain(|identity| identity.loaded.strong_count() > 0);
        session.identities.push(SnapshotIdentity {
          loaded: Arc::downgrade(&loaded),
          window: session.window.clone(),
          reading: false,
        });
        session.loaded = Some(loaded);
        session.error = None;
        state.enforce_budget(first_explicit.then_some(locator));
        reset
      };
      self.ready.notify_all();
      self.notify(Some(locator), reset);
    }
  }

  pub(crate) fn native(
    &self,
    locator: &SessionLocator,
    index: usize,
    inspection: &mut tokn_session_service::reading::Inspection<'_>,
  ) -> Result<Option<serde_json::Value>, String> {
    let state = self.state.lock().map_err(|_| "Session cache lock poisoned")?;
    if !state.sessions.get(locator).is_some_and(|session| {
      session
        .displayed
        .as_deref()
        .is_some_and(|current| std::ptr::eq(current, inspection.display))
        || session.identities.iter().any(|id| {
          id.reading
            && id.window.generation == session.window.generation
            && std::ptr::eq(id.loaded.as_ptr(), inspection.display)
        })
    }) {
      return Ok(None);
    }
    drop(state);
    inspection.native(index)
  }

  /// Only newest-page requests advance the displayed snapshot. Pagination,
  /// expanded trajectories and Inspector requests remain on that same image.
  pub(crate) fn advance(self: &Arc<Self>, locator: &SessionLocator) -> Result<Arc<SessionWindow>, String> {
    self.load(locator)?;
    let mut state = self.state.lock().unwrap();
    let session = state
      .sessions
      .get_mut(locator)
      .ok_or("Session reader changed. Reload the session.")?;
    session.displayed = session.loaded.clone();
    session.displayed_bytes = session.estimated_bytes;
    session
      .displayed
      .clone()
      .ok_or_else(|| "Session snapshot unavailable".into())
  }

  fn notify(&self, locator: Option<&SessionLocator>, reset: bool) {
    let session_key = locator.and_then(|locator| encode_session_key(locator).ok());
    let _ = self.changes.send(HistoryChange { session_key, reset });
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::{fs::OpenOptions, io::Write};

  #[tokio::test]
  async fn invalid_earlier_history_leaves_the_live_follower_on_its_committed_window() {
    use serde_json::json;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("rollout-window.jsonl");
    let mut body = format!("{}\n", json!({"type":"session_meta","payload":{"id":"window"}}));
    let turn = |i: usize| {
      format!(
        "{}\n{}\n",
        json!({"type":"event_msg","payload":{"type":"task_started","turn_id":format!("turn-{i}")}}),
        json!({"type":"event_msg","payload":{"type":"user_message","message":format!("prompt-{i}")}})
      )
    };
    for i in 0..7 {
      body.push_str(&turn(i));
      if i == 2 {
        body.push_str("{broken\n");
      }
    }
    std::fs::write(&path, body).unwrap();
    let manager = ViewerReader::new();
    let locator = SessionLocator {
      version: 1,
      provider: ViewerProvider::Codex,
      session_id: "window".into(),
      source_path: path.clone(),
    };
    manager.configure_fixture(&locator, false);
    let mut changes = manager.changes.subscribe();
    let load = manager.clone();
    let key = locator.clone();
    let (initial, info, follower) = tokio::task::spawn_blocking(move || {
      let initial = load.load(&key).unwrap();
      let info = load.window_info(&key, &initial).unwrap();
      assert!(info.has_earlier);
      let follower = load.state.lock().unwrap().sessions[&key].cancel.clone();
      assert!(info.viewport(&initial, Seek::Before(info.event_offset)).is_err());
      (initial, info, follower)
    })
    .await
    .unwrap();
    assert!(manager.follow_error(&locator).is_none());
    assert!(Arc::ptr_eq(&initial, &manager.advance(&locator).unwrap()));
    OpenOptions::new()
      .append(true)
      .open(&path)
      .unwrap()
      .write_all(turn(7).as_bytes())
      .unwrap();
    tokio::time::timeout(Duration::from_secs(4), async {
      loop {
        let latest = manager.advance(&locator).unwrap();
        if latest.events.len() > initial.events.len() {
          let new = manager.window_info(&locator, &latest).unwrap();
          assert_eq!((new.generation, new.event_offset), (info.generation, info.event_offset));
          break;
        }
        changes.recv().await.unwrap();
      }
    })
    .await
    .unwrap();
    assert!(!follower.is_cancelled());
    manager.shutdown().await;
    assert!(follower.is_cancelled());
  }

  #[tokio::test]
  async fn pinned_snapshot_survives_updates_and_reader_restart() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("session.jsonl");
    const HEADER: &str = "{\"type\":\"session\",\"id\":\"session-1\",\"timestamp\":\"2026-01-01\",\"cwd\":\"/tmp\"}\n";
    const MESSAGE: &str =
      "{\"type\":\"message\",\"id\":\"one\",\"message\":{\"role\":\"user\",\"content\":\"hello\"}}\n";
    std::fs::write(&path, format!("{HEADER}{MESSAGE}")).unwrap();
    let manager = ViewerReader::new();
    let locator = SessionLocator {
      version: 1,
      provider: ViewerProvider::Pi,
      session_id: "session-1".into(),
      source_path: path.clone(),
    };
    manager.configure_fixture(&locator, true);
    let mut changes = manager.changes.subscribe();
    let load_manager = manager.clone();
    let load_locator = locator.clone();
    let initial = tokio::task::spawn_blocking(move || load_manager.load(&load_locator))
      .await
      .unwrap()
      .unwrap();
    let initial_count = initial.events.len();
    OpenOptions::new()
      .append(true)
      .open(&path)
      .unwrap()
      .write_all(MESSAGE.replace("one", "two").as_bytes())
      .unwrap();
    tokio::time::timeout(Duration::from_secs(4), async {
      loop {
        if manager.state.lock().unwrap().sessions[&locator]
          .loaded
          .as_ref()
          .unwrap()
          .events
          .len()
          > initial_count
        {
          break;
        }
        changes.recv().await.unwrap();
      }
    })
    .await
    .unwrap();
    assert!(
      Arc::ptr_eq(&initial, &manager.load(&locator).unwrap()),
      "details and paging retain the displayed snapshot"
    );
    let latest = manager.advance(&locator).unwrap();
    assert_eq!(latest.events.len(), initial_count + 1);
    assert!(
      manager
        .native(&locator, initial_count, &mut latest.inspect())
        .unwrap()
        .is_some()
    );
    assert!(
      manager.native(&locator, 0, &mut initial.inspect()).unwrap().is_none(),
      "native payload cannot cross snapshots"
    );
    manager
      .restart_runtime(&manager.runtime_info().instance_id)
      .await
      .unwrap();
    assert!(Arc::ptr_eq(&latest, &manager.load(&locator).unwrap()));
    OpenOptions::new()
      .append(true)
      .open(&path)
      .unwrap()
      .write_all(MESSAGE.replace("one", "three").as_bytes())
      .unwrap();
    tokio::time::timeout(Duration::from_secs(4), async {
      loop {
        if manager.state.lock().unwrap().sessions[&locator]
          .loaded
          .as_ref()
          .unwrap()
          .events
          .len()
          > latest.events.len()
        {
          break;
        }
        changes.recv().await.unwrap();
      }
    })
    .await
    .unwrap();
    assert_eq!(manager.advance(&locator).unwrap().events.len(), initial_count + 2);
    manager.configure(ReaderSettings::default()).unwrap();
    assert!(manager.state.lock().unwrap().sessions.is_empty());
    assert!(manager.native(&locator, 0, &mut latest.inspect()).unwrap().is_none());
    manager.shutdown().await;
  }

  #[tokio::test]
  async fn follow_failure_preserves_last_snapshot_and_notifies_recovery() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("session.jsonl");
    const HEADER: &str = "{\"type\":\"session\",\"id\":\"session-1\",\"timestamp\":\"2026-01-01\",\"cwd\":\"/tmp\"}\n";
    const MESSAGE: &str =
      "{\"type\":\"message\",\"id\":\"one\",\"message\":{\"role\":\"user\",\"content\":\"hello\"}}\n";
    std::fs::write(&path, format!("{HEADER}{MESSAGE}")).unwrap();
    let manager = ViewerReader::new();
    let locator = SessionLocator {
      version: 1,
      provider: ViewerProvider::Pi,
      session_id: "session-1".into(),
      source_path: path.clone(),
    };
    manager.configure_fixture(&locator, false);
    let mut changes = manager.changes.subscribe();
    let key = encode_session_key(&locator).unwrap();
    let load_manager = manager.clone();
    let load_locator = locator.clone();
    let initial = tokio::task::spawn_blocking(move || load_manager.load(&load_locator))
      .await
      .unwrap()
      .unwrap();
    assert_eq!(manager.follow_error(&locator), None);

    OpenOptions::new()
      .append(true)
      .open(&path)
      .unwrap()
      .write_all(&[0xff, b'\n'])
      .unwrap();
    let failure = tokio::time::timeout(Duration::from_secs(4), async {
      loop {
        let change = changes.recv().await.unwrap();
        if change.session_key.as_deref() == Some(key.as_str()) && manager.follow_error(&locator).is_some() {
          break change;
        }
      }
    })
    .await
    .unwrap();
    assert!(!failure.reset);
    assert!(manager.follow_error(&locator).unwrap().contains("UTF-8"));
    assert_eq!(manager.status().phase, ReaderPhase::Live);
    assert_eq!(manager.status().error, None);
    assert!(Arc::ptr_eq(&initial, &manager.advance(&locator).unwrap()));

    std::fs::write(&path, format!("{HEADER}{MESSAGE}{}", MESSAGE.replace("one", "two"))).unwrap();
    let recovery = tokio::time::timeout(Duration::from_secs(8), async {
      loop {
        let change = changes.recv().await.unwrap();
        if change.session_key.as_deref() == Some(key.as_str())
          && manager.follow_error(&locator).is_none()
          && manager.state.lock().unwrap().sessions[&locator]
            .loaded
            .as_ref()
            .is_some_and(|loaded| loaded.events.len() > initial.events.len())
        {
          break change;
        }
      }
    })
    .await
    .unwrap();
    assert_eq!(recovery.session_key.as_deref(), Some(key.as_str()));
    assert_eq!(
      manager.advance(&locator).unwrap().events.len(),
      initial.events.len() + 1
    );
    manager.shutdown().await;
  }
}
