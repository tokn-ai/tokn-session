//! A cursor decodes one physical source. It owns the checkpoint, never a
//! journal, an engine revision or a client window. The caller stages each
//! change and invalidates the checkpoint if committing it fails.
use crate::{
  JsonlReader as FileState, SourceEntry, SourceRecord,
  file_version::FileVersion,
  native::{Change, HistoryHandle, NativeReader, RecordVisitor},
};
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, sync::Arc};
use tokio_util::sync::CancellationToken;
use tokn_session_core::{NormalizedRecord, Provider, SessionHeader, SessionHistoryStatus, SessionRef, SnapshotRecord};
use tokn_session_opencode::{OpenCodeCompactCache, OpenCodeSessionSource};

/// Requested suffix and soft limits for a long execution without prompts.
/// The decoder may widen the range to preserve complete dependencies.
#[derive(Clone, Copy)]
pub struct PageTarget {
  pub turns: usize,
  pub decoded_bytes: u64,
  pub records: u64,
}

pub fn check_cancelled(cancel: Option<&CancellationToken>) -> Result<(), String> {
  if cancel.is_some_and(CancellationToken::is_cancelled) {
    Err("Session snapshot read cancelled".into())
  } else {
    Ok(())
  }
}

/// Physical bookmarks stay private to the source. The service stores and
/// compares them without interpreting provider paths, positions or cursors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Boundary(Position);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum Position {
  File(tokn_session_codex::CodexHistoryBoundary),
  Native(Option<String>, Option<[u8; 32]>),
}

impl Boundary {
  pub fn is_start(&self) -> bool {
    match &self.0 {
      Position::File(position) => position.is_start(),
      Position::Native(cursor, _) => cursor.is_none(),
    }
  }
  pub fn page_limited(&self) -> bool {
    match &self.0 {
      Position::File(position) => position.page_limited(),
      Position::Native(..) => true,
    }
  }
}

/// A source may restart a page when it discovers an earlier dependency.
/// Only publish the last successful begin and its complete sequence of rows.
pub trait RecordSink {
  fn needs_empty_native(&self) -> bool;
  fn begin(&mut self, reference: &SessionRef, reset: bool) -> Result<(), String>;
  fn push(&mut self, record: NormalizedRecord, source_bytes: usize) -> Result<(), String>;
}

struct FilePage<'a>(&'a mut dyn RecordSink);
impl tokn_session_codex::CodexHistoryPage for FilePage<'_> {
  fn needs_empty_native(&self) -> bool {
    self.0.needs_empty_native()
  }
  fn begin(&mut self, reference: &SessionRef) -> Result<(), String> {
    self.0.begin(reference, true)
  }
  fn push_record(&mut self, row: NormalizedRecord, bytes: usize) -> Result<(), String> {
    self.0.push(row, bytes)
  }
}
struct NativePage<'a> {
  sink: &'a mut dyn RecordSink,
  reference: &'a SessionRef,
}
impl RecordVisitor for NativePage<'_> {
  fn begin(&mut self, reset: bool) -> Result<(), String> {
    self.sink.begin(self.reference, reset)
  }
  fn record(&mut self, row: NormalizedRecord) -> Result<(), String> {
    self.sink.push(row, 0)
  }
}

/// Records before `first` are unchanged. Reused positions refer to the
/// previous committed image. A replaced file requires a new generation.
pub struct SnapshotUpdate {
  pub reference: SessionRef,
  pub header: SessionHeader,
  pub records: Vec<SnapshotRecord>,
  pub first: usize,
  pub status: SessionHistoryStatus,
  pub replaced: bool,
}

pub enum Update {
  Unchanged,
  /// The sink has received the complete range. An absent origin denotes
  /// an opaque native cursor with an unknown preceding observation count.
  Streamed {
    reference: Box<SessionRef>,
    status: SessionHistoryStatus,
    reset: bool,
    origin: Option<usize>,
  },
  Append {
    records: Vec<SourceRecord>,
    reset: bool,
  },
  Reconcile(Box<SnapshotUpdate>),
}

