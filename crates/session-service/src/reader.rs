//! Turn provider checkpoints into committed, generation-scoped journals.
//! Physical reads and cursor reconciliation belong to session-source.
use std::{
  path::PathBuf,
  sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
  },
  time::SystemTime,
};

use crate::journal::{History, SizedRecord, WORK_PAGE};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tokn_session_core::{NormalizedRecord, Provider, SessionHistoryStatus, SessionRef, SnapshotRecord};
use tokn_session_source::{
  RecordOperation, SessionContext, SourceEntry, SourceRecord,
  identity::SessionLocator,
  native::HistoryHandle,
  reader::{SnapshotUpdate, SourceReader, Update, check_cancelled},
  watcher::SourceWatch,
};

mod page;
use page::WindowPage;
pub mod viewport;

#[cfg(test)]
mod native_tests;
#[cfg(test)]
mod tests;

#[derive(Clone)]
pub struct Snapshot {
  native: NativePayloads,
  pub generation: String,
  pub revision: u64,
  pub records: History,
  pub entry: SourceEntry,
  pub history_source: crate::model::HistorySource,
  pub history_status: SessionHistoryStatus,
  pub error: Option<String>,
  /// Opaque generation-scoped anchor, not a count of omitted events.
  pub event_base: usize,
  pub has_earlier: bool,
}

/// The opening transaction moves its compact records directly to one local reader.
pub type OpeningRows = Vec<(NormalizedRecord, usize)>;

fn generation() -> String {
  static COUNTER: AtomicU64 = AtomicU64::new(0);
  format!(
    "{}-{}-{}",
    std::process::id(),
    SystemTime::now()
      .duration_since(SystemTime::UNIX_EPOCH)
      .unwrap_or_default()
      .as_nanos(),
    COUNTER.fetch_add(1, Ordering::Relaxed)
  )
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PresentationSource {
  Provider,
  Index,
}

/// Inspector can only address a native payload through a displayed event.
/// A raw subscriber can also address the records with no events.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum NativePayloads {
  Disabled,
  Records,
  Inspector,
}

impl NativePayloads {
  pub fn for_reader(enabled: bool, display_only: bool) -> Self {
    match (enabled, display_only) {
      (false, _) => Self::Disabled,
      (true, false) => Self::Records,
      (true, true) => Self::Inspector,
    }
  }
}

/// A normal open builds the live edge and backwards seek points. Reports
/// spool the entire sequence so they can visit it once in source order.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReadMode {
  Window,
  Report,
}

/// Host-supplied, passive lookup. None explicitly selects local storage.
/// A failed lookup must never be treated as permission to switch histories.
pub type HistoryResolver = Arc<dyn Fn(&SessionLocator) -> Result<Option<HistoryHandle>, String> + Send + Sync>;

fn resolve(entry: &SourceEntry, resolver: Option<&HistoryResolver>) -> Result<Option<HistoryHandle>, String> {
  let Some(resolve) = resolver else { return Ok(None) };
  let locator = entry.locator();
  let handle = resolve(&locator)?;
  if handle.as_ref().is_some_and(|h| h.locator() != &locator) {
    return Err("Native history does not match the selected session".into());
  }
  Ok(handle)
}

pub struct SessionReader {
  input: SourceReader,
  #[cfg(test)]
  database_reads: usize,
  presentation: PresentationSource,
  root: PathBuf,
  paging: viewport::Bookmarks,
  // Single-use transfer, never part of a snapshot. A subsequent publish
  // invalidates the page before any subscriber can take stale rows.
  opening_rows: OpeningRows,
  cancel: Option<CancellationToken>,
  pub snapshot: Snapshot,
}

impl SessionReader {
  #[cfg(test)]
  pub fn new(entry: SourceEntry, native: bool, root: PathBuf) -> Result<Self, String> {
    Self::open(
      entry,
      NativePayloads::for_reader(native, false),
      root,
      None,
      ReadMode::Report,
      PresentationSource::Provider,
    )
  }

  pub fn open(
    entry: SourceEntry,
    payloads: NativePayloads,
    root: PathBuf,
    cancel: Option<CancellationToken>,
    mode: ReadMode,
    presentation: PresentationSource,
  ) -> Result<Self, String> {
    Self::with_source(entry, payloads, root, cancel, mode, presentation, None)
  }

  pub fn open_report(entry: SourceEntry, root: PathBuf, resolver: Option<&HistoryResolver>) -> Result<Self, String> {
    let handle = resolve(&entry, resolver)?;
    Self::with_source(
      entry,
      NativePayloads::Disabled,
      root,
      None,
      ReadMode::Report,
      PresentationSource::Provider,
      handle,
    )
  }

  pub fn uses_native_history(&self) -> bool {
    self.snapshot.history_source == crate::model::HistorySource::Native
  }

