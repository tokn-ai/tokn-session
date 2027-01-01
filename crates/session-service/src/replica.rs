//! Immutable replicas of committed reading windows. Apply each update atomically.
use crate::{
  delivery::{MessageDeliveryMode, OpenSessionRequest, OrderEdit, SessionResume, UpdateLevel, UpdateScope},
  model::{EventDetail, HistorySource, HistoryStatus, OutstandingQuestion, TimelineItem},
};
use imbl::{HashMap, Vector};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, sync::Arc};
use tokn_interaction_core::managed_sessions::SessionModelState;

#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidRevision;
impl std::fmt::Display for InvalidRevision {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str("Session update is incomplete or does not match the requested view or its predecessor.")
  }
}
impl std::error::Error for InvalidRevision {}

pub type SessionDelta = crate::delivery::SessionUpdate<SessionItem, ViewState>;

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
  UserMessage,
  AssistantMessage,
  Notification,
  ToolSummary,
  WorkSummary,
  Detail,
  Event,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct SessionItem {
  pub item_id: String,
  pub kind: ItemKind,
  pub level: UpdateLevel,
  /// Source or display row addressed by an event or detail item.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub event_key: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub summary: Option<Box<TimelineItem>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub detail: Option<Box<EventDetail>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub event: Option<Box<EventDetail>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub notification: Option<Box<SourceNotice>>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct SourceNotice {
  #[serde(rename = "type")]
  pub kind: String,
  pub message: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ViewState {
  pub current_model: SessionModelState,
  pub is_running: bool,
  pub total_events: usize,
  pub next_cursor: Option<String>,
  pub previous_cursor: Option<String>,
  pub history_source: HistorySource,
  pub history_status: HistoryStatus,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub source_revision: Option<String>,
  pub attention_revision: Option<String>,
  pub outstanding_questions: Vec<OutstandingQuestion>,
  pub follow_error: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub error: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub scope: Option<UpdateScope>,
}

impl ViewState {
  pub fn message_delivery(&self) -> MessageDeliveryMode {
    self
      .scope
      .as_ref()
      .map(|scope| scope.message_delivery)
      .unwrap_or_default()
  }
}

#[derive(Clone, Debug, Default)]
struct Rows {
  items: HashMap<String, Arc<SessionItem>>,
  display: Order,
  semantic: Order,
  observations: Order,
}

/// An immutable conversation at a specific delivery level and revision.
#[derive(Clone, Debug)]
pub struct SessionView {
  session_key: String,
  level: UpdateLevel,
  cursor: SessionResume,
  state: Arc<ViewState>,
  rows: Rows,
}

fn revision_number(value: &str) -> Option<u64> {
  if !matches!(value.as_bytes().first(), Some(b'1'..=b'9')) {
    return None;
  }
  value.parse().ok()
}

/// Validate splices against the persistent membership index. Appending a
/// message checks only the inserted keys, even with older pages loaded.
#[derive(Clone, Debug, Default)]
struct Order {
  ids: Vector<String>,
  members: imbl::HashSet<String>,
}

impl Order {
  fn apply(
    &mut self,
    snapshot: bool,
    full: Option<Vec<String>>,
    edit: Option<OrderEdit>,
    valid: impl Fn(&str) -> bool,
  ) -> Result<(), InvalidRevision> {
    let change = match (snapshot, full, edit) {
      (true, Some(insert), None) => OrderEdit {
        start: 0,
        delete_count: 0,
        insert,
      },
      (false, None, Some(edit)) => edit,
      (false, None, None) => return Ok(()),
      _ => return Err(InvalidRevision),
    };
    let end = change
      .start
      .checked_add(change.delete_count)
      .filter(|&end| end <= self.ids.len())
      .ok_or(InvalidRevision)?;
    let tail = self.ids.split_off(end);
    for id in self.ids.split_off(change.start) {
      self.members.remove(&id);
    }
    for id in change.insert {
      if !valid(&id) || self.members.insert(id.clone()).is_some() {
        return Err(InvalidRevision);
      }
      self.ids.push_back(id);
    }
    self.ids.append(tail);
    Ok(())
  }
}

impl SessionItem {
  fn valid(&self, level: UpdateLevel) -> bool {
    let key = &self.item_id;
    if key.is_empty() || self.event_key.as_deref() == Some("") || self.level > level {
      return false;
    }
    match (&self.kind, &self.summary, &self.detail, &self.event, &self.notification) {
      (ItemKind::Event, None, None, Some(event), None) => {
        self.level == UpdateLevel::All
          && self.event_key.as_ref() == Some(&event.event_key)
          && key.strip_prefix("event:") == self.event_key.as_deref()
      }
      (ItemKind::Detail, None, Some(detail), None, None) => {
        self.level == UpdateLevel::All
          && self.event_key.as_ref() == Some(&detail.event_key)
          && key.strip_prefix("detail:") == self.event_key.as_deref()
      }
      (ItemKind::Notification, None, None, None, Some(_)) => key.starts_with("notification:"),
      (ItemKind::Event | ItemKind::Detail, ..) => false,
      (_, Some(summary), None, None, None) => {
        key == &summary.event_key && self.event_key.as_ref().is_none_or(|id| id == key)
      }
      _ => false,
    }
  }
}

impl SessionView {
  pub fn session_key(&self) -> &str {
    &self.session_key
  }
  pub fn level(&self) -> UpdateLevel {
    self.level
  }
  pub fn cursor(&self) -> &SessionResume {
    &self.cursor
  }
  pub fn state(&self) -> &ViewState {
    &self.state
  }
  pub fn item(&self, id: &str) -> Option<&SessionItem> {
    self.rows.items.get(id).map(Arc::as_ref)
  }

  /// Top-level rows, including work disclosures for steps and all.
  pub fn timeline(&self) -> impl DoubleEndedIterator<Item = &TimelineItem> {
    let order = if self.level <= UpdateLevel::Messages {
      &self.rows.semantic
    } else {
      &self.rows.display
    };
    order.ids.iter().filter_map(|id| self.item(id)?.summary.as_deref())
  }

  /// Resolve a work group against this revision only. A missing member means
  /// the group is collapsed or incomplete. Never return a partial group.
  pub fn group_members(&self, key: &str) -> Option<Vec<&TimelineItem>> {
    let group = self.item(key)?.summary.as_deref()?;
    if !matches!(group.event_type.as_str(), "trajectory" | "activity_group") {
      return None;
    }
    group
      .child_keys
      .as_ref()?
      .iter()
      .map(|id| self.item(id)?.summary.as_deref())
      .collect()
  }

  /// Includes messages inside work disclosures.
  pub fn semantic(&self) -> impl DoubleEndedIterator<Item = &SessionItem> {
    self.rows.semantic.ids.iter().filter_map(|id| self.item(id))
  }

  /// Individual source events in their original order, available with `UpdateLevel::All`.
  pub fn observations(&self) -> impl DoubleEndedIterator<Item = &EventDetail> {
    self
      .rows
      .observations
      .ids
      .iter()
      .filter_map(|id| self.item(id)?.event.as_deref())
  }

  pub fn detail(&self, event_key: &str) -> Option<&EventDetail> {
    self.item(&format!("detail:{event_key}"))?.detail.as_deref()
  }

  pub fn already_applied(&self, delta: &SessionDelta) -> bool {
    delta.generation == self.cursor.generation
      && revision_number(&delta.revision)
        .zip(revision_number(&self.cursor.revision))
        .is_some_and(|(new, old)| new < old || (new == old && delta.state_hash == self.cursor.state_hash))
  }

  /// An explicit open may switch generations but must answer the same request.
  pub fn for_request(
    before: Option<&Self>,
    request: &OpenSessionRequest,
    update: SessionDelta,
  ) -> Result<Self, InvalidRevision> {
    if update.session_key != request.session_key
      || update.level != request.level
      || update.subscription_id != request.subscription_id
      || update.state.message_delivery() != request.message_delivery()
    {
      return Err(InvalidRevision);
    }
    Self::project(before, update)
  }

  /// Apply an initial snapshot or a delta. Failure leaves the prior view valid.
  pub fn project(before: Option<&Self>, update: SessionDelta) -> Result<Self, InvalidRevision> {
    let snapshot = update.snapshot;
    let mut rows = if snapshot {
      if update.base_revision.is_some()
        || update.base_state_hash.is_some()
        || update.order_edits.is_some()
        || !update.removed_items.is_empty()
      {
        return Err(InvalidRevision);
      }
      Rows::default()
    } else {
      let base = before.ok_or(InvalidRevision)?;
      if base.cursor.subscription_id != update.subscription_id
        || base.session_key != update.session_key
        || base.level != update.level
        || base.state.message_delivery() != update.state.message_delivery()
        || base.cursor.generation != update.generation
        || Some(&base.cursor.revision) != update.base_revision.as_ref()
        || Some(&base.cursor.state_hash) != update.base_state_hash.as_ref()
      {
        return Err(InvalidRevision);
      }
      let revision = revision_number(&base.cursor.revision).ok_or(InvalidRevision)?;
      if update.revision == base.cursor.revision
        && update.state_hash == base.cursor.state_hash
        && update.items.is_empty()
        && update.groups.is_empty()
        && update.removed_items.is_empty()
        && update.order_edits.is_none()
        && update.item_order.is_none()
        && update.semantic_order.is_none()
        && update.event_order.is_none()
      {
        return Ok(base.clone());
      }
      if revision.checked_add(1).map(|n| n.to_string()).as_ref() != Some(&update.revision) {
        return Err(InvalidRevision);
      }
      base.rows.clone()
    };
    if update.generation.is_empty()
      || update.subscription_id.is_empty()
      || update.session_key.is_empty()
      || revision_number(&update.revision).is_none()
      || update.state_hash.len() != 64
      || !update
        .state_hash
        .bytes()
        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
      return Err(InvalidRevision);
    }
    let mut touched = HashSet::new();
    let mut check_children = false;
    for key in update.removed_items {
      let old = rows.items.remove(&key).ok_or(InvalidRevision)?;
      check_children |= old.summary.is_some();
      touched.insert(key);
    }
    for item in update.items.into_iter().chain(update.groups) {
      if !item.valid(update.level) || !touched.insert(item.item_id.clone()) {
        return Err(InvalidRevision);
      }
      let has_summary = item.summary.is_some();
      let old = rows.items.insert(item.item_id.clone(), Arc::new(item));
      check_children |= !has_summary && old.is_some_and(|row| row.summary.is_some());
    }
    let edits = update.order_edits.unwrap_or_default();
    let summary = |id: &str| rows.items.get(id).is_some_and(|item| item.summary.is_some());
    let raw = |id: &str| rows.items.get(id).is_some_and(|item| item.event.is_some());
    rows
      .display
      .apply(snapshot, update.item_order, edits.item_order, summary)?;
    rows
      .semantic
      .apply(snapshot, update.semantic_order, edits.semantic_order, summary)?;
    rows
      .observations
      .apply(snapshot, update.event_order, edits.event_order, raw)?;
    for id in &touched {
      if ((rows.display.members.contains(id) || rows.semantic.members.contains(id)) && !summary(id))
        || (rows.observations.members.contains(id) && !raw(id))
      {
        return Err(InvalidRevision);
      }
    }
    if update.level == UpdateLevel::All {
      let valid_children = |item: &Arc<SessionItem>| {
        item
          .summary
          .as_ref()
          .and_then(|s| s.child_keys.as_ref())
          .is_none_or(|keys| keys.iter().all(|id| summary(id)))
      };
      // A removal may invalidate an otherwise untouched parent.
      if !(if check_children {
        rows.items.values().all(valid_children)
      } else {
        touched.iter().filter_map(|id| rows.items.get(id)).all(valid_children)
      }) {
        return Err(InvalidRevision);
      }
    }
    Ok(Self {
      session_key: update.session_key,
      level: update.level,
      cursor: SessionResume {
        subscription_id: update.subscription_id,
        generation: update.generation,
        revision: update.revision,
        state_hash: update.state_hash,
      },
      rows,
      state: Arc::new(update.state),
    })
  }
}
