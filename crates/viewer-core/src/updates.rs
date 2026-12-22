//! Semantic delivery levels. Source history stays authoritative; this bounded
//! store holds only subscribed display objects and replaces snapshots on gaps.
use crate::{
  ViewerService,
  model::{EventPageRequest, HistoryWindowMode, PageDirection},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
  collections::{BTreeMap, BTreeSet, HashMap, HashSet},
  io::BufWriter,
  sync::{Arc, Mutex, Weak},
  time::{Duration, Instant},
};

#[cfg(test)]
mod incremental_tests;
mod order;
use order::Order;
use scope::Semantic;
mod scope;
use crate::service::{DisplayImage, ReadingWindow};
use tokn_session_engine::Revision;

// Generated keys always end in the absolute hexadecimal source position,
// including window, activity, detail and event namespaces.
fn position(id: &str) -> Option<usize> {
  usize::from_str_radix(id.rsplit_once('.')?.1, 16).ok()
}

pub(crate) struct ProjectionCursor {
  pub revision: Revision,
  pub reading: Option<ReadingWindow>,
  pub pinned_after: Option<usize>,
  pub image: Option<DisplayImage>,
  pub group_change: Option<(String, usize)>,
}
pub use scope::{HistoryScope, UpdateScope};

const MAX_SUBSCRIPTIONS: usize = 24;
const MAX_DORMANT: usize = 8;
const LEASE: Duration = Duration::from_secs(90);
const MEMORY_TARGET: usize = 64 * 1024 * 1024;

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

type SessionScope = Option<Arc<HashSet<String>>>;

