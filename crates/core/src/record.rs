use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

use crate::{AgentEvent, SessionHistoryStatus, SessionRef};

/// One source record and its ordered normalization output. IDs are scoped to
/// the source path and session. A record can normalize to no events.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct NormalizedRecord {
  pub record_id: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub native: Option<Value>,
  pub events: Vec<AgentEvent>,
}

impl NormalizedRecord {
  /// The native payload belongs to all siblings. Apply this before slicing a
  /// record so that a hidden sibling outside the selected range stays private.
  pub fn redact_native(&mut self) {
    if self.events.iter().any(|event| !event.allows_native_detail()) {
      self.native = None;
    }
  }
}

/// Position in a reconciled snapshot. Unchanged records are addressed by
/// their ordinal in the previous committed image, even after reordering.
pub enum SnapshotRecord {
  Reused(usize),
  Changed(Arc<NormalizedRecord>),
}

/// A normalized batch. For an incremental read this covers the suffix from
/// the previous checkpoint, including any revised rows in the active turn.
#[derive(Debug)]
pub struct SessionRecords {
  pub reference: SessionRef,
  pub records: Vec<NormalizedRecord>,
  pub history_status: SessionHistoryStatus,
}

impl SessionRecords {
  pub fn observations(&self) -> impl DoubleEndedIterator<Item = &AgentEvent> {
    self.records.iter().flat_map(|record| &record.events)
  }

  pub fn into_observations(self) -> impl DoubleEndedIterator<Item = AgentEvent> {
    self.records.into_iter().flat_map(|record| record.events)
  }
}

/// Both positions identify the first row whose meaning can still change.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TranscriptCheckpoint {
  pub offset: usize,
  pub records: usize,
}

/// Storage supplies complete lines starting at the last checkpoint. Decoders
/// own provider-specific state. A rewind across a checkpoint returns None so
/// the reader can retry with a fresh decoder. Discard on any failure, including
/// a failed commit of the decoded batch.
pub trait TranscriptDecoder: Send + Sync {
  fn checkpoint(&self) -> TranscriptCheckpoint;
  fn decode(&mut self, lines: &[u8]) -> Result<Option<SessionRecords>, String>;
}
