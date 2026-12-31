//! Bounded replay for explicit local bindings and automatic peer subscriptions.
//! A peer join can cover the middle of a turn. Its initial snapshot shares
//! the notification budget and must be evicted before any of its suffix.
use super::*;
use std::{collections::VecDeque, sync::Weak};
use tokio::sync::watch;

const MAX_EVENTS: usize = 8192;
const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_CURSOR_BYTES: usize = 16 * 1024;

pub(super) struct Frame(Arc<[u8]>);

impl Frame {
  pub(super) fn capture(method: &str, native: &Value) -> Option<Self> {
    if native.get("id").is_some() || native["method"] != method || native["params"]["threadId"].as_str().is_none() {
      return None;
    }
    if method == "thread/settings/updated" {
      let settings = &native["params"]["threadSettings"];
      let public = json!({"method":method, "params":{
        "threadId":native["params"]["threadId"],
        "threadSettings": {"model": settings["model"].as_str(),"modelProvider":settings["modelProvider"].as_str()}
      }});
      return Some(Self(serde_json::to_vec(&public).ok()?.into()));
    }
    // Explicitly admit public history notifications only. In particular,
    // neither approval callbacks nor raw Responses API items are history.
    if !matches!(
      method,
      "turn/started"
        | "turn/completed"
        | "item/started"
        | "item/completed"
        | "item/agentMessage/delta"
        | "item/reasoning/summaryTextDelta"
        | "item/reasoning/textDelta"
        | "item/plan/delta"
        | "item/commandExecution/outputDelta"
        | "item/fileChange/outputDelta"
        | "thread/tokenUsage/updated"
        | "thread/goal/updated"
        | "thread/goal/cleared"
        | "error"
    ) {
      return None;
    }
    #[derive(serde::Serialize)]
    struct Public<'a> {
      method: &'a str,
      params: &'a Value,
    }
    Some(Self(
      serde_json::to_vec(&Public {
        method,
        params: &native["params"],
      })
      .ok()?
      .into(),
    ))
  }
}

struct Stream {
  id: String,
  context: wire::ThreadHistoryContext,
  created: bool,
  lost_through: u64,
  revision: watch::Sender<u64>,
}

struct Entry {
  thread: String,
  revision: u64,
  frame: Frame,
  initial: bool,
}

/// Share the budget across the adapter, including sessions with no readers.
#[derive(Default)]
pub(super) struct Streams {
  threads: BTreeMap<String, Stream>,
  log: VecDeque<Entry>,
  bytes: usize,
}

impl Streams {
  pub(super) fn open(&mut self, id: &str, created: bool, thread: &Value) {
    self.open_context(
      wire::ThreadHistoryContext {
        id: id.into(),
        cwd: thread["cwd"].as_str().map(str::to_owned),
        created_at: thread["createdAt"].as_i64(),
        model: thread["model"].as_str().map(str::to_owned),
        model_provider: thread["modelProvider"].as_str().map(str::to_owned),
      },
      created,
    );
  }

  fn open_context(&mut self, context: wire::ThreadHistoryContext, created: bool) -> &Stream {
    self.threads.entry(context.id.clone()).or_insert_with(|| Stream {
      id: uuid::Uuid::new_v4().to_string(),
      context,
      created,
      lost_through: 0,
      revision: watch::channel(0).0,
    })
  }

  pub(super) fn close(&mut self, id: &str) {
    if self.threads.remove(id).is_some() {
      self.discard(id);
    }
  }

  fn discard(&mut self, id: &str) {
    self.log.retain(|entry| {
      if entry.thread != id {
        return true;
      }
      self.bytes -= entry.frame.0.len();
      false
    });
  }

  /// Mark a gap in notifications, including the interval before a peer
  /// joined. Readers must fetch a page before applying the new suffix.
  #[cfg(unix)]
  pub(super) fn rebase(&mut self, id: &str, initial_turn: Option<Arc<[u8]>>) {
    self.discard(id);
    let Some(stream) = self.threads.get_mut(id) else { return };
    let revision = *stream.revision.borrow() + 1;
    stream.lost_through = revision;
    if let Some(turn) = initial_turn {
      self.append(id, revision, Frame(turn), true);
    }
    self.threads[id].revision.send_replace(revision);
  }

