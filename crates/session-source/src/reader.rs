use std::{
  path::PathBuf,
  sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
  },
  time::SystemTime,
};

use tokio_util::sync::CancellationToken;
use tokn_session_core::{NormalizedRecord, Provider, SessionHeader, SessionHistoryStatus, SessionRef};
use tokn_session_opencode::{CompactRecord, OpenCodeCompactCache, OpenCodeSessionSource};

use crate::{JsonlReader as FileState, RecordOperation, SessionContext, SourceRecord};
use crate::{
  SourceEntry,
  journal::{CODEX_PAGE, History, SizedRecord, check_cancelled},
};

mod codex_page;
pub mod managed_codex;
use codex_page::{CodexEnvelope, WindowPage};
pub mod viewport;

#[cfg(test)]
mod tests;

#[derive(Clone)]
pub struct Snapshot {
  native: NativePayloads,
  pub generation: String,
  pub revision: u64,
  pub records: History,
  pub entry: SourceEntry,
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

/// One decoder per open source. Only the SQLite variant allocates a
/// normalization cache. Journal publication is shared by all variants.
enum Input {
  ManagedCodex(Box<managed_codex::Live>),
  Codex(Box<tokn_session_codex::CodexHistoryReader>),
  Pi(Option<Box<FileState>>),
  Database {
    source: OpenCodeSessionSource,
    cache: Box<OpenCodeCompactCache>,
  },
  Transcript(Option<crate::transcript::Transcript>),
}

impl Input {
  fn new(entry: &SourceEntry, native: bool, mode: ReadMode) -> Self {
    match entry.provider {
      Provider::Codex => Self::Codex(Box::new(if mode == ReadMode::Window {
        tokn_session_codex::CodexHistoryReader::new_window_with_limits(
          entry.header.path.clone(),
          native,
          tokn_session_codex::CodexHistoryLimits {
            max_snapshot_bytes: crate::MAX_MATERIALIZED_SOURCE_BYTES,
            // The previous model can be a long execution away. Look back
            // through small rows without retaining their payloads.
            max_checkpoint_bytes: 32 * 1024 * 1024,
            ..Default::default()
          },
          crate::journal::INITIAL_HISTORY_TURNS,
        )
        .with_prompt_boundaries(CODEX_PAGE)
        .with_scratch_reuse()
      } else {
        tokn_session_codex::CodexHistoryReader::new(
          entry.header.path.clone(),
          native,
          // The journal enforces its own record, index and disk limits.
          // No complete source buffer is allocated during forward scans.
          usize::MAX,
        )
      })),
      Provider::Pi => Self::Pi(None),
      Provider::OpenCode | Provider::ZCode => Self::Database {
        source: crate::providers::database(entry.provider, Some(entry.header.path.clone())),
        cache: Box::new(OpenCodeCompactCache::with_max_source_bytes(
          crate::MAX_MATERIALIZED_SOURCE_BYTES,
        )),
      },
      Provider::WorkBuddy | Provider::Dsh | Provider::Qoder | Provider::Grok => Self::Transcript(None),
    }
  }

  /// A decode can succeed before the journal rejects a transaction. Replay
  /// from the last published snapshot on retry, never from a rejected cursor.
  fn invalidate(&mut self) {
    match self {
      Self::ManagedCodex(reader) => reader.invalidate(),
      Self::Codex(reader) => reader.invalidate(),
      Self::Pi(file) => *file = None,
      Self::Database { cache, .. } => cache.invalidate(),
      Self::Transcript(cursor) => *cursor = None,
    }
  }
}

/// Move the decoder out during the read. A rejected batch must never
/// leave an advanced cursor attached to a retry.
fn read_pi(
  slot: &mut Option<Box<FileState>>,
  entry: &SourceEntry,
  root: &std::path::Path,
  native: bool,
  previous: &[Option<FileVersion>],
  current: &[Option<FileVersion>],
) -> Result<(Vec<SourceRecord>, bool), String> {
  let length = current.first().and_then(Option::as_ref).map(|v| v.length);
  if length.is_some_and(|n| n > crate::MAX_MATERIALIZED_SOURCE_BYTES as u64) {
    return Err("Pi source exceeds the size limit".into());
  }
  // FileState detects truncation and replacement. Rebuild here for an
  // equal-length rewrite, or when an unsuccessful read dropped the decoder.
  let reset = !previous.is_empty() && (slot.is_none() || previous[0].as_ref().map(|v| v.length) == length);
  let mut file = match slot.take() {
    Some(file) if !reset => file,
    _ => Box::new(FileState::for_snapshot(
      entry.header.path.clone(),
      Provider::Pi,
      native,
      root,
    )?),
  };
  let (update, replaced) = file.follow_snapshot()?;
  if !update.warnings.is_empty() {
    return Err(update.warnings.join("; "));
  }
  *slot = Some(file);
  Ok((update.records, reset || replaced))
}

pub struct SessionReader {
  input: Input,
  #[cfg(test)]
  database_reads: usize,
  presentation: PresentationSource,
  root: PathBuf,
  version: Vec<Option<FileVersion>>,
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
    let native = payloads != NativePayloads::Disabled;
    let input = Input::new(&entry, native, mode);
    Self::with_input(entry, payloads, root, cancel, mode, presentation, input)
  }