  pub fn open_watched(
    entry: SourceEntry,
    payloads: NativePayloads,
    root: PathBuf,
    cancel: CancellationToken,
    notify: watch::Sender<()>,
    presentation: PresentationSource,
    resolver: Option<&HistoryResolver>,
  ) -> Result<(Self, Option<SourceWatch>), String> {
    let handle = resolve(&entry, resolver)?;
    let watcher = watch_history(&entry, handle.as_ref(), notify);
    let reader = Self::with_source(
      entry,
      payloads,
      root,
      Some(cancel),
      ReadMode::Window,
      presentation,
      handle,
    )?;
    Ok((reader, watcher))
  }

  /// Install a fresh watcher before opening the replacement source. Publish
  /// neither a mixed baseline nor an advanced cursor if the open fails.
  pub fn reselect(
    &mut self,
    resolver: &HistoryResolver,
    notify: watch::Sender<()>,
    watcher: &mut Option<SourceWatch>,
  ) -> Result<bool, String> {
    let entry = &self.snapshot.entry;
    let handle = resolve(entry, Some(resolver))?;
    match (self.input.handle(), &handle) {
      (Some(old), Some(next)) if old.changes().same_channel(&next.changes()) => return Ok(false),
      (None, None) => return Ok(false),
      _ => {}
    }
    let next = watch_history(entry, handle.as_ref(), notify);
    *self = Self::with_source(
      entry.clone(),
      self.snapshot.native,
      self.root.clone(),
      self.cancel.clone(),
      ReadMode::Window,
      self.presentation,
      handle,
    )?;
    *watcher = next;
    Ok(true)
  }

  fn with_source(
    entry: SourceEntry,
    payloads: NativePayloads,
    root: PathBuf,
    cancel: Option<CancellationToken>,
    mode: ReadMode,
    presentation: PresentationSource,
    handle: Option<HistoryHandle>,
  ) -> Result<Self, String> {
    check_cancelled(cancel.as_ref())?;
    let history_source = if handle.is_some() {
      crate::model::HistorySource::Native
    } else {
      crate::model::HistorySource::Storage
    };
    let input = SourceReader::new(
      &entry,
      root.clone(),
      payloads != NativePayloads::Disabled,
      (mode == ReadMode::Window).then_some(WORK_PAGE),
      handle,
    )?;
    let mut reader = Self {
      input,
      #[cfg(test)]
      database_reads: 0,
      presentation,
      root,
      paging: Default::default(),
      opening_rows: OpeningRows::default(),
      cancel,
      snapshot: Snapshot {
        native: payloads,
        generation: generation(),
        revision: 0,
        records: History::new()?,
        entry,
        history_source,
        history_status: SessionHistoryStatus::Complete,
        error: None,
        event_base: 0,
        has_earlier: false,
      },
    };
    let _stage = tokn_session_source::timing::stage("initial_read");
    if mode == ReadMode::Window && reader.snapshot.entry.provider == Provider::Codex && !reader.uses_native_history() {
      reader.advance(false, OpeningRows::new())?;
    } else {
      reader.poll()?;
    }
    Ok(reader)
  }

  pub fn take_opening_rows(&mut self) -> OpeningRows {
    std::mem::take(&mut self.opening_rows)
  }

  pub fn poll(&mut self) -> Result<bool, String> {
    self.advance(self.snapshot.error.is_some(), ())
  }

  fn advance<T: page::PageOutput>(&mut self, force: bool, output: T) -> Result<bool, String> {
    let mut page = WindowPage::new(&self.snapshot, self.cancel.as_ref(), output);
    let update = self
      .input
      .poll(&self.snapshot.entry, force, self.cancel.as_ref(), &mut page)?;
    // The physical checkpoint advanced. A failed journal commit must discard it.
    let result = if let Err(error) = check_cancelled(self.cancel.as_ref()) {
      Err(error)
    } else {
      match update {
        Update::Unchanged => Ok(false),
        Update::Append { records, reset } => self.commit_append(records, reset),
        Update::Reconcile(batch) => {
          #[cfg(test)]
          {
            self.database_reads += 1;
          }
          self.reconcile(*batch)
        }
        Update::Streamed {
          reference,
          status,
          reset,
          origin,
        } => page.commit().map(|(records, output)| {
          self.opening_rows = output.opening_rows();
          if reset || self.snapshot.revision == 0 {
            if self.snapshot.revision != 0 {
              self.snapshot.generation = generation();
            }
            // Native pages can have an opaque predecessor count. Reserve
            // positions for backfill within this generation only.
            self.snapshot.event_base = origin.unwrap_or(1 << 30);
          }
          self.snapshot.has_earlier = origin != Some(0);
          self.snapshot.records = records;
          self.snapshot.history_status = status;
          self.publish(*reference);
          true
        }),
      }
    };
    if result.is_err() {
      self.input.invalidate();
    }
    result
  }

