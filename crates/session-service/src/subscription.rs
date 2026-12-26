use std::{sync::Arc, time::Duration};

use tokio::net::TcpStream;
use tokn_session_core::{NormalizedRecord, Provider};
use tokn_session_engine::{Events, RecordEdit, SessionState, Transaction};

use crate::protocol::*;
use tokn_session_source::window::WindowSource;

pub struct RelayCatalog {
  pub entries: Vec<SourceEntry>,
  pub providers: Vec<Provider>,
  pub native: bool,
  pub warnings: Vec<String>,
}

enum Input {
  Socket(Box<dyn tokio::io::AsyncRead + Send + Unpin>),
  Local(LocalInput),
}

struct LocalInput {
  frames: tokio::sync::mpsc::Receiver<Delivery>,
  handler: tokio::task::AbortHandle,
}

/// Only the embedded transport can attach a journal to a window boundary.
/// Neither the journal nor its handle is part of the socket protocol.
pub(crate) struct Delivery {
  pub frame: Frame,
  pub charge: usize,
  pub source: Option<Box<WindowSource>>,
}

impl Delivery {
  pub fn new(frame: Frame, charge: usize) -> Self {
    Self {
      frame,
      charge,
      source: None,
    }
  }
}

impl Drop for LocalInput {
  fn drop(&mut self) {
    self.handler.abort();
  }
}

impl Input {
  async fn next(&mut self) -> Result<Delivery, String> {
    let received = tokio::time::timeout(Duration::from_secs(10), async {
      match self {
        Input::Socket(stream) => read_sized_frame(stream)
          .await
          .map(|(frame, bytes)| Delivery::new(frame, bytes)),
        Input::Local(input) => input
          .frames
          .recv()
          .await
          .ok_or_else(|| "Embedded session reader closed".to_owned()),
      }
    })
    .await
    .map_err(|_| "Relay response timed out")??;
    match received {
      Delivery {
        frame: Frame::Error { message },
        ..
      } => Err(message),
      value => Ok(value),
    }
  }
}

#[derive(Clone)]
pub enum Connection {
  Tcp(String),
  Embedded(Arc<crate::server::Service>),
}

/// Compact rows rely on the embedded journal for inspection. Socket
/// snapshots and export consumers receive complete records.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PayloadMode {
  Compact,
  Complete,
}

async fn connect(
  connection: &Connection,
  action: Action,
  local: PayloadMode,
) -> Result<(Input, Vec<Provider>, bool), String> {
  let mut stream = match connection {
    Connection::Tcp(endpoint) => {
      let mut stream = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(local_endpoint(endpoint)?))
        .await
        .map_err(|_| "Relay connection timed out")?
        .map_err(|e| e.to_string())?;
      write_frame(
        &mut stream,
        &Request {
          version: PROTOCOL_VERSION,
          action,
        },
      )
      .await?;
      Input::Socket(Box::new(stream))
    }
    Connection::Embedded(service) => {
      let (sender, frames) = tokio::sync::mpsc::channel(4);
      let service = service.clone();
      let handler = tokio::spawn(async move {
        let mut output = crate::server::Output::Local(sender.clone());
        if let Err(message) = service.respond(action, &mut output, local).await {
          let _ = sender.send(Delivery::new(Frame::Error { message }, 0)).await;
        }
      });
      Input::Local(LocalInput {
        frames,
        handler: handler.abort_handle(),
      })
    }
  };
  match stream.next().await?.frame {
    Frame::Hello {
      version: PROTOCOL_VERSION,
      native,
      providers,
    } => Ok((stream, providers, native)),
    _ => Err("Unsupported Relay handshake".into()),
  }
}

pub async fn load_catalog(endpoint: &str) -> Result<RelayCatalog, String> {
  load_catalog_from(&Connection::Tcp(endpoint.into())).await
}

pub async fn load_catalog_from(connection: &Connection) -> Result<RelayCatalog, String> {
  let (mut stream, providers, native) = connect(connection, Action::Catalog, PayloadMode::Complete).await?;
  let mut entries = Vec::new();
  let mut bytes = 0usize;
  loop {
    match stream.next().await?.frame {
      Frame::Header { entry } => {
        bytes = bytes.saturating_add(serde_json::to_vec(&entry).map_err(|e| e.to_string())?.len());
        if bytes > MAX_CATALOG_PAYLOAD_BYTES {
          return Err("Relay catalog exceeds the buffered catalog budget".into());
        }
        entries.push(entry);
      }
      Frame::CatalogEnd { warnings } => {
        return Ok(RelayCatalog {
          entries,
          providers,
          native,
          warnings,
        });
      }
      _ => return Err("Unexpected Relay catalog frame".into()),
    }
  }
}