  fn with_input(
    entry: SourceEntry,
    payloads: NativePayloads,
    root: PathBuf,
    cancel: Option<CancellationToken>,
    mode: ReadMode,
    presentation: PresentationSource,
    input: Input,
  ) -> Result<Self, String> {
    check_cancelled(cancel.as_ref())?;
    let mut reader = Self {
      input,
      #[cfg(test)]
      database_reads: 0,
      presentation,
      root,
      version: Vec::new(),
      paging: Default::default(),
      opening_rows: OpeningRows::default(),
      cancel,
      snapshot: Snapshot {
        native: payloads,
        generation: generation(),
        revision: 0,
        records: History::new()?,
        entry,
        history_status: SessionHistoryStatus::Complete,
        error: None,
        event_base: 0,
        has_earlier: false,
      },
    };
    let _stage = crate::timing::stage("initial_read");
    reader.initialize(mode)?;
    Ok(reader)
  }

  pub fn poll(&mut self) -> Result<bool, String> {
    check_cancelled(self.cancel.as_ref())?;
    let result = self.poll_source();
    check_cancelled(self.cancel.as_ref())?;
    result
  }

  pub fn take_opening_rows(&mut self) -> OpeningRows {
    std::mem::take(&mut self.opening_rows)
  }

  fn poll_source(&mut self) -> Result<bool, String> {
    // Codex checks its linked segments against the reader's own lineage
    // guard. Other providers share the dependency version check.
    let entry = &self.snapshot.entry;
    let version = if matches!(self.input, Input::Codex(_) | Input::ManagedCodex(_)) {
      Vec::new()
    } else {
      let version = crate::file_version::session_versions(entry, &self.root)?;
      if version == self.version && self.snapshot.error.is_none() {
        return Ok(false);
      }
      version
    };
    self.read_version(version)
  }

  fn read_version(&mut self, version: Vec<Option<FileVersion>>) -> Result<bool, String> {
    let entry = &self.snapshot.entry;
    let native = self.snapshot.native != NativePayloads::Disabled;
    let result = match &mut self.input {
      Input::ManagedCodex(reader) => reader.poll(&mut self.snapshot, self.cancel.as_ref()),
      Input::Codex(reader) => {
        let source = tokn_session_codex::CodexSessionSource::new(Some(self.root.clone()));
        let Some(update) = reader.poll(&source)? else {
          return Ok(false);
        };
        self.commit_codex_history(update)
      }
      Input::Pi(file) => {
        let (records, reset) = read_pi(file, entry, &self.root, native, &self.version, &version)?;
        self.commit_pi(records, reset, version)
      }
      Input::Database { source, cache } => {
        #[cfg(test)]
        {
          self.database_reads += 1;
        }
        let loaded = {
          let _read = crate::timing::stage("database_read");
          source.load_session_records_compact_exact(&entry.header.id, native, cache)?
        };
        self.reconcile(
          loaded.reference,
          loaded.header,
          loaded.records,
          version,
          0,
          SessionHistoryStatus::Complete,
        )
      }
      Input::Transcript(cursor) => {
        let update = crate::transcript::Transcript::read(entry, &self.root, native, &version, cursor.take())?;
        *cursor = update.next;
        let loaded = update.batch;
        let mut header = entry.header.clone();
        header.title = loaded.reference.title.clone();
        header.preview = loaded.reference.preview.clone();
        header.cwd = loaded.reference.cwd.clone();
        header.parent_session_id = loaded.reference.parent_session_id.clone();
        self.reconcile(
          loaded.reference,
          header,
          loaded
            .records
            .into_iter()
            .map(|record| CompactRecord::Changed(Arc::new(record)))
            .collect(),
          version,
          update.first,
          loaded.history_status,
        )
      }
    };
    if result.is_err() {
      self.input.invalidate();
    }
    result
  }

