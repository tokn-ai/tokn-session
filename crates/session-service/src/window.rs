//! The embedded Viewer keeps presentation data in memory. An inspector reads
//! the exact committed record from the same immutable journal as the display,
//! even if the provider file has since been replaced or the window widened.
use std::{
  borrow::Cow,
  sync::{Arc, Mutex, Weak},
};

use serde_json::Value;
use tokn_session_core::{
  AgentEvent, MetadataEvent, MetadataKind, NormalizedRecord, Provider, ToolOperation, tool_output_exit_code,
};
use tokn_session_engine::{RecordBatch, SessionState};

use crate::journal::{History, SizedRecord};
use crate::model::HistorySource;
use crate::reader::SessionReader;

pub struct SessionWindow {
  pub history_source: HistorySource,
  pub state: SessionState,
  pub(crate) source: Option<Box<WindowJournals>>,
}

/// Only the live follower can seek. A displayed page pins the exact journal
/// it came from, without keeping the follower or the provider file alive.
pub struct WindowSource {
  pub history_source: HistorySource,
  pub history: History,
  pub offset: usize,
  pub include_native: bool,
  pub(crate) reader: Weak<Mutex<SessionReader>>,
  pub compact_codex: bool,
}

pub(crate) struct WindowJournals {
  pub pages: Vec<Arc<SourcePage>>,
  pub include_native: bool,
  pub compact_codex: bool,
}

pub(crate) struct SourcePage {
  pub history: History,
  pub offset: usize,
  pub records: RecordBatch,
}

impl WindowJournals {
  fn locate(&self, mut index: usize) -> Result<(usize, &History, usize), String> {
    for (number, page) in self.pages.iter().enumerate() {
      if index < page.records.event_count() {
        return Ok((number, &page.history, page.offset + index));
      }
      index -= page.records.event_count();
    }
    Err("Observation outside the displayed history".into())
  }
}

impl WindowSource {
  #[cfg(feature = "test-support")]
  pub fn fixture(history: History, offset: usize, include_native: bool) -> Self {
    Self {
      history_source: HistorySource::Storage,
      history,
      offset,
      include_native,
      reader: Weak::new(),
      compact_codex: true,
    }
  }

  #[cfg(feature = "test-support")]
  pub fn display(self, state: SessionState) -> SessionWindow {
    SessionWindow::new(state, Some(Box::new(self)))
  }

  /// Keep only the fields consumed by grouping, summaries, filtering and
  /// live state. This path is private to Codex display windows. Exports,
  /// public subscriptions and the journal retain the complete observation.
  pub fn trim_record(record: &mut NormalizedRecord) {
    record.native = None;
    for event in &mut record.events {
      match event {
        AgentEvent::Usage(usage) => usage.native = Value::Null,
        AgentEvent::AgentActivity(activity) => activity.native = None,
        AgentEvent::Metadata(_) if event.is_response_cancelled() => {}
        AgentEvent::Metadata(meta) if !metadata_needs_body(meta) => meta.native = Value::Null,
        AgentEvent::Reasoning(reasoning) => {
          // Presence is meaningful for both display and fragment assembly.
          if let Some(payload) = &mut reasoning.encrypted_content {
            *payload = String::new();
          }
        }
        AgentEvent::ToolCall(tool) => {
          if let Some(output) = &mut tool.output {
            // A result can arrive before the tool kind is known. Preserve
            // its exit code and output presence (which owns the image set).
            *output = tool_output_exit_code(output).map_or(Value::Null, |code| serde_json::json!({"exit_code":code}));
          }
        }
        _ => {}
      }
    }
  }

  pub fn compact(&self, record: &mut NormalizedRecord) -> Result<usize, String> {
    Self::trim_record(record);
    // The complete envelope is already charged to the disk journal. Apply
    // the retained window limit to the record that actually enters Events,
    // including on append and across retained-page joins.
    encoded_size(record).map_err(|error| error.to_string())
  }
}

/// Count the exact wire bytes without allocating a serialized copy.
pub fn encoded_size(value: &impl serde::Serialize) -> Result<usize, serde_json::Error> {
  let mut size = PayloadSize::default();
  serde_json::to_writer(&mut size, value)?;
  Ok(size.0)
}

#[derive(Default)]
struct PayloadSize(usize);

impl std::io::Write for PayloadSize {
  fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
    self.0 = self.0.saturating_add(bytes.len());
    Ok(bytes.len())
  }

  fn flush(&mut self) -> std::io::Result<()> {
    Ok(())
  }
}

impl std::ops::Deref for SessionWindow {
  type Target = SessionState;
  fn deref(&self) -> &SessionState {
    &self.state
  }
}

impl SessionWindow {
  #[cfg(feature = "test-support")]
  pub fn detached(state: SessionState) -> Self {
    Self {
      history_source: HistorySource::Storage,
      state,
      source: None,
    }
  }

