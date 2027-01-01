use std::{
  collections::HashMap,
  sync::{Arc, Weak},
  time::Duration,
};

use tokio::{
  net::TcpListener,
  sync::{Mutex, OnceCell, Semaphore, watch},
};
use tokio_util::sync::CancellationToken;
use tokn_session_core::Provider;
use tokn_session_engine::RecordEdit;
use tokn_session_source::catalog::SessionCatalog;

use crate::{
  HistoryResolver,
  journal::SizedRecord,
  reader::{NativePayloads, PresentationSource, ReadMode, SessionReader, Snapshot},
  window::WindowSource,
};
use crate::{
  SourceConfig,
  protocol::*,
  subscription::{Delivery, PayloadMode},
};
use tokn_session_source::{SourceEntry, metadata::PresentationCache, watcher::SourceWatch};

struct FollowedSession {
  current: OnceCell<watch::Sender<Arc<Snapshot>>>,
  reader: OnceCell<Arc<std::sync::Mutex<SessionReader>>>,
  initialized: watch::Sender<Option<Result<(), String>>>,
  wake: watch::Sender<()>,
  cancel: CancellationToken,
  #[cfg(test)]
  polls: std::sync::atomic::AtomicUsize,
}

impl FollowedSession {
  fn snapshots(&self) -> &watch::Sender<Arc<Snapshot>> {
    self.current.get().expect("follow waits for reader initialization")
  }
}

impl Drop for FollowedSession {
  fn drop(&mut self) {
    self.cancel.cancel();
  }
}

// A burst gets one reader pass after a short quiet period, bounded so sustained
// writes still reach the viewer. Changes arriving during a poll remain pending.
const READER_QUIET_PERIOD: Duration = Duration::from_millis(16);
const READER_MAX_BATCH_AGE: Duration = Duration::from_millis(80);

async fn wait_for_reader_poll(wake: &mut watch::Receiver<()>, cancel: &CancellationToken, interval: Duration) -> bool {
  tokio::select! {
    biased;
    _ = cancel.cancelled() => return false,
    _ = tokio::time::sleep(interval) => return true,
    result = wake.changed() => if result.is_err() { return false; },
  }
  let deadline = tokio::time::Instant::now() + READER_MAX_BATCH_AGE;
  loop {
    let quiet = (tokio::time::Instant::now() + READER_QUIET_PERIOD).min(deadline);
    tokio::select! {
      biased;
      _ = cancel.cancelled() => return false,
      _ = tokio::time::sleep_until(quiet) => return true,
      result = wake.changed() => if result.is_err() { return false; },
    }
  }
}

struct DiscoveredSessions {
  read_at: std::time::Instant,
  entries: Vec<SourceEntry>,
  warnings: Vec<String>,
}

pub struct HistoryServer {
  selected: Option<SourceEntry>,
  index: Option<Arc<tokn_session_index::SessionIndex>>,
  history_resolver: Option<HistoryResolver>,
  config: SourceConfig,
  // Share the reader only with subscribers that need the same native rows.
  sessions: Mutex<HashMap<(String, NativePayloads), Weak<FollowedSession>>>,
  discovery: Mutex<Option<DiscoveredSessions>>,
  metadata: Arc<PresentationCache>,
  #[cfg(test)]
  load_gates: std::sync::Mutex<HashMap<String, Arc<tests::LoadGate>>>,
}

/// Serve independently configured local consumers. Session bodies are opened
/// for follow requests and a shared background title/preview backfill.
pub async fn serve(endpoint: &str, config: SourceConfig) -> Result<(), String> {
  let listener = TcpListener::bind(local_endpoint(endpoint)?)
    .await
    .map_err(|err| err.to_string())?;
  serve_listener(listener, config).await
}

pub async fn serve_listener(listener: TcpListener, config: SourceConfig) -> Result<(), String> {
  if config.poll_interval.is_zero() {
    return Err("Poll interval must be positive".into());
  }
  if !listener.local_addr().map_err(|e| e.to_string())?.ip().is_loopback() {
    return Err("Snapshot service listener must be loopback-only".into());
  }
  let service = HistoryServer::new(config)?;
  let connections = Arc::new(Semaphore::new(64));
  // Dropping the service future closes its client sockets as well as its
  // listener, so consumers actually reconnect after a service shutdown.
  let mut peers = tokio::task::JoinSet::new();
  loop {
    let accepted = tokio::select! {
      accepted = listener.accept() => accepted,
      _ = peers.join_next(), if !peers.is_empty() => continue,
    };
    let (mut stream, _) = accepted.map_err(|err| err.to_string())?;
    let Ok(permit) = connections.clone().try_acquire_owned() else {
      continue;
    };
    let service = service.clone();
    peers.spawn(async move {
      let _permit = permit;
      if let Err(message) = service.handle(&mut stream).await {
        let _ = tokio::time::timeout(
          Duration::from_secs(2),
          write_frame(&mut stream, &Frame::Error { message }),
        )
        .await;
      }
    });
  }
}

impl HistoryServer {
  pub fn new(config: SourceConfig) -> Result<Arc<Self>, String> {
    Self::create(config, None, None, None)
  }

  /// Only the embedded host can supply a verified native history stream.
  pub fn from_index(
    config: SourceConfig,
    index: Arc<tokn_session_index::SessionIndex>,
    lookup: Option<HistoryResolver>,
  ) -> Result<Arc<Self>, String> {
    Self::create(config, Some(index), None, lookup)
  }

