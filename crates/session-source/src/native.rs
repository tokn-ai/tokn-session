//! Passive access to a verified provider stream. The adapter owns the
//! connection. A handle conveys neither process lifetime nor input authority.
use std::sync::Arc;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tokn_session_core::NormalizedRecord;

use crate::identity::SessionLocator;

/// All handles for one activation share the same watch channel. Replacing
/// that channel invalidates checkpoints even if the native ID is unchanged.
pub trait NativeHistory: Send + Sync {
  fn locator(&self) -> &SessionLocator;
  fn changes(&self) -> watch::Receiver<u64>;
  /// Each reader has its own decoder and replay position. None requests a
  /// complete forward scan, e.g. for an explicit export or activity fold.
  fn open(&self, include_native: bool, recent_turns: Option<usize>) -> Box<dyn NativeCursor>;
}

pub type HistoryHandle = Arc<dyn NativeHistory>;

/// A decoder starts each update with begin, then streams records in order.
/// The sink stays private until the complete read has succeeded.
pub trait RecordVisitor {
  fn begin(&mut self, reset: bool) -> Result<(), String>;
  fn record(&mut self, row: NormalizedRecord) -> Result<(), String>;
}

pub trait NativeCursor: Send {
  /// Begin a baseline on the first read. A later poll may begin a replacement
  /// or append, or leave the visitor untouched when nothing changed.
  fn poll(&mut self, cancel: Option<&CancellationToken>, sink: &mut dyn RecordVisitor) -> Result<(), String>;
  /// Forward-only streams require no paging implementation.
  fn earlier(&self) -> Option<&str> {
    None
  }
  /// Read a sealed range without advancing the live cursor. The digest
  /// detects changed items when reopening a previously evicted range.
  fn previous(
    &self,
    _cursor: &str,
    _limit: usize,
    _cancel: Option<&CancellationToken>,
    _visit: &mut dyn FnMut(NormalizedRecord) -> Result<(), String>,
  ) -> Result<(Option<String>, [u8; 32]), String> {
    Err("This stream has no earlier pages".into())
  }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Change {
  Unchanged,
  Reset,
  Append,
}

/// Enforce the same transaction boundaries for activity scans and timelines.
/// A failed poll drops the decoder so a retry cannot skip uncommitted rows.
pub struct NativeReader {
  handle: HistoryHandle,
  include_native: bool,
  recent_turns: Option<usize>,
  cursor: Option<Box<dyn NativeCursor>>,
}

impl NativeReader {
  pub fn new(handle: HistoryHandle, include_native: bool, recent_turns: Option<usize>) -> Self {
    Self {
      handle,
      include_native,
      recent_turns,
      cursor: None,
    }
  }

  pub fn handle(&self) -> &HistoryHandle {
    &self.handle
  }

  pub(crate) fn cursor(&self) -> Option<&dyn NativeCursor> {
    self.cursor.as_deref()
  }

  pub(crate) fn invalidate(&mut self) {
    self.cursor = None;
  }

  pub fn poll(&mut self, cancel: Option<&CancellationToken>, sink: &mut dyn RecordVisitor) -> Result<Change, String> {
    crate::reader::check_cancelled(cancel)?;
    let opening = self.cursor.is_none();
    let mut cursor = self
      .cursor
      .take()
      .unwrap_or_else(|| self.handle.open(self.include_native, self.recent_turns));
    let mut batch = Batch {
      sink,
      change: Change::Unchanged,
      opening,
    };
    cursor.poll(cancel, &mut batch)?;
    crate::reader::check_cancelled(cancel)?;
    if opening && batch.change != Change::Reset {
      return Err("Native history did not supply an initial baseline".into());
    }
    self.cursor = Some(cursor);
    Ok(batch.change)
  }
}

struct Batch<'a> {
  sink: &'a mut dyn RecordVisitor,
  change: Change,
  opening: bool,
}

impl RecordVisitor for Batch<'_> {
  fn begin(&mut self, reset: bool) -> Result<(), String> {
    if self.change != Change::Unchanged || self.opening && !reset {
      return Err("Invalid native history transaction boundary".into());
    }
    self.sink.begin(reset)?;
    self.change = if reset { Change::Reset } else { Change::Append };
    Ok(())
  }
  fn record(&mut self, row: NormalizedRecord) -> Result<(), String> {
    if self.change == Change::Unchanged {
      return Err("Native history record outside a transaction".into());
    }
    self.sink.record(row)
  }
}
