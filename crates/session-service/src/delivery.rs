//! Typed subscription contract shared by hosts and clients. Each cursor names one source window.
pub use crate::publication::{
  DeferredMember, DisplayImage, DisplayRow, LinkRevision, Projection, ProjectionCursor, Projector, Semantic,
  SessionDelivery, SessionScope, UpdateStore, WorkMember,
};
pub use crate::reading::ReadingWindow;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HistoryScope {
  #[default]
  LatestTurn,
  RecentTurns,
  Retained,
}

pub const MAX_EXPANDED_GROUPS: usize = 128;

/// When to show assistant text. Independent of which items a level selects.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MessageDeliveryMode {
  #[default]
  Streaming,
  Completed,
}

impl MessageDeliveryMode {
  pub fn is_streaming(&self) -> bool {
    *self == Self::Streaming
  }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct UpdateScope {
  #[serde(default)]
  pub history: HistoryScope,
  #[serde(default, skip_serializing_if = "MessageDeliveryMode::is_streaming")]
  pub message_delivery: MessageDeliveryMode,
  /// Pin the initial turn so live appends extend, rather than slide, the view.
  #[serde(default)]
  pub turn_key: Option<String>,
  /// Reopen this same reading window across level changes and reconnects.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub window_cursor: Option<String>,
  #[serde(default)]
  pub group_keys: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, Eq, PartialEq, Ord, PartialOrd)]
#[serde(rename_all = "snake_case")]
pub enum UpdateLevel {
  Final,
  Messages,
  #[default]
  Steps,
  All,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct OpenSessionRequest {
  pub subscription_id: String,
  pub session_key: String,
  #[serde(default)]
  pub level: UpdateLevel,
  /// One-shot move to an adjacent window, separate from the revision cursor.
  #[serde(default)]
  pub history_cursor: Option<String>,
  #[serde(default)]
  pub scope: Option<UpdateScope>,
  pub resume: Option<SessionResume>,
}

/// Identifies exactly the projection the client still holds. A revision alone
/// can coincide across sessions, delivery levels and host restarts.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SessionResume {
  pub subscription_id: String,
  pub generation: String,
  pub revision: String,
  pub state_hash: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct SessionReleaseRequest {
  pub subscription_id: String,
  pub session_key: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct SessionReleaseResponse {
  pub subscription_id: String,
  pub unsubscribed: bool,
}

/// Identity-only acknowledgement. Missing leases require registration and a
/// fresh baseline before the client can rely on live source updates again.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct SessionSubscriptionRenewal {
  pub renewed_ids: Vec<String>,
  pub missing_ids: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct OrderEdit {
  pub start: usize,
  pub delete_count: usize,
  pub insert: Vec<String>,
}

impl OrderEdit {
  /// Replace the portion between the two unchanged ends. An append carries
  /// only new IDs, even when the receiver has thousands of retained items.
  pub fn between(before: &[String], after: &[String]) -> Option<Self> {
    let start = before.iter().zip(after).take_while(|(a, b)| a == b).count();
    if start == before.len() && start == after.len() {
      return None;
    }
    let suffix = before[start..]
      .iter()
      .rev()
      .zip(after[start..].iter().rev())
      .take_while(|(a, b)| a == b)
      .count();
    Some(Self {
      start,
      delete_count: before.len() - start - suffix,
      insert: after[start..after.len() - suffix].to_vec(),
    })
  }
}

#[derive(Debug, Default, Deserialize, Serialize)]
pub struct OrderEdits {
  #[serde(skip_serializing_if = "Option::is_none")]
  pub item_order: Option<OrderEdit>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub semantic_order: Option<OrderEdit>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub event_order: Option<OrderEdit>,
}

impl OrderEdits {
  pub fn is_empty(&self) -> bool {
    self.item_order.is_none() && self.semantic_order.is_none() && self.event_order.is_none()
  }
}

/// Inspection changes are valid only for the exact source image named here.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ResourceDelta {
  pub base_source_revision: String,
  pub invalidated_keys: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct SessionUpdate<Item = Arc<Value>, State = Value> {
  pub subscription_id: String,
  pub session_key: String,
  pub level: UpdateLevel,
  pub generation: String,
  pub base_revision: Option<String>,
  pub revision: String,
  pub base_state_hash: Option<String>,
  pub state_hash: String,
  pub snapshot: bool,
  /// Semantic objects: user_message, assistant_message, notification,
  /// tool_summary, or detail.
  pub items: Vec<Item>,
  /// Logical work groups, referenced by item_order. Semantic readers use semantic_order.
  pub groups: Vec<Item>,
  pub semantic_order: Option<Vec<String>>,
  /// Individual source records, including lifecycle and tool-result fragments.
  pub event_order: Option<Vec<String>>,
  pub removed_items: Vec<String>,
  pub item_order: Option<Vec<String>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub order_edits: Option<OrderEdits>,
  pub state: State,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub resource_delta: Option<ResourceDelta>,
}

impl OpenSessionRequest {
  pub fn message_delivery(&self) -> MessageDeliveryMode {
    self
      .scope
      .as_ref()
      .map(|scope| scope.message_delivery)
      .unwrap_or_default()
  }

  pub fn with_message_delivery(mut self, mode: MessageDeliveryMode) -> Self {
    self.window_scope().message_delivery = mode;
    self
  }

  pub(crate) fn window_scope(&mut self) -> &mut UpdateScope {
    self.scope.get_or_insert_with(|| UpdateScope {
      history: if self.history_cursor.is_some() {
        HistoryScope::Retained
      } else {
        HistoryScope::RecentTurns
      },
      ..Default::default()
    })
  }

  /// A fresh live window, or a pinned read at an adjacent window cursor.
  pub fn window(subscription_id: String, session_key: String, level: UpdateLevel, cursor: Option<String>) -> Self {
    let mut request = Self {
      subscription_id,
      session_key,
      level,
      scope: None,
      history_cursor: cursor,
      resume: None,
    };
    request.window_scope();
    request
  }

  pub fn release(&self) -> SessionReleaseRequest {
    SessionReleaseRequest {
      subscription_id: self.subscription_id.clone(),
      session_key: self.session_key.clone(),
    }
  }
}