  pub(super) fn push(&mut self, id: &str, frame: Frame) {
    let Some(stream) = self.threads.get(id) else { return };
    let revision = *stream.revision.borrow() + 1;
    self.append(id, revision, frame, false);
    self.threads[id].revision.send_replace(revision);
  }

  fn append(&mut self, id: &str, revision: u64, frame: Frame, initial: bool) {
    self.bytes += frame.0.len();
    self.log.push_back(Entry {
      thread: id.to_owned(),
      revision,
      frame,
      initial,
    });
    while self.log.len() > MAX_EVENTS || self.bytes > MAX_BYTES {
      let removed = self.log.pop_front().expect("nonempty history");
      self.bytes -= removed.frame.0.len();
      if let Some(stream) = self.threads.get_mut(&removed.thread) {
        stream.lost_through = removed.revision;
      }
    }
  }

  fn after(&self, id: &str, since: Option<u64>) -> Result<ThreadEvents, InteractionError> {
    let stream = self.threads.get(id).ok_or_else(stale)?;
    let revision = *stream.revision.borrow();
    let last = since.unwrap_or_default();
    if last > revision {
      return Err(stale());
    }
    let count = revision - last.max(stream.lost_through);
    let mut entries = self.log.iter().rev().filter(|entry| entry.thread == id);
    let mut events: Vec<_> = entries
      .by_ref()
      .take(count as usize)
      .map(|entry| entry.frame.0.clone())
      .collect();
    events.reverse();
    let initial_turn = if since.is_none() && stream.lost_through != 0 {
      entries
        .next()
        .filter(|entry| entry.initial)
        .map(|entry| entry.frame.0.clone())
    } else {
      None
    };
    Ok(ThreadEvents {
      context: since.is_none().then(|| stream.context.clone()),
      initial_turn,
      revision,
      requires_page: last < stream.lost_through || (since.is_none() && !stream.created),
      events,
    })
  }
}

fn stale() -> InteractionError {
  InteractionError::new(ErrorKind::StaleTarget, "Codex is no longer serving this thread")
}

/// Ordered, already-redacted JSON notifications for a single native thread.
pub struct ThreadEvents {
  pub context: Option<wire::ThreadHistoryContext>,
  /// A redacted native turn captured at the start of the retained suffix.
  pub initial_turn: Option<Arc<[u8]>>,
  pub revision: u64,
  pub requires_page: bool,
  pub events: Vec<Arc<[u8]>>,
}

/// Read-only capability. A display lease cannot keep the app-server alive.
#[derive(Clone)]
pub struct ThreadHistory {
  origin: Origin,
  id: String,
  stream_id: String,
  changes: watch::Receiver<u64>,
}

#[derive(Clone)]
enum Origin {
  Bound(Weak<Inner>),
  #[cfg(unix)]
  Observed {
    transport: Weak<Transport>,
    replay: Weak<Mutex<observer::PeerHistory>>,
  },
  #[cfg(unix)]
  Saved {
    transport: Weak<Transport>,
    context: Arc<wire::ThreadHistoryContext>,
  },
}

impl CodexAdapter {
  /// This never starts, attaches, resumes or otherwise takes control of a thread.
  pub fn managed_history(&self, target: &SessionTarget) -> Option<ThreadHistory> {
    self.inner.check_target(target).ok()?;
    let id = target.session_id.as_ref()?;
    let snapshot = self.inner.snapshot.lock().unwrap_or_else(|e| e.into_inner());
    if !self.inner.descriptor.capabilities.native_session_history || !snapshot.bound.contains(id) {
      return None;
    }
    let stream = snapshot.history.threads.get(id)?;
    Some(ThreadHistory {
      origin: Origin::Bound(Arc::downgrade(&self.inner)),
      id: id.clone(),
      stream_id: stream.id.clone(),
      changes: stream.revision.subscribe(),
    })
  }
}

impl ThreadHistory {
  /// Changes on every new activation, even for a reused native thread ID.
  pub fn stream_id(&self) -> &str {
    &self.stream_id
  }

  pub fn changes(&self) -> watch::Receiver<u64> {
    self.changes.clone()
  }