  fn commit_pi(
    &mut self,
    records: Vec<SourceRecord>,
    reset: bool,
    version: Vec<Option<FileVersion>>,
  ) -> Result<bool, String> {
    if records
      .iter()
      .any(|record| record.session.session_id != self.snapshot.entry.header.id)
    {
      return Err("Session identity changed. Refresh the session list.".into());
    }
    if records.is_empty() && !reset {
      self.version = version;
      return Ok(false);
    }
    self.commit_records(&records, reset)?;
    if self.presentation == PresentationSource::Provider
      && let Some(last) = records.last()
    {
      self.snapshot.entry.header.title.clone_from(&last.session.title);
    }
    self.version = version;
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

  /// The reader is still private. A failed decode, journal write or final
  /// validation drops the whole reader, including the unpublished page.
  fn initialize(&mut self, mode: ReadMode) -> Result<(), String> {
    let Input::Codex(reader) = &mut self.input else {
      self.poll()?;
      return Ok(());
    };
    let source = tokn_session_codex::CodexSessionSource::new(Some(self.root.clone()));
    let (update, history) = if mode == ReadMode::Window {
      let mut page = WindowPage::new(&self.snapshot, self.cancel.as_ref(), OpeningRows::new());
      let update = reader.open_into(&source, &mut page)?;
      let (history, rows) = page.commit()?;
      self.opening_rows = rows;
      (update, history)
    } else {
      let mut page = WindowPage::new(&self.snapshot, self.cancel.as_ref(), ());
      let update = reader.open_into(&source, &mut page)?;
      (update, page.commit()?.0)
    };
    let base = usize::try_from(update.source_start.unwrap_or(0)).map_err(|_| "Codex history position overflow")?;
    self.snapshot.records = history;
    self.snapshot.event_base = base;
    self.snapshot.has_earlier = base > 0;
    self.snapshot.history_status = update.history_status;
    self.publish_codex(update.reference);
    Ok(())
  }

  fn commit_codex_history(&mut self, mut update: tokn_session_codex::CodexHistoryUpdate) -> Result<bool, String> {
    if update.reference.id != self.snapshot.entry.header.id {
      return Err("Session identity changed. Refresh the session list.".into());
    }
    // The provider may resolve a selected plain path to a compressed sibling.
    // Keep the selected source identity on the wire across that transition.
    update.reference.path = self.snapshot.entry.header.path.clone();
    let envelope = CodexEnvelope::new(&update.reference, self.snapshot.native);
    let records = update
      .records
      .into_iter()
      .map(|row| envelope.wrap(row))
      .collect::<Vec<_>>();
    let base = if update.reset {
      usize::try_from(update.source_start.unwrap_or(0)).map_err(|_| "Codex history position overflow")?
    } else {
      self.snapshot.event_base
    };
    self.commit_records(&records, update.reset)?;
    self.opening_rows = OpeningRows::default();
    self.snapshot.event_base = base;
    self.snapshot.has_earlier = update.source_start.is_some_and(|start| start > 0);
    if update.reset {
      self
        .snapshot
        .records
        .model_baseline
        .clone_from(&update.reference.model_baseline);
    }
    self.snapshot.history_status = update.history_status;
    self.publish_codex(update.reference);
    Ok(true)
  }

  fn publish_codex(&mut self, reference: SessionRef) {
    if self.presentation == PresentationSource::Provider {
      self.snapshot.entry.header.title = reference.title;
      self.snapshot.entry.header.preview = reference.preview;
    }
    self.snapshot.entry.header.cwd = reference.cwd;
    self.snapshot.entry.header.parent_session_id = reference.parent_session_id;
    self.snapshot.revision += 1;
    self.snapshot.error = None;
  }

  fn reconcile(
    &mut self,
    reference: SessionRef,
    mut header: SessionHeader,
    records: Vec<CompactRecord>,
    version: Vec<Option<FileVersion>>,
    first: usize,
    status: SessionHistoryStatus,
  ) -> Result<bool, String> {
    let _stage = crate::timing::stage("reconcile");
    let original_len = self.snapshot.records.len();
    if first > original_len {
      return Err("Missing committed transcript prefix".into());
    }
    let total = first + records.len();
    let mut prefix = first;
    for (position, record) in (first..original_len).zip(&records) {
      let unchanged = match record {
        CompactRecord::Reused(previous) => *previous == position,
        CompactRecord::Changed(record) => self.snapshot.records.matches(position, record)?,
      };
      if !unchanged {
        break;
      }
      prefix += 1;
    }
    #[cfg(unix)]
    let replaced = self.version.first().and_then(Option::as_ref).map(|v| v.identity)
      != version.first().and_then(Option::as_ref).map(|v| v.identity);
    #[cfg(not(unix))]
    let replaced = false;
    let edited = prefix < original_len;
    let mut reset = replaced || total < original_len || status != self.snapshot.history_status;
    if self.presentation == PresentationSource::Index {
      header.title.clone_from(&self.snapshot.entry.header.title);
      header.preview.clone_from(&self.snapshot.entry.header.preview);
    }
    let header_changed = header != self.snapshot.entry.header;
    let changed = reset || edited || total != original_len || header_changed || self.snapshot.error.is_some();
    if !changed {
      self.version = version;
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
          CompactRecord::Reused(old) => *old == position,
          CompactRecord::Changed(row) => {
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
        CompactRecord::Reused(previous) => self.snapshot.records.read(previous)?.0.record,
        CompactRecord::Changed(record) => Arc::unwrap_or_clone(record),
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
    self.version = version;
    Ok(true)
  }
}

pub use crate::file_version::{FileVersion, versions};