struct Opening {
  session_key: String,
  level: UpdateLevel,
  session_scope: SessionScope,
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
  fn between(before: &[String], after: &[String]) -> Option<Self> {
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
  fn is_empty(&self) -> bool {
    self.item_order.is_none() && self.semantic_order.is_none() && self.event_order.is_none()
  }
}

#[derive(Serialize)]
enum OrderChange<'a> {
  Snapshot([&'a [String]; 3]),
  Delta(&'a OrderEdits),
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
  /// tool_summary, or detail. Existing card summaries are a presentation adapter.
  pub items: Vec<Item>,
  /// Optional grouping adapter for the existing conversation UI; semantic
  /// consumers use items and semantic_order without knowing about folds.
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

#[derive(Clone)]
struct Subscription {
  session_scope: SessionScope,
  request: OpenSessionRequest,
  generation: String,
  revision: u64,
  state_hash: String,
  source: Option<Revision>,
  image: Option<DisplayImage>,
  reading: Option<ReadingWindow>,
  items: imbl::OrdMap<String, Arc<Value>>,
  item_bytes: usize,
  order: Order,
  semantic_order: Order,
  event_order: Order,
  state: Value,
  accessed: Instant,
  bytes: usize,
}

#[derive(Default)]
pub(crate) struct UpdateStore {
  // The registry lock is only for leases and installing prepared revisions.
  // Each source serializes its own opens and publications independently.
  gates: HashMap<String, Weak<Mutex<()>>>,
  subscriptions: HashMap<String, Subscription>,
  opening: HashMap<String, Arc<Opening>>,
  // Released projections share the active memory budget. They neither hold
  // a source lease nor receive publications while the user is elsewhere.
  dormant: HashMap<String, Subscription>,
}

fn classify(summary: &Value) -> (&'static str, UpdateLevel) {
  if summary["is_error"] == true {
    return ("notification", UpdateLevel::Final);
  }
  match summary["type"].as_str().unwrap_or("unknown") {
    "message" if summary["role"] == "user" => ("user_message", UpdateLevel::Final),
    "message" if summary["role"] == "assistant" => (
      "assistant_message",
      if summary["delivery"] == "final" {
        UpdateLevel::Final
      } else {
        UpdateLevel::Messages
      },
    ),
    "question_reply" => ("user_message", UpdateLevel::Final),
    "question_request" | "error" | "model_changed" => ("notification", UpdateLevel::Final),
    "tool_call" | "trajectory" | "activity_group" => ("tool_summary", UpdateLevel::Steps),
    _ => ("notification", UpdateLevel::Steps),
  }
}

// Move the prepared data into its envelope. The published update and the
// retained subscription share one body even for large tool results.
fn update_item(mut envelope: Value, field: &str, body: Value) -> Arc<Value> {
  envelope[field] = body;
  Arc::new(envelope)
}

/// An All response already owns the bounded JSON bodies. Serialize the
/// smaller typed fields and move both trees into the resulting envelope.
fn encode_detail(mut detail: crate::model::EventDetail) -> Result<Value, String> {
  let event = detail.event.take();
  let native = detail.native.take();
  let mut encoded = serde_json::to_value(detail).map_err(|e| e.to_string())?;
  encoded["event"] = event;
  if let Some(native) = native {
    encoded["native"] = native;
  }
  Ok(encoded)
}

fn weight(value: &Value) -> usize {
  match value {
    Value::String(value) => value.len().saturating_mul(2),
    Value::Array(values) => values.iter().map(weight).sum::<usize>().saturating_add(24),
    Value::Object(values) => values
      .iter()
      .map(|(key, value)| key.len().saturating_mul(2).saturating_add(weight(value)))
      .sum::<usize>()
      .saturating_add(32),
    _ => 8,
  }
}

fn default_history_scope(request: &mut OpenSessionRequest) {
  request.scope.get_or_insert_with(|| UpdateScope {
    history: if request.history_cursor.is_some() {
      HistoryScope::Retained
    } else {
      HistoryScope::RecentTurns
    },
    ..Default::default()
  });
}

fn source_generation(page: &Value) -> Option<&str> {
  page["source_revision"]
    .as_str()?
    .rsplit_once(':')
    .map(|(generation, _)| generation)
}

impl UpdateStore {
  fn gate(&mut self, key: &str) -> Arc<Mutex<()>> {
    if let Some(gate) = self.gates.get(key).and_then(Weak::upgrade) {
      return gate;
    }
    self.gates.retain(|_, gate| gate.strong_count() > 0);
    let gate = Arc::new(Mutex::new(()));
    self.gates.insert(key.to_owned(), Arc::downgrade(&gate));
    gate
  }

  fn begin_open(&mut self, request: &OpenSessionRequest, session_scope: &SessionScope) -> Result<Arc<Opening>, String> {
    let ticket = Arc::new(Opening {
      session_key: request.session_key.clone(),
      level: request.level,
      session_scope: session_scope.clone(),
    });
    self.expire_leases(Instant::now());
    let id = &request.subscription_id;
    if self.subscriptions.get(id).is_some_and(|s| {
      s.request.session_key != ticket.session_key
        || s.request.level != ticket.level
        || s.session_scope != ticket.session_scope
    }) || self.opening.get(id).is_some_and(|s| {
      s.session_key != ticket.session_key || s.level != ticket.level || s.session_scope != ticket.session_scope
    }) {
      return Err("Subscription identity changed; use a new subscription id".into());
    }
    if (!self.opening.contains_key(id) && self.opening.len() >= MAX_SUBSCRIPTIONS)
      || (!self.subscriptions.contains_key(id) && self.subscriptions.len() >= MAX_SUBSCRIPTIONS)
    {
      return Err("Too many session subscriptions".into());
    }
    self.opening.insert(id.clone(), ticket.clone());
    Ok(ticket)
  }

  fn finish_open(&mut self, id: &str, ticket: &Arc<Opening>) -> Result<(), String> {
    if !self.opening.get(id).is_some_and(|current| Arc::ptr_eq(current, ticket)) {
      return Err("Session open was superseded".into());
    }
    self.opening.remove(id);
    Ok(())
  }

  fn baseline(
    &self,
    request: &OpenSessionRequest,
    session_scope: &SessionScope,
    resume: Option<&SessionResume>,
  ) -> (Subscription, Option<String>) {
    // A dormant projection remains available until the open commits. Concurrent
    // release or invalidation can still revoke the pending ticket.
    let subscription = self
      .subscriptions
      .get(&request.subscription_id)
      .or_else(|| {
        let proof = resume?;
        self
          .dormant
          .get(&proof.subscription_id)
          .filter(|s| s.session_scope == *session_scope && s.matches_resume(request, proof))
      })
      .cloned()
      .unwrap_or_else(|| Subscription::new(request, session_scope.clone()));
    let cursor = resume
      .filter(|proof| subscription.matches_resume(request, proof))
      .map(|proof| proof.revision.clone());
    (subscription, cursor)
  }

  fn release(&mut self, id: &str) {
    if let Some(mut subscription) = self.subscriptions.remove(id)
      && subscription.revision != 0
    {
      subscription.accessed = Instant::now();
      // A resume proof needs the projected items, never the reader's pages.
      if subscription.reading.take().is_some() {
        subscription.measure_bytes();
      }
      self.dormant.insert(id.to_owned(), subscription);
      if self.dormant.len() > MAX_DORMANT {
        Self::evict_oldest(&mut self.dormant);
      }
    }
  }

  fn expire_leases(&mut self, now: Instant) {
    let expired: Vec<_> = self
      .subscriptions
      .iter()
      .filter(|(_, subscription)| now.saturating_duration_since(subscription.accessed) >= LEASE)
      .map(|(id, _)| id.clone())
      .collect();
    for id in expired {
      self.release(&id);
    }
  }

  fn evict_oldest(entries: &mut HashMap<String, Subscription>) {
    if let Some(key) = entries
      .iter()
      .min_by_key(|(_, sub)| sub.accessed)
      .map(|(key, _)| key.clone())
    {
      entries.remove(&key);
    }
  }

  fn enforce_budget(&mut self) {
    while self
      .subscriptions
      .values()
      .chain(self.dormant.values())
      .map(|s| s.bytes)
      .sum::<usize>()
      > MEMORY_TARGET
    {
      if self.dormant.is_empty() {
        Self::evict_oldest(&mut self.subscriptions);
      } else {
        Self::evict_oldest(&mut self.dormant);
      }
    }
  }
}

impl Subscription {
  fn new(request: &OpenSessionRequest, session_scope: SessionScope) -> Self {
    Self {
      session_scope,
      request: request.clone(),
      generation: uuid::Uuid::new_v4().to_string(),
      revision: 0,
      state_hash: String::new(),
      source: None,
      image: None,
      reading: None,
      item_bytes: 0,
      items: Default::default(),
      order: Default::default(),
      semantic_order: Default::default(),
      event_order: Default::default(),
      state: Value::Null,
      accessed: Instant::now(),
      bytes: 0,
    }
  }

  fn matches_resume(&self, request: &OpenSessionRequest, resume: &SessionResume) -> bool {
    self.revision != 0
      && self.request.subscription_id == resume.subscription_id
      && self.request.session_key == request.session_key
      && self.request.level == request.level
      && self.generation == resume.generation
      && self.revision.to_string() == resume.revision
      && self.state_hash == resume.state_hash
  }

  /// Commit to a full projection on reset and only the actual changes thereafter.
  /// The short-lived subscription ID can change when this projection is resumed.
  fn next_hash(
    &self,
    parent: Option<&str>,
    upserts: &[&Arc<Value>],
    removed: &[String],
    orders: OrderChange<'_>,
    state: &Value,
  ) -> String {
    let mut digest = Sha256::new();
    digest.update(b"tokn:session-projection:v1\0");
    // Coalesce small serializer writes without materializing the entire
    // All response in a second buffer.
    let mut writer = BufWriter::new(digest);
    serde_json::to_writer(
      &mut writer,
      &(
        parent,
        &self.request.session_key,
        self.request.level,
        &self.generation,
        self.revision,
        upserts,
        removed,
        orders,
        state,
      ),
    )
    .expect("projection contains only JSON values and an infallible hash writer");
    let digest = writer
      .into_inner()
      .unwrap_or_else(|_| unreachable!("infallible hash writer"));
    format!("{:x}", digest.finalize())
  }

  fn measure_bytes(&mut self) {
    self.bytes = self.request.subscription_id.len()
      + self.state_hash.len()
      + self.request.session_key.len()
      + self
        .session_scope
        .iter()
        .flat_map(|scope| scope.iter())
        .map(String::len)
        .sum::<usize>()
      + weight(&self.state)
      + self
        .reading
        .as_ref()
        .map_or(0, |reading| reading.view.display.events.retained_bytes())
      + self.item_bytes
      + self.order.bytes
      + self.semantic_order.bytes
      + self.event_order.bytes;
  }

  fn insert(&mut self, key: String, value: Arc<Value>) {
    self.item_bytes += key.len() + weight(&value);
    if let Some(old) = self.items.insert(key.clone(), value) {
      self.item_bytes -= key.len() + weight(&old);
    }
  }

  fn failure(&mut self, error: String) -> Option<SessionUpdate> {
    let error = if self.session_scope.is_some() {
      "Session updates are temporarily unavailable".to_owned()
    } else {
      error
    };
    let id = "notification:source-error".to_string();
    let item = Arc::new(
      json!({"item_id":id,"kind":"notification","level":"final","notification":{"type":"source_error","message":error}}),
    );
    if self.items.get(&id) == Some(&item) {
      return None;
    }
    let base_revision = self.revision.to_string();
    let snapshot = self.revision == 0;
    let base_state_hash = (!snapshot).then(|| self.state_hash.clone());
    self.revision += 1;
    self.image = None;
    self.state["error"] = json!(error);
    let empty_edits = OrderEdits::default();
    let orders = if snapshot {
      OrderChange::Snapshot([&[], &[], &[]])
    } else {
      OrderChange::Delta(&empty_edits)
    };
    self.state_hash = self.next_hash(base_state_hash.as_deref(), &[&item], &[], orders, &self.state);
    self.insert(id, item.clone());
    self.measure_bytes();
    Some(SessionUpdate {
      subscription_id: self.request.subscription_id.clone(),
      session_key: self.request.session_key.clone(),
      level: self.request.level,
      generation: self.generation.clone(),
      base_revision: (!snapshot).then_some(base_revision),
      revision: self.revision.to_string(),
      base_state_hash,
      state_hash: self.state_hash.clone(),
      snapshot,
      items: vec![item],
      groups: Vec::new(),
      semantic_order: snapshot.then(|| self.semantic_order.snapshot()),
      event_order: snapshot.then(|| self.event_order.snapshot()),
      removed_items: Vec::new(),
      item_order: snapshot.then(|| self.order.snapshot()),
      order_edits: None,
      resource_delta: None,
      state: self.state.clone(),
    })
  }

  #[cfg(test)]
  fn update(
    &mut self,
    page: Value,
    semantic: Vec<Value>,
    details: Vec<(String, Value)>,
    reset: bool,
    cursor: Option<&str>,
  ) -> SessionUpdate {
    self.update_with_events(page, semantic, details, Vec::new(), reset, cursor)
  }

  #[cfg(test)]
  fn update_with_events(
    &mut self,
    page: Value,
    semantic: Vec<Value>,
    details: Vec<(String, Value)>,
    events: Vec<Value>,
    reset: bool,
    cursor: Option<&str>,
  ) -> SessionUpdate {
    self.apply_projection(Projection::fixture(page, semantic, details, events), reset, cursor)
  }

  fn projection_cursor(&self) -> Option<ProjectionCursor> {
    let revision = self.source.clone()?;
    let pinned_after = if self.state["outstanding_questions"]
      .as_array()
      .is_some_and(|q| !q.is_empty())
    {
      None
    } else {
      self.request.scope.as_ref().map_or(Some(0), |scope| {
        if scope.history == HistoryScope::Retained {
          Some(0)
        } else {
          scope.turn_key.as_deref().and_then(position)
        }
      })
    };
    Some(ProjectionCursor {
      revision,
      reading: self.reading.clone(),
      pinned_after,
      group_change: None,
      image: if self.session_scope.is_none() {
        self.image.clone()
      } else {
        None
      },
    })
  }

  /// Acknowledged group changes can reuse earlier turns. Include removals
  /// as well as additions so evicted interests actually drop their children.
  fn group_cursor(&self, request: &OpenSessionRequest) -> Option<ProjectionCursor> {
    if self.reading.is_some()
      || request.history_cursor.is_some()
      || request.level != UpdateLevel::Steps
      || !self.state["follow_error"].is_null()
    {
      return None;
    }
    let old = self.request.scope.as_ref()?;
    let new = request.scope.as_ref()?;
    if old.history != new.history || old.turn_key != new.turn_key || old.window_cursor != new.window_cursor {
      return None;
    }
    let before: HashSet<_> = old.group_keys.iter().collect();
    let after: HashSet<_> = new.group_keys.iter().collect();
    let mut earliest = usize::MAX;
    for id in before.symmetric_difference(&after) {
      earliest = earliest.min(position(id.strip_prefix("activity:")?)?);
    }
    if earliest == usize::MAX {
      return None;
    }
    let mut cursor = self.projection_cursor()?;
    cursor.image.as_ref()?;
    cursor.group_change = Some((self.state["source_revision"].as_str()?.to_owned(), earliest));
    Some(cursor)
  }

  fn apply_projection(&mut self, mut projection: Projection, reset: bool, cursor: Option<&str>) -> SessionUpdate {
    let _stage = crate::timing::stage("diff_update");
    let all = self.request.level == UpdateLevel::All;
    if !all {
      projection.events.clear();
      projection.details.clear();
    }
    if let Some(scope) = &mut self.request.scope {
      if projection.suffix.is_some() && scope.history != HistoryScope::Retained {
        projection.page["previous_cursor"] = self.state["previous_cursor"].clone();
      }
      scope.window_cursor = projection.reading.as_ref().map(|view| view.cursor.clone());
      if scope.window_cursor.is_some() {
        scope.history = HistoryScope::Retained;
        scope.turn_key = None;
      }
      scope::project_from(&mut projection, scope, all);
    }
    let Projection {
      source,
      image,
      reading,
      suffix,
      invalidated_keys,
      page: mut state,
      rows,
      semantic,
      details,
      events,
    } = projection;
    let resource_delta =
      self.state["source_revision"]
        .as_str()
        .zip(invalidated_keys)
        .map(|(revision, invalidated_keys)| ResourceDelta {
          base_source_revision: revision.to_owned(),
          invalidated_keys,
        });
    self.source = source;
    self.reading = reading;
    self.request.history_cursor = None;
    // A suffix can inherit a verified target revision, but cannot establish
    // a reusable image if the retained prefix was never checked.
    self.image = if suffix.is_none() || self.image.is_some() {
      image
    } else {
      None
    };
    let mut items = BTreeMap::new();
    let mut order = Vec::new();
    let mut semantic_order = Vec::new();
    for summary in semantic {
      let summary = summary.into_value();
      let (kind, level) = classify(&summary);
      if level > self.request.level {
        continue;
      }
      let item_id = summary["event_key"].as_str().unwrap().to_owned();
      semantic_order.push(item_id.clone());
      items.insert(
        item_id.clone(),
        update_item(json!({"item_id":item_id,"kind":kind,"level":level}), "summary", summary),
      );
    }
    for row in rows {
      let summary = match row {
        DisplayRow::Semantic(id) => {
          if items.contains_key(&id) {
            order.push(id);
          }
          continue;
        }
        DisplayRow::Summary(summary) => summary,
      };
      let (_, level) = classify(&summary);
      if level > self.request.level {
        continue;
      }
      let item_id = summary["event_key"].as_str().unwrap().to_owned();
      order.push(item_id.clone());
      if !items.contains_key(&item_id) {
        items.insert(
          item_id.clone(),
          update_item(
            json!({"item_id":item_id,"kind":"work_summary","level":"steps"}),
            "summary",
            summary,
          ),
        );
      }
    }
    for (key, detail) in details {
      if self.request.scope.is_some() && !items.contains_key(&key) {
        continue;
      }
      let item_id = format!("detail:{key}");
      items.insert(
        item_id.clone(),
        update_item(
          json!({"item_id":item_id,"kind":"detail","level":UpdateLevel::All,"event_key":key}),
          "detail",
          detail,
        ),
      );
    }
    let mut event_order = Vec::new();
    if self.request.level == UpdateLevel::All {
      for event in events {
        let event_key = event["event_key"].as_str().unwrap().to_owned();
        let item_id = format!("event:{event_key}");
        event_order.push(item_id.clone());
        items.insert(
          item_id.clone(),
          update_item(
            json!({"item_id":item_id,"kind":"event","level":"all","event_key":event_key}),
            "event",
            event,
          ),
        );
      }
    }
    let old_revision = self.revision.to_string();
    let reset = reset || self.revision == 0;
    let snapshot = reset || cursor != Some(old_revision.as_str());
    let base_state_hash = (!snapshot).then(|| self.state_hash.clone());
    debug_assert!(suffix.is_none() || !snapshot);
    if reset {
      self.items.clear();
      self.item_bytes = 0;
      self.order = Order::default();
      self.semantic_order = Order::default();
      self.event_order = Order::default();
    }
    let mut candidates = BTreeSet::new();
    let edits = OrderEdits {
      item_order: self.order.replace(order, suffix, &mut candidates),
      semantic_order: self.semantic_order.replace(semantic_order, suffix, &mut candidates),
      event_order: self.event_order.replace(event_order, suffix, &mut candidates),
    };
    state["total_events"] = json!(self.order.len());

    // Orders cover every displayed item. Details belong to the corresponding
    // parent. Notifications from a failed read sit outside all three orders.
    if suffix.is_none() {
      candidates.extend(self.items.keys().cloned());
    } else {
      if all {
        let details: Vec<_> = candidates.iter().map(|id| format!("detail:{id}")).collect();
        candidates.extend(details);
      }
      candidates.insert("notification:source-error".to_owned());
    }
    let removed: Vec<String> = candidates
      .into_iter()
      .filter(|key| !items.contains_key(key) && self.items.contains_key(key))
      .collect();
    let upserts: Vec<_> = items
      .iter()
      .filter(|(key, value)| self.items.get(*key) != Some(*value))
      .map(|(_, value)| value)
      .collect();
    let changed = reset || !upserts.is_empty() || !removed.is_empty() || !edits.is_empty() || self.state != state;
    if reset && self.revision != 0 {
      self.generation = uuid::Uuid::new_v4().to_string();
    }
    if changed {
      self.revision += 1;
      let full;
      let orders = if reset {
        full = [
          self.order.snapshot(),
          self.semantic_order.snapshot(),
          self.event_order.snapshot(),
        ];
        OrderChange::Snapshot([&full[0], &full[1], &full[2]])
      } else {
        OrderChange::Delta(&edits)
      };
      self.state_hash = self.next_hash(
        (!reset).then_some(self.state_hash.as_str()),
        &upserts,
        &removed,
        orders,
        &state,
      );
    }
    let additions = if snapshot && !reset {
      items.values().collect()
    } else {
      upserts
    };
    let (groups, additions) = additions
      .into_iter()
      .cloned()
      .partition(|item| item["kind"] == "work_summary");
    for key in &removed {
      if let Some(value) = self.items.remove(key) {
        self.item_bytes -= key.len() + weight(&value);
      }
    }
    for (key, value) in items {
      if self.items.get(&key) != Some(&value) {
        self.insert(key, value);
      }
    }
    self.state = state;
    self.measure_bytes();
    SessionUpdate {
      subscription_id: self.request.subscription_id.clone(),
      session_key: self.request.session_key.clone(),
      level: self.request.level,
      generation: self.generation.clone(),
      base_revision: (!snapshot).then_some(old_revision),
      revision: self.revision.to_string(),
      base_state_hash,
      state_hash: self.state_hash.clone(),
      snapshot,
      groups,
      items: additions,
      semantic_order: snapshot.then(|| self.semantic_order.snapshot()),
      event_order: snapshot.then(|| self.event_order.snapshot()),
      removed_items: if snapshot { Vec::new() } else { removed },
      item_order: snapshot.then(|| self.order.snapshot()),
      order_edits: (!snapshot && !edits.is_empty()).then_some(edits),
      resource_delta: if snapshot { None } else { resource_delta },
      state: self.state.clone(),
    }
  }
}

/// Standalone rows reference the semantic item. Groups have a display-only
/// summary and can be expanded without a second copy of their children.
#[derive(Clone)]
enum DisplayRow {
  Semantic(String),
  Summary(Value),
}

#[derive(Clone)]
struct Projection {
  source: Option<Revision>,
  image: Option<DisplayImage>,
  reading: Option<ReadingWindow>,
  suffix: Option<usize>,
  invalidated_keys: Option<Vec<String>>,
  page: Value,
  rows: Vec<DisplayRow>,
  semantic: Vec<Semantic>,
  details: Vec<(String, Value)>,
  events: Vec<Value>,
}

impl ProjectionCursor {
  fn shared<'a>(mut subscriptions: impl Iterator<Item = &'a Subscription>) -> Option<Self> {
    let mut cursor = subscriptions.next()?.projection_cursor()?;
    for sub in subscriptions {
      let other = sub.projection_cursor()?;
      if cursor.revision != other.revision {
        return None;
      }
      if cursor.image.as_ref().map(|i| i.targets) != other.image.as_ref().map(|i| i.targets) {
        return None;
      }
      cursor.pinned_after = cursor.pinned_after.zip(other.pinned_after).map(|(a, b)| a.max(b));
    }
    Some(cursor)
  }
}

impl Projection {
  fn for_level(&self, level: UpdateLevel) -> Self {
    if level == UpdateLevel::All {
      return self.clone();
    }
    Self {
      source: self.source.clone(),
      image: self.image.clone(),
      reading: self.reading.clone(),
      suffix: self.suffix,
      invalidated_keys: self.invalidated_keys.clone(),
      page: self.page.clone(),
      rows: self.rows.clone(),
      semantic: self.semantic.clone(),
      details: Vec::new(),
      events: Vec::new(),
    }
  }
}

impl ViewerService {
  /// Grant adapters namespace subscription identities before dispatch.
  /// Unrestricted clients must never publish under one of their return addresses.
  pub(crate) fn valid_subscription_id(&self, id: &str) -> bool {
    if id.starts_with("share_") {
      // The adapter prefixes the caller's bounded ID with its grant digest.
      return self.session_scope.is_some() && id.len() <= 208;
    }
    !id.is_empty() && id.len() <= 128
  }

  fn prepare_projection(
    &self,
    session_key: &str,
    include_all: bool,
    history_cursor: Option<&str>,
    previous: Option<&ProjectionCursor>,
  ) -> Result<Projection, String> {
    let _stage = crate::timing::stage("prepare_projection");
    let (page, semantic, payloads) = self.load_retained_pages(
      EventPageRequest {
        session_key: session_key.to_string(),
        window_mode: Some(if history_cursor.is_some() {
          HistoryWindowMode::Earlier
        } else {
          HistoryWindowMode::Retained
        }),
        cursor: history_cursor.map(str::to_owned),
        offset: None,
        direction: PageDirection::Backward,
        limit: None,
      },
      true,
      include_all,
      previous,
    )?;
    Projection::encode(page, semantic, payloads)
  }
}

impl Projection {
  #[cfg(test)]
  fn fixture(mut page: Value, semantic: Vec<Value>, details: Vec<(String, Value)>, events: Vec<Value>) -> Self {
    let Some(Value::Array(events_on_page)) = page.as_object_mut().unwrap().remove("events") else {
      panic!("expected a test timeline")
    };
    let ids: HashSet<_> = semantic.iter().filter_map(|item| item["event_key"].as_str()).collect();
    let rows = events_on_page
      .into_iter()
      .map(|summary| match summary["event_key"].as_str() {
        Some(id) if ids.contains(id) => DisplayRow::Semantic(id.to_owned()),
        _ => DisplayRow::Summary(summary),
      })
      .collect();
    Self {
      source: None,
      image: None,
      reading: None,
      suffix: None,
      invalidated_keys: None,
      page,
      rows,
      semantic: semantic.into_iter().map(Semantic::Ready).collect(),
      details,
      events,
    }
  }

  fn encode(
    mut page: crate::model::EventPage,
    semantic: Vec<crate::service::SemanticRow>,
    payloads: crate::service::UpdatePayloads,
  ) -> Result<Self, String> {
    use crate::service::SemanticRow;
    let mut rows = page
      .events
      .drain(..)
      .map(|summary| serde_json::to_value(summary).map(DisplayRow::Summary))
      .collect::<Result<Vec<_>, _>>()
      .map_err(|e| e.to_string())?;
    let semantic = semantic
      .into_iter()
      .map(|entry| match entry {
        SemanticRow::Folded(step) => Ok(Semantic::Folded(step)),
        SemanticRow::Inline(summary) => serde_json::to_value(summary)
          .map(Semantic::Ready)
          .map_err(|e| e.to_string()),
        SemanticRow::Visible(index) => {
          let row = &mut rows[index];
          let DisplayRow::Summary(summary) = row else {
            return Err("Repeated semantic row".to_owned());
          };
          let id = summary["event_key"].as_str().expect("summary key").to_owned();
          let value = summary.take();
          *row = DisplayRow::Semantic(id);
          Ok(Semantic::Ready(value))
        }
      })
      .collect::<Result<Vec<_>, _>>()?;
    let mut page = serde_json::to_value(page).map_err(|e| e.to_string())?;
    page.as_object_mut().unwrap().remove("events");
    page["is_running"] = json!(payloads.is_running);
    if let Some(revision) = payloads.source_revision {
      page["source_revision"] = json!(revision);
    }
    Ok(Projection {
      source: payloads.revision,
      image: payloads.image,
      reading: payloads.reading,
      suffix: payloads.suffix,
      invalidated_keys: payloads.invalidated_keys,
      page,
      rows,
      semantic,
      details: payloads
        .details
        .into_iter()
        .map(|detail| {
          let key = detail.event_key.clone();
          encode_detail(detail).map(|detail| (key, detail))
        })
        .collect::<Result<_, _>>()?,
      events: payloads
        .events
        .into_iter()
        .map(encode_detail)
        .collect::<Result<_, _>>()?,
    })
  }
}

impl ViewerService {
  pub fn release_session(&self, request: SessionReleaseRequest) -> Result<SessionReleaseResponse, String> {
    if !self.valid_subscription_id(&request.subscription_id) {
      return Err("Invalid session subscription identity".into());
    }
    self.check_session_scope(&request.session_key)?;
    let mut store = self.updates.lock().map_err(|_| "Update store lock poisoned")?;
    let id = &request.subscription_id;
    if store
      .opening
      .get(id)
      .is_some_and(|s| s.session_key == request.session_key && s.session_scope == self.session_scope)
    {
      store.opening.remove(id);
    }
    if store
      .subscriptions
      .get(id)
      .is_some_and(|s| s.request.session_key == request.session_key && s.session_scope == self.session_scope)
    {
      store.release(id);
    }
    Ok(SessionReleaseResponse {
      subscription_id: request.subscription_id,
      unsubscribed: true,
    })
  }

  pub fn renew_session_subscriptions(&self, ids: &[String]) -> Result<SessionSubscriptionRenewal, String> {
    if ids.len() > MAX_SUBSCRIPTIONS || ids.iter().any(|id| !self.valid_subscription_id(id)) {
      return Err("Invalid session subscription renewal".into());
    }
    let mut store = self.updates.lock().map_err(|_| "Update store lock poisoned")?;
    let now = Instant::now();
    store.expire_leases(now);
    let mut renewal = SessionSubscriptionRenewal::default();
    let mut seen = std::collections::HashSet::new();
    for id in ids {
      if !seen.insert(id) {
        continue;
      }
      if let Some(subscription) = store.subscriptions.get_mut(id)
        && subscription.session_scope == self.session_scope
      {
        subscription.accessed = now;
        renewal.renewed_ids.push(id.clone());
      } else {
        renewal.missing_ids.push(id.clone());
      }
    }
    Ok(renewal)
  }

  pub fn open_session(&self, mut request: OpenSessionRequest) -> Result<SessionUpdate, String> {
    let _stage = crate::timing::stage("open_session");
    let resume = request.resume.take();
    if !self.valid_subscription_id(&request.subscription_id)
      || request.history_cursor.as_ref().is_some_and(|s| s.len() > 320)
      || request
        .scope
        .as_ref()
        .and_then(|scope| scope.window_cursor.as_ref())
        .is_some_and(|s| s.len() > 320 || !s.starts_with("at.history.v1."))
      || request.scope.as_ref().is_some_and(|s| s.group_keys.len() > 128)
      || resume.as_ref().is_some_and(|r| {
        !self.valid_subscription_id(&r.subscription_id) || r.generation.len() > 128 || r.revision.len() > 20
      })
    {
      return Err("Invalid session open request".into());
    }
    self.check_session_scope(&request.session_key)?;
    default_history_scope(&mut request);

    // Reserve the identity before the cold source read. Release or a newer
    // request can cancel this ticket without waiting for another session's I/O.
    let (ticket, gate, opening) = {
      let mut store = self.updates.lock().map_err(|_| "Update store lock poisoned")?;
      (
        store.begin_open(&request, &self.session_scope)?,
        store.gate(&request.session_key),
        !store.subscriptions.contains_key(&request.subscription_id) && request.history_cursor.is_none(),
      )
    };
    let id = request.subscription_id.clone();
    let prepared = (|| {
      let locator = self.validated_session(&request.session_key, opening)?;
      if self.relay.covers(locator.provider) {
        self.relay.load(&locator)?;
      }
      Ok::<_, String>(())
    })();
    // Never wait for a source while holding the registry. Publication also
    // acquires this source's gate before selecting a revision to diff against.
    let _guard = gate.lock().map_err(|_| "Session update lock poisoned")?;
    let result = prepared.and_then(|()| {
      let (mut subscription, cursor) = {
        let mut store = self.updates.lock().map_err(|_| "Update store lock poisoned")?;
        store.expire_leases(Instant::now());
        store.baseline(&request, &self.session_scope, resume.as_ref())
      };
      let groups = cursor.as_ref().and_then(|_| subscription.group_cursor(&request));
      let history = request.history_cursor.as_deref().or_else(|| {
        let scope = request.scope.as_ref().filter(|s| s.history == HistoryScope::Retained)?;
        scope.window_cursor.as_deref().or_else(|| {
          cursor.as_ref()?;
          subscription.request.scope.as_ref()?.window_cursor.as_deref()
        })
      });
      let projection = self.prepare_projection(
        &request.session_key,
        request.level == UpdateLevel::All,
        history,
        groups.as_ref(),
      )?;
      let generation = source_generation(&projection.page);
      let reset =
        subscription.revision == 0 || generation.is_none() || source_generation(&subscription.state) != generation;
      subscription.request = request;
      let update = subscription.apply_projection(projection, reset, cursor.as_deref());
      Ok::<_, String>((subscription, update))
    });
    let mut store = self.updates.lock().map_err(|_| "Update store lock poisoned")?;
    store.finish_open(&id, &ticket)?;
    let (mut subscription, update) = result?;
    store.expire_leases(Instant::now());
    if !store.subscriptions.contains_key(&id) && store.subscriptions.len() >= MAX_SUBSCRIPTIONS {
      return Err("Too many session subscriptions".into());
    }
    if let Some(proof) = resume
      && store
        .dormant
        .get(&proof.subscription_id)
        .is_some_and(|s| s.session_scope == self.session_scope && s.matches_resume(&subscription.request, &proof))
    {
      store.dormant.remove(&proof.subscription_id);
    }
    subscription.accessed = Instant::now();
    store.subscriptions.insert(id, subscription);
    store.enforce_budget();
    Ok(update)
  }

  pub(crate) fn invalidate_session_subscriptions(&self, key: Option<&str>) -> Vec<SessionReleaseRequest> {
    let Ok(mut store) = self.updates.lock() else {
      return Vec::new();
    };
    store.expire_leases(Instant::now());
    let affected = |sub: &Subscription| key.is_none_or(|key| key == sub.request.session_key);
    store.dormant.retain(|_, sub| !affected(sub));
    store
      .opening
      .retain(|_, open| key.is_some_and(|key| key != open.session_key));
    let mut guest_interests = Vec::new();
    store.subscriptions.retain(|id, sub| {
      if !affected(sub) {
        return true;
      }
      // Owners receive the relay reset. A grant sees only its exact interests.
      if sub.session_scope.is_some() {
        guest_interests.push(SessionReleaseRequest {
          subscription_id: id.clone(),
          session_key: sub.request.session_key.clone(),
        });
      }
      false
    });
    guest_interests
  }

  pub(crate) fn publish_session_updates(&self, key: Option<&str>) -> Vec<SessionUpdate> {
    let keys: HashSet<_> = {
      let Ok(mut store) = self.updates.lock() else {
        return Vec::new();
      };
      store.expire_leases(Instant::now());
      // Include pending opens so a commit during preparation cannot disappear
      // between snapshot selection and installation of the new interest.
      store
        .subscriptions
        .values()
        .map(|s| &s.request.session_key)
        .chain(store.opening.values().map(|s| &s.session_key))
        .filter(|session| key.is_none_or(|k| k == session.as_str()))
        .cloned()
        .collect()
    };
    let mut result = Vec::new();
    for key in keys {
      self.publish_one_session(&key, &mut result);
    }
    result
  }

  #[cfg(test)]
  pub(crate) fn all_displays_current(&self, key: &str) -> bool {
    let subscriptions = self
      .updates
      .lock()
      .unwrap()
      .subscriptions
      .values()
      .filter(|s| s.request.session_key == key)
      .cloned()
      .collect::<Vec<_>>();
    self.already_published(key, &subscriptions)
  }

  /// The open and publication paths share a source gate. A queued wake often
  /// names the exact snapshot just returned to every subscriber. Check the
  /// immutable image and separate attention state before projecting it again.
  fn already_published(&self, key: &str, subscriptions: &[Subscription]) -> bool {
    let Some(first) = subscriptions.first() else {
      return false;
    };
    let Some(image) = &first.image else { return false };
    let attention = first.state["attention_revision"].as_str();
    subscriptions.iter().all(|s| {
      s.session_scope.is_none()
        && s.state["follow_error"].is_null()
        && s.state["attention_revision"].as_str() == attention
        && s
          .image
          .as_ref()
          .is_some_and(|other| image.targets == other.targets && Weak::ptr_eq(&image.source, &other.source))
    }) && self.display_is_current(key, image, attention)
  }

  fn publish_one_session(&self, key: &str, result: &mut Vec<SessionUpdate>) {
    let gate = {
      let Ok(mut store) = self.updates.lock() else { return };
      store.gate(key)
    };
    let Ok(_guard) = gate.lock() else { return };
    let subscriptions: Vec<_> = {
      let Ok(mut store) = self.updates.lock() else { return };
      store.expire_leases(Instant::now());
      store
        .subscriptions
        .values()
        .filter(|s| s.request.session_key == key)
        .cloned()
        .collect()
    };
    if subscriptions.is_empty() || self.already_published(key, &subscriptions) {
      return;
    }
    let shared = |s: &&Subscription| s.session_scope.is_none() && s.reading.is_none();
    let include_all = subscriptions
      .iter()
      .filter(shared)
      .any(|s| s.request.level == UpdateLevel::All);
    let cursor = ProjectionCursor::shared(subscriptions.iter().filter(shared));
    let mut unrestricted = None;
    let mut remaining = subscriptions.iter().filter(shared).count();
    let mut prepared = Vec::new();
    for mut subscription in subscriptions {
      // Permission-scoped reads must use the original visibility rules. Only
      // unrestricted readers at the live edge share the same prepared page.
      let projection = if subscription.session_scope.is_some() || subscription.reading.is_some() {
        let mut service = self.clone();
        service.session_scope = subscription.session_scope.clone();
        service.prepare_projection(
          key,
          subscription.request.level == UpdateLevel::All,
          subscription.reading.as_ref().map(|view| view.cursor.as_str()),
          subscription.projection_cursor().as_ref(),
        )
      } else {
        let page = unrestricted.get_or_insert_with(|| self.prepare_projection(key, include_all, None, cursor.as_ref()));
        remaining -= 1;
        if remaining == 0 {
          unrestricted.take().unwrap()
        } else {
          page
            .as_ref()
            .map(|p| p.for_level(subscription.request.level))
            .map_err(Clone::clone)
        }
      };
      let cursor = subscription.revision.to_string();
      let update = match projection {
        Ok(page) => {
          let reset = source_generation(&subscription.state) != source_generation(&page.page);
          let update = subscription.apply_projection(page, reset, Some(&cursor));
          (update.snapshot || update.revision != cursor).then_some(update)
        }
        Err(error) => subscription.failure(error),
      };
      if let Some(update) = update {
        prepared.push((subscription, update));
      }
    }
    let Ok(mut store) = self.updates.lock() else { return };
    store.expire_leases(Instant::now());
    for (mut subscription, update) in prepared {
      let Some(active) = store.subscriptions.get_mut(&subscription.request.subscription_id) else {
        continue;
      };
      // Release, invalidation and renewals are deliberately concurrent. An
      // invalidation can retire an interest while its source is being read.
      if active.request.session_key != key || active.session_scope != subscription.session_scope {
        continue;
      }
      subscription.accessed = active.accessed;
      *active = subscription;
      result.push(update);
    }
    store.enforce_budget();
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn all_detail_moves_json_bodies_without_changing_the_wire_shape() {
    for native in [None, Some(Value::Null), Some(json!({"body":["δ",{"native":true}]}))] {
      let detail = crate::model::EventDetail {
        event_key: "event.v1.0".into(),
        event: json!({"type":"tool_call","output":"first\nsecond"}),
        content_revision: native.as_ref().map(|_| "revision".into()),
        native,
        is_hidden: false,
        tool_output: Some(crate::model::ToolOutputPreview {
          sections: Vec::new(),
          truncated: false,
          original_size_bytes: 12,
          source_event_key: "event.v1.1".into(),
        }),
      };
      let expected = json!(detail);
      assert_eq!(encode_detail(detail).unwrap(), expected);
    }
  }

  fn subscription(level: UpdateLevel) -> Subscription {
    let mut sub = Subscription::new(
      &OpenSessionRequest {
        subscription_id: "view".into(),
        session_key: "session".into(),
        level,
        resume: None,
        scope: None,
        history_cursor: None,
      },
      None,
    );
    sub.generation = "initial".into();
    sub
  }

  fn message(id: &str, role: &str, delivery: &str, text: &str) -> Value {
    json!({"event_key":id,"type":"message","role":role,"delivery":delivery,"summary":text})
  }

  fn page(events: Vec<Value>, questions: Vec<Value>) -> Value {
    json!({"events":events,"total_events":0,"outstanding_questions":questions,"previous_cursor":null,"next_cursor":null,"history_status":"complete","attention_revision":null,"is_running":false})
  }

  #[test]
  fn genuine_model_separators_and_context_are_retained_at_every_delivery_level() {
    let model = json!({"model":{"model_provider":"test","model_id":"new","display_name":null},"source":"recorded","revision":"new"});
    for level in [
      UpdateLevel::Final,
      UpdateLevel::Messages,
      UpdateLevel::Steps,
      UpdateLevel::All,
    ] {
      for scoped in [false, true] {
        let mut subscription = subscription(level);
        if scoped {
          subscription.request.scope = Some(UpdateScope {
            history: HistoryScope::Retained,
            ..Default::default()
          });
        }
        let mut page = page(
          vec![json!({"event_key":"change","type":"model_changed","summary":"old → new","is_bookkeeping":false})],
          vec![],
        );
        page["current_model"] = model.clone();
        let semantic = page["events"].as_array().unwrap().clone();
        let projected = subscription.update(page, semantic, Vec::new(), true, None);
        assert!(
          projected
            .items
            .iter()
            .any(|item| item["summary"]["type"] == "model_changed"
              && item["kind"] == "notification"
              && item["level"] == "final"),
          "{level:?}: {:?}",
          projected.items
        );
        assert_eq!(projected.state["current_model"], model);
      }
    }
  }

  #[test]
  fn renewal_acknowledges_present_and_missing_ids_without_reading_source_history() {
    let root = tempfile::tempdir().unwrap();
    let service = ViewerService::native(root.path().join("index.sqlite")).unwrap();
    let mut active = subscription(UpdateLevel::Steps);
    // This identity cannot load a body. Renewal still succeeds because it
    // inspects only the existing lease, preserving its accepted projection.
    active.request.session_key = "unresolvable-body-identity".into();
    active.revision = 42;
    active.state = json!({"is_running":true});
    active.accessed = Instant::now() - LEASE / 2;
    let previous_access = active.accessed;
    service
      .updates
      .lock()
      .unwrap()
      .subscriptions
      .insert("view".into(), active);

    let renewal = service
      .renew_session_subscriptions(&["view".into(), "missing".into(), "view".into(), "missing".into()])
      .unwrap();
    assert_eq!(
      serde_json::to_value(renewal).unwrap(),
      json!({"renewed_ids":["view"],"missing_ids":["missing"]})
    );
    let store = service.updates.lock().unwrap();
    let renewed = &store.subscriptions["view"];
    assert!(renewed.accessed > previous_access);
    assert_eq!(renewed.revision, 42);
    assert_eq!(renewed.generation, "initial");
    assert_eq!(renewed.state, json!({"is_running":true}));
    assert_eq!(store.subscriptions.len(), 1);
  }

  #[test]
  fn renewal_expires_leases_before_lookup_and_never_resurrects_them() {
    let root = tempfile::tempdir().unwrap();
    let service = ViewerService::native(root.path().join("index.sqlite")).unwrap();
    let mut expired = subscription(UpdateLevel::Steps);
    expired.accessed = Instant::now() - LEASE;
    let mut other_expired = subscription(UpdateLevel::Steps);
    other_expired.accessed = expired.accessed;
    service
      .updates
      .lock()
      .unwrap()
      .subscriptions
      .extend([("expired".into(), expired), ("unrequested".into(), other_expired)]);

    let renewal = service.renew_session_subscriptions(&["expired".into()]).unwrap();
    assert_eq!(renewal.renewed_ids, Vec::<String>::new());
    assert_eq!(renewal.missing_ids, ["expired"]);
    assert!(service.updates.lock().unwrap().subscriptions.is_empty());
    assert_eq!(
      service.renew_session_subscriptions(&["expired".into()]).unwrap(),
      renewal
    );
  }

  #[test]
  fn releasing_an_open_in_progress_prevents_late_registration() {
    let root = tempfile::tempdir().unwrap();
    let service = ViewerService::native(root.path().join("index.sqlite")).unwrap();
    let request = subscription(UpdateLevel::Steps).request;
    let first = service.updates.lock().unwrap().begin_open(&request, &None).unwrap();
    service
      .release_session(SessionReleaseRequest {
        subscription_id: request.subscription_id.clone(),
        session_key: request.session_key.clone(),
      })
      .unwrap();
    let mut store = service.updates.lock().unwrap();
    let successor = store.begin_open(&request, &None).unwrap();
    assert!(store.finish_open(&request.subscription_id, &first).is_err());
    assert!(store.finish_open(&request.subscription_id, &successor).is_ok());
    assert!(store.opening.is_empty());
    assert!(store.subscriptions.is_empty());
  }

  #[test]
  fn dormant_baselines_yield_to_live_leases_and_require_exact_revision() {
    let mut store = UpdateStore::default();
    let mut first = subscription(UpdateLevel::Steps);
    first.revision = 5;
    first.bytes = MEMORY_TARGET / 2;
    let mut request = first.request.clone();
    store.subscriptions.insert("view".into(), first);
    store.release("view");
    request.subscription_id = "reopen".into();
    let stale = SessionResume {
      subscription_id: "view".into(),
      generation: "initial".into(),
      revision: "4".into(),
      state_hash: String::new(),
    };
    let (mut opened, cursor) = store.baseline(&request, &None, Some(&stale));
    assert!(cursor.is_none());
    assert_ne!(opened.generation, "initial");
    opened.bytes = MEMORY_TARGET;
    store.subscriptions.insert(request.subscription_id, opened);
    store.enforce_budget();
    assert!(store.dormant.is_empty());
    assert!(store.subscriptions.contains_key("reopen"));
  }

  #[test]
  fn scoped_projection_failures_hide_reader_diagnostics() {
    let mut guest = subscription(UpdateLevel::Steps);
    guest.session_scope = Some(Arc::new(HashSet::from(["session".into()])));
    let update = guest.failure("private host diagnostic".into()).unwrap();
    let wire = serde_json::to_string(&update).unwrap();
    assert!(!wire.contains("private host diagnostic"));
    assert_eq!(update.state["error"], "Session updates are temporarily unavailable");
  }

  #[tokio::test]
  async fn source_resets_emit_one_owner_signal_and_only_active_grant_invalidations() {
    let root = tempfile::tempdir().unwrap();
    let service = ViewerService::native(root.path().join("index.sqlite")).unwrap();
    let (events, mut received) = tokio::sync::broadcast::channel(16);
    {
      let mut store = service.updates.lock().unwrap();
      for (id, key, guest, dormant) in [
        ("owner", "replaced", false, false),
        ("guest", "replaced", true, false),
        ("away", "replaced", true, true),
        ("other", "unchanged", false, false),
        ("other-away", "unchanged", false, true),
      ] {
        let mut sub = subscription(UpdateLevel::All);
        sub.request.session_key = key.into();
        sub.request.subscription_id = id.into();
        sub.revision = 3;
        sub.session_scope = guest.then(|| Arc::new(HashSet::from([key.to_owned()])));
        store.subscriptions.insert(id.into(), sub);
        if dormant {
          store.release(id);
        }
      }
    }
    let change = |session_key| crate::relay::RelayChange {
      session_key,
      reset: true,
    };
    crate::runtime::publish_relay_change(service.clone(), &events, change(Some("replaced".into()))).await;
    let guest = received.try_recv().unwrap();
    assert_eq!(guest.event, "session-subscription-invalidated");
    assert_eq!(
      *guest.payload,
      json!({"subscription_id":"guest","session_key":"replaced"})
    );
    let owner = received.try_recv().unwrap();
    assert_eq!(owner.event, "relay-changed");
    assert_eq!(*owner.payload, json!({"session_key":"replaced","reset":true}));
    assert!(received.try_recv().is_err());
    {
      let store = service.updates.lock().unwrap();
      assert_eq!(store.subscriptions.len(), 1);
      assert!(store.subscriptions.contains_key("other"));
      assert_eq!(store.dormant.len(), 1);
      assert!(store.dormant.contains_key("other-away"));
    }
    crate::runtime::publish_relay_change(service.clone(), &events, change(None)).await;
    assert_eq!(received.try_recv().unwrap().event, "relay-changed");
    assert!(received.try_recv().is_err());
    let store = service.updates.lock().unwrap();
    assert!(store.subscriptions.is_empty() && store.dormant.is_empty());
  }

  #[test]
  fn levels_keep_questions_and_errors_but_filter_intermediate_messages_and_tools() {
    let events = vec![
      message("u", "user", "unspecified", "hi"),
      message("step", "assistant", "commentary", "looking"),
      message("final", "assistant", "final", "done"),
      json!({"event_key":"tool","type":"tool_call"}),
      json!({"event_key":"q","type":"question_request"}),
      json!({"event_key":"error","type":"error"}),
    ];
    let final_update =
      subscription(UpdateLevel::Final).update(page(events.clone(), vec![]), events.clone(), vec![], true, None);
    assert_eq!(final_update.items.len(), 4);
    assert!(final_update.items.iter().all(|item| item["level"] == "final"));
    let messages =
      subscription(UpdateLevel::Messages).update(page(events.clone(), vec![]), events.clone(), vec![], true, None);
    assert_eq!(messages.items.len(), 5);
    assert!(
      messages
        .items
        .iter()
        .any(|item| item["item_id"] == "step" && item["level"] == "messages")
    );
    assert!(!messages.items.iter().any(|item| item["item_id"] == "tool"));
    let steps = subscription(UpdateLevel::Steps).update(page(events.clone(), vec![]), events, vec![], true, None);
    assert_eq!(steps.items.len(), 6);
  }

  #[test]
  fn all_tracks_every_source_record_independently_of_semantic_folding_and_detail_keys() {
    let events: Vec<_> = (0..24)
      .map(|index| json!({"event_key":format!("event.v1.{index}"),"event":{"type":"lifecycle","sequence":index}}))
      .collect();
    let mut state = subscription(UpdateLevel::All);
    let first = state.update_with_events(page(vec![], vec![]), vec![], vec![], events.clone(), true, None);
    assert_eq!(first.items.len(), 24);
    assert_eq!(first.event_order.as_ref().unwrap().len(), 24);
    assert_eq!(first.item_order, Some(vec![]));
    let mut changed = events.clone();
    changed[3]["event"]["sequence"] = json!(99);
    let next = state.update_with_events(
      page(vec![], vec![]),
      vec![],
      vec![],
      changed,
      false,
      Some(&first.revision),
    );
    assert_eq!(next.items.len(), 1);
    assert_eq!(next.items[0]["item_id"], "event:event.v1.3");
    assert!(next.event_order.is_none());
    let removed = state.update_with_events(
      page(vec![], vec![]),
      vec![],
      vec![],
      events[..3].to_vec(),
      false,
      Some(&next.revision),
    );
    assert_eq!(removed.removed_items.len(), 21);
    let edit = removed.order_edits.unwrap().event_order.unwrap();
    assert_eq!((edit.start, edit.delete_count), (3, 21));
    assert!(edit.insert.is_empty());
    let steps =
      subscription(UpdateLevel::Steps).update_with_events(page(vec![], vec![]), vec![], vec![], events, true, None);
    assert!(steps.items.is_empty());
    assert_eq!(steps.event_order, Some(vec![]));
  }

  #[test]
  fn appends_send_only_changed_items_and_no_unchanged_order() {
    let mut state = subscription(UpdateLevel::Steps);
    let initial = vec![
      message("u", "user", "unspecified", "hi"),
      message("a", "assistant", "commentary", "reading"),
    ];
    let first = state.update(page(initial.clone(), vec![]), initial.clone(), vec![], true, None);
    let mut next = initial;
    next[1]["summary"] = json!("read complete");
    let update = state.update(
      page(next.clone(), vec![]),
      next.clone(),
      vec![],
      false,
      Some(&first.revision),
    );
    assert!(!update.snapshot);
    assert_eq!(update.items.len(), 1);
    assert!(update.item_order.is_none());
    assert!(update.order_edits.is_none());
    assert_eq!(update.base_state_hash.as_ref(), Some(&first.state_hash));
    assert_ne!(update.state_hash, first.state_hash);
    let unchanged = state.update(page(next.clone(), vec![]), next, vec![], false, Some(&update.revision));
    assert_eq!(unchanged.revision, update.revision);
    assert_eq!(unchanged.state_hash, update.state_hash);
    assert_eq!(unchanged.base_state_hash.as_ref(), Some(&update.state_hash));
    assert!(unchanged.items.is_empty());
  }

  #[test]
  fn append_wire_size_is_independent_of_the_retained_order_length() {
    let mut subscription = subscription(UpdateLevel::Steps);
    let mut events: Vec<_> = (0..1000)
      .map(|i| message(&format!("existing-message-{i}"), "user", "unspecified", "earlier"))
      .collect();
    let first = subscription.update(page(events.clone(), vec![]), events.clone(), vec![], true, None);
    assert_eq!(first.state_hash.len(), 64);
    assert!(
      first
        .state_hash
        .bytes()
        .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    );
    assert!(first.base_state_hash.is_none());
    events.push(message("new-message", "assistant", "final", "latest"));
    let next = subscription.update(
      page(events.clone(), vec![]),
      events,
      vec![],
      false,
      Some(&first.revision),
    );
    let wire = serde_json::to_string(&next).unwrap();
    assert!(wire.len() < 1500, "one appended message used {} bytes", wire.len());
    assert!(!wire.contains("existing-message-"));
    let edit = json!({"start":1000,"delete_count":0,"insert":["new-message"]});
    assert_eq!(
      json!(next.order_edits),
      json!({"item_order":edit,"semantic_order":edit})
    );
    assert_eq!(next.base_state_hash.as_ref(), Some(&first.state_hash));
  }

  #[test]
  fn order_splice_reconstructs_insertion_deletion_and_reordering() {
    let before = ["a", "b", "c", "d"].map(String::from);
    for (after, start, delete_count, insert) in [
      (vec!["x", "a", "b", "c", "d"], 0, 0, vec!["x"]),
      (vec!["a", "c", "d"], 1, 1, vec![]),
      (vec!["a", "c", "b", "d"], 1, 2, vec!["c", "b"]),
      (vec![], 0, 4, vec![]),
    ] {
      let after: Vec<_> = after.into_iter().map(String::from).collect();
      let edit = OrderEdit::between(&before, &after).unwrap();
      assert_eq!((edit.start, edit.delete_count), (start, delete_count));
      assert_eq!(edit.insert, insert);
      let mut rebuilt = before.to_vec();
      rebuilt.splice(edit.start..edit.start + edit.delete_count, edit.insert);
      assert_eq!(rebuilt, after);
    }
    assert!(OrderEdit::between(&before, &before).is_none());
  }

  #[test]
  fn revision_commitment_binds_predecessor_and_order_for_equal_counters() {
    let mut left = subscription(UpdateLevel::Steps);
    let mut right = subscription(UpdateLevel::Steps);
    let a = message("a", "user", "unspecified", "A");
    let b = message("b", "user", "unspecified", "B");
    let initial =
      |sub: &mut Subscription, items: Vec<Value>| sub.update(page(items.clone(), vec![]), items, vec![], true, None);
    let first = initial(&mut left, vec![a.clone(), b.clone()]);
    let reversed = initial(&mut right, vec![b.clone(), a.clone()]);
    assert_ne!(first.state_hash, reversed.state_hash);
    let edit = |sub: &mut Subscription, cursor: &str| {
      let items = vec![a.clone(), b.clone(), message("c", "assistant", "final", "C")];
      sub.update(page(items.clone(), vec![]), items, vec![], false, Some(cursor))
    };
    let left_final = edit(&mut left, &first.revision);
    let right_final = edit(&mut right, &reversed.revision);
    assert_eq!(left_final.revision, right_final.revision);
    assert_ne!(left_final.state_hash, right_final.state_hash);
    assert_eq!(left_final.base_state_hash, Some(first.state_hash));
    assert_eq!(right_final.base_state_hash, Some(reversed.state_hash));
  }

  #[test]
  fn resolving_questions_changes_control_state_without_resending_messages() {
    let mut state = subscription(UpdateLevel::Final);
    let events = vec![message("u", "user", "unspecified", "hi")];
    let first = state.update(
      page(
        events.clone(),
        vec![json!({"event_key":"q","requires_input":true,"unanswered_count":1})],
      ),
      events.clone(),
      vec![],
      true,
      None,
    );
    let resolved = state.update(
      page(events.clone(), vec![]),
      events,
      vec![],
      false,
      Some(&first.revision),
    );
    assert!(resolved.items.is_empty());
    assert_eq!(resolved.state["outstanding_questions"], json!([]));
    assert_ne!(resolved.revision, first.revision);
    assert_ne!(resolved.state_hash, first.state_hash);
    assert_eq!(resolved.base_state_hash, Some(first.state_hash));
    assert!(resolved.order_edits.is_none());
  }

  #[test]
  fn work_groups_do_not_hide_semantic_step_messages() {
    let mut state = subscription(UpdateLevel::Steps);
    let grouped = vec![json!({"event_key":"work","type":"trajectory","trajectory":{"status":"working"}})];
    let semantic = vec![
      message("comment", "assistant", "commentary", "checking"),
      json!({"event_key":"tool","type":"tool_call"}),
    ];
    let mut current = page(grouped, vec![]);
    current["is_running"] = json!(true);
    let update = state.update(current, semantic, vec![], true, None);
    assert_eq!(update.items.len(), 2);
    assert_eq!(update.groups.len(), 1);
    assert_eq!(update.item_order, Some(vec!["work".into()]));
    assert_eq!(update.semantic_order, Some(vec!["comment".into(), "tool".into()]));
    assert_eq!(update.state["is_running"], true);
  }

  #[test]
  fn session_running_state_does_not_follow_historical_or_scoped_work_groups() {
    for (is_running, display_status) in [(false, "working"), (true, "unknown")] {
      let mut state = subscription(UpdateLevel::Steps);
      state.request.scope = Some(UpdateScope::default());
      let grouped = vec![
        json!({"event_key":"work","type":"trajectory","child_keys":["tool"],"trajectory":{"status":display_status}}),
      ];
      let semantic = vec![json!({"event_key":"tool","type":"tool_call"})];
      let mut current = page(grouped, vec![]);
      current["is_running"] = json!(is_running);
      let update = state.update(current, semantic, vec![], true, None);
      assert_eq!(update.state["is_running"], is_running);
    }
  }

  #[test]
  fn gaps_and_replacements_produce_complete_snapshots() {
    let mut state = subscription(UpdateLevel::Steps);
    let events = vec![message("u", "user", "unspecified", "hi")];
    let first = state.update(page(events.clone(), vec![]), events.clone(), vec![], true, None);
    let gap = state.update(
      page(events.clone(), vec![]),
      events.clone(),
      vec![],
      false,
      Some("missing"),
    );
    assert!(gap.snapshot);
    assert_eq!(gap.items.len(), 1);
    let reset = state.update(page(vec![], vec![]), vec![], vec![], true, Some(&first.revision));
    assert!(reset.snapshot);
    assert_ne!(reset.generation, first.generation);
    assert_eq!(reset.item_order, Some(vec![]));
  }

  #[test]
  fn details_are_delivered_and_removed_at_item_scope() {
    let mut state = subscription(UpdateLevel::All);
    let first = state.update(
      page(vec![], vec![]),
      vec![],
      vec![("tool".into(), json!({"output":"first"}))],
      true,
      None,
    );
    let next = state.update(
      page(vec![], vec![]),
      vec![],
      vec![("tool".into(), json!({"output":"second"}))],
      false,
      Some(&first.revision),
    );
    assert_eq!(next.items[0]["detail"]["output"], "second");
    let removed = state.update(page(vec![], vec![]), vec![], vec![], false, Some(&next.revision));
    assert_eq!(removed.removed_items, vec!["detail:tool"]);
  }
  #[test]
  fn source_errors_preserve_display_and_recovery_retires_the_notification() {
    let mut state = subscription(UpdateLevel::Steps);
    let events = vec![message("u", "user", "unspecified", "hi")];
    let first = state.update(page(events.clone(), vec![]), events.clone(), vec![], true, None);
    let failed = state.failure("source unavailable".into()).unwrap();
    assert_eq!(failed.base_state_hash.as_ref(), Some(&first.state_hash));
    assert_ne!(failed.state_hash, first.state_hash);
    assert_eq!(failed.items[0]["notification"]["message"], "source unavailable");
    assert!(state.failure("source unavailable".into()).is_none());
    let recovered = state.update(
      page(events.clone(), vec![]),
      events,
      vec![],
      false,
      Some(&failed.revision),
    );
    assert!(recovered.items.is_empty());
    assert_eq!(recovered.removed_items, vec!["notification:source-error"]);
    assert_eq!(recovered.base_state_hash.as_ref(), Some(&failed.state_hash));
    assert_ne!(recovered.state_hash, failed.state_hash);
    assert!(recovered.state.get("error").is_none());
  }
}
