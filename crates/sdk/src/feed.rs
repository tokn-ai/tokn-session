//! Subscribe before opening history. Each complete revision is applied to a
//! fresh persistent view, so consumers can retain an earlier page safely.
use crate::{
  Client, Error, Event, Events, HistoryStatus, OutstandingQuestion, Session, SessionModelState, Uuid,
  viewer::{
    EventDetail, EventSummary, HistoryScope, OpenSessionRequest, OrderEdit, SessionReleaseRequest, SessionResume,
    UpdateLevel, UpdateScope,
  },
};
use imbl::{HashMap, Vector};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, sync::Arc, time::Duration};
use tokio::time::Instant;

pub type SessionDelta = tokn_viewer_core::updates::SessionUpdate<SessionItem, ViewState>;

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
  pub summary: Option<Box<EventSummary>>,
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

fn invalid() -> Error {
  Error::InvalidResponse("Session projection is incomplete or does not match its predecessor.".into())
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
  ) -> Result<(), Error> {
    let change = match (snapshot, full, edit) {
      (true, Some(insert), None) => OrderEdit {
        start: 0,
        delete_count: 0,
        insert,
      },
      (false, None, Some(edit)) => edit,
      (false, None, None) => return Ok(()),
      _ => return Err(invalid()),
    };
    let end = change
      .start
      .checked_add(change.delete_count)
      .filter(|&end| end <= self.ids.len())
      .ok_or_else(invalid)?;
    let tail = self.ids.split_off(end);
    for id in self.ids.split_off(change.start) {
      self.members.remove(&id);
    }
    for id in change.insert {
      if !valid(&id) || self.members.insert(id.clone()).is_some() {
        return Err(invalid());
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
  pub fn timeline(&self) -> impl DoubleEndedIterator<Item = &EventSummary> {
    let order = if self.level <= UpdateLevel::Messages {
      &self.rows.semantic
    } else {
      &self.rows.display
    };
    order.ids.iter().filter_map(|id| self.item(id)?.summary.as_deref())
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

  fn already_applied(&self, delta: &SessionDelta) -> bool {
    delta.generation == self.cursor.generation
      && revision_number(&delta.revision)
        .zip(revision_number(&self.cursor.revision))
        .is_some_and(|(new, old)| new < old || (new == old && delta.state_hash == self.cursor.state_hash))
  }

  /// Apply an initial snapshot or a delta. Failure leaves the prior view valid.
  pub fn project(before: Option<&Self>, update: SessionDelta) -> Result<Self, Error> {
    let snapshot = update.snapshot;
    let mut rows = if snapshot {
      if update.base_revision.is_some()
        || update.base_state_hash.is_some()
        || update.order_edits.is_some()
        || !update.removed_items.is_empty()
      {
        return Err(invalid());
      }
      Rows::default()
    } else {
      let base = before.ok_or_else(invalid)?;
      if base.cursor.subscription_id != update.subscription_id
        || base.session_key != update.session_key
        || base.level != update.level
        || base.cursor.generation != update.generation
        || Some(&base.cursor.revision) != update.base_revision.as_ref()
        || Some(&base.cursor.state_hash) != update.base_state_hash.as_ref()
      {
        return Err(invalid());
      }
      let revision = revision_number(&base.cursor.revision).ok_or_else(invalid)?;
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
        return Err(invalid());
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
      return Err(invalid());
    }
    let mut touched = HashSet::new();
    let mut check_children = false;
    for key in update.removed_items {
      let old = rows.items.remove(&key).ok_or_else(invalid)?;
      check_children |= old.summary.is_some();
      touched.insert(key);
    }
    for item in update.items.into_iter().chain(update.groups) {
      if !item.valid(update.level) || !touched.insert(item.item_id.clone()) {
        return Err(invalid());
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
        return Err(invalid());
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
        return Err(invalid());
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

/// A private daemon subscription. Call next while following the session and
/// close when finished. Abandoned subscriptions expire on the host.
pub struct SessionFeed {
  client: Client,
  stream: Events,
  request: OpenSessionRequest,
  view: SessionView,
  renew_at: Instant,
}

const RENEW_AFTER: Duration = Duration::from_secs(30);

impl Session {
  pub async fn follow(&self, level: UpdateLevel) -> Result<SessionFeed, Error> {
    let prefix = Uuid::new_v4().to_string();
    let mut stream = Events::new(self.client.local_daemon()?.scoped_event_stream(&prefix).await?);
    if !matches!(stream.next().await?, Some(Event::Ready)) {
      return Err(invalid());
    }
    let mut request = OpenSessionRequest {
      session_key: self.session_key().await?,
      subscription_id: format!("{prefix}:timeline"),
      level,
      scope: Some(UpdateScope {
        history: HistoryScope::RecentTurns,
        ..Default::default()
      }),
      history_cursor: None,
      resume: None,
    };
    let delta = self.client.viewer().open_session(request.clone()).await?;
    let view = SessionView::project(None, delta)?;
    check_view(&request, &view)?;
    request.scope = view.state.scope.clone();
    Ok(SessionFeed {
      client: self.client.clone(),
      stream,
      request,
      view,
      renew_at: Instant::now() + RENEW_AFTER,
    })
  }
}

fn check_view(request: &OpenSessionRequest, view: &SessionView) -> Result<(), Error> {
  if view.session_key != request.session_key
    || view.level != request.level
    || view.cursor.subscription_id != request.subscription_id
  {
    return Err(invalid());
  }
  Ok(())
}

impl SessionFeed {
  pub fn view(&self) -> &SessionView {
    &self.view
  }

  async fn open(&mut self, cursor: Option<String>) -> Result<(), Error> {
    let mut request = self.request.clone();
    if cursor.is_some() {
      request.history_cursor = cursor;
      request.scope = Some(UpdateScope {
        history: HistoryScope::Retained,
        ..Default::default()
      });
      request.resume = Some(self.view.cursor.clone());
    }
    let delta = self.client.viewer().open_session(request.clone()).await?;
    let view = SessionView::project(Some(&self.view), delta)?;
    check_view(&request, &view)?;
    self.request.scope = view.state.scope.clone();
    self.view = view;
    self.renew_at = Instant::now() + RENEW_AFTER;
    Ok(())
  }

  pub async fn load_earlier(&mut self) -> Result<bool, Error> {
    let Some(cursor) = self.view.state.previous_cursor.clone() else {
      return Ok(false);
    };
    self.open(Some(cursor)).await?;
    Ok(true)
  }

  /// Move one overlapping page toward the live edge.
  pub async fn load_newer(&mut self) -> Result<bool, Error> {
    let Some(cursor) = self.view.state.next_cursor.clone() else {
      return Ok(false);
    };
    self.open(Some(cursor)).await?;
    Ok(true)
  }

  /// Leave a pinned historical range and resume following recent turns.
  pub async fn jump_to_latest(&mut self) -> Result<(), Error> {
    let previous = self.request.scope.replace(UpdateScope {
      history: HistoryScope::RecentTurns,
      ..Default::default()
    });
    if let Err(error) = self.open(None).await {
      self.request.scope = previous;
      return Err(error);
    }
    Ok(())
  }

  /// Return the next committed revision. On transport EOF, reconnect the
  /// client and follow again. A gap on a healthy connection reopens the view.
  pub async fn next(&mut self) -> Result<Option<&SessionView>, Error> {
    loop {
      let event = tokio::select! {
        biased;
        _ = tokio::time::sleep_until(self.renew_at) => {
          let id = &self.request.subscription_id;
          let renewal = self.client.viewer().renew_session_subscriptions(std::slice::from_ref(id)).await?;
          self.renew_at = Instant::now() + RENEW_AFTER;
          if renewal.renewed_ids.contains(id) { continue; }
          self.open(None).await?;
          return Ok(Some(&self.view));
        }
        event=self.stream.next() => event?,
      };
      match event {
        None => return Ok(None),
        Some(Event::SessionUpdated(delta)) if delta.subscription_id == self.request.subscription_id => {
          if delta.session_key != self.request.session_key || delta.level != self.request.level {
            return Err(invalid());
          }
          if self.view.already_applied(&delta) {
            continue;
          }
          // A reset received in the queue may predate an acknowledged open.
          // Only an explicit open can install a new source generation.
          if !delta.snapshot
            && let Ok(view) = SessionView::project(Some(&self.view), *delta)
          {
            self.request.scope = view.state.scope.clone();
            self.view = view;
          } else {
            self.open(None).await?;
          }
        }
        Some(Event::HistoryReset { session_key })
          if session_key.as_ref().is_none_or(|k| k == &self.request.session_key) =>
        {
          self.open(None).await?;
        }
        _ => continue,
      }
      return Ok(Some(&self.view));
    }
  }

  pub async fn close(self) -> Result<(), Error> {
    self
      .client
      .viewer()
      .release_session(SessionReleaseRequest {
        session_key: self.request.session_key,
        subscription_id: self.request.subscription_id,
      })
      .await?;
    Ok(())
  }
}

#[cfg(test)]
mod tests;