pub struct SessionSubscription {
  stream: Input,
  generation: String,
  revision: u64,
  events: Events,
  event_offset: usize,
  has_earlier: bool,
}

#[derive(Debug)]
pub struct SessionSnapshot {
  pub generation: String,
  pub revision: String,
  pub event_offset: usize,
  pub has_earlier: bool,
  pub estimated_bytes: usize,
  pub loaded: SessionState,
}

fn check_retained_bytes(pending: &Transaction, limit: usize) -> Result<(), String> {
  if pending.retained_bytes() > limit {
    return Err("Relay history window exceeds the retained payload budget".into());
  }
  Ok(())
}

async fn append_display_batch(
  mut pending: Transaction,
  rows: Vec<(NormalizedRecord, usize)>,
  offset: usize,
  limit: usize,
) -> Result<Transaction, String> {
  for (i, (mut record, start)) in rows.into_iter().enumerate() {
    // One local transfer may contain thousands of rows. Give other
    // subscriptions time to run without yielding on every observation.
    if i > 0 && i % 1024 == 0 {
      tokio::task::yield_now().await;
    }
    let skip = offset.saturating_sub(start);
    if start.saturating_sub(offset) != pending.len() || (skip != 0 && (i != 0 || skip >= record.events.len())) {
      return Err("Misaligned compact history batch".into());
    }
    if skip != 0 {
      record.events.drain(..skip);
    }
    let charge = tokn_session_source::window::encoded_size(&record).map_err(|e| e.to_string())?;
    pending = pending.apply(RecordEdit::Append, record, charge)?;
    check_retained_bytes(&pending, limit)?;
  }
  Ok(pending)
}

impl SessionSubscription {
  pub async fn connect(endpoint: &str, session_key: &str) -> Result<Self, String> {
    Self::connect_from(&Connection::Tcp(endpoint.into()), session_key).await
  }

  pub async fn connect_from(connection: &Connection, session_key: &str) -> Result<Self, String> {
    Self::connect_action(
      connection,
      Action::Follow {
        session_key: session_key.into(),
      },
      PayloadMode::Complete,
    )
    .await
  }

  /// Follow recent turns and retain a bounded live tail.
  pub async fn follow(connection: &Connection, session_key: &str) -> Result<Self, String> {
    Self::connect_action(
      connection,
      Action::Follow {
        session_key: session_key.into(),
      },
      PayloadMode::Compact,
    )
    .await
  }

  pub async fn read_window(
    connection: &Connection,
    session_key: String,
    generation: String,
    seek: WindowSeek,
  ) -> Result<(SessionSnapshot, usize, Option<usize>), String> {
    let mut subscription = Self::connect_action(
      connection,
      Action::ReadWindow {
        session_key,
        generation: generation.clone(),
        seek,
      },
      PayloadMode::Complete,
    )
    .await?;
    let Frame::Page { anchor, next } = subscription.stream.next().await?.frame else {
      return Err("Missing Relay page boundary".into());
    };
    let page = subscription.next_display().await?.0;
    let start = page.event_offset;
    if page.generation != generation
      || anchor < start
      || anchor - start >= page.loaded.events.len()
      || next.is_some_and(|mid| mid <= anchor || mid - start >= page.loaded.events.len())
    {
      return Err("Invalid Relay page boundary".into());
    }
    Ok((page, anchor, next))
  }

  async fn connect_action(connection: &Connection, action: Action, local: PayloadMode) -> Result<Self, String> {
    let (stream, _, _) = connect(connection, action, local).await?;
    Ok(Self {
      stream,
      generation: String::new(),
      revision: 0,
      events: Events::default(),
      event_offset: 0,
      has_earlier: false,
    })
  }

  /// No partial snapshot escapes this method. Interrupted transactions leave
  /// the caller's last committed snapshot intact and require reconnection.
  pub async fn next_snapshot(&mut self) -> Result<SessionSnapshot, String> {
    self.next_snapshot_with_limit(MAX_RETAINED_WINDOW_BYTES).await
  }

  async fn next_snapshot_with_limit(&mut self, max_retained_bytes: usize) -> Result<SessionSnapshot, String> {
    self
      .read_snapshot(max_retained_bytes)
      .await
      .map(|(snapshot, _)| snapshot)
  }

  pub async fn next_display(&mut self) -> Result<(SessionSnapshot, Option<Box<WindowSource>>), String> {
    self.read_snapshot(MAX_RETAINED_WINDOW_BYTES).await
  }

