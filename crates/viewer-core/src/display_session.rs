//! The embedded Viewer keeps presentation data in memory. An inspector reads
//! the exact committed record from the same immutable journal as the display,
//! even if the provider file has since been replaced or the window widened.
use std::borrow::Cow;

use serde_json::Value;
use tokn_session_core::{
  AgentEvent, NormalizedRecord, SessionHistoryStatus, SessionRef, ToolOperation, tool_output_exit_code,
};
use tokn_session_engine::{Events, SessionState};

use crate::service_history::{History, SizedRecord};

pub(crate) struct DisplaySession {
  pub reference: SessionRef,
  pub history_status: SessionHistoryStatus,
  pub events: Events,
  source: Option<Box<WindowSource>>,
}

/// Offset into this journal, independent of the absolute event keys used by
/// clients. A cloned History pins committed extents, never the live file.
pub(crate) struct WindowSource {
  pub history: History,
  pub offset: usize,
  pub include_native: bool,
}

impl WindowSource {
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
        AgentEvent::Metadata(meta) if !crate::service::metadata_needs_body(meta) => meta.native = Value::Null,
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
pub(crate) fn encoded_size(value: &impl serde::Serialize) -> Result<usize, serde_json::Error> {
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

impl DisplaySession {
  pub fn new(state: SessionState, source: Option<Box<WindowSource>>) -> Self {
    Self {
      reference: state.reference,
      history_status: state.history_status,
      events: state.events,
      source,
    }
  }

  pub fn inspect(&self) -> Inspection<'_> {
    Inspection {
      display: self,
      sequential: false,
      rows: Vec::new(),
      timing: crate::timing::Total::new("journal_details"),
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
pub(crate) struct Inspection<'a> {
  pub display: &'a DisplaySession,
  sequential: bool,
  rows: Vec<SizedRecord<NormalizedRecord>>,
  timing: crate::timing::Total,
}

impl Inspection<'_> {
  fn read(&mut self, index: usize) -> Result<(&NormalizedRecord, usize), String> {
    let source = self.display.source.as_ref().ok_or("Missing observation journal")?;
    let position = source
      .offset
      .checked_add(index)
      .filter(|&p| p < source.history.events)
      .ok_or("Observation outside the displayed history")?;
    let mut row = self
      .rows
      .partition_point(|(record, start, _)| *start + record.events.len() <= position);
    if self.rows.get(row).is_none_or(|(_, start, _)| *start > position) {
      self.rows = self
        .timing
        .measure(|| source.history.observations(position, self.sequential))?;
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
    if self.display.source.is_none() || !needs_body {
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
    if self.display.source.is_none() || operation.output.is_none() {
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