  #[cfg(unix)]
  pub(super) fn observed(
    transport: &Arc<Transport>,
    replay: &Arc<Mutex<observer::PeerHistory>>,
    context: wire::ThreadHistoryContext,
  ) -> Self {
    let mut buffer = replay.lock().unwrap_or_else(|e| e.into_inner());
    let stream = buffer.streams.open_context(context, false);
    Self {
      id: stream.context.id.clone(),
      stream_id: stream.id.clone(),
      changes: stream.revision.subscribe(),
      origin: Origin::Observed {
        transport: Arc::downgrade(transport),
        replay: Arc::downgrade(replay),
      },
    }
  }

  #[cfg(unix)]
  pub(super) fn saved(
    transport: &Arc<Transport>,
    context: wire::ThreadHistoryContext,
    changes: watch::Receiver<u64>,
  ) -> Self {
    Self {
      id: context.id.clone(),
      stream_id: uuid::Uuid::new_v4().to_string(),
      changes,
      origin: Origin::Saved {
        transport: Arc::downgrade(transport),
        context: Arc::new(context),
      },
    }
  }

  fn current_binding(inner: &Weak<Inner>) -> Result<Arc<Inner>, InteractionError> {
    let inner = inner.upgrade().ok_or_else(stale)?;
    inner.ensure_open()?;
    if inner.disconnected.load(Ordering::Acquire) {
      return Err(stale());
    }
    Ok(inner)
  }

  fn transport(&self) -> Result<Arc<Transport>, InteractionError> {
    if self.changes.has_changed().is_err() {
      return Err(stale());
    }
    match &self.origin {
      Origin::Bound(inner) => Ok(Self::current_binding(inner)?.transport.clone()),
      #[cfg(unix)]
      Origin::Observed { transport, .. } | Origin::Saved { transport, .. } => {
        transport.upgrade().filter(|t| !t.is_closed()).ok_or_else(stale)
      }
    }
  }

  pub fn events_after(&self, revision: Option<u64>) -> Result<ThreadEvents, InteractionError> {
    match &self.origin {
      Origin::Bound(inner) => {
        let inner = Self::current_binding(inner)?;
        let snapshot = inner.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        if self.changes.has_changed().is_err() {
          return Err(stale());
        }
        snapshot.history.after(&self.id, revision)
      }
      #[cfg(unix)]
      Origin::Observed { replay, .. } => {
        let replay = replay.upgrade().ok_or_else(stale)?;
        let buffer = replay.lock().unwrap_or_else(|e| e.into_inner());
        self.transport()?;
        buffer.streams.after(&self.id, revision)
      }
      #[cfg(unix)]
      Origin::Saved { context, .. } => {
        self.transport()?;
        let current = *self.changes.borrow();
        if revision.is_some_and(|previous| previous > current) {
          return Err(stale());
        }
        Ok(ThreadEvents {
          context: revision.is_none().then(|| (**context).clone()),
          initial_turn: None,
          revision: current,
          requires_page: revision != Some(current),
          events: Vec::new(),
        })
      }
    }
  }

  /// Full native items for a bounded number of turns, newest first. Private
  /// reads never reconcile active-turn state or enter the public event pump.
  pub async fn turns(&self, cursor: Option<&str>, limit: usize) -> Result<wire::ThreadTurnsPage, InteractionError> {
    let transport = self.transport()?;
    if !(1..=16).contains(&limit) || cursor.is_some_and(|s| s.is_empty() || s.len() > MAX_CURSOR_BYTES) {
      return Err(InteractionError::invalid("Invalid Codex history page request"));
    }
    let mut params = json!({"threadId":self.id,"limit":limit,"sortDirection":"desc","itemsView":"full"});
    if let Some(cursor) = cursor {
      params["cursor"] = json!(cursor);
    }
    let value = transport.rpc_private("thread/turns/list", params).await?;
    self.transport()?;
    decode_page(value, &self.id, cursor, limit)
  }
}