  /// A caller-selected local file or database row. This is never populated
  /// from an incoming request. No discovery pass runs for a single selection.
  pub(crate) fn selected(
    entry: SourceEntry,
    root: std::path::PathBuf,
    lookup: Option<HistoryResolver>,
  ) -> Result<Arc<Self>, String> {
    let mut config = SourceConfig::new(vec![tokn_session_source::ProviderRoot::new(entry.provider, root)]);
    if lookup.is_some() {
      config.poll_interval = Duration::from_millis(250);
    }
    Self::create(config, None, Some(entry), lookup)
  }

  fn create(
    config: SourceConfig,
    index: Option<Arc<tokn_session_index::SessionIndex>>,
    selected: Option<SourceEntry>,
    history_resolver: Option<HistoryResolver>,
  ) -> Result<Arc<Self>, String> {
    if config.poll_interval.is_zero() {
      return Err("Poll interval must be positive".into());
    }
    let service = Arc::new(Self {
      index,
      selected,
      history_resolver,
      config,
      sessions: Mutex::new(HashMap::new()),
      discovery: Mutex::new(None),
      metadata: Arc::new(PresentationCache::default()),
      #[cfg(test)]
      load_gates: std::sync::Mutex::new(HashMap::new()),
    });
    let weak = Arc::downgrade(&service);
    if service.index.is_none() && service.selected.is_none() {
      tokio::spawn(async move {
        loop {
          tokio::time::sleep(Duration::from_millis(250)).await;
          let Some(service) = weak.upgrade() else {
            return;
          };
          let metadata = service.metadata.clone();
          drop(service);
          if tokio::task::spawn_blocking(move || metadata.step()).await.is_err() {
            return;
          }
        }
      });
    }
    Ok(service)
  }

  /// An explicit full refresh also invalidates discovery metadata.
  pub async fn invalidate(&self) {
    *self.discovery.lock().await = None;
    self.wake_matching(|_| true).await;
  }

  /// A watcher notification must not cause unrelated followers to read.
  /// A pending open can receive an extra wake so there is no registration gap.
  pub async fn wake_matching(&self, matches: impl Fn(&SourceEntry) -> bool) {
    for session in self.sessions.lock().await.values().filter_map(Weak::upgrade) {
      if session
        .current
        .get()
        .is_none_or(|snapshot| matches(&snapshot.borrow().entry))
      {
        session.wake.send_replace(());
      }
    }
  }

  async fn list_sources(&self) -> Result<(Vec<SourceEntry>, Vec<String>), String> {
    if let Some(entry) = &self.selected {
      return Ok((vec![entry.clone()], Vec::new()));
    }
    if let Some(index) = &self.index {
      let index = index.clone();
      let entries = tokio::task::spawn_blocking(move || crate::index::snapshot_entries(&index))
        .await
        .map_err(|error| error.to_string())??;
      return Ok((entries, Vec::new()));
    }
    let mut cached = self.discovery.lock().await;
    if let Some(found) = cached.as_ref()
      && found.read_at.elapsed() < Duration::from_secs(2)
    {
      return Ok((self.metadata.decorate(&found.entries), found.warnings.clone()));
    }
    let roots = self.config.roots.clone();
    let metadata = self.metadata.clone();
    let (entries, warnings) = tokio::task::spawn_blocking(move || {
      let mut entries = Vec::new();
      let mut warnings = Vec::new();
      for root in roots {
        // Providers are optional installations. An absent resolved root is an
        // empty source; corrupt or inaccessible existing roots still report errors.
        if matches!(std::fs::metadata(&root.path), Err(error) if error.kind() == std::io::ErrorKind::NotFound) {
          continue;
        }
        let source = root.provider;
        match SessionCatalog::list_session_headers(source, Some(root.path)) {
          Ok(headers) => {
            for header in headers {
              match SourceEntry::new(source, header) {
                Ok(entry) => entries.push(entry),
                Err(error) => warnings.push(error),
              }
            }
          }
          Err(error) => warnings.push(format!("{:?}: {error}", root.provider)),
        }
      }
      entries.sort_by(|a, b| a.key.cmp(&b.key));
      entries.dedup_by(|a, b| a.key == b.key);
      metadata.reconcile(&entries);
      (entries, warnings)
    })
    .await
    .map_err(|err| err.to_string())?;
    let result = self.metadata.decorate(&entries);
    *cached = Some(DiscoveredSessions {
      read_at: std::time::Instant::now(),
      entries,
      warnings: warnings.clone(),
    });
    Ok((result, warnings))
  }

  #[cfg(test)]
  async fn follow(self: &Arc<Self>, key: &str) -> Result<Arc<FollowedSession>, String> {
    self
      .follow_mode(key, NativePayloads::for_reader(self.config.include_native, false))
      .await
  }