  async fn read_snapshot(
    &mut self,
    max_retained_bytes: usize,
  ) -> Result<(SessionSnapshot, Option<Box<WindowSource>>), String> {
    let (generation, revision, reset, header, history_status) = loop {
      match self.stream.next().await?.frame {
        Frame::Begin {
          generation,
          revision,
          reset,
          header,
          history_status,
        } => break (generation, revision, reset, header, history_status),
        Frame::Heartbeat => continue,
        _ => return Err("Expected Relay snapshot boundary".into()),
      }
    };
    let _stage = tokn_session_source::timing::stage("engine_apply");
    // Window generations become part of every viewer event identity. Bound
    // this token separately from the frame limit to avoid per-event expansion.
    if generation.is_empty() || generation.len() > 128 {
      return Err("Invalid Relay snapshot generation".into());
    }
    let sequence: u64 = revision.parse().map_err(|_| "Invalid Relay revision")?;
    if !reset && (generation != self.generation || sequence <= self.revision) {
      return Err("Relay cursor mismatch; resnapshot required".into());
    }
    let mut pending = if reset {
      Events::default().transaction()
    } else {
      self.events.transaction()
    };
    let mut event_offset = if reset { 0 } else { self.event_offset };
    let mut has_earlier = !reset && self.has_earlier;
    let mut model_baseline = None;
    let mut saw_window = false;
    let mut source = None;
    let mut saw_record = false;
    loop {
      let Delivery {
        frame,
        charge,
        source: window,
      } = self.stream.next().await?;
      match frame {
        Frame::Window {
          event_offset: offset,
          has_earlier: earlier,
          model_baseline: baseline,
        } => {
          if saw_window || saw_record {
            return Err("Unexpected Relay history window metadata".into());
          }
          // Lazy readers use an opaque positive anchor even after all earlier
          // ranges have loaded. Only the explicit flag describes coverage.
          if earlier && offset == 0 {
            return Err("Invalid Relay history window boundary".into());
          }
          if !reset && offset != self.event_offset {
            return Err("Relay history window changed without reset".into());
          }
          saw_window = true;
          source = window;
          model_baseline = baseline;
          event_offset = offset;
          has_earlier = earlier;
        }
        Frame::DisplayBatch { rows } if reset && saw_window && !saw_record => {
          let source = source.as_ref().ok_or("Unexpected compact history without a journal")?;
          saw_record = true;
          pending = append_display_batch(pending, rows, source.offset, max_retained_bytes).await?;
        }
        Frame::Record { edit, mut record } => {
          if !saw_window {
            return Err("Missing Relay history window metadata".into());
          }
          saw_record = true;
          if record.path != header.path || record.session.session_id != header.id {
            return Err("Relay snapshot contains a record outside its session".into());
          }
          if record.operation != tokn_session_source::RecordOperation::Upsert || (reset && edit != RecordEdit::Append) {
            return Err("Unexpected record operation in a Relay transaction".into());
          }
          let charge = match source.as_ref().filter(|source| source.compact_codex) {
            Some(source) => source.compact(&mut record.record)?,
            None => charge,
          };
          pending = pending.apply(edit, record.record, charge)?;
          check_retained_bytes(&pending, max_retained_bytes)?;
        }
        Frame::Commit {
          generation: end_generation,
          revision: end_revision,
        } if end_generation == generation && end_revision == revision => {
          if !saw_window {
            return Err("Missing Relay history window metadata".into());
          }
          break;
        }
        _ => return Err("Invalid Relay snapshot transaction".into()),
      }
    }
    event_offset
      .checked_add(pending.len())
      .ok_or("Relay history window position overflow")?;
    if let Some(source) = &source
      && source.offset.checked_add(pending.len()) != Some(source.history.events)
    {
      return Err("Displayed history does not match its journal".into());
    }
    let bytes = pending.retained_bytes();
    self.events = pending.commit();
    self.event_offset = event_offset;
    self.has_earlier = has_earlier;
    self.generation = generation.clone();
    self.revision = sequence;
    Ok((
      SessionSnapshot {
        generation,
        revision,
        event_offset,
        has_earlier,
        estimated_bytes: bytes,
        loaded: SessionState {
          reference: header.into_reference(model_baseline, self.events.message_count()),
          events: self.events.clone(),
          history_status,
        },
      },
      source,
    ))
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::SourceRecord;
  use serde_json::json;
  use tokn_session_core::{AgentEvent, SessionHistoryStatus};

  fn fixture_header() -> tokn_session_core::SessionHeader {
    serde_json::from_value(json!({ "id": "fixture", "path": "/tmp/fixture.jsonl" })).unwrap()
  }

  fn fixture_record() -> Frame {
    Frame::Record {
      edit: RecordEdit::Append,
      record: Box::new(
        serde_json::from_value(json!({
          "path": "/tmp/fixture.jsonl", "topic": "pi.fixture", "operation": "upsert", "record_id": "jsonl:0",
          "session": { "provider": "pi", "session_id": "fixture" },
          "events": [{ "type": "session_started", "provider": "pi", "session_id": "fixture" }]
        }))
        .unwrap(),
      ),
    }
  }

  fn scripted_subscription(frames: Vec<Frame>) -> SessionSubscription {
    let (client, mut server) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
      for frame in frames {
        if write_frame(&mut server, &frame).await.is_err() {
          break;
        }
      }
    });
    SessionSubscription {
      stream: Input::Socket(Box::new(client)),
      generation: String::new(),
      revision: 0,
      events: Events::default(),
      event_offset: 0,
      has_earlier: false,
    }
  }

  #[tokio::test]
  async fn display_batch_checks_contiguous_slots_after_clipping_and_charges_every_record() {
    let Frame::Record { record, .. } = fixture_record() else {
      unreachable!()
    };
    let row = record.record;
    let mut first = row.clone();
    first.events.extend(row.events.clone());
    let batch = |start| vec![(first.clone(), 8), (row.clone(), start)];
    let charge = tokn_session_source::window::encoded_size(&row).unwrap();
    let read = |start, limit| append_display_batch(Events::default().transaction(), batch(start), 9, limit);
    let loaded = read(10, 2 * charge).await.unwrap().commit();
    assert_eq!(loaded.len(), 2);
    assert_eq!(loaded.retained_bytes(), 2 * charge);
    assert!(
      read(10, 2 * charge - 1)
        .await
        .err()
        .unwrap()
        .contains("retained payload budget")
    );
    for start in [7, 9, 11, usize::MAX] {
      assert!(read(start, usize::MAX).await.err().unwrap().contains("Misaligned"));
    }
  }

  #[tokio::test]
  async fn retained_window_budget_counts_live_appends_and_keeps_the_last_commit() {
    let frames = (1..=2)
      .flat_map(|revision| {
        [
          Frame::Begin {
            history_status: SessionHistoryStatus::Complete,
            generation: "generation".into(),
            revision: revision.to_string(),
            reset: revision == 1,
            header: fixture_header(),
          },
          Frame::Window {
            model_baseline: None,
            event_offset: 0,
            has_earlier: false,
          },
          fixture_record(),
          Frame::Commit {
            generation: "generation".into(),
            revision: revision.to_string(),
          },
        ]
      })
      .collect();
    let mut subscription = scripted_subscription(frames);
    let one_record = serde_json::to_vec(&fixture_record()).unwrap().len();
    let budget = one_record + one_record / 2;
    let first = subscription.next_snapshot_with_limit(budget).await.unwrap();
    let error = subscription.next_snapshot_with_limit(budget).await.err().unwrap();
    assert!(error.contains("retained payload budget"));
    assert_eq!(subscription.revision, 1);
    assert_eq!(subscription.events.retained_bytes(), one_record);
    assert_eq!(subscription.events.len(), first.loaded.events.len());
  }

  #[tokio::test]
  async fn fully_loaded_history_can_keep_a_positive_anchor() {
    let baseline = tokn_session_core::ModelObservation {
      model: tokn_session_core::ModelIdentity {
        model_id: "model-before".into(),
        model_provider: None,
      },
      origin: tokn_session_core::ModelOrigin::Request,
    };
    let mut subscription = scripted_subscription(vec![
      Frame::Begin {
        history_status: SessionHistoryStatus::Complete,
        generation: "first".into(),
        revision: "1".into(),
        reset: true,
        header: fixture_header(),
      },
      Frame::Window {
        model_baseline: Some(baseline.clone()),
        event_offset: 4,
        has_earlier: false,
      },
      fixture_record(),
      Frame::Commit {
        generation: "first".into(),
        revision: "1".into(),
      },
    ]);
    let snapshot = subscription.next_snapshot().await.unwrap();
    assert_eq!(snapshot.loaded.reference.model_baseline, Some(baseline));
    assert_eq!(subscription.event_offset, 4);
    assert!(!subscription.has_earlier);
  }

  #[tokio::test]
  async fn malformed_window_transactions_preserve_the_last_committed_snapshot() {
    let begin = |reset| Frame::Begin {
      history_status: SessionHistoryStatus::Complete,
      generation: if reset { "replacement" } else { "first" }.into(),
      revision: "2".into(),
      reset,
      header: fixture_header(),
    };
    let commit = |reset| Frame::Commit {
      generation: if reset { "replacement" } else { "first" }.into(),
      revision: "2".into(),
    };
    let window = |event_offset, has_earlier| Frame::Window {
      model_baseline: None,
      event_offset,
      has_earlier,
    };
    let cases = [
      (
        "reset missing window",
        vec![begin(true), fixture_record(), commit(true)],
      ),
      ("empty reset missing window", vec![begin(true), commit(true)]),
      (
        "append missing window",
        vec![begin(false), fixture_record(), commit(false)],
      ),
      (
        "duplicate window",
        vec![begin(true), window(0, false), window(0, false), commit(true)],
      ),
      (
        "window after record",
        vec![
          begin(true),
          window(0, false),
          fixture_record(),
          window(0, false),
          commit(true),
        ],
      ),
      ("earlier at zero", vec![begin(true), window(0, true), commit(true)]),
      (
        "offset overflow",
        vec![begin(true), window(usize::MAX, true), fixture_record(), commit(true)],
      ),
      (
        "shift without reset",
        vec![begin(false), window(3, true), fixture_record(), commit(false)],
      ),
      (
        "incomplete reset",
        vec![begin(true), window(0, false), fixture_record()],
      ),
    ];
    for (name, invalid) in cases {
      let mut frames = vec![
        Frame::Begin {
          history_status: SessionHistoryStatus::Complete,
          generation: "first".into(),
          revision: "1".into(),
          reset: true,
          header: fixture_header(),
        },
        window(5, true),
        fixture_record(),
        Frame::Commit {
          generation: "first".into(),
          revision: "1".into(),
        },
      ];
      frames.extend(invalid);
      let mut subscription = scripted_subscription(frames);
      let committed = subscription.next_snapshot().await.unwrap();
      let previous_events = serde_json::to_value(&subscription.events).unwrap();
      assert!(subscription.next_snapshot().await.is_err(), "{name} must be rejected");
      assert_eq!(subscription.generation, "first", "{name}");
      assert_eq!(subscription.revision, 1, "{name}");
      assert_eq!(subscription.event_offset, 5, "{name}");
      assert!(subscription.has_earlier, "{name}");
      assert_eq!(
        subscription.events.retained_bytes(),
        committed.estimated_bytes,
        "{name}"
      );
      assert_eq!(
        serde_json::to_value(&subscription.events).unwrap(),
        previous_events,
        "{name}"
      );
    }
  }

  #[tokio::test]
  async fn generation_tokens_are_nonempty_and_bounded_before_event_keys_expand_them() {
    for generation in [String::new(), "x".repeat(129), "界".repeat(43)] {
      let mut subscription = scripted_subscription(vec![Frame::Begin {
        history_status: SessionHistoryStatus::Complete,
        generation,
        revision: "1".into(),
        reset: true,
        header: fixture_header(),
      }]);
      assert!(
        subscription
          .next_snapshot()
          .await
          .unwrap_err()
          .contains("Invalid Relay snapshot generation")
      );
      assert!(subscription.events.is_empty());
      assert_eq!(subscription.revision, 0);
    }
    let generation = "x".repeat(128);
    let mut subscription = scripted_subscription(vec![
      Frame::Begin {
        history_status: SessionHistoryStatus::Complete,
        generation: generation.clone(),
        revision: "1".into(),
        reset: true,
        header: fixture_header(),
      },
      Frame::Window {
        model_baseline: None,
        event_offset: 0,
        has_earlier: false,
      },
      fixture_record(),
      Frame::Commit {
        generation: generation.clone(),
        revision: "1".into(),
      },
    ]);
    assert_eq!(subscription.next_snapshot().await.unwrap().generation, generation);
  }

  #[tokio::test]
  async fn window_appends_check_absolute_end() {
    let mut subscription = scripted_subscription(vec![
      Frame::Begin {
        history_status: SessionHistoryStatus::Complete,
        generation: "first".into(),
        revision: "1".into(),
        reset: true,
        header: fixture_header(),
      },
      Frame::Window {
        model_baseline: None,
        event_offset: usize::MAX - 1,
        has_earlier: true,
      },
      fixture_record(),
      Frame::Commit {
        generation: "first".into(),
        revision: "1".into(),
      },
      Frame::Begin {
        history_status: SessionHistoryStatus::Complete,
        generation: "first".into(),
        revision: "2".into(),
        reset: false,
        header: fixture_header(),
      },
      Frame::Window {
        model_baseline: None,
        event_offset: usize::MAX - 1,
        has_earlier: true,
      },
      fixture_record(),
      Frame::Commit {
        generation: "first".into(),
        revision: "2".into(),
      },
    ]);
    subscription.next_snapshot().await.unwrap();
    assert!(
      subscription
        .next_snapshot()
        .await
        .unwrap_err()
        .contains("position overflow")
    );
    assert_eq!(subscription.events.len(), 1);
    assert_eq!(subscription.revision, 1);
  }

  #[tokio::test]
  async fn embedded_codex_charges_visible_payloads_and_inspects_the_original_after_replacement() {
    use std::io::Write;
    use tokn_session_source::window::SessionWindow;
    use tokn_session_source::{FeedConfig, ProviderRoot};

    const LIMIT: usize = 4096;
    let root = tempfile::TempDir::new().unwrap();
    let path = root.path().join("rollout-fixture.jsonl");
    let header = json!({"type":"session_meta","payload":{"id":"fixture"}});
    let user = |text: &str| json!({"type":"event_msg","payload":{"type":"user_message","message":text}});
    let mut initial = user("first");
    initial["extra"] = json!("x".repeat(2 * LIMIT));
    std::fs::write(&path, format!("{header}\n{initial}\n")).unwrap();
    let mut config = FeedConfig::new(vec![ProviderRoot::new(Provider::Codex, root.path().into())]);
    config.include_native = true;
    let service = crate::server::Service::new(config).unwrap();
    let connection = Connection::Embedded(service.clone());
    let key = load_catalog_from(&connection).await.unwrap().entries.remove(0).key;
    let open = || SessionSubscription::connect_from(&connection, &key);
    let mut live = SessionSubscription::follow(&connection, &key).await.unwrap();
    let (first, source) = live.read_snapshot(LIMIT).await.unwrap();
    assert!(first.estimated_bytes < LIMIT);
    let display = SessionWindow::new(first.loaded, source);
    let index = display
      .events
      .iter()
      .position(|e| matches!(e, AgentEvent::Message(_)))
      .unwrap();
    assert!(display.events.native(index).is_none());
    assert_eq!(display.inspect().native(index).unwrap().as_ref(), Some(&initial));
    let mut public = open().await.unwrap();
    assert!(
      public
        .next_snapshot_with_limit(LIMIT)
        .await
        .unwrap_err()
        .contains("retained payload budget")
    );
    let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(file, "{}", user(&"a".repeat(2 * LIMIT))).unwrap();
    drop(file);
    service.invalidate().await;
    let err = live.read_snapshot(LIMIT).await.err().unwrap();
    assert!(err.contains("retained payload budget"), "{err}");
    assert_eq!(live.events.len(), display.events.len());
    drop(live);
    drop(public);
    std::fs::write(&path, format!("{header}\n{}\n", user("replacement"))).unwrap();
    assert_eq!(display.inspect().native(index).unwrap(), Some(initial));
  }

  #[tokio::test]
  async fn subagent_history_status_crosses_the_subscription_boundary() {
    use tokn_session_source::{FeedConfig, ProviderRoot};
    let root = tempfile::TempDir::new().unwrap();
    let path = root.path().join("rollout-child.jsonl");
    let header = json!({"type":"session_meta","payload":{"id":"child","cwd":"/tmp","parent_thread_id":"parent","source":{"subagent":{"thread_spawn":{"parent_thread_id":"parent","depth":1}}}}});
    let parent = json!({"type":"session_meta","payload":{"id":"parent","cwd":"/tmp"}});
    let inherited = json!({"type":"event_msg","payload":{"type":"user_message","message":"inherited text"}});
    std::fs::write(&path, format!("{header}\n{parent}\n{inherited}\n")).unwrap();
    let config = FeedConfig::new(vec![ProviderRoot::new(Provider::Codex, root.path().into())]);
    let connection = Connection::Embedded(crate::server::Service::new(config).unwrap());
    let key = load_catalog_from(&connection).await.unwrap().entries.remove(0).key;
    let mut reader = SessionSubscription::follow(&connection, &key).await.unwrap();
    let window = reader.next_window().await.unwrap();
    assert_eq!(
      window.display.history_status,
      SessionHistoryStatus::SubagentBodyUnavailable
    );
    assert!(
      !serde_json::to_string(&window.display.events)
        .unwrap()
        .contains("inherited text")
    );
  }

  #[tokio::test]
  async fn a_historical_read_does_not_change_the_shared_codex_tail() {
    use std::io::Write;
    use tokn_session_source::{FeedConfig, ProviderRoot};
    let root = tempfile::TempDir::new().unwrap();
    let path = root.path().join("rollout-fixture.jsonl");
    let mut body = format!(
      "{}\n",
      json!({"type":"session_meta","payload":{"id":"fixture","cwd":"/tmp"}})
    );
    for index in 0..5 {
      body.push_str(&format!(
        "{}\n{}\n",
        json!({"type":"event_msg","payload":{"type":"task_started","turn_id":format!("turn-{index}")}}),
        json!({"type":"event_msg","payload":{"type":"user_message","message":format!("prompt-{index}")}})
      ));
    }
    std::fs::write(&path, body).unwrap();
    let mut config = FeedConfig::new(vec![ProviderRoot::new(Provider::Codex, root.path().into())]);
    config.include_native = true;
    let service = crate::server::Service::new(config).unwrap();
    let connection = Connection::Embedded(service.clone());
    let key = load_catalog_from(&connection).await.unwrap().entries.remove(0).key;
    let mut live = SessionSubscription::connect_from(&connection, &key).await.unwrap();
    let initial = live.next_snapshot().await.unwrap();
    assert!(initial.has_earlier);
    assert!(initial.event_offset > 0);
    let (earlier, _, _) = SessionSubscription::read_window(
      &connection,
      key.clone(),
      initial.generation.clone(),
      WindowSeek::Before(initial.event_offset),
    )
    .await
    .unwrap();
    assert_eq!(earlier.generation, initial.generation);
    assert!(earlier.event_offset < initial.event_offset);
    assert!(!earlier.has_earlier);
    let mut other = SessionSubscription::connect_from(&connection, &key).await.unwrap();
    let recent = other.next_snapshot().await.unwrap();
    assert_eq!(recent.generation, initial.generation);
    assert_eq!(recent.event_offset, initial.event_offset);
    assert_eq!(recent.loaded.events.len(), initial.loaded.events.len());
    let row = json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"live output"}]}});
    writeln!(std::fs::OpenOptions::new().append(true).open(&path).unwrap(), "{row}").unwrap();
    service.invalidate().await;
    for sub in [&mut live, &mut other] {
      tokio::time::timeout(Duration::from_secs(4), async {
        loop {
          let next = sub.next_snapshot().await.unwrap();
          assert_eq!(next.event_offset, initial.event_offset);
          assert_eq!(next.generation, initial.generation);
          if serde_json::to_string(&next.loaded.events)
            .unwrap()
            .contains("live output")
          {
            break;
          }
        }
      })
      .await
      .expect("both followers receive the append");
    }
    assert!(
      SessionSubscription::read_window(&connection, key, "wrong".into(), WindowSeek::At(earlier.event_offset))
        .await
        .is_err()
    );
  }

  #[tokio::test]
  async fn pi_follow_and_independent_read_survive_appends_and_reset_on_replacement() {
    use std::io::Write;
    use tokn_session_source::{FeedConfig, ProviderRoot};
    let root = tempfile::TempDir::new().unwrap();
    let path = root.path().join("session.jsonl");
    let header = "{\"type\":\"session\",\"id\":\"fixture\",\"timestamp\":\"2026-01-01\",\"cwd\":\"/tmp\"}\n";
    let message = |id: usize| {
      format!(
        "{}\n",
        json!({"type":"message", "id":format!("user-{id}"),
      "message":{"role":"user", "content":format!("prompt {id}")}})
      )
    };
    std::fs::write(&path, format!("{header}{}", (0..8).map(message).collect::<String>())).unwrap();
    let mut config = FeedConfig::new(vec![ProviderRoot::new(Provider::Pi, root.path().into())]);
    config.include_native = true;
    config.poll_interval = Duration::from_millis(10);
    let service = crate::server::Service::new(config).unwrap();
    let connection = Connection::Embedded(service.clone());
    let key = load_catalog_from(&connection).await.unwrap().entries.remove(0).key;
    let mut client = SessionSubscription::connect_from(&connection, &key).await.unwrap();
    let first = client.next_snapshot().await.unwrap();
    assert_eq!(first.event_offset, 6);
    assert!(first.has_earlier);
    assert_eq!(first.loaded.events.len(), 3);
    assert!(first.loaded.events.records().all(|record| record.native.is_some()));
    let (expanded, _, _) = SessionSubscription::read_window(
      &connection,
      key.clone(),
      first.generation.clone(),
      WindowSeek::Before(first.event_offset),
    )
    .await
    .unwrap();
    assert_eq!(expanded.event_offset, 3);
    assert_eq!(expanded.loaded.events.len(), 6);
    assert_eq!(expanded.generation, first.generation);
    assert_eq!(
      serde_json::to_value(expanded.loaded.events.iter().skip(3).collect::<Vec<_>>()).unwrap(),
      serde_json::to_value(&first.loaded.events).unwrap()
    );
    std::fs::OpenOptions::new()
      .append(true)
      .open(&path)
      .unwrap()
      .write_all(message(8).as_bytes())
      .unwrap();
    service.invalidate().await;
    let appended = tokio::time::timeout(Duration::from_secs(3), async {
      loop {
        let next = client.next_snapshot().await.unwrap();
        if next.loaded.events.len() == 4 {
          break next;
        }
      }
    })
    .await
    .unwrap();
    assert_eq!(appended.event_offset, first.event_offset);
    assert_eq!(appended.generation, expanded.generation);
    let mut reconnect = SessionSubscription::connect_from(&connection, &key).await.unwrap();
    let retained = reconnect.next_snapshot().await.unwrap();
    assert_eq!(retained.loaded.events.len(), 3);
    assert_eq!(retained.event_offset, 7);
    let replacement = root.path().join("replacement.jsonl");
    std::fs::write(
      &replacement,
      format!("{header}{}", (100..110).map(message).collect::<String>()),
    )
    .unwrap();
    std::fs::rename(replacement, &path).unwrap();
    service.invalidate().await;
    let rewritten = tokio::time::timeout(Duration::from_secs(3), async {
      loop {
        let next = reconnect.next_snapshot().await.unwrap();
        if next.generation != retained.generation {
          break next;
        }
      }
    })
    .await
    .unwrap();
    assert_eq!(rewritten.event_offset, 8);
    assert_eq!(rewritten.loaded.events.len(), 3);
    // A rewrite shorter than the retained range chooses a useful fresh window.
    std::fs::write(&path, format!("{header}{}", message(99))).unwrap();
    service.invalidate().await;
    let reset = tokio::time::timeout(Duration::from_secs(3), async {
      loop {
        let next = reconnect.next_snapshot().await.unwrap();
        if next.generation != rewritten.generation {
          break next;
        }
      }
    })
    .await
    .unwrap();
    assert_eq!(reset.event_offset, 0);
    assert!(!reset.has_earlier);
    assert_eq!(reset.loaded.events.len(), 2);
    assert!(
      reset
        .loaded
        .events
        .iter()
        .any(|event| matches!(event, AgentEvent::Message(message) if message.text == "prompt 99"))
    );
  }

  #[tokio::test]
  async fn redacted_sibling_native_is_withheld_and_incomplete_reset_does_not_commit() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("tcp://{}", listener.local_addr().unwrap());
    let header: tokn_session_core::SessionHeader =
      serde_json::from_value(json!({ "id": "fixture", "path": "/tmp/fixture.jsonl" })).unwrap();
    let record: SourceRecord = serde_json::from_value(json!({
      "path": "/tmp/fixture.jsonl", "topic": "pi.fixture", "operation": "upsert", "record_id": "jsonl:0",
      "session": { "provider": "pi", "session_id": "fixture" }, "native": { "private": "redacted source" },
      "events": [
        { "type": "reasoning", "provider": "pi", "text_update": "snapshot", "phase": "finished", "redacted": true },
        { "type": "session_started", "provider": "pi", "session_id": "fixture" }
      ]
    }))
    .unwrap();
    let server = tokio::spawn(async move {
      let (mut stream, _) = listener.accept().await.unwrap();
      let _: Request = read_frame(&mut stream).await.unwrap();
      for frame in [
        Frame::Hello {
          version: PROTOCOL_VERSION,
          providers: vec![Provider::Pi],
          native: true,
        },
        Frame::Begin {
          history_status: SessionHistoryStatus::Complete,
          generation: "first".into(),
          revision: "1".into(),
          reset: true,
          header: header.clone(),
        },
        Frame::Window {
          model_baseline: None,
          event_offset: 0,
          has_earlier: false,
        },
        Frame::Record {
          edit: RecordEdit::Append,
          record: Box::new(record.clone()),
        },
        Frame::Commit {
          generation: "first".into(),
          revision: "1".into(),
        },
        Frame::Begin {
          history_status: SessionHistoryStatus::Complete,
          generation: "replacement".into(),
          revision: "2".into(),
          reset: true,
          header,
        },
        Frame::Window {
          model_baseline: None,
          event_offset: 0,
          has_earlier: false,
        },
        Frame::Record {
          edit: RecordEdit::Append,
          record: Box::new(record),
        },
      ] {
        write_frame(&mut stream, &frame).await.unwrap();
      }
      // Drop the stream mid-transaction, before commit.
    });
    let mut subscription = SessionSubscription::connect(&endpoint, "fixture").await.unwrap();
    let first = subscription.next_snapshot().await.unwrap();
    assert_eq!(first.loaded.events.len(), 2);
    assert!(first.loaded.events.records().all(|record| record.native.is_none()));
    let bytes = subscription.events.retained_bytes();
    assert!(subscription.next_snapshot().await.is_err());
    assert_eq!(subscription.generation, "first");
    assert_eq!(subscription.revision, 1);
    assert_eq!(subscription.events.len(), 2);
    assert_eq!(subscription.events.retained_bytes(), bytes);
    server.await.unwrap();
  }
}