/// One decoder per open source. Only the SQLite variant allocates a
/// normalization cache. All variants produce normalized observations.
enum Input {
  Native(NativeReader),
  Codex(Box<tokn_session_codex::CodexHistoryReader>),
  Pi(Option<Box<FileState>>),
  Database {
    source: OpenCodeSessionSource,
    cache: Box<OpenCodeCompactCache>,
  },
  Transcript(Option<crate::transcript::Transcript>),
}

impl Input {
  fn new(entry: &SourceEntry, native: bool, page: Option<PageTarget>) -> Self {
    match entry.provider {
      Provider::Codex => Self::Codex(Box::new(if let Some(page) = page {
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
          page.turns,
        )
        .with_prompt_boundaries(tokn_session_codex::CodexPageTarget {
          decoded_bytes: page.decoded_bytes,
          records: page.records,
        })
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

  fn invalidate(&mut self) {
    match self {
      Self::Native(reader) => reader.invalidate(),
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

pub struct SourceReader {
  input: Input,
  root: PathBuf,
  version: Vec<Option<FileVersion>>,
  native: bool,
  opening: bool,
}

impl SourceReader {
  pub fn new(
    entry: &SourceEntry,
    root: PathBuf,
    native: bool,
    page: Option<PageTarget>,
    handle: Option<HistoryHandle>,
  ) -> Result<Self, String> {
    let recent_turns = page.map(|target| target.turns);
    let input = if let Some(handle) = handle {
      if handle.locator() != &entry.locator() {
        return Err("Native history does not match the selected session".into());
      }
      Input::Native(NativeReader::new(handle, native, recent_turns))
    } else {
      Input::new(entry, native, page)
    };
    Ok(Self {
      input,
      root,
      version: Vec::new(),
      native,
      opening: true,
    })
  }

  pub fn handle(&self) -> Option<&HistoryHandle> {
    match &self.input {
      Input::Native(reader) => Some(reader.handle()),
      _ => None,
    }
  }

  pub fn invalidate(&mut self) {
    self.input.invalidate();
    self.opening = true;
  }

  pub fn poll(
    &mut self,
    entry: &SourceEntry,
    force: bool,
    cancel: Option<&CancellationToken>,
    sink: &mut dyn RecordSink,
  ) -> Result<Update, String> {
    check_cancelled(cancel)?;
    let result = self.read(entry, force, cancel, sink);
    if result.is_err() {
      self.invalidate()
    } else {
      self.opening = false;
    }
    result
  }

  fn read(
    &mut self,
    entry: &SourceEntry,
    force: bool,
    cancel: Option<&CancellationToken>,
    sink: &mut dyn RecordSink,
  ) -> Result<Update, String> {
    match &mut self.input {
      Input::Native(reader) => {
        let reference = entry.header.clone().into_reference(None, 0);
        let mut page = NativePage {
          reference: &reference,
          sink,
        };
        let reset = match reader.poll(cancel, &mut page)? {
          Change::Unchanged => return Ok(Update::Unchanged),
          Change::Append => false,
          Change::Reset => true,
        };
        return Ok(Update::Streamed {
          reference: Box::new(reference),
          status: SessionHistoryStatus::Complete,
          reset,
          origin: reader
            .cursor()
            .and_then(|cursor| cursor.earlier())
            .is_none()
            .then_some(0),
        });
      }
      Input::Codex(reader) => {
        let source = tokn_session_codex::CodexSessionSource::new(Some(self.root.clone()));
        let mut update = if self.opening {
          reader.open_into(&source, &mut FilePage(sink))?
        } else {
          let Some(mut update) = reader.poll(&source)? else {
            return Ok(Update::Unchanged);
          };
          sink.begin(&update.reference, update.reset)?;
          for record in std::mem::take(&mut update.records) {
            sink.push(record, 0)?;
          }
          update
        };
        // Compressed siblings share the selected logical identity.
        update.reference.path = entry.header.path.clone();
        let origin =
          usize::try_from(update.source_start.unwrap_or(0)).map_err(|_| "Codex history position overflow")?;
        return Ok(Update::Streamed {
          reference: Box::new(update.reference),
          status: update.history_status,
          reset: update.reset,
          origin: Some(origin),
        });
      }
      _ => {}
    }
    let version = crate::file_version::session_versions(entry, &self.root)?;
    if !force && !self.opening && version == self.version {
      return Ok(Update::Unchanged);
    }
    #[cfg(unix)]
    let replaced = self.version.first().and_then(Option::as_ref).map(|v| v.identity)
      != version.first().and_then(Option::as_ref).map(|v| v.identity);
    #[cfg(not(unix))]
    let replaced = false;
    let result = match &mut self.input {
      Input::Pi(file) => {
        let (records, reset) = read_pi(file, entry, &self.root, self.native, &self.version, &version)?;
        Update::Append { records, reset }
      }
      Input::Database { source, cache } => {
        let _stage = crate::timing::stage("database_read");
        let loaded = source.load_session_records_compact_exact(&entry.header.id, self.native, cache)?;
        Update::Reconcile(Box::new(SnapshotUpdate {
          reference: loaded.reference,
          header: loaded.header,
          records: loaded.records,
          first: 0,
          status: SessionHistoryStatus::Complete,
          replaced,
        }))
      }
      Input::Transcript(cursor) => {
        let update = crate::transcript::Transcript::read(entry, &self.root, self.native, &version, cursor.take())?;
        *cursor = update.next;
        let loaded = update.batch;
        let mut header = entry.header.clone();
        header.title = loaded.reference.title.clone();
        header.preview = loaded.reference.preview.clone();
        header.cwd = loaded.reference.cwd.clone();
        header.parent_session_id = loaded.reference.parent_session_id.clone();
        Update::Reconcile(Box::new(SnapshotUpdate {
          reference: loaded.reference,
          header,
          records: loaded
            .records
            .into_iter()
            .map(|record| SnapshotRecord::Changed(Arc::new(record)))
            .collect(),
          first: update.first,
          status: loaded.history_status,
          replaced,
        }))
      }
      _ => unreachable!(),
    };
    self.version = version;
    Ok(result)
  }

  pub fn boundary(&self) -> Option<Boundary> {
    match &self.input {
      Input::Native(reader) => reader
        .cursor()
        .map(|cursor| Boundary(Position::Native(cursor.earlier().map(str::to_owned), None))),
      Input::Codex(reader) => reader.window_boundary().map(|p| Boundary(Position::File(p))),
      _ => None,
    }
  }

  pub fn read_before(
    &mut self,
    entry: &SourceEntry,
    before: &Boundary,
    prompts: usize,
    turns: usize,
    cancel: Option<&CancellationToken>,
    sink: &mut dyn RecordSink,
  ) -> Result<Boundary, String> {
    check_cancelled(cancel)?;
    match (&mut self.input, &before.0) {
      (Input::Native(reader), Position::Native(Some(token), _)) => {
        let cursor = reader.cursor().ok_or("Native history requires a fresh baseline")?;
        sink.begin(&entry.header.clone().into_reference(None, 0), true)?;
        let (next, digest) = cursor.previous(token, prompts, cancel, &mut |row| sink.push(row, 0))?;
        check_cancelled(cancel)?;
        if next.as_ref() == Some(token) {
          return Err("Native history returned the same page cursor".into());
        }
        Ok(Boundary(Position::Native(next, Some(digest))))
      }
      (Input::Codex(reader), Position::File(position)) => {
        let source = tokn_session_codex::CodexSessionSource::new(Some(self.root.clone()));
        let boundary = reader.read_before_into(&source, *position, prompts, turns, &mut FilePage(sink))?;
        Ok(Boundary(Position::File(boundary)))
      }
      _ => Err("History source changed while paging".into()),
    }
  }

  /// Physical work, independent of the number of logical items rendered.
  pub fn rows_parsed(&self) -> Option<u64> {
    match &self.input {
      Input::Codex(reader) => Some(reader.stats().rows_parsed),
      _ => None,
    }
  }
}