pub(super) fn decode_page(
  mut value: Value,
  id: &str,
  cursor: Option<&str>,
  limit: usize,
) -> Result<wire::ThreadTurnsPage, InteractionError> {
  let invalid = || InteractionError::unavailable("Invalid Codex turn history page");
  // Turn is also used for start receipts, which may omit items. Treating a
  // partial history reply as an empty turn would silently lose observations.
  if value.get("threadId").is_some_and(|thread| thread != id)
    || value["data"]
      .as_array()
      .is_none_or(|turns| turns.len() > limit || turns.iter().any(|turn| !turn["items"].is_array()))
  {
    return Err(invalid());
  }
  dynamic_tools::redact_turns(value.get_mut("data"));
  let page: wire::ThreadTurnsPage = serde_json::from_value(value).map_err(|_| invalid())?;
  let mut ids = BTreeSet::new();
  if page
    .next_cursor
    .as_deref()
    .is_some_and(|c| c.is_empty() || c.len() > MAX_CURSOR_BYTES || Some(c) == cursor || page.data.is_empty())
    || page.data.iter().any(|turn| {
      !mapping::valid_id(&turn.id)
        || !ids.insert(&turn.id)
        || turn.extra.get("itemsView").is_some_and(|view| view != "full")
        || turn.extra.get("threadId").is_some_and(|thread| thread != id)
    })
  {
    return Err(invalid());
  }
  Ok(page)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn eviction_only_invalidates_readers_that_missed_a_record() {
    let mut streams = Streams::default();
    streams.open("one", true, &json!({}));
    streams.open("two", true, &json!({}));
    streams.push("unknown", Frame(Arc::from([0])));
    streams.push("one", Frame(Arc::from([0])));
    streams.push("two", Frame(Arc::from([1])));
    for _ in 1..MAX_EVENTS {
      streams.push("one", Frame(Arc::from([2])));
    }
    assert_eq!(streams.bytes, MAX_EVENTS);
    assert!(streams.after("one", None).unwrap().requires_page);
    let retained = streams.after("one", Some(1)).unwrap();
    assert!(!retained.requires_page);
    assert_eq!(retained.events.len(), MAX_EVENTS - 1);
    let sibling = streams.after("two", None).unwrap();
    assert!(!sibling.requires_page);
    assert_eq!(&*sibling.events[0], &[1]);
    streams.close("one");
    assert_eq!(streams.bytes, 1);
    assert!(streams.after("one", None).is_err());
    streams.push("two", Frame(vec![0; MAX_BYTES + 1].into()));
    assert_eq!(streams.bytes, 0);
    let gap = streams.after("two", Some(1)).unwrap();
    assert!(gap.requires_page && gap.events.is_empty());
    assert!(!streams.after("two", Some(gap.revision)).unwrap().requires_page);
  }

  #[test]
  fn never_store_requests_callbacks_or_raw_provider_traffic() {
    for method in [
      "item/tool/call",
      "item/commandExecution/requestApproval",
      "rawResponseItem/completed",
      "thread/realtime/item/started",
      "unknown",
    ] {
      let frame = json!({"method":method,"params":{"threadId":"one"}});
      assert!(Frame::capture(method, &frame).is_none());
    }
    let request = json!({"id":18,"method":"item/started","params":{"threadId":"one"}});
    assert!(Frame::capture("item/started", &request).is_none());
  }

  #[cfg(unix)]
  #[test]
  fn a_join_snapshot_has_a_revision_boundary_and_shares_the_replay_budget() {
    let mut streams = Streams::default();
    streams.open("peer", false, &json!({}));
    streams.push("peer", Frame(Arc::from([1])));
    streams.rebase("peer", Some(Arc::from([2])));
    streams.push("peer", Frame(Arc::from([3])));
    let all = streams.after("peer", None).unwrap();
    assert_eq!(all.initial_turn.as_deref(), Some(&[2][..]));
    assert_eq!(all.events.len(), 1);
    assert_eq!(all.events[0].as_ref(), &[3]);
    assert!(streams.after("peer", Some(1)).unwrap().requires_page);
    let after = streams.after("peer", Some(2)).unwrap();
    assert!(!after.requires_page && after.initial_turn.is_none());
    for _ in 0..MAX_EVENTS {
      streams.push("peer", Frame(Arc::from([4])));
    }
    let evicted = streams.after("peer", None).unwrap();
    assert!(evicted.requires_page && evicted.initial_turn.is_none());
    assert_eq!(evicted.events.len(), MAX_EVENTS);
    streams.rebase("peer", None);
    assert_eq!(streams.bytes, 0);
    assert!(streams.after("peer", Some(evicted.revision)).unwrap().requires_page);
  }
}
