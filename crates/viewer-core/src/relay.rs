//! Viewer Relay adapter. Covered providers never fall back to local
//! body reads while a Relay catalog is authoritative, including reconnects.
mod cache;
#[cfg(test)]
mod runtime_tests;
mod runtimes;
mod settings;
pub use settings::{RelayMode, RelaySettings};
use std::{
  collections::HashMap,
  path::PathBuf,
  sync::{
    Arc, Condvar, Mutex, Weak,
    atomic::{AtomicBool, Ordering},
  },
  time::{Duration, Instant},
};

use cache::{CachePolicy, SessionPriority};
use serde::Serialize;
use tokio::sync::{Notify, broadcast};
use tokio_util::sync::CancellationToken;
#[cfg(test)]
use tokn_session_core::Provider;
use tokn_session_core::SessionHeader;
pub(crate) use tokn_session_service::reading::WindowInfo;
use tokn_session_service::{
  protocol::SourceEntry,
  subscription::{Connection, SessionSubscription, load_catalog_from},
};
use tokn_session_source::reader::viewport::{Seek, Viewport};
use tokn_session_source::window::SessionWindow;

use crate::model::{SessionLocator, ViewerProvider, encode_session_key};

#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, Serialize)]
pub struct RelayStatus {
  pub settings: RelaySettings,
  pub active_endpoint: Option<String>,
  pub phase: String,
  pub native: bool,
  pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct RelayChange {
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
  settings: RelaySettings,
  phase: String,
  error: Option<String>,
  native: bool,
  epoch: u64,
  cancel: CancellationToken,
  connection_cancel: CancellationToken,
  active_endpoint: Option<String>,
  connection: Option<Connection>,
  local: Option<Connection>,
  providers: Vec<ViewerProvider>,
  entries: Option<Vec<SourceEntry>>,
  sessions: HashMap<SessionLocator, CachedSession>,
  cache: CachePolicy,
  instance_id: String,
  started_at_ms: Option<i64>,
}

pub struct ViewerRelay {
  owner: crate::runtimes::RuntimeOwnership,
  index: Arc<tokn_session_index::SessionIndex>,
  managed_codex: Option<tokn_session_source::reader::managed_codex::Lookup>,
  pub(crate) index_scope_changed: Notify,
  pub configure_lock: tokio::sync::Mutex<()>,
  state: Mutex<State>,
  ready: Condvar,
  prefetch_wake: Notify,
  pub changes: broadcast::Sender<RelayChange>,
  closed: AtomicBool,
}

impl ViewerRelay {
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
    managed_codex: Option<tokn_session_source::reader::managed_codex::Lookup>,
  ) -> Arc<Self> {
    Arc::new(Self {
      owner,
      index,
      managed_codex,
      index_scope_changed: Notify::new(),
      configure_lock: tokio::sync::Mutex::new(()),
      state: Mutex::new(State {
        settings: RelaySettings::default(),
        phase: "starting".into(),
        error: None,
        native: false,
        epoch: 0,
        cancel: CancellationToken::new(),
        connection_cancel: CancellationToken::new(),
        active_endpoint: None,
        connection: None,
        local: None,
        providers: Vec::new(),
        entries: None,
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
    state.connection_cancel.cancel();
    state.active_endpoint = None;
    state.connection = None;
    state.local = None;
    state.sessions.clear();
    state.started_at_ms = None;
    state.phase = "stopped".into();
    self.ready.notify_all();
  }

  pub fn status(&self) -> RelayStatus {
    let state = self.state.lock().unwrap();
    let error = state.error.clone();
    RelayStatus {
      settings: state.settings.clone(),
      active_endpoint: state.active_endpoint.clone(),
      phase: if error.is_some() && state.phase == "live" {
        "reconnecting".into()
      } else {
        state.phase.clone()
      },
      native: state.native,
      error,
    }
  }

  pub fn configure(self: &Arc<Self>, settings: RelaySettings) -> Result<(), String> {
    self.configure_inner(settings, false, None)
  }

  fn configure_inner(
    self: &Arc<Self>,
    settings: RelaySettings,
    preserve_sessions: bool,
    expected_instance_id: Option<&str>,
  ) -> Result<(), String> {
    if self.closed.load(Ordering::Acquire) {
      return Err("The session reader is shutting down".into());
    }
    settings.validate()?;
    // The local service owns every provider unless the selected external
    // endpoint explicitly advertises it. Configuration never reads bodies.
    let mut config = tokn_session_source::default_config(settings.include_native)?;
    config.poll_interval = Duration::from_millis(500);
    let embedded = Connection::Embedded(tokn_session_service::server::Service::from_index_with_codex(
      config,
      self.index.clone(),
      self.managed_codex.clone(),
    )?);
    let (connection, local) = match settings.mode {
      RelayMode::Automatic => (Some(embedded), None),
      RelayMode::External => (None, Some(embedded)),
    };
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
      state.connection_cancel.cancel();
      for session in state.sessions.values() {
        session.cancel.cancel();
      }
      // An explicit source change retires old windows. A reader restart keeps them visible.
      let reset = !preserve_sessions && (state.settings != settings || state.entries.is_none());
      if reset {
        state.entries = None;
        state.providers.clear();
        state.sessions.clear();
      }
      if state.entries.is_none() {
        state.providers = ViewerProvider::ALL.to_vec();
      }
      state.epoch += 1;
      state.instance_id = uuid::Uuid::new_v4().to_string();
      state.started_at_ms = connection.as_ref().map(|_| crate::runtimes::now_ms());
      state.cancel = CancellationToken::new();
      state.connection_cancel = state.cancel.child_token();
      state.active_endpoint = connection.as_ref().map(|_| "embedded".into());
      state.connection = connection;
      state.local = local;
      state.native = state.connection.is_some() && settings.include_native;
      state.settings = settings.clone();
      state.phase = match settings.mode {
        RelayMode::Automatic => "live",
        RelayMode::External => "connecting",
      }
      .into();
      state.error = None;
      self.ready.notify_all();
      (state.epoch, state.cancel.clone(), reset)
    };
    self.index_scope_changed.notify_one();
    self.notify(None, reset);
    let maintenance = self.clone();
    let maintenance_cancel = cancel.clone();
    tokio::spawn(async move {
      maintenance.cache_loop(epoch, maintenance_cancel).await;
    });
    if settings.mode == RelayMode::External {
      self.connect_endpoint(settings.endpoint, epoch);
    }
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
    let service = {
      let state = self.state.lock().unwrap();
      match state.local.as_ref().or(state.connection.as_ref()) {
        Some(Connection::Embedded(service)) => service.clone(),
        _ => return,
      }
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
      state.phase = "failed".into();
      state.error = Some(error);
      // Never silently read a different source when saved settings are invalid.
      state.providers = ViewerProvider::ALL.to_vec();
    }
    self.notify(None, false);
  }

  fn connect_endpoint(self: &Arc<Self>, endpoint: String, epoch: u64) {
    self.connect_source(Connection::Tcp(endpoint.clone()), endpoint, epoch);
  }

  fn connect_source(self: &Arc<Self>, connection: Connection, endpoint: String, epoch: u64) {
    let cancel = {
      let mut state = self.state.lock().unwrap();
      if state.epoch != epoch || state.cancel.is_cancelled() {
        return;
      }
      state.connection_cancel.cancel();
      state.connection_cancel = state.cancel.child_token();
      state.active_endpoint = Some(endpoint.clone());
      state.connection = Some(connection.clone());
      state.phase = "connecting".into();
      state.error = None;
      state.connection_cancel.clone()
    };
    let manager = self.clone();
    tokio::task::spawn(async move {
      manager.catalog_loop(connection, epoch, cancel).await;
    });
    self.notify(None, false);
  }

  async fn catalog_loop(self: Arc<Self>, connection: Connection, epoch: u64, cancel: CancellationToken) {
    loop {
      let result = tokio::select! {
        _ = cancel.cancelled() => return,
        result = load_catalog_from(&connection) => result,
      };
      let mut changed_sources = Vec::new();
      let (changed, scope_changed, resume) = {
        let mut state = self.state.lock().unwrap();
        if state.epoch != epoch || cancel.is_cancelled() {
          return;
        }
        let mut headers_changed = false;
        let mut coverage_changed = false;
        let had_catalog = state.entries.is_some();
        let was_live = state.phase == "live";
        let old_error = state.error.clone();
        match result {
          Ok(catalog) => {
            coverage_changed = state.providers != catalog.providers;
            if had_catalog && coverage_changed {
              let previous = state.providers.clone();
              state.sessions.retain(|locator, session| {
                let same = previous.contains(&locator.provider) == catalog.providers.contains(&locator.provider);
                if !same {
                  session.cancel.cancel();
                }
                same
              });
            }
            state.providers = catalog.providers;
            state.native = catalog.native;
            // Catalog failures keep the last complete catalog rather than
            // presenting partial discovery as authoritative deletion.
            if (catalog.warnings.is_empty() || state.entries.is_none())
              && state.entries.as_ref() != Some(&catalog.entries)
            {
              headers_changed = true;
              if let Some(previous) = &state.entries {
                let previous: HashMap<_, _> = previous.iter().map(|entry| (&entry.key, entry)).collect();
                changed_sources.extend(
                  catalog
                    .entries
                    .iter()
                    .filter(|entry| {
                      previous.get(&entry.key).is_none_or(|old| {
                        old.header.updated_at != entry.header.updated_at
                          || old.header.updated_at_ms != entry.header.updated_at_ms
                          || old.header.path != entry.header.path
                      })
                    })
                    .map(|entry| (entry.provider, entry.header.path.clone(), entry.header.id.clone())),
                );
              }
              state.entries = Some(catalog.entries);
            }
            state.error = (!catalog.warnings.is_empty()).then(|| catalog.warnings.join("; "));
            state.phase = "live".into();
          }
          Err(error) => {
            state.phase = "reconnecting".into();
            state.error = Some(error);
          }
        }
        let became_live = !was_live && state.phase == "live";
        let resume: Vec<_> = if became_live {
          state
            .sessions
            .iter()
            .filter(|(_, s)| s.cancel.is_cancelled())
            .map(|(key, _)| key.clone())
            .collect()
        } else {
          Vec::new()
        };
        (
          coverage_changed || headers_changed || became_live || old_error != state.error,
          coverage_changed || (!had_catalog && state.entries.is_some()),
          resume,
        )
      };
      self.ready.notify_all();
      for (provider, path, session_id) in changed_sources {
        self.changed_session_source(provider, &path, Some(&session_id));
      }
      if scope_changed {
        self.index_scope_changed.notify_one();
      }
      if changed {
        self.notify(None, scope_changed);
      }
      for locator in resume {
        let manager = self.clone();
        tokio::task::spawn_blocking(move || {
          let priority = manager.state.lock().unwrap().sessions.get(&locator).map(|s| s.priority);
          if let Some(priority) = priority {
            let _ = manager.ensure_session(&locator, priority);
          }
        });
      }
      tokio::select! { _ = cancel.cancelled() => return, _ = tokio::time::sleep(Duration::from_secs(3)) => {} }
    }
  }

  /// Until the first external handshake all providers belong to that source.
  /// Afterwards the indexer owns each provider the endpoint did not offer.
  pub(crate) fn needs_local_index(&self) -> bool {
    let state = self.state.lock().unwrap();
    state.settings.mode == RelayMode::Automatic
      || (state.entries.is_some() && ViewerProvider::ALL.iter().any(|p| !state.providers.contains(p)))
  }

  pub fn covers(&self, provider: ViewerProvider) -> bool {
    let state = self.state.lock().unwrap();
    state.providers.contains(&provider) || (state.local.is_some() && state.entries.is_some())
  }

  pub(crate) fn external_catalog_covers(&self, provider: ViewerProvider) -> bool {
    let state = self.state.lock().unwrap();
    state.settings.mode == RelayMode::External && state.providers.contains(&provider)
  }

  pub fn has_catalog(&self) -> bool {
    self.state.lock().unwrap().entries.is_some()
  }

  pub fn headers(&self, provider: ViewerProvider) -> Vec<SessionHeader> {
    self
      .state
      .lock()
      .unwrap()
      .entries
      .as_ref()
      .into_iter()
      .flatten()
      .filter(|entry| entry.provider == provider)
      .map(|entry| entry.header.clone())
      .collect()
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
    let use_local = state.local.is_some() && state.entries.is_some() && !state.providers.contains(&locator.provider);
    let connection = if use_local { &state.local } else { &state.connection };
    let Some(connection) = connection.clone() else {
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
    let entry = if use_local || state.settings.mode == RelayMode::Automatic {
      tokn_session_service::index::snapshot_entry(&self.index, locator)?
    } else {
      state
        .entries
        .as_ref()
        .into_iter()
        .flatten()
        .find(|entry| matches_locator(entry, locator))
        .cloned()
    }
    .ok_or("Session is no longer in the index")?;
    if !state.sessions.contains_key(locator) && !state.admit(locator, priority) {
      return if priority == SessionPriority::Background {
        Ok(())
      } else {
        Err("All cached sessions are currently open; close a viewer before opening another session".into())
      };
    }
    let cancel = state.connection_cancel.child_token();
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
        .session_loop(connection, entry.key, locator, epoch, cancel)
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
        return Err("Relay connection changed; reload the session".into());
      }
      let unavailable = state
        .error
        .clone()
        .unwrap_or_else(|| "Waiting for Relay; retry once it is live".into());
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
        return Err("Waiting for Relay snapshot; retry when connected".into());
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

  pub(crate) fn viewport(
    &self,
    locator: &SessionLocator,
    tail: &SessionWindow,
    info: &WindowInfo,
    seek: Seek,
  ) -> Result<Viewport, String> {
    if tail.source.is_some() {
      return info.viewport(tail, seek);
    }
    let (connection, key) = {
      let state = self.state.lock().map_err(|_| "Session cache lock poisoned")?;
      let connection = state.connection.clone().ok_or("Session reader unavailable")?;
      let entry = state
        .entries
        .as_ref()
        .and_then(|entries| entries.iter().find(|row| matches_locator(row, locator)))
        .ok_or("Session is no longer in the index")?;
      (connection, entry.key.clone())
    };
    let info = info.clone();
    let locator = locator.clone();
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    let read = tokio::spawn(async move {
      let page = info.remote_viewport(&connection, key, &locator, seek).await;
      let _ = sender.send(page);
    });
    receiver.recv_timeout(Duration::from_secs(12)).map_err(|_| {
      read.abort();
      "Timed out waiting for a Relay page"
    })?
  }

  /// Subscriptions own their reading windows. The relay keeps weak lookup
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
    inspection: &mut tokn_session_source::window::Inspection<'_>,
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
      .ok_or("Relay connection changed; reload the session")?;
    session.displayed = session.loaded.clone();
    session.displayed_bytes = session.estimated_bytes;
    session
      .displayed
      .clone()
      .ok_or_else(|| "Relay snapshot unavailable".into())
  }

  fn notify(&self, locator: Option<&SessionLocator>, reset: bool) {
    let session_key = locator.and_then(|locator| encode_session_key(locator).ok());
    let _ = self.changes.send(RelayChange { session_key, reset });
  }
}

fn matches_locator(entry: &SourceEntry, locator: &SessionLocator) -> bool {
  entry.provider == locator.provider
    && entry.header.path == locator.source_path
    && entry.header.id == locator.session_id
}

pub fn read_settings(path: &PathBuf) -> Result<RelaySettings, String> {
  match std::fs::read(path) {
    Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("Invalid Relay settings: {e}")),
    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(RelaySettings::default()),
    Err(e) => Err(e.to_string()),
  }
}

pub fn write_settings(path: &PathBuf, settings: &RelaySettings) -> Result<(), String> {
  settings.validate()?;
  let parent = path.parent().ok_or("Invalid settings path")?;
  std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
  let bytes = serde_json::to_vec_pretty(settings).map_err(|e| e.to_string())?;
  let temporary = path.with_extension("json.tmp");
  std::fs::write(&temporary, bytes).map_err(|e| e.to_string())?;
  std::fs::rename(temporary, path).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::{fs::OpenOptions, io::Write};
  use tokn_session_service::protocol::DEFAULT_SERVICE_ENDPOINT;
  use tokn_session_service::server::serve_listener;
  use tokn_session_source::{FeedConfig, ProviderRoot};

  #[test]
  fn saves_settings_and_rejects_nonlocal_endpoint_without_overwriting() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("settings/relay.json");
    assert_eq!(read_settings(&path).unwrap().mode, RelayMode::Automatic);
    write_settings(
      &path,
      &RelaySettings {
        endpoint: DEFAULT_SERVICE_ENDPOINT.into(),
        mode: RelayMode::External,
        ..Default::default()
      },
    )
    .unwrap();
    assert!(
      write_settings(
        &path,
        &RelaySettings {
          endpoint: "tcp://0.0.0.0:5557".into(),
          mode: RelayMode::External,
          ..Default::default()
        }
      )
      .is_err()
    );
    assert_eq!(read_settings(&path).unwrap().mode, RelayMode::External);
  }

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
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
      .await
      .unwrap();
    let endpoint = format!("tcp://{}", listener.local_addr().unwrap());
    let mut config = FeedConfig::new(vec![ProviderRoot::new(Provider::Codex, root.path().into())]);
    config.poll_interval = Duration::from_millis(20);
    let server = tokio::spawn(serve_listener(listener, config));
    let manager = ViewerRelay::new();
    let mut changes = manager.changes.subscribe();
    manager
      .configure(RelaySettings {
        endpoint,
        mode: RelayMode::External,
        ..Default::default()
      })
      .unwrap();
    tokio::time::timeout(Duration::from_secs(4), async {
      while !manager.has_catalog() {
        changes.recv().await.unwrap();
      }
    })
    .await
    .unwrap();
    let locator = SessionLocator {
      version: 1,
      provider: ViewerProvider::Codex,
      session_id: "window".into(),
      source_path: path.clone(),
    };
    let load = manager.clone();
    let key = locator.clone();
    let (initial, info, follower) = tokio::task::spawn_blocking(move || {
      let initial = load.load(&key).unwrap();
      let info = load.window_info(&key, &initial).unwrap();
      assert!(info.has_earlier);
      let follower = load.state.lock().unwrap().sessions[&key].cancel.clone();
      assert!(
        load
          .viewport(&key, &initial, &info, Seek::Before(info.event_offset))
          .is_err()
      );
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
    server.abort();
  }

  #[tokio::test]
  async fn pinned_snapshot_survives_updates_disconnect_and_reconnect() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("session.jsonl");
    const HEADER: &str = "{\"type\":\"session\",\"id\":\"session-1\",\"timestamp\":\"2026-01-01\",\"cwd\":\"/tmp\"}\n";
    const MESSAGE: &str =
      "{\"type\":\"message\",\"id\":\"one\",\"message\":{\"role\":\"user\",\"content\":\"hello\"}}\n";
    std::fs::write(&path, format!("{HEADER}{MESSAGE}")).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("tcp://{}", listener.local_addr().unwrap());
    let mut config = FeedConfig::new(vec![ProviderRoot::new(Provider::Pi, root.path().into())]);
    config.include_native = true;
    config.poll_interval = Duration::from_millis(20);
    let server = tokio::spawn(serve_listener(listener, config.clone()));
    let manager = ViewerRelay::new();
    let mut changes = manager.changes.subscribe();
    manager
      .configure(RelaySettings {
        endpoint: endpoint.clone(),
        mode: RelayMode::External,
        ..Default::default()
      })
      .unwrap();
    tokio::time::timeout(Duration::from_secs(4), async {
      while !manager.has_catalog() {
        changes.recv().await.unwrap();
      }
    })
    .await
    .unwrap();
    assert!(manager.covers(ViewerProvider::Pi));
    assert!(manager.needs_local_index());
    assert!(manager.external_catalog_covers(ViewerProvider::Pi));
    assert!(!manager.external_catalog_covers(ViewerProvider::Codex));
    assert!(
      manager.covers(ViewerProvider::Codex),
      "other providers use the embedded reader"
    );
    let locator = SessionLocator {
      version: 1,
      provider: ViewerProvider::Pi,
      session_id: "session-1".into(),
      source_path: path.clone(),
    };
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
    server.abort();
    let _ = server.await;
    assert!(Arc::ptr_eq(&latest, &manager.load(&locator).unwrap()));
    let listener = tokio::net::TcpListener::bind(endpoint.trim_start_matches("tcp://"))
      .await
      .unwrap();
    let server = tokio::spawn(serve_listener(listener, config));
    manager
      .configure(RelaySettings {
        endpoint: endpoint.clone(),
        mode: RelayMode::External,
        ..Default::default()
      })
      .unwrap();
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
    manager
      .configure(RelaySettings {
        endpoint,
        mode: RelayMode::Automatic,
        ..Default::default()
      })
      .unwrap();
    manager
      .configure(RelaySettings {
        endpoint: "tcp://127.0.0.1:1".into(),
        mode: RelayMode::Automatic,
        ..Default::default()
      })
      .unwrap();
    assert!(manager.covers(ViewerProvider::Pi));
    assert!(
      manager.load(&locator).is_err(),
      "different services never share cached snapshots"
    );
    server.abort();
  }

  #[tokio::test]
  async fn follow_failure_preserves_last_snapshot_and_notifies_recovery() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("session.jsonl");
    const HEADER: &str = "{\"type\":\"session\",\"id\":\"session-1\",\"timestamp\":\"2026-01-01\",\"cwd\":\"/tmp\"}\n";
    const MESSAGE: &str =
      "{\"type\":\"message\",\"id\":\"one\",\"message\":{\"role\":\"user\",\"content\":\"hello\"}}\n";
    std::fs::write(&path, format!("{HEADER}{MESSAGE}")).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("tcp://{}", listener.local_addr().unwrap());
    let mut config = FeedConfig::new(vec![ProviderRoot::new(Provider::Pi, root.path().into())]);
    config.poll_interval = Duration::from_millis(20);
    let server = tokio::spawn(serve_listener(listener, config));
    let manager = ViewerRelay::new();
    let mut changes = manager.changes.subscribe();
    manager
      .configure(RelaySettings {
        endpoint,
        mode: RelayMode::External,
        ..Default::default()
      })
      .unwrap();
    tokio::time::timeout(Duration::from_secs(4), async {
      while !manager.has_catalog() {
        changes.recv().await.unwrap();
      }
    })
    .await
    .unwrap();
    let locator = SessionLocator {
      version: 1,
      provider: ViewerProvider::Pi,
      session_id: "session-1".into(),
      source_path: path.clone(),
    };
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
    assert_eq!(manager.status().phase, "live");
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
    server.abort();
  }
}
