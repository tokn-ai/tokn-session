//! Persistent state for one session. A reader commits a complete batch at a
//! time. Old snapshots keep the exact observations and item identities they
//! saw, including while a provider is rewriting its current message.
mod activity;
mod items;
mod questions;
mod source;
mod turns;
pub use turns::{PromptPosition, PromptTracker, Turn, TurnLifecycle};

pub use activity::{Activity, ActivitySummary, SessionPresentation};
pub use items::SessionItem;
pub use questions::{QuestionAttention, Questions};
pub use source::{RecordEdit, RecordRef, can_replace_record};

use items::Projection;
use serde::{Serialize, Serializer};
use serde_json::Value;
use source::Source;
use std::{fmt, ops::Index, sync::Arc};
use tokn_session_core::{
  AgentEvent, CompactionOperation, LoadedSession, NormalizedRecord, SessionHistoryStatus, SessionRef, ToolOperation,
};

#[derive(Clone, Debug)]
pub struct SessionState {
  pub reference: SessionRef,
  pub events: Events,
  pub history_status: SessionHistoryStatus,
}

impl From<LoadedSession> for SessionState {
  fn from(loaded: LoadedSession) -> Self {
    Self {
      reference: loaded.reference,
      history_status: loaded.history_status,
      events: loaded.events.into(),
    }
  }
}

/// Source indices are local to a retained window. The reader owns its
/// generation and absolute offset. An item can move without changing its key.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Changes {
  /// Previously published observations that were replaced, including changes
  /// to inspection data alone. A new suffix starts at the old event count.
  pub replaced: Vec<std::ops::Range<usize>>,
  /// Earliest logical item that may have changed, including late results.
  pub items_from: usize,
  /// Existing logical items whose source content or inspection data changed.
  pub affected: Vec<usize>,
  /// Number of observations folded into the new state, useful for profiling.
  pub observed: usize,
}

/// A cursor pins only the revision identity, never the payloads.
#[derive(Clone, Default, Debug)]
pub struct Revision(Arc<()>);

impl PartialEq for Revision {
  fn eq(&self, other: &Self) -> bool {
    Arc::ptr_eq(&self.0, &other.0)
  }
}
impl Eq for Revision {}

#[derive(Clone, Default)]
pub struct Events {
  source: Source,
  projection: Projection,
  // Bound replay for a mutable last message without retaining a copy of
  // every intermediate state. There is only one checkpoint per live image.
  checkpoint: Option<Arc<(usize, Projection)>>,
  version: Revision,
  previous: Option<Revision>,
  independent_reply: bool,
  changes: Changes,
}

const CHECKPOINT_INTERVAL: usize = 128;

/// A page of immutable source records without a second set of logical items.
/// Adjacent windows can reuse the overlap and assemble across its boundaries.
#[derive(Clone, Default)]
pub struct RecordBatch(Source);

impl RecordBatch {
  pub fn push(&mut self, record: NormalizedRecord, bytes: usize) -> Result<(), String> {
    self.0.append(record, bytes)
  }

  pub fn event_count(&self) -> usize {
    self.0.events.len()
  }

  pub fn retained_bytes(&self) -> usize {
    self.0.bytes
  }
}

impl Events {
  pub fn record_batch(&self) -> RecordBatch {
    RecordBatch(self.source.clone())
  }

  pub fn len(&self) -> usize {
    self.source.events.len()
  }

  pub fn is_empty(&self) -> bool {
    self.source.events.is_empty()
  }

  pub fn get(&self, index: usize) -> Option<&AgentEvent> {
    self.source.events.get(index).map(Arc::as_ref)
  }

  pub fn iter(&self) -> impl DoubleEndedIterator<Item = &AgentEvent> + ExactSizeIterator {
    self.source.events.iter().map(Arc::as_ref)
  }

  pub fn last(&self) -> Option<&AgentEvent> {
    self.iter().next_back()
  }