  async fn follow_mode(self: &Arc<Self>, key: &str, native: NativePayloads) -> Result<Arc<FollowedSession>, String> {
    let session = {
      let mut sessions = self.sessions.lock().await;
      let reader_key = (key.to_owned(), native);
      if let Some(session) = sessions.get(&reader_key).and_then(Weak::upgrade) {
        session
      } else {
        sessions.retain(|_, value| value.strong_count() > 0);
        if sessions.len() >= 16 {
          return Err("Snapshot active-session limit reached; close an unused viewer session".into());
        }
        let session = Arc::new(FollowedSession {
          current: OnceCell::new(),
          reader: OnceCell::new(),
          initialized: watch::channel(None).0,
          wake: watch::channel(()).0,
          cancel: CancellationToken::new(),
          #[cfg(test)]
          polls: std::sync::atomic::AtomicUsize::new(0),
        });
        // Reserve this key before any I/O. The weak entry counts in-flight
        // loads toward the limit without making unused readers resident.
        sessions.insert(reader_key, Arc::downgrade(&session));
        let service = self.clone();
        let key = key.to_owned();
        let worker = Arc::downgrade(&session);
        let cancel = session.cancel.clone();
        let notify = session.wake.clone();
        let wake = notify.subscribe();
        tokio::spawn(async move {
          let result = tokio::select! {
            _ = cancel.cancelled() => return,
            result = service.initialize_reader(&key, &cancel, native, notify) => result,
          };
          let Some(session) = worker.upgrade() else {
            return;
          };
          match result {
            Ok((reader, watcher)) => {
              session
                .current
                .set(watch::channel(Arc::new(reader.snapshot.clone())).0)
                .unwrap_or_else(|_| unreachable!("one initializer per reserved session"));
              session
                .reader
                .set(Arc::new(std::sync::Mutex::new(reader)))
                .unwrap_or_else(|_| unreachable!("one initializer per reserved session"));
              session.initialized.send_replace(Some(Ok(())));
              service.follow_reader(worker, cancel, wake, watcher);
            }
            Err(error) => {
              session.initialized.send_replace(Some(Err(error)));
            }
          }
        });
        session
      }
    };
    // Every caller owns the same reservation. Cancelling one waiter leaves
    // other subscribers' initialization intact; the last drop cancels it.
    let mut initialized = session.initialized.subscribe();
    loop {
      let result = initialized.borrow_and_update().clone();
      if let Some(result) = result {
        result?;
        return Ok(session);
      }
      initialized
        .changed()
        .await
        .map_err(|_| "Snapshot reader initialization stopped")?;
    }
  }

  async fn initialize_reader(
    &self,
    key: &str,
    cancel: &CancellationToken,
    native: NativePayloads,
    notify: watch::Sender<()>,
  ) -> Result<(SessionReader, Option<SourceWatch>), String> {
    #[cfg(test)]
    {
      let gate = self.load_gates.lock().unwrap().get(key).cloned();
      if let Some(gate) = gate {
        gate.entered.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let _permit = gate.release.acquire().await.map_err(|e| e.to_string())?;
      }
    }
    let entry = if let Some(index) = &self.index {
      let index = index.clone();
      let key = key.to_owned();
      tokio::task::spawn_blocking(move || crate::index::snapshot_entry_for_key(&index, &key))
        .await
        .map_err(|e| e.to_string())??
    } else {
      let (entries, _) = self.list_sources().await?;
      entries.into_iter().find(|entry| entry.key == key)
    }
    .ok_or(if self.index.is_some() {
      "Unknown session; refresh the index"
    } else {
      "Unknown snapshot session; refresh the session list"
    })?;
    let root = self
      .config
      .roots
      .iter()
      .find(|root| root.provider == entry.provider && entry.header.path.starts_with(&root.path))
      .map(|root| root.path.clone());
    let root = match root {
      Some(root) => root,
      // A managed or explicitly selected file can sit outside all default
      // discovery roots. Its lineage belongs to its own directory.
      None if self.config.roots.iter().any(|r| r.provider == entry.provider) => entry.root()?,
      None => return Err("Snapshot provider is no longer configured".into()),
    };
    let cancel = cancel.clone();
    let indexed = self.index.is_some();
    let watch_source = self.selected.is_some();
    let lookup = self.history_resolver.clone();
    tokio::task::spawn_blocking(move || {
      if indexed || watch_source {
        let presentation = if indexed {
          PresentationSource::Index
        } else {
          PresentationSource::Provider
        };
        return SessionReader::open_watched(entry, native, root, cancel, notify, presentation, lookup.as_ref());
      }
      let reader = SessionReader::open(
        entry,
        native,
        root,
        Some(cancel),
        ReadMode::Window,
        PresentationSource::Provider,
      )?;
      Ok((reader, None))
    })
    .await
    .map_err(|e| e.to_string())?
  }