  pub(crate) fn new(state: SessionState, source: Option<Box<WindowSource>>) -> Self {
    // The loopback snapshot server reads storage without a native resolver.
    let history_source = source
      .as_ref()
      .map_or(HistorySource::Storage, |source| source.history_source);
    let source = source.map(|source| {
      Box::new(WindowJournals {
        include_native: source.include_native,
        compact_codex: source.compact_codex,
        pages: vec![Arc::new(SourcePage {
          history: source.history,
          offset: source.offset,
          records: state.events.record_batch(),
        })],
      })
    });
    Self {
      history_source,
      state,
      source,
    }
  }

  pub fn inspect(&self) -> Inspection<'_> {
    Inspection {
      display: self,
      sequential: false,
      page: 0,
      rows: Vec::new(),
      timing: tokn_session_source::timing::Total::new("journal_details"),
    }
  }

  pub fn inspect_all(&self) -> Inspection<'_> {
    Inspection {
      sequential: true,
      ..self.inspect()
    }
  }
}

/// A single request can need a row's normalized event, native envelope and
/// siblings. Keep a bounded read window for a sequential All traversal, or
/// one row for an individual Inspector lookup. Never cache it on the session.
pub struct Inspection<'a> {
  pub display: &'a SessionWindow,
  sequential: bool,
  page: usize,
  rows: Vec<SizedRecord<NormalizedRecord>>,
  timing: tokn_session_source::timing::Total,
}

impl Inspection<'_> {
  fn read(&mut self, index: usize) -> Result<(&NormalizedRecord, usize), String> {
    let source = self.display.source.as_ref().ok_or("Missing observation journal")?;
    let (page, journal, position) = source.locate(index)?;
    if self.page != page {
      self.page = page;
      self.rows.clear();
    }
    let mut row = self
      .rows
      .partition_point(|(record, start, _)| *start + record.events.len() <= position);
    if self.rows.get(row).is_none_or(|(_, start, _)| *start > position) {
      self.rows = self
        .timing
        .measure(|| journal.observations(position, self.sequential))?;
      for (record, _, _) in &mut self.rows {
        // Test all siblings, including any before the first visible event.
        record.redact_native();
      }
      row = 0;
    }
    let (record, start, _) = &self.rows[row];
    let event = position
      .checked_sub(*start)
      .filter(|&i| i < record.events.len())
      .ok_or("Invalid observation position in the displayed history")?;
    Ok((record, event))
  }

  pub fn native(&mut self, index: usize) -> Result<Option<Value>, String> {
    let Some(source) = &self.display.source else {
      return Ok(self.display.events.native(index).cloned());
    };
    if !source.include_native || index >= self.display.events.len() {
      return Ok(None);
    }
    Ok(self.read(index)?.0.native.clone())
  }

  /// Joined text blocks have no encrypted fragments. Keep their assembled
  /// text for display details and use the individual source rows for All.
  pub fn detail_event<'a>(&'a mut self, index: usize, event: &'a AgentEvent) -> Result<&'a AgentEvent, String> {
    let needs_body = match event {
      AgentEvent::Usage(_) | AgentEvent::AgentActivity(_) | AgentEvent::Metadata(_) => true,
      AgentEvent::Reasoning(reasoning) => reasoning.encrypted_content.is_some() && event.allows_native_detail(),
      AgentEvent::ToolCall(tool) => tool.output.is_some(),
      _ => false,
    };
    if !needs_body || !self.display.source.as_ref().is_some_and(|source| source.compact_codex) {
      return Ok(event);
    }
    let (record, slot) = self.read(index)?;
    let original = &record.events[slot];
    if std::mem::discriminant(original) != std::mem::discriminant(event) {
      return Err("Displayed observation does not match its source".into());
    }
    Ok(original)
  }

  pub fn detail_tool<'a>(&mut self, operation: &'a ToolOperation) -> Result<Cow<'a, ToolOperation>, String> {
    if operation.output.is_none() || !self.display.source.as_ref().is_some_and(|source| source.compact_codex) {
      return Ok(Cow::Borrowed(operation));
    }
    // The assembler replaces the output on the last observation that
    // supplies one. Status-only updates leave the previous output intact.
    for &index in operation.source_event_indices.iter().rev() {
      let event = &self.display.events[index];
      if matches!(event, AgentEvent::ToolCall(tool) if tool.output.is_some())
        && let AgentEvent::ToolCall(tool) = self.detail_event(index, event)?
      {
        // An explicit JSON null also supersedes earlier progress. The
        // journal's Option<Value> decodes it as None, but the live record
        // retained the presence bit.
        return Ok(Cow::Owned(ToolOperation {
          output: Some(tool.output.clone().unwrap_or(Value::Null)),
          ..operation.clone()
        }));
      }
    }
    Err("Tool output is missing from the displayed history".into())
  }
}

pub fn metadata_needs_body(event: &MetadataEvent) -> bool {
  matches!(
    (event.provider, event.kind, event.native_type.as_str()),
    (
      Provider::Codex,
      MetadataKind::Context,
      "event_msg.item_started.AgentMessage"
        | "event_msg.item_completed.AgentMessage"
        | "event_msg.item_started.SubAgentActivity"
    )
  )
}