  pub fn records(&self) -> impl ExactSizeIterator<Item = RecordRef<'_>> {
    (0..self.source.records.len()).map(|i| self.source.record(i))
  }

  /// The record owning an observation, independent of the current page.
  pub fn record_for_event(&self, index: usize) -> Option<RecordRef<'_>> {
    self.source.owner(index)
  }

  pub fn native(&self, index: usize) -> Option<&Value> {
    self.source.native(index)
  }

  pub fn retained_bytes(&self) -> usize {
    self.source.bytes
  }

  pub fn message_count(&self) -> usize {
    self.projection.message_count
  }

  pub fn activity(&self) -> &Activity {
    &self.projection.activity
  }

  /// Most recent native turn state without searching unrelated observations.
  pub fn turn_lifecycle_at(&self, position: usize) -> Option<&TurnLifecycle> {
    self.projection.turns.lifecycle.get_prev(&position)?.1.as_ref()
  }

  pub fn is_prompt_continuation(&self, index: usize) -> bool {
    self.projection.turns.continuations.contains(&index)
  }

  pub fn prompt_positions(&self) -> impl DoubleEndedIterator<Item = usize> + '_ {
    self.turns().map(|turn| turn.prompt)
  }

  pub fn turns(&self) -> impl DoubleEndedIterator<Item = &Turn> + ExactSizeIterator {
    self.projection.turns.entries.iter()
  }

  pub fn model_observations(&self) -> impl Iterator<Item = (usize, &AgentEvent)> {
    self.projection.turns.models.iter().map(|&index| (index, &self[index]))
  }

  /// Return a safe point for rebuilding only the suffix of a conversation.
  /// Inter-session links have a separate source of truth. The caller must
  /// verify the old links before reusing rows with related sessions.
  pub fn replay_start(&self, previous: &Revision, related_sessions_current: bool) -> Option<usize> {
    let changes = self.changes_from(previous)?;
    let turns = &self.projection.turns;
    if (turns.has_related_sessions && !related_sessions_current) || self.activity().questions().first_index().is_some()
    {
      return None;
    }
    let from = changes
      .replaced
      .first()
      .map_or(changes.items_from, |r| changes.items_from.min(r.start));
    // A mutable final answer is a standalone row. Pure content edits leave
    // the preceding work card, its completion timestamp and the prompt intact.
    if self.independent_reply && !turns.has_goal_context && from + 1 == self.len() && self.anchor(from) == Some(from) {
      return Some(from);
    }
    self.replay_before(from)
  }

  /// Earliest work in this turn may depend on the previous one. Only cut
  /// at a closed boundary that no later operation has crossed.
  pub fn replay_before(&self, position: usize) -> Option<usize> {
    self
      .projection
      .turns
      .boundaries
      .iter()
      .rev()
      .copied()
      .find(|&start| start < position)
  }

  pub fn items(&self) -> impl DoubleEndedIterator<Item = SessionItem<'_>> {
    self.items_from(0)
  }

  pub fn items_from(&self, position: usize) -> impl DoubleEndedIterator<Item = SessionItem<'_>> {
    let mut slots = self.projection.slots.focus();
    (position..slots.len()).filter_map(move |position| {
      let slot = *slots.index(position);
      let anchor = slot.anchor;
      slot.in_order.then(|| SessionItem {
        anchor,
        position,
        events: self,
        tool: self.tool(anchor),
        compaction: self.compaction(anchor),
      })
    })
  }

  pub fn get_display(&self, index: usize) -> Option<&AgentEvent> {
    self.get(index).map(|event| {
      self
        .projection
        .text
        .get(&index)
        .map_or(event, |block| block.display(index, &self.source.events))
    })
  }

  pub fn display_event(&self, anchor: usize) -> &AgentEvent {
    self.get_display(anchor).expect("invalid item anchor")
  }

  pub fn text_sources(&self, anchor: usize) -> Option<std::ops::Range<usize>> {
    self.projection.text.get(&anchor).map(|block| anchor..block.end)
  }

  pub fn anchor(&self, index: usize) -> Option<usize> {
    self.projection.slots.get(index).map(|slot| slot.anchor)
  }

  pub fn tool_anchor(&self, index: usize) -> Option<usize> {
    let anchor = self.anchor(index)?;
    self.projection.tool_indices.contains_key(&anchor).then_some(anchor)
  }

  pub fn tool(&self, anchor: usize) -> Option<&Arc<ToolOperation>> {
    self
      .projection
      .tool_indices
      .get(&anchor)
      .map(|&i| &self.projection.tools.operations()[i])
  }

  pub fn compaction(&self, anchor: usize) -> Option<&CompactionOperation> {
    self.projection.compactions.get(&anchor).map(Arc::as_ref)
  }

  pub fn has_item(&self, anchor: usize) -> bool {
    self
      .projection
      .slots
      .get(anchor)
      .is_some_and(|slot| slot.anchor == anchor && (slot.in_order || self.tool(anchor).is_some()))
  }

  pub fn same_revision(&self, other: &Self) -> bool {
    self.version == other.version
  }

  pub fn revision(&self) -> Revision {
    self.version.clone()
  }

  /// Only a direct predecessor can consume a delta. A reader that skipped
  /// commits or changed its history window must rebuild from current state.
  pub fn changes_from(&self, revision: &Revision) -> Option<&Changes> {
    (self.previous.as_ref() == Some(revision)).then_some(&self.changes)
  }

  pub fn changes_since(&self, before: &Self) -> Option<&Changes> {
    self.changes_from(&before.version)
  }

  pub fn transaction(&self) -> Transaction {
    Transaction {
      staged: Self {
        version: Revision::default(),
        previous: Some(self.version.clone()),
        independent_reply: false,
        changes: Changes {
          items_from: self.len(),
          ..Changes::default()
        },
        ..self.clone()
      },
      previous_len: self.len(),
      replay_from: self.len(),
      next_patch: 0,
      appended: false,
    }
  }
}

/// Edits are staged against an immutable snapshot. Dropping an incomplete
/// transaction leaves its predecessor and all readers untouched.
#[must_use = "a session transaction is invisible until committed"]
pub struct Transaction {
  staged: Events,
  previous_len: usize,
  replay_from: usize,
  next_patch: usize,
  appended: bool,
}