  fn follow_reader(
    &self,
    worker: Weak<FollowedSession>,
    cancel: CancellationToken,
    mut wake: watch::Receiver<()>,
    mut watcher: Option<SourceWatch>,
  ) {
    let interval = self.config.poll_interval;
    let metadata = self.metadata.clone();
    let index = self.index.clone();
    let lookup = self.history_resolver.clone();
    tokio::spawn(async move {
      loop {
        if !wait_for_reader_poll(&mut wake, &cancel, interval).await {
          break;
        }
        #[cfg(test)]
        if let Some(worker) = worker.upgrade() {
          worker.polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        let Some(session) = worker.upgrade() else {
          break;
        };
        let reader = session.reader.get().unwrap().clone();
        let notify = session.wake.clone();
        drop(session);
        let lookup = lookup.clone();
        let metadata = metadata.clone();
        let index = index.clone();
        let publisher = worker.clone();
        let result = tokio::task::spawn_blocking(move || {
          let mut reader = reader.lock().map_err(|_| "Session reader lock poisoned".to_string())?;
          let reader = &mut *reader;
          let result = (|| {
            if let Some(lookup) = &lookup {
              if reader.reselect(lookup, notify.clone(), &mut watcher)? {
                return Ok(true);
              }
              let polled = poll_reader(reader, index.as_deref(), &metadata);
              // A close can race an in-flight read. Recover only if the
              // exact owner changed, never by ignoring a native read error.
              if polled.is_err() && reader.reselect(lookup, notify, &mut watcher)? {
                return Ok(true);
              }
              return polled;
            }
            poll_reader(reader, index.as_deref(), &metadata)
          })();
          if let Err(error) = &result {
            reader.snapshot.error = Some(error.clone());
          }
          if (result.is_err() || result.as_ref().is_ok_and(|changed| *changed))
            && let Some(publisher) = publisher.upgrade()
          {
            // Publish in journal commit order.
            publisher.snapshots().send_replace(Arc::new(reader.snapshot.clone()));
          }
          result.map(|_| watcher)
        })
        .await;
        let Some(worker) = worker.upgrade() else {
          break;
        };
        match result {
          Ok(Ok(next)) => watcher = next,
          Ok(Err(_)) => break,
          Err(error) => {
            let mut failed = worker.snapshots().borrow().as_ref().clone();
            failed.error = Some(format!("Snapshot session reader stopped: {error}"));
            worker.snapshots().send_replace(Arc::new(failed));
            break;
          }
        }
      }
    });
  }

  pub async fn handle(
    self: &Arc<Self>,
    stream: &mut (impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send),
  ) -> Result<(), String> {
    let request: Request = tokio::time::timeout(Duration::from_secs(10), read_frame(stream))
      .await
      .map_err(|_| "Snapshot request timed out")??;
    if request.version != PROTOCOL_VERSION {
      return Err("Unsupported snapshot protocol version".into());
    }
    self
      .respond(request.action, &mut Output::Socket(stream), PayloadMode::Complete)
      .await
  }

  pub(crate) async fn respond(
    self: &Arc<Self>,
    action: Action,
    stream: &mut Output<'_>,
    mode: PayloadMode,
  ) -> Result<(), String> {
    let mut providers = Vec::new();
    for root in &self.config.roots {
      if !providers.contains(&root.provider) {
        providers.push(root.provider);
      }
    }
    send(
      stream,
      Frame::Hello {
        version: PROTOCOL_VERSION,
        native: self.config.include_native,
        providers,
      },
    )
    .await?;
    match action {
      Action::Catalog => {
        let (entries, warnings) = self.list_sources().await?;
        for entry in entries {
          send(stream, Frame::Header { entry }).await?;
        }
        send(stream, Frame::CatalogEnd { warnings }).await
      }
      Action::ReadWindow {
        session_key,
        generation,
        seek,
      } => {
        let session = self
          .follow_mode(
            &session_key,
            NativePayloads::for_reader(self.config.include_native, false),
          )
          .await?;
        let reader = session.reader.get().unwrap().clone();
        let (snapshot, selection) = tokio::task::spawn_blocking(move || {
          let mut reader = reader.lock().map_err(|_| "Session reader lock poisoned")?;
          let snapshot = reader.snapshot.clone();
          if snapshot.generation != generation {
            return Err("History changed while paging".to_owned());
          }
          let selection = reader.select_pages(&snapshot.records, None, seek)?;
          Ok((snapshot, selection))
        })
        .await
        .map_err(|e| e.to_string())??;
        send(
          stream,
          Frame::Page {
            anchor: selection.anchor,
            next: selection.next,
          },
        )
        .await?;
        send(
          stream,
          Frame::Begin {
            generation: snapshot.generation.clone(),
            revision: snapshot.revision.to_string(),
            reset: true,
            history_status: snapshot.history_status,
            header: snapshot.entry.header,
          },
        )
        .await?;
        send(
          stream,
          Frame::Window {
            event_offset: selection.start,
            model_baseline: selection.pages[0].history.model_before(selection.pages[0].offset),
            has_earlier: selection.has_earlier,
          },
        )
        .await?;
        // Journal handles stay private. A socket reader receives the exact
        // observations in this range, including any enabled native records.
        for page in selection.pages {
          let mut position = page.history.record_at_event(page.offset);
          let end = page.history.record_at_event(page.offset + page.records.event_count());
          while position < end {
            let history = page.history.clone();
            let rows = tokio::task::spawn_blocking(move || history.read_batch_until(position, end))
              .await
              .map_err(|e| e.to_string())??;
            position += rows.len();
            for row in rows {
              send_record(stream, row, page.offset, RecordEdit::Append).await?;
            }
          }
        }
        send(
          stream,
          Frame::Commit {
            generation: snapshot.generation,
            revision: snapshot.revision.to_string(),
          },
        )
        .await
      }
      Action::Follow { session_key } => {
        let display_only = mode == PayloadMode::Compact;
        let native = NativePayloads::for_reader(self.config.include_native, display_only);
        let session = self.follow_mode(&session_key, native).await?;
        let reader = session.reader.get().unwrap().clone();
        // Consume the compact opening batch exactly once, and only if a poll
        // has not advanced the journal by the time delivery starts.
        let mut opening = tokio::task::spawn_blocking(move || {
          let mut reader = reader.lock().map_err(|_| "Session reader lock poisoned")?;
          let rows = reader.take_opening_rows();
          Ok::<_, String>((display_only && !rows.is_empty()).then_some((reader.snapshot.revision, rows)))
        })
        .await
        .map_err(|e| e.to_string())??;
        let mut changes = session.snapshots().subscribe();
        let mut previous_generation = String::new();
        let mut previous_length = 0;
        let mut previous_revision = 0;
        let mut first_record = 0;
        let mut event_offset: usize = 0;
        let mut base = 0;
        loop {
          let snapshot = changes.borrow_and_update().clone();
          if let Some(error) = &snapshot.error {
            return Err(error.clone());
          }
          let generation_changed = previous_generation != snapshot.generation;
          let previous_offset = event_offset;
          let previous_base = base;
          base = snapshot.event_base;
          event_offset = base
            + if generation_changed {
              snapshot.records.tail_start()
            } else {
              snapshot.records.live_start(previous_offset.saturating_sub(base))
            };
          let local_offset = event_offset.saturating_sub(base);
          let reset = generation_changed || event_offset != previous_offset || base != previous_base;
          send(
            stream,
            Frame::Begin {
              generation: snapshot.generation.clone(),
              revision: snapshot.revision.to_string(),
              reset,
              history_status: snapshot.history_status,
              header: snapshot.entry.header.clone(),
            },
          )
          .await?;
          {
            let mut delivery = Delivery::new(
              Frame::Window {
                model_baseline: snapshot.records.model_before(local_offset),
                event_offset,
                has_earlier: snapshot.has_earlier || local_offset > 0,
              },
              0,
            );
            if display_only {
              delivery.source = Some(Box::new(WindowSource {
                history_source: snapshot.history_source,
                history: snapshot.records.clone(),
                offset: local_offset,
                include_native: self.config.include_native,
                reader: Arc::downgrade(session.reader.get().unwrap()),
                compact_codex: snapshot.entry.provider == Provider::Codex,
              }));
            }
            send_delivery(stream, delivery).await?;
          }
          if reset {
            first_record = snapshot.records.record_at_event(local_offset);
          } else {
            for index in snapshot.records.replacements_after(previous_revision) {
              if index < first_record || index >= previous_length {
                continue;
              }
              let history = snapshot.records.clone();
              let row = tokio::task::spawn_blocking(move || history.read_sized(index))
                .await
                .map_err(|e| e.to_string())??;
              send_record(
                stream,
                row,
                local_offset,
                RecordEdit::Replace {
                  position: index - first_record,
                },
              )
              .await?;
            }
          }
          let mut position = if reset { first_record } else { previous_length };
          let end = snapshot.records.len();
          if let Some((revision, mut rows)) = opening.take()
            && reset
            && revision == snapshot.revision
            && position < end.min(rows.len())
          {
            rows.truncate(end);
            rows.drain(..position);
            position += rows.len();
            send(stream, Frame::DisplayBatch { rows }).await?;
          }
          while position < end {
            let history = snapshot.records.clone();
            let records = tokio::task::spawn_blocking(move || history.read_batch_until(position, end))
              .await
              .map_err(|e| e.to_string())??;
            position += records.len();
            for row in records {
              send_record(stream, row, local_offset, RecordEdit::Append).await?;
            }
          }
          previous_revision = snapshot.revision;
          send(
            stream,
            Frame::Commit {
              generation: snapshot.generation.clone(),
              revision: snapshot.revision.to_string(),
            },
          )
          .await?;
          previous_generation = snapshot.generation.clone();
          previous_length = snapshot.records.len();
          loop {
            tokio::select! {
              result = changes.changed() => { result.map_err(|_| "Snapshot session reader stopped")?; break; }
              _ = tokio::time::sleep(Duration::from_secs(2)) => send(stream, Frame::Heartbeat).await?,
            }
          }
        }
      }
    }
  }
}

fn poll_reader(
  reader: &mut SessionReader,
  index: Option<&tokn_session_index::SessionIndex>,
  metadata: &PresentationCache,
) -> Result<bool, String> {
  let _stage = tokn_session_source::timing::stage("live_poll");
  let changed = reader.poll()?;
  let before = &reader.snapshot.entry.header;
  if let Some(index) = index {
    if let Some(entry) = crate::index::snapshot_entry_for_key(index, &reader.snapshot.entry.key)?
      && (before.title != entry.header.title || before.preview != entry.header.preview)
    {
      let header = &mut reader.snapshot.entry.header;
      header.title = entry.header.title;
      header.preview = entry.header.preview;
      reader.snapshot.revision += 1;
      return Ok(true);
    }
    return Ok(changed);
  }
  if reader.uses_native_history() {
    return Ok(changed);
  }
  // Refresh even when a metadata-only source row produced no events.
  metadata.refresh_followed(&reader.snapshot.entry);
  // OpenCode follows already load current presentation metadata.
  // JSONL follows need their separately cached names/previews.
  if matches!(reader.snapshot.entry.provider, Provider::Codex | Provider::Pi) {
    let before = before.clone();
    metadata.apply(
      &reader.snapshot.entry.key,
      reader.snapshot.entry.provider,
      &mut reader.snapshot.entry.header,
    );
    if before != reader.snapshot.entry.header {
      reader.snapshot.revision += 1;
      return Ok(true);
    }
  }
  Ok(changed)
}

async fn send_record(
  stream: &mut Output<'_>,
  (mut record, start, bytes): SizedRecord,
  offset: usize,
  edit: RecordEdit,
) -> Result<(), String> {
  record.record.redact_native();
  if start < offset {
    let skip = (offset - start).min(record.record.events.len());
    record.record.events.drain(..skip);
  }
  send_sized(
    stream,
    Frame::Record {
      edit,
      record: Box::new(record),
    },
    bytes,
  )
  .await
}

pub(crate) enum Output<'a> {
  Socket(&'a mut (dyn tokio::io::AsyncWrite + Send + Unpin)),
  Local(tokio::sync::mpsc::Sender<Delivery>),
}

async fn send(stream: &mut Output<'_>, frame: Frame) -> Result<(), String> {
  send_sized(stream, frame, 0).await
}

async fn send_sized(stream: &mut Output<'_>, frame: Frame, bytes: usize) -> Result<(), String> {
  send_delivery(stream, Delivery::new(frame, bytes)).await
}

async fn send_delivery(stream: &mut Output<'_>, delivery: Delivery) -> Result<(), String> {
  // Embedded readers already validated and charged the journal encoding.
  // Move the typed value through a bounded channel, without a JSON round trip.
  tokio::time::timeout(Duration::from_secs(10), async {
    match stream {
      Output::Socket(writer) => write_frame(writer, &delivery.frame).await,
      Output::Local(sender) => sender
        .send(delivery)
        .await
        .map_err(|_| "Session reader closed".to_owned()),
    }
  })
  .await
  .map_err(|_| "Snapshot subscriber is too slow; reconnect for a fresh snapshot")?
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::subscription::{Connection, SessionSubscription};
  use std::sync::atomic::{AtomicUsize, Ordering};
  use tokn_session_source::ProviderRoot;

  pub(super) struct LoadGate {
    pub entered: AtomicUsize,
    pub release: Semaphore,
  }

  impl LoadGate {
    async fn wait_for_load(&self) {
      tokio::time::timeout(Duration::from_secs(2), async {
        while self.entered.load(Ordering::SeqCst) == 0 {
          tokio::task::yield_now().await;
        }
      })
      .await
      .expect("reader should start");
    }
  }

  fn gate(service: &HistoryServer, key: &str) -> Arc<LoadGate> {
    let gate = Arc::new(LoadGate {
      entered: AtomicUsize::new(0),
      release: Semaphore::new(0),
    });
    service.load_gates.lock().unwrap().insert(key.into(), gate.clone());
    gate
  }

  async fn fixture() -> (tempfile::TempDir, Arc<HistoryServer>, Vec<String>) {
    let root = tempfile::TempDir::new().unwrap();
    for id in ["slow", "fast"] {
      std::fs::write(
        root.path().join(format!("{id}.jsonl")),
        format!(
          "{{\"type\":\"session\",\"id\":\"{id}\",\"timestamp\":\"2026-01-01\",\"cwd\":\"/tmp\"}}\n\
           {{\"type\":\"message\",\"id\":\"user\",\"message\":{{\"role\":\"user\",\"content\":\"hello\"}}}}\n"
        ),
      )
      .unwrap();
    }
    let mut config = SourceConfig::new(vec![ProviderRoot::new(Provider::Pi, root.path().into())]);
    config.poll_interval = Duration::from_secs(60);
    let service = HistoryServer::new(config).unwrap();
    let (entries, _) = service.list_sources().await.unwrap();
    let keys = ["slow", "fast"]
      .iter()
      .map(|id| entries.iter().find(|entry| entry.header.id == *id).unwrap().key.clone())
      .collect();
    (root, service, keys)
  }

  async fn session_cancel(service: &HistoryServer, key: &str) -> CancellationToken {
    service.sessions.lock().await[&(key.to_owned(), NativePayloads::Disabled)]
      .upgrade()
      .unwrap()
      .cancel
      .clone()
  }

  #[tokio::test]
  async fn inspector_omits_eventless_native_bodies_without_changing_raw_subscriptions_or_offsets() {
    use serde_json::json;
    use std::io::Write;

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("rollout-inspection.jsonl");
    let prompt = |ordinal: u64| {
      json!({
        "ordinal":ordinal,"type":"event_msg","payload":{"type":"item_completed","thread_id":"inspection","turn_id":"turn",
          "item":{"type":"UserMessage","id":format!("prompt-{ordinal}"),"content":[{"type":"text","text":"hello"}]}}
      })
    };
    let duplicate = |ordinal: u64, size: usize| {
      json!({
        "ordinal":ordinal,"type":"response_item","payload":{"type":"message","role":"user",
          "content":[{"type":"input_text","text":"x".repeat(size)}]}
      })
    };
    let mut file = std::fs::File::create(&path).unwrap();
    for row in [
      json!({"ordinal":0,"type":"session_meta","payload":{"id":"inspection","history_mode":"paginated"}}),
      json!({"ordinal":1,"type":"event_msg","payload":{"type":"task_started","turn_id":"turn"}}),
      prompt(2),
      duplicate(3, 32),
    ] {
      writeln!(file, "{row}").unwrap();
    }
    let mut config = SourceConfig::new(vec![ProviderRoot::new(Provider::Codex, root.path().to_owned())]);
    config.include_native = true;
    config.poll_interval = Duration::from_secs(60);
    let service = HistoryServer::new(config).unwrap();
    let key = service.list_sources().await.unwrap().0[0].key.clone();
    let connection = Connection::Embedded(service.clone());
    let mut display = SessionSubscription::follow(&connection, &key).await.unwrap();
    let (initial, source) = display.next_display().await.unwrap();
    let source = source.unwrap();
    let mut raw = SessionSubscription::connect_from(&connection, &key).await.unwrap();
    let full = raw.next_snapshot().await.unwrap();
    let record = full.loaded.events.records().last().unwrap();
    assert_eq!(record.native, Some(&duplicate(3, 32)));
    assert!(record.range.is_empty());
    assert_eq!(
      initial.loaded.events.records().len(),
      full.loaded.events.records().len()
    );
    assert_eq!(initial.loaded.events.len(), full.loaded.events.len());
    let earlier = source.history.read(source.history.len() - 1).unwrap().0.record;
    assert_eq!(earlier.record_id, record.record_id);
    assert!(earlier.native.is_none());
    drop(raw);

    // The same record limit still applies. No Inspector can address this
    // duplicate, but it must not prevent the following prompt from arriving.
    writeln!(file, "{}", duplicate(4, MAX_NORMALIZED_RECORD_BYTES)).unwrap();
    writeln!(file, "{}", prompt(5)).unwrap();
    service.invalidate().await;
    let (later, source) = tokio::time::timeout(Duration::from_secs(10), display.next_display())
      .await
      .unwrap()
      .unwrap();
    assert_eq!(later.generation, initial.generation);
    assert_eq!(later.loaded.events.len(), initial.loaded.events.len() + 1);
    let rows = source.unwrap().history;
    assert_eq!(rows.len(), 6);
    assert!(rows.read(4).unwrap().0.record.native.is_none());
    assert_eq!(rows.read(5).unwrap().0.record.native, Some(prompt(5)));
  }

  #[tokio::test]
  async fn indexed_reader_starts_with_current_presentation_and_publishes_later_edits() {
    use crate::index::{index_catalog_source_key, index_source_key_for_path};
    use tokn_session_core::Provider as Source;
    use tokn_session_index::{SessionIndex, SessionKey, SessionMetadata, SourceReplacement, SourceState};

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("rollout-history.jsonl");
    let mut rollout = String::from(r#"{"type":"session_meta","payload":{"id":"history"}}"#);
    for turn in 0..5 {
      rollout.push_str(&format!(
        "\n{}\n{}",
        serde_json::json!({"type":"event_msg","payload":{"type":"task_started","turn_id":format!("turn-{turn}")}}),
        serde_json::json!({"type":"event_msg","payload":{"type":"user_message","message":format!("prompt {turn}")}})
      ));
    }
    std::fs::write(&path, format!("{rollout}\n")).unwrap();

    let index = Arc::new(SessionIndex::open_in_memory().unwrap());
    let provider = Source::Codex;
    index
      .replace_source(SourceReplacement::baseline(
        SourceState::new(index_catalog_source_key(provider), "ready", 0),
        Vec::new(),
      ))
      .unwrap();
    let source = index_source_key_for_path(provider, &path).unwrap();
    let key = SessionKey::new(&source.provider, &source.source_key, "history");
    let set_presentation = |title: &str, preview: &str| {
      let mut metadata = SessionMetadata::new(key.clone(), path.to_str().unwrap());
      metadata.title = Some(title.into());
      metadata.preview = Some(preview.into());
      index
        .replace_source(SourceReplacement::baseline(
          SourceState::new(source.clone(), title, 0),
          vec![metadata],
        ))
        .unwrap();
    };
    set_presentation("Indexed title", "Indexed preview");
    let mut config = SourceConfig::new(vec![ProviderRoot::new(Provider::Codex, root.path().into())]);
    config.poll_interval = Duration::from_secs(60);
    let service = HistoryServer::from_index(config, index.clone(), None).unwrap();
    let key = serde_json::to_string(&(Provider::Codex, &path, "history")).unwrap();
    let session = service.follow_mode(&key, NativePayloads::Disabled).await.unwrap();
    let mut changes = session.snapshots().subscribe();
    let cold = changes.borrow_and_update().clone();
    assert_eq!(cold.entry.header.title.as_deref(), Some("Indexed title"));
    assert_eq!(cold.entry.header.preview.as_deref(), Some("Indexed preview"));

    {
      let mut reader = session.reader.get().unwrap().lock().unwrap();
      assert!(!poll_reader(&mut reader, Some(&index), &service.metadata).unwrap());
      assert_eq!(reader.snapshot.revision, cold.revision);
    }

    set_presentation("Renamed", "Updated preview");
    session.wake.send_replace(());
    tokio::time::timeout(Duration::from_secs(3), changes.changed())
      .await
      .unwrap()
      .unwrap();
    let updated = changes.borrow_and_update().clone();
    assert_eq!(updated.generation, cold.generation);
    assert_eq!(updated.revision, cold.revision + 1);
    assert_eq!(updated.entry.header.title.as_deref(), Some("Renamed"));
    assert_eq!(updated.entry.header.preview.as_deref(), Some("Updated preview"));

    // No managed hint and the safety poll is a minute away.
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(
      file,
      "{}",
      serde_json::json!({"type":"event_msg","payload":{"type":"agent_message","message":"new answer"}})
    )
    .unwrap();
    file.flush().unwrap();
    tokio::time::timeout(Duration::from_secs(3), changes.changed())
      .await
      .expect("native append should wake the active indexed reader")
      .unwrap();
    let appended = changes.borrow_and_update().clone();
    assert_eq!(appended.generation, updated.generation);
    assert_eq!(appended.records.len(), updated.records.len() + 1);
  }

  #[tokio::test]
  async fn source_bursts_poll_only_the_changed_session_once() {
    use std::io::Write;
    let (root, service, keys) = fixture().await;
    let slow = service.follow(&keys[0]).await.unwrap();
    let fast = service.follow(&keys[1]).await.unwrap();
    let mut slow_changes = slow.snapshots().subscribe();
    let mut fast_changes = fast.snapshots().subscribe();
    for id in ["slow", "fast"] {
      let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(root.path().join(format!("{id}.jsonl")))
        .unwrap();
      writeln!(
        file,
        "{{\"type\":\"message\",\"id\":\"appended\",\"message\":{{\"role\":\"user\",\"content\":\"new prompt\"}}}}"
      )
      .unwrap();
    }
    let slow_path = root.path().join("slow.jsonl");
    for _ in 0..100 {
      service
        .wake_matching(|entry| entry.provider == Provider::Pi && entry.header.path == slow_path)
        .await;
    }
    tokio::time::timeout(Duration::from_secs(2), slow_changes.changed())
      .await
      .unwrap()
      .unwrap();
    assert_eq!(slow_changes.borrow().records.len(), 3);
    assert_eq!(
      slow.polls.load(Ordering::SeqCst),
      1,
      "a hundred hints must coalesce into one reader poll"
    );
    assert_eq!(fast.polls.load(Ordering::SeqCst), 0, "unrelated sources must not poll");
    assert_eq!(fast_changes.borrow().records.len(), 2);

    service.wake_matching(|entry| entry.header.id == "fast").await;
    tokio::time::timeout(Duration::from_secs(2), fast_changes.changed())
      .await
      .unwrap()
      .unwrap();
    assert_eq!(fast_changes.borrow().records.len(), 3);
    assert_eq!(fast.polls.load(Ordering::SeqCst), 1);
  }

  #[tokio::test(start_paused = true)]
  async fn sustained_reader_hints_cannot_postpone_a_poll_indefinitely() {
    let (sender, mut receiver) = watch::channel(());
    let producer = tokio::spawn(async move {
      loop {
        sender.send_replace(());
        tokio::time::sleep(Duration::from_millis(10)).await;
      }
    });
    let started = tokio::time::Instant::now();
    assert!(wait_for_reader_poll(&mut receiver, &CancellationToken::new(), Duration::from_secs(60)).await);
    assert_eq!(started.elapsed(), READER_MAX_BATCH_AGE);
    producer.abort();
  }

  #[tokio::test]
  async fn unrelated_session_loads_do_not_wait_for_a_slow_initializer() {
    let (_root, service, keys) = fixture().await;
    let slow = gate(&service, &keys[0]);
    let loader = service.clone();
    let key = keys[0].clone();
    let pending = tokio::spawn(async move { loader.follow(&key).await });
    slow.wait_for_load().await;

    let fast = tokio::time::timeout(Duration::from_secs(2), service.follow(&keys[1]))
      .await
      .expect("unrelated session must not wait for the slow reader")
      .unwrap();
    assert_eq!(fast.snapshots().borrow().entry.header.id, "fast");
    assert_eq!(slow.entered.load(Ordering::SeqCst), 1);
    pending.abort();
    let _ = pending.await;
  }

  #[tokio::test]
  async fn same_session_load_is_shared_when_one_initial_waiter_is_cancelled() {
    let (_root, service, keys) = fixture().await;
    let slow = gate(&service, &keys[0]);
    let loader = service.clone();
    let key = keys[0].clone();
    let first = tokio::spawn(async move { loader.follow(&key).await });
    slow.wait_for_load().await;
    let cancel = session_cancel(&service, &keys[0]).await;
    let loader = service.clone();
    let key = keys[0].clone();
    let second = tokio::spawn(async move { loader.follow(&key).await });
    tokio::time::timeout(Duration::from_secs(2), async {
      while service.sessions.lock().await[&(keys[0].clone(), NativePayloads::Disabled)].strong_count() < 2 {
        tokio::task::yield_now().await;
      }
    })
    .await
    .unwrap();
    first.abort();
    let _ = first.await;
    assert!(!cancel.is_cancelled(), "remaining waiter must keep its initializer");
    assert_eq!(slow.entered.load(Ordering::SeqCst), 1);

    slow.release.add_permits(1);
    let loaded = tokio::time::timeout(Duration::from_secs(2), second)
      .await
      .unwrap()
      .unwrap()
      .unwrap();
    let shared = service.follow(&keys[0]).await.unwrap();
    assert!(Arc::ptr_eq(&loaded, &shared));
    assert_eq!(slow.entered.load(Ordering::SeqCst), 1);
  }

  #[tokio::test]
  async fn dropping_embedded_subscription_cancels_its_queued_initial_load() {
    let (_root, service, keys) = fixture().await;
    let slow = gate(&service, &keys[0]);
    let connection = Connection::Embedded(service.clone());
    let client = SessionSubscription::connect_from(&connection, &keys[0]).await.unwrap();
    slow.wait_for_load().await;
    let cancel = session_cancel(&service, &keys[0]).await;
    drop(client);
    tokio::time::timeout(Duration::from_secs(2), cancel.cancelled())
      .await
      .expect("client drop must release the handler and cancel the reader");
    assert!(
      service.sessions.lock().await[&(keys[0].clone(), NativePayloads::Disabled)]
        .upgrade()
        .is_none()
    );

    let mut fast = SessionSubscription::connect_from(&connection, &keys[1]).await.unwrap();
    let loaded = tokio::time::timeout(Duration::from_secs(2), fast.next_snapshot())
      .await
      .expect("explicit follow should remain responsive")
      .unwrap();
    assert_eq!(loaded.loaded.reference.id, "fast");
  }

  #[tokio::test]
  async fn pending_initializers_count_toward_the_limit_and_release_on_drop() {
    let (_root, service, _) = fixture().await;
    let mut pending = Vec::new();
    for id in 0..16 {
      let key = format!("blocked-{id}");
      let blocked = gate(&service, &key);
      let loader = service.clone();
      pending.push(tokio::spawn(async move { loader.follow(&key).await }));
      blocked.wait_for_load().await;
    }
    assert!(
      service
        .follow("overflow")
        .await
        .err()
        .unwrap()
        .contains("active-session limit")
    );
    let cancel = session_cancel(&service, "blocked-0").await;
    pending.remove(0).abort();
    tokio::time::timeout(Duration::from_secs(2), cancel.cancelled())
      .await
      .unwrap();
    let replacement = gate(&service, "replacement");
    let loader = service.clone();
    pending.push(tokio::spawn(async move { loader.follow("replacement").await }));
    replacement.wait_for_load().await;
    assert_eq!(service.sessions.lock().await.len(), 16);
    for task in pending {
      task.abort();
      let _ = task.await;
    }
  }
}