  fn commit_append(&mut self, records: Vec<SourceRecord>, reset: bool) -> Result<bool, String> {
    if records
      .iter()
      .any(|record| record.session.session_id != self.snapshot.entry.header.id)
    {
      return Err("Session identity changed. Refresh the session list.".into());
    }
    if records.is_empty() && !reset {
      return Ok(false);
    }
    self.commit_records(&records, reset)?;
    if self.presentation == PresentationSource::Provider
      && let Some(last) = records.last()
    {
      self.snapshot.entry.header.title.clone_from(&last.session.title);
    }
    self.snapshot.revision += 1;
    self.snapshot.error = None;
    Ok(true)
  }

  fn commit_records(&mut self, records: &[SourceRecord], reset: bool) -> Result<(), String> {
    let mut history = if reset {
      History::new()?
    } else {
      self.snapshot.records.clone()
    };
    history.append_cancellable(records, self.cancel.as_ref())?;
    self.snapshot.records = history;
    if reset {
      self.snapshot.generation = generation();
    }
    Ok(())
  }

  fn publish(&mut self, reference: SessionRef) {
    if self.presentation == PresentationSource::Provider {
      self.snapshot.entry.header.title = reference.title;
      self.snapshot.entry.header.preview = reference.preview;
    }
    self.snapshot.entry.header.cwd = reference.cwd;
    self.snapshot.entry.header.parent_session_id = reference.parent_session_id;
    self.snapshot.revision += 1;
    self.snapshot.error = None;
  }

  fn reconcile(&mut self, batch: SnapshotUpdate) -> Result<bool, String> {
    let _stage = tokn_session_source::timing::stage("reconcile");
    let SnapshotUpdate {
      reference,
      mut header,
      records,
      replaced,
      first,
      status,
    } = batch;
    let selected = &self.snapshot.entry.header;
    if reference.id != selected.id || header.id != selected.id || header.path != selected.path {
      return Err("Session identity changed. Refresh the session list.".into());
    }
    let original_len = self.snapshot.records.len();
    if first > original_len {
      return Err("Missing committed transcript prefix".into());
    }
    let total = first + records.len();
    let mut prefix = first;
    for (position, record) in (first..original_len).zip(&records) {
      let unchanged = match record {
        SnapshotRecord::Reused(previous) => *previous == position,
        SnapshotRecord::Changed(record) => self.snapshot.records.matches(position, record)?,
      };
      if !unchanged {
        break;
      }
      prefix += 1;
    }
    let edited = prefix < original_len;
    let mut reset = replaced || total < original_len || status != self.snapshot.history_status;
    if self.presentation == PresentationSource::Index {
      header.title.clone_from(&self.snapshot.entry.header.title);
      header.preview.clone_from(&self.snapshot.entry.header.preview);
    }
    let header_changed = header != self.snapshot.entry.header;
    let changed = reset || edited || total != original_len || header_changed || self.snapshot.error.is_some();
    if !changed {
      return Ok(false);
    }
    let context = SessionContext::from_session_ref(self.snapshot.entry.provider, &reference);
    let envelope = |record| SourceRecord {
      path: reference.path.clone(),
      topic: format!("{}.{}", context.provider.as_str(), context.session_id),
      session: context.clone(),
      operation: RecordOperation::Upsert,
      record,
    };
    let mut staged = self.snapshot.records.clone();
    if edited && !reset {
      for (position, record) in (first..original_len).zip(&records).skip(prefix - first) {
        check_cancelled(self.cancel.as_ref())?;
        let compatible = match record {
          SnapshotRecord::Reused(old) => *old == position,
          SnapshotRecord::Changed(row) => {
            staged.matches(position, row)?
              || staged.replace(position, &envelope(row.as_ref().clone()), self.snapshot.revision + 1)?
          }
        };
        if !compatible {
          reset = true;
          break;
        }
      }
    }
    if reset {
      staged = History::new()?;
      // Structural edits require a new generation. Stream the sealed prefix
      // from the committed journal without retaining it or decoding the file.
      for index in 0..first {
        check_cancelled(self.cancel.as_ref())?;
        let record = self.snapshot.records.read(index)?.0;
        staged.append_cancellable(&[record], self.cancel.as_ref())?;
      }
    }
    let start = if reset { 0 } else { original_len - first };
    let mut additions = Vec::with_capacity(records.len() - start);
    for record in records.into_iter().skip(start) {
      let normalized = match record {
        SnapshotRecord::Reused(previous) => self.snapshot.records.read(previous)?.0.record,
        SnapshotRecord::Changed(record) => Arc::unwrap_or_clone(record),
      };
      additions.push(envelope(normalized));
    }
    staged.append_cancellable(&additions, self.cancel.as_ref())?;
    if reset {
      self.snapshot.generation = generation();
    }
    self.snapshot.records = staged;
    self.snapshot.entry.header = header;
    self.snapshot.history_status = status;
    self.snapshot.revision += 1;
    self.snapshot.error = None;
    Ok(true)
  }
}

fn watch_history(
  entry: &SourceEntry,
  handle: Option<&HistoryHandle>,
  notify: watch::Sender<()>,
) -> Option<SourceWatch> {
  match handle {
    Some(history) => Some(SourceWatch::native(history.changes(), notify)),
    None => SourceWatch::start(entry, notify),
  }
}