impl Transaction {
  /// Complete a freshly opened history range with an already validated
  /// immutable suffix. Rebuild logical items across the join on commit.
  pub fn append_retained(mut self, suffix: &Events) -> Result<Self, String> {
    self.append_source(&suffix.source)?;
    Ok(self)
  }

  pub fn append_batch(mut self, page: &RecordBatch) -> Result<Self, String> {
    self.append_source(&page.0)?;
    Ok(self)
  }

  fn append_source(&mut self, source: &Source) -> Result<(), String> {
    if self.previous_len != 0 || self.next_patch != 0 {
      return Err("Retained records require a fresh history range".into());
    }
    if self.staged.source.records.is_empty() {
      self.staged.source = source.clone();
    } else {
      self.staged.source.append_source(source)?;
    }
    self.appended = true;
    Ok(())
  }

  pub fn retained_bytes(&self) -> usize {
    self.staged.source.bytes
  }

  pub fn len(&self) -> usize {
    self.staged.len()
  }

  pub fn is_empty(&self) -> bool {
    self.staged.is_empty()
  }

  /// Consume the staged state so that a rejected edit cannot be ignored and
  /// followed by a partial commit. Start a new transaction on error.
  pub fn apply(mut self, edit: RecordEdit, record: NormalizedRecord, bytes: usize) -> Result<Self, String> {
    match edit {
      RecordEdit::Append => {
        self.staged.source.append(record, bytes)?;
        self.appended = true;
      }
      RecordEdit::Replace { position } => {
        if self.appended || position < self.next_patch {
          return Err("Session replacements must be ordered and precede appends".into());
        }
        let previous_tail = self.staged.source.events.back().cloned();
        let (range, changed) = self.staged.source.replace(position, record, bytes)?;
        if range.len() == 1 && range.end == self.previous_len {
          self.staged.independent_reply = matches!((previous_tail.as_deref(), self.staged.last()),
            (Some(AgentEvent::Message(old)), Some(event @ AgentEvent::Message(new)))
              if new.role == tokn_session_core::Role::Assistant
                && new.delivery == tokn_session_core::MessageDelivery::Final
                && !event.is_hidden()
                && old.phase == new.phase && old.timestamp == new.timestamp);
        }
        self.next_patch = position + 1;
        if changed {
          self.replay_from = self.replay_from.min(range.start);
          // Dependencies may move on replay. Invalidate both the original
          // anchor and the one produced by the new observation.
          for i in range.clone() {
            self.staged.changes.items_from = self
              .staged
              .changes
              .items_from
              .min(self.staged.projection.slots[i].anchor);
          }
        }
        for i in range.clone() {
          self
            .staged
            .changes
            .affected
            .push(self.staged.projection.slots[i].anchor);
        }
        if !range.is_empty() {
          self.staged.changes.replaced.push(range);
        }
      }
    }
    Ok(self)
  }

  pub fn commit(self) -> Events {
    let mut next = self.staged;
    let mut start = self.previous_len;
    if self.replay_from < start {
      (start, next.projection) = next
        .checkpoint
        .take()
        .filter(|checkpoint| checkpoint.0 <= self.replay_from)
        .map(Arc::unwrap_or_clone)
        .unwrap_or_default();
    }
    for index in start..next.len() {
      if index % CHECKPOINT_INTERVAL == 0 && index != 0 {
        next.checkpoint = Some(Arc::new((index, next.projection.clone())));
      }
      let anchor = next.projection.observe(index, &next.source.events);
      if index >= self.previous_len && anchor < self.previous_len {
        next.changes.affected.push(anchor);
      }
      if index >= self.replay_from {
        next.changes.items_from = next.changes.items_from.min(anchor);
      }
    }
    for range in &next.changes.replaced {
      next
        .changes
        .affected
        .extend(range.clone().map(|i| next.projection.slots[i].anchor));
    }
    next.changes.affected.sort_unstable();
    next.changes.affected.dedup();
    next.changes.observed = next.len() - start;
    next
  }
}

impl Index<usize> for Events {
  type Output = AgentEvent;
  fn index(&self, i: usize) -> &AgentEvent {
    &self.source.events[i]
  }
}

impl From<Vec<AgentEvent>> for Events {
  fn from(events: Vec<AgentEvent>) -> Self {
    events.into_iter().collect()
  }
}

impl FromIterator<AgentEvent> for Events {
  fn from_iter<I: IntoIterator<Item = AgentEvent>>(iter: I) -> Self {
    let mut tx = Self::default().transaction();
    for (index, event) in iter.into_iter().enumerate() {
      tx = tx
        .apply(
          RecordEdit::Append,
          NormalizedRecord {
            record_id: index.to_string(),
            native: None,
            events: vec![event],
          },
          0,
        )
        .expect("in-memory events have no encoded byte charge");
    }
    tx.commit()
  }
}

impl Serialize for Events {
  fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(self.iter())
  }
}

impl fmt::Debug for Events {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("Events")
      .field("observations", &self.len())
      .field(
        "items",
        &self.projection.slots.iter().filter(|slot| slot.in_order).count(),
      )
      .finish()
  }
}

#[cfg(test)]
mod tests;
