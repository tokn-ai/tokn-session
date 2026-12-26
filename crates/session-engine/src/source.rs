//! A record owns zero or more source positions. Identity checks operate on
//! the complete record, including when its native payload alone changed.
use imbl::Vector;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{ops::Range, sync::Arc};
use tokn_session_core::{AgentEvent, NormalizedRecord, Phase, Role, TextUpdate};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RecordEdit {
  Append,
  Replace { position: usize },
}

#[derive(Clone)]
pub(super) struct Record {
  id: Arc<str>,
  range: Range<usize>,
  native: Option<Arc<Value>>,
  bytes: usize,
}

#[derive(Clone, Default)]
pub(super) struct Source {
  pub events: Vector<Arc<AgentEvent>>,
  owners: Vector<usize>,
  pub(super) records: Vector<Record>,
  pub bytes: usize,
}

pub struct RecordRef<'a> {
  pub record_id: &'a str,
  pub native: Option<&'a Value>,
  pub range: Range<usize>,
  source: &'a Source,
}

impl RecordRef<'_> {
  pub fn events(&self) -> impl DoubleEndedIterator<Item = &AgentEvent> + ExactSizeIterator {
    self.range.clone().map(|i| self.source.events[i].as_ref())
  }
}

/// An in-place update must leave ordering, turn boundaries, dependencies,
/// question identities and per-record event offsets intact. The journal
/// separately checks whether it can carry forward a completed reply.
pub fn can_replace_record(before: &NormalizedRecord, after: &NormalizedRecord) -> bool {
  before.record_id == after.record_id
    && before.events.len() == after.events.len()
    && before.events.iter().zip(&after.events).all(|(a, b)| compatible(a, b))
}

fn compatible(a: &AgentEvent, b: &AgentEvent) -> bool {
  if a == b {
    return true;
  }
  if a.is_hidden() != b.is_hidden() {
    return false;
  }
  match (a, b) {
    (AgentEvent::Message(old), AgentEvent::Message(new)) => {
      old.role == Role::Assistant
        && new.role == Role::Assistant
        && old.provider == new.provider
        && old.session_id == new.session_id
        && old.message_id == new.message_id
        && old.parent_id == new.parent_id
        && old.text_update == TextUpdate::Snapshot
        && new.text_update == TextUpdate::Snapshot
        && old.delivery == new.delivery
        && (old.phase == new.phase || (old.phase == Phase::Delta && new.phase == Phase::Finished))
        && old.images == new.images
    }
    (AgentEvent::Reasoning(old), AgentEvent::Reasoning(new)) => {
      old.provider == new.provider
        && old.session_id == new.session_id
        && old.message_id == new.message_id
        && old.parent_id == new.parent_id
        && old.phase == new.phase
        && old.text_update == TextUpdate::Snapshot
        && new.text_update == TextUpdate::Snapshot
        && old.redacted == new.redacted
    }
    (AgentEvent::ToolCall(old), AgentEvent::ToolCall(new)) => {
      old.provider == new.provider
        && old.session_id == new.session_id
        && old.message_id == new.message_id
        && old.turn_id == new.turn_id
        && old.tool_call_id == new.tool_call_id
        && old.record_kind == new.record_kind
        && old.phase == new.phase
        && old.is_error == new.is_error
        && old.images == new.images
    }
    _ => false,
  }
}

impl Source {
  pub fn record(&self, position: usize) -> RecordRef<'_> {
    let record = &self.records[position];
    RecordRef {
      record_id: &record.id,
      native: record.native.as_deref(),
      range: record.range.clone(),
      source: self,
    }
  }

  pub fn native(&self, index: usize) -> Option<&Value> {
    self.records.get(*self.owners.get(index)?)?.native.as_deref()
  }

  pub fn owner(&self, index: usize) -> Option<RecordRef<'_>> {
    Some(self.record(*self.owners.get(index)?))
  }

  pub fn append(&mut self, mut record: NormalizedRecord, bytes: usize) -> Result<(), String> {
    self.bytes = self.bytes.checked_add(bytes).ok_or("Retained session size overflow")?;
    record.redact_native();
    let native = record.native.take().map(Arc::new);
    let start = self.events.len();
    for event in record.events {
      self.events.push_back(Arc::new(event));
      self.owners.push_back(self.records.len());
    }
    self.records.push_back(Record {
      id: record.record_id.into(),
      range: start..self.events.len(),
      native,
      bytes,
    });
    Ok(())
  }

  // Keep the original record charges and shared bodies. Only positions in
  // the new, wider window need rebasing. Empty records still own a position.
  pub fn append_source(&mut self, suffix: &Self) -> Result<(), String> {
    self.bytes = self
      .bytes
      .checked_add(suffix.bytes)
      .ok_or("Retained session size overflow")?;
    let base = self.events.len();
    let first = self.records.len();
    self.events.append(suffix.events.clone());
    self.owners.extend(suffix.owners.iter().map(|&owner| first + owner));
    self.records.extend(suffix.records.iter().map(|record| Record {
      range: base + record.range.start..base + record.range.end,
      ..record.clone()
    }));
    Ok(())
  }

  pub fn replace(
    &mut self,
    position: usize,
    mut record: NormalizedRecord,
    bytes: usize,
  ) -> Result<(Range<usize>, bool), String> {
    let old = self
      .records
      .get(position)
      .ok_or("Replacement outside the retained session")?;
    let range = old.range.clone();
    if old.id.as_ref() != record.record_id
      || range.len() != record.events.len()
      || !range
        .clone()
        .zip(&record.events)
        .all(|(i, event)| compatible(&self.events[i], event))
    {
      return Err("Replacement changed session record identity or layout".into());
    }
    let updated = (self.bytes - old.bytes)
      .checked_add(bytes)
      .ok_or("Retained session size overflow")?;
    record.redact_native();
    let native = record.native.take().map(Arc::new);
    let mut changed = false;
    for (i, event) in range.clone().zip(record.events) {
      if *self.events[i] != event {
        self.events[i] = Arc::new(event);
        changed = true;
      }
    }
    self.records[position] = Record {
      id: old.id.clone(),
      range: range.clone(),
      native,
      bytes,
    };
    self.bytes = updated;
    Ok((range, changed))
  }
}
