use super::*;
use crate::activity::NativeActivity;
use serde_json::{Value, json};
use std::{sync::Mutex, time::Duration};
use tokn_session_core::AgentEvent;
use tokn_session_engine::{Events, RecordBatch};
use tokn_session_source::codex::{self, Batch, Thread, ThreadTurnsPage};

#[derive(Default)]
struct State {
  frames: Vec<Arc<[u8]>>,
  lost: usize,
  pages: Vec<(Option<String>, ThreadTurnsPage)>,
  reads: Vec<Option<String>>,
}

struct Owner {
  state: Mutex<State>,
  revision: watch::Sender<u64>,
}

impl Owner {
  fn new() -> Arc<Self> {
    Arc::new(Self {
      state: Mutex::default(),
      revision: watch::channel(0).0,
    })
  }

  fn send(&self, method: &str, mut params: Value) {
    params["threadId"] = json!("ours");
    let mut state = self.state.lock().unwrap();
    state.frames.push(
      serde_json::to_vec(&json!({"method":method,"params":params}))
        .unwrap()
        .into(),
    );
    self.revision.send_replace(state.frames.len() as u64);
  }

  fn start(&self, id: &str) {
    self.send(
      "turn/started",
      json!({"turn":{"id":id,"status":"inProgress","items":[]}}),
    );
    self.send("item/started", json!({"turnId":id,"item":prompt(id)}));
    self.send("item/completed", json!({"turnId":id,"item":prompt(id)}));
  }

  fn page(&self, cursor: Option<&str>, ids: &[&str], next: Option<&str>) {
    self.state.lock().unwrap().pages.push((
      cursor.map(str::to_owned),
      serde_json::from_value(json!({
        "data":ids.iter().map(|id| turn(id)).collect::<Vec<_>>(), "nextCursor":next
      }))
      .unwrap(),
    ));
  }
}

impl Thread for Owner {
  fn changes(&self) -> watch::Receiver<u64> {
    self.revision.subscribe()
  }

  fn events_after(&self, revision: Option<u64>) -> Result<Batch, String> {
    let state = self.state.lock().unwrap();
    let pos = revision.unwrap_or_default() as usize;
    Ok(Batch {
      context: None,
      initial_turn: None,
      requires_page: (revision.is_none() && !state.pages.is_empty()) || pos < state.lost,
      revision: state.frames.len() as u64,
      events: state.frames[pos.max(state.lost)..].to_vec(),
    })
  }

  fn turns(&self, cursor: Option<&str>, limit: usize) -> Result<ThreadTurnsPage, String> {
    let mut state = self.state.lock().unwrap();
    state.reads.push(cursor.map(str::to_owned));
    let (_, page) = state
      .pages
      .iter()
      .find(|(key, _)| key.as_deref() == cursor)
      .ok_or("Unexpected cursor")?;
    assert!(page.data.len() <= limit);
    Ok(page.clone())
  }
}

fn prompt(id: &str) -> Value {
  json!({"id":"q","type":"userMessage","content":[{"type":"text","text":id,"text_elements":[]}]})
}

fn turn(id: &str) -> Value {
  json!({"id":id,"status":"completed","items":[prompt(id),{"id":"a","type":"agentMessage","text":format!("answer {id}"),"phase":"final_answer"}]})
}

fn entry(root: &std::path::Path) -> SourceEntry {
  SourceEntry::new(
    Provider::Codex,
    serde_json::from_value(json!({
      "path": root.join("rollout-ours.jsonl"), "id":"ours"
    }))
    .unwrap(),
  )
  .unwrap()
}

fn events(history: &History) -> Events {
  let mut batch = RecordBatch::default();
  for i in 0..history.len() {
    batch.push(history.read(i).unwrap().0.record, 1).unwrap();
  }
  Events::default().transaction().append_batch(&batch).unwrap().commit()
}

fn messages(events: &Events) -> Vec<String> {
  events
    .items()
    .filter_map(|item| match item.event() {
      AgentEvent::Message(message) => Some(message.text.clone()),
      _ => None,
    })
    .collect()
}

fn open(root: &std::path::Path, owner: &Arc<Owner>) -> (SessionReader, Option<SourceWatch>, watch::Receiver<()>) {
  let (notify, wake) = watch::channel(());
  let owner = owner.clone();
  let lookup: HistoryResolver = Arc::new(move |locator| codex::history(locator.clone(), owner.clone()).map(Some));
  let (reader, watcher) = SessionReader::open_watched(
    entry(root),
    NativePayloads::Inspector,
    root.into(),
    CancellationToken::new(),
    notify,
    PresentationSource::Index,
    Some(&lookup),
  )
  .unwrap();
  (reader, watcher, wake)
}

#[tokio::test]
async fn initial_buffer_live_deltas_and_final_summary_make_one_turn_without_a_file() {
  let directory = tempfile::tempdir().unwrap();
  let owner = Owner::new();
  owner.start("live");
  let (mut reader, _watch, mut wake) = open(directory.path(), &owner);
  let initial = reader.snapshot.clone();
  assert!(events(&initial.records).activity().running);
  assert_eq!(messages(&events(&initial.records)), ["live"]);
  assert!(!reader.poll().unwrap());

  owner.send(
    "item/started",
    json!({"turnId":"live","item":{"id":"a","type":"agentMessage","text":""}}),
  );
  for fragment in ["an", "swer"] {
    owner.send(
      "item/agentMessage/delta",
      json!({"turnId":"live","itemId":"a","delta":fragment}),
    );
  }
  tokio::time::timeout(Duration::from_secs(1), wake.changed())
    .await
    .unwrap()
    .unwrap();
  assert!(reader.poll().unwrap());
  assert_eq!(messages(&events(&reader.snapshot.records)), ["live", "answer"]);
  owner.send(
    "item/completed",
    json!({"turnId":"live","item":turn("live")["items"][1]}),
  );
  owner.send("turn/completed", json!({"turn":turn("live")}));
  assert!(reader.poll().unwrap());
  let complete = events(&reader.snapshot.records);
  assert_eq!(messages(&complete), ["live", "answer live"]);
  assert!(!complete.activity().running);
  assert_eq!(complete.activity().final_count, 1);
  assert_eq!(complete.turns().count(), 1);
  assert_eq!(reader.snapshot.generation, initial.generation);
  assert_eq!(messages(&events(&initial.records)), ["live"]);
  assert_eq!(complete.native(0).unwrap()["method"], "turn/started");
  assert!(owner.state.lock().unwrap().reads.is_empty());
}

#[tokio::test]
async fn native_resume_keeps_one_copy_of_the_overlap_and_seeks_by_opaque_cursor() {
  let directory = tempfile::tempdir().unwrap();
  let owner = Owner::new();
  owner.page(None, &["D", "C"], Some("opaque"));
  owner.page(Some("opaque"), &["B", "A"], None);
  owner.start("D");
  owner.send("turn/completed", json!({"turn":turn("D")}));
  owner.start("E");
  let (mut reader, _watch, _) = open(directory.path(), &owner);
  let tail = reader.snapshot.clone();
  assert_eq!(
    messages(&events(&tail.records)),
    ["C", "answer C", "D", "answer D", "E"]
  );
  assert!(tail.has_earlier);
  let page = reader
    .select_pages(
      &tail.records,
      None,
      crate::protocol::WindowSeek::Before(tail.event_base),
    )
    .unwrap();
  assert!(!page.has_earlier);
  assert_eq!(
    messages(&events(&page.pages[0].history)),
    ["A", "answer A", "B", "answer B"]
  );
  assert_eq!(page.anchor + page.pages[0].history.events, tail.event_base);
  let anchor = page.anchor;
  drop(page);
  let reopened = reader
    .select_pages(&tail.records, None, crate::protocol::WindowSeek::At(anchor))
    .unwrap();
  assert_eq!(reopened.anchor, anchor);
  assert_eq!(
    owner.state.lock().unwrap().reads,
    [None, Some("opaque".into()), Some("opaque".into())]
  );
  assert_eq!(reader.snapshot.generation, tail.generation);
  drop(reopened);
  // The cursor and event count still match but the sealed page changed.
  owner.state.lock().unwrap().pages[1].1.data[0].items[0] = prompt("different");
  assert!(
    reader
      .select_pages(&tail.records, None, crate::protocol::WindowSeek::At(anchor))
      .is_err()
  );
}

#[tokio::test]
async fn buffer_loss_replaces_a_generation_and_replays_newer_turns() {
  let directory = tempfile::tempdir().unwrap();
  let owner = Owner::new();
  owner.start("A");
  let (mut reader, _watch, _) = open(directory.path(), &owner);
  let initial = reader.snapshot.clone();
  owner.send("turn/completed", json!({"turn":turn("A")}));
  owner.page(None, &["A"], None);
  owner.start("B");
  owner.state.lock().unwrap().lost = 4;
  assert!(reader.poll().unwrap());
  assert_ne!(reader.snapshot.generation, initial.generation);
  assert_eq!(messages(&events(&reader.snapshot.records)), ["A", "answer A", "B"]);
  assert_eq!(owner.state.lock().unwrap().reads, [None]);
  assert!(!reader.poll().unwrap());
}

#[tokio::test]
async fn active_text_on_a_recovery_page_can_still_receive_deltas_and_finish() {
  let directory = tempfile::tempdir().unwrap();
  let owner = Owner::new();
  owner.start("A");
  let (mut reader, _watch, _) = open(directory.path(), &owner);
  owner.send(
    "item/agentMessage/delta",
    json!({"turnId":"A","itemId":"a","delta":"ans"}),
  );
  owner.page(None, &["A"], None);
  {
    let mut state = owner.state.lock().unwrap();
    state.lost = state.frames.len();
    let active = &mut state.pages[0].1.data[0];
    active.status = "inProgress".into();
    active.items[1]["text"] = json!("ans");
  }
  assert!(reader.poll().unwrap());
  assert_eq!(messages(&events(&reader.snapshot.records)), ["A", "ans"]);
  owner.send(
    "item/agentMessage/delta",
    json!({"turnId":"A","itemId":"a","delta":"wer"}),
  );
  assert!(reader.poll().unwrap());
  assert_eq!(messages(&events(&reader.snapshot.records)), ["A", "answer"]);
  owner.send("item/completed", json!({"turnId":"A","item":turn("A")["items"][1]}));
  owner.send("turn/completed", json!({"turn":turn("A")}));
  assert!(reader.poll().unwrap());
  let complete = events(&reader.snapshot.records);
  assert_eq!(messages(&complete), ["A", "answer A"]);
  assert_eq!(complete.activity().final_count, 1);
}

#[tokio::test]
async fn gaining_replacing_and_losing_ownership_never_combines_sources() {
  let directory = tempfile::tempdir().unwrap();
  let root = directory.path();
  let entry = entry(root);
  std::fs::write(
    &entry.header.path,
    format!(
      "{}\n{}\n",
      json!({"type":"session_meta","payload":{"id":"ours","cwd":root}}),
      json!({"type":"event_msg","payload":{"type":"user_message","message":"file"}})
    ),
  )
  .unwrap();
  let selected = Arc::new(Mutex::new(None::<Arc<dyn Thread>>));
  let current = selected.clone();
  let lookup: HistoryResolver = Arc::new(move |locator| {
    current
      .lock()
      .unwrap()
      .clone()
      .map(|t| codex::history(locator.clone(), t))
      .transpose()
  });
  let (notify, _wake) = watch::channel(());
  let (mut reader, mut watcher) = SessionReader::open_watched(
    entry,
    NativePayloads::Disabled,
    root.into(),
    CancellationToken::new(),
    notify.clone(),
    PresentationSource::Index,
    Some(&lookup),
  )
  .unwrap();
  assert_eq!(messages(&events(&reader.snapshot.records)), ["file"]);
  for source in ["one", "two", "file"] {
    let owner = Owner::new();
    owner.start(source);
    *selected.lock().unwrap() = if source == "file" { None } else { Some(owner) };
    let before = reader.snapshot.generation.clone();
    assert!(reader.reselect(&lookup, notify.clone(), &mut watcher).unwrap());
    assert_ne!(reader.snapshot.generation, before);
    assert_eq!(messages(&events(&reader.snapshot.records)), [source]);
    assert!(!reader.reselect(&lookup, notify.clone(), &mut watcher).unwrap());
    assert!(events(&reader.snapshot.records).native(0).is_none());
  }
}

#[test]
fn native_report_and_attention_include_all_earlier_pages_without_reading_the_rollout() {
  let directory = tempfile::tempdir().unwrap();
  let root = directory.path();
  let owner = Owner::new();
  owner.page(None, &["D"], Some("two"));
  owner.page(Some("two"), &["C", "B"], Some("one"));
  owner.page(Some("one"), &["A"], None);
  let source = owner.clone();
  let lookup: HistoryResolver = Arc::new(move |locator| codex::history(locator.clone(), source.clone()).map(Some));
  let report = SessionReader::open_report(entry(root), root.into(), Some(&lookup)).unwrap();
  assert!(!report.snapshot.has_earlier);
  assert_eq!(
    messages(&events(&report.snapshot.records)),
    ["A", "answer A", "B", "answer B", "C", "answer C", "D", "answer D"]
  );
  let mut reader = NativeActivity::new(codex::history(entry(root).locator(), owner.clone()).unwrap());
  let header = entry(root).header;
  let idle = reader.read(&header).unwrap();
  assert_eq!(idle.final_count, 4);
  assert_eq!(idle.presentation.preview.as_deref(), Some("A"));
  assert!(!idle.running);
  owner.start("E");
  assert!(reader.read(&header).unwrap().running);
  owner.send("turn/completed", json!({"turn":turn("E")}));
  let done = reader.read(&header).unwrap();
  assert!(!done.running);
  assert_eq!(done.final_count, idle.final_count + 1);
  assert_eq!(owner.state.lock().unwrap().reads.len(), 6);
}

#[tokio::test]
async fn one_command_operation_retains_live_output_and_the_terminal_exit_code() {
  let directory = tempfile::tempdir().unwrap();
  let owner = Owner::new();
  owner.start("command");
  let mut tool = json!({"id":"cmd","type":"commandExecution","command":"fixture","cwd":"/tmp","status":"inProgress"});
  owner.send("item/started", json!({"turnId":"command","item":tool}));
  owner.send(
    "item/commandExecution/outputDelta",
    json!({"turnId":"command","itemId":"cmd","delta":"oops"}),
  );
  tool["status"] = json!("failed");
  tool["exitCode"] = json!(1);
  tool["aggregatedOutput"] = json!("oops!");
  owner.send("item/completed", json!({"turnId":"command","item":tool}));
  owner.send(
    "turn/completed",
    json!({"turn":{"id":"command","status":"completed","items":[tool]}}),
  );
  let (reader, _watch, _) = open(directory.path(), &owner);
  let committed = events(&reader.snapshot.records);
  let tools = committed.items().filter_map(|item| item.tool).collect::<Vec<_>>();
  assert_eq!(tools.len(), 1);
  assert_eq!(tools[0].source_event_indices.len(), 3);
  assert_eq!(tools[0].status, tokn_session_core::ToolOperationStatus::Failed);
  let output = tools[0].output.as_ref().unwrap();
  assert_eq!(output["exit_code"], 1);
  assert_eq!(output["aggregated_output"], "oops!");
  assert!(!committed.activity().running);
}

// This stream supplies normalized observations only. It has no process,
// transport, approval handler, or way to issue a native command.
mod passive_stream {
  use super::*;
  use tokn_session_core::{MessageDelivery, MessageEvent, Phase, Role, TextUpdate};
  use tokn_session_source::native::{NativeCursor, NativeHistory, RecordVisitor};

  #[derive(Clone, Copy)]
  enum Step {
    Baseline,
    Append,
    Broken,
    OutsideBatch,
    Cancel,
    Replacement,
  }

  #[derive(Clone)]
  struct Stream {
    locator: SessionLocator,
    revision: watch::Sender<u64>,
    step: Arc<Mutex<Step>>,
  }

  impl Stream {
    fn new(entry: &SourceEntry) -> Self {
      Self {
        locator: entry.locator(),
        revision: watch::channel(0).0,
        step: Arc::new(Mutex::new(Step::Baseline)),
      }
    }

    fn change(&self, step: Step) {
      *self.step.lock().unwrap() = step;
      self.revision.send_modify(|rev| *rev += 1);
    }

    fn resolver(&self) -> HistoryResolver {
      let stream = Arc::new(self.clone());
      Arc::new(move |_| Ok(Some(stream.clone())))
    }
  }

  impl NativeHistory for Stream {
    fn locator(&self) -> &SessionLocator {
      &self.locator
    }
    fn changes(&self) -> watch::Receiver<u64> {
      self.revision.subscribe()
    }
    fn open(&self, _: bool, _: Option<usize>) -> Box<dyn NativeCursor> {
      Box::new(Cursor(self.clone(), None))
    }
  }

  fn row(id: &str) -> NormalizedRecord {
    NormalizedRecord {
      record_id: id.to_owned(),
      native: None,
      events: vec![AgentEvent::Message(MessageEvent {
        provider: Provider::Pi,
        session_id: Some("ours".into()),
        message_id: Some(id.into()),
        delivery: MessageDelivery::Unspecified,
        role: Role::User,
        phase: Phase::Finished,
        text_update: TextUpdate::Snapshot,
        text: id.into(),
        images: vec![],
        timestamp: None,
        provenance: None,
        response_metadata: None,
        parent_id: None,
      })],
    }
  }

  struct Cursor(Stream, Option<u64>);
  impl NativeCursor for Cursor {
    fn poll(&mut self, cancel: Option<&CancellationToken>, sink: &mut dyn RecordVisitor) -> Result<(), String> {
      let revision = *self.0.revision.borrow();
      if self.1 == Some(revision) {
        return Ok(());
      }
      let step = *self.0.step.lock().unwrap();
      let opening = self.1.replace(revision).is_none();
      if matches!(step, Step::OutsideBatch) {
        return sink.record(row("malformed"));
      }
      sink.begin(opening && !matches!(step, Step::Append))?;
      match step {
        Step::Baseline => sink.record(row("original")),
        Step::Append => sink.record(row("external")),
        Step::Replacement => sink.record(row("recovered")),
        Step::Cancel => {
          sink.record(row("cancelled"))?;
          cancel.unwrap().cancel();
          Ok(())
        }
        Step::Broken => {
          // Fail after the journal has flushed at least one private batch.
          for n in 0..80 {
            sink.record(row(&format!("partial-{n}")))?;
          }
          Err("native stream disconnected".into())
        }
        Step::OutsideBatch => unreachable!(),
      }
    }
  }

  #[tokio::test]
  async fn any_provider_can_follow_without_control_and_recover_atomically() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let entry = SourceEntry::new(Provider::Pi, entry(root).header).unwrap();
    let stream = Stream::new(&entry);
    let mut different = stream.clone();
    different.locator.source_path = root.join("other.jsonl");
    assert!(SessionReader::open_report(entry.clone(), root.into(), Some(&different.resolver())).is_err());
    let (notify, _wake) = watch::channel(());
    let (mut reader, mut watcher) = SessionReader::open_watched(
      entry,
      NativePayloads::Inspector,
      root.into(),
      CancellationToken::new(),
      notify.clone(),
      PresentationSource::Index,
      Some(&stream.resolver()),
    )
    .unwrap();
    assert!(!reader.poll().unwrap());
    let generation = reader.snapshot.generation.clone();
    stream.change(Step::Append);
    assert!(reader.poll().unwrap());
    assert_eq!(reader.snapshot.generation, generation);
    let committed = reader.snapshot.clone();
    assert_eq!(messages(&events(&committed.records)), ["original", "external"]);
    let unavailable: HistoryResolver = Arc::new(|_| Err("host unavailable".into()));
    assert!(reader.reselect(&unavailable, notify.clone(), &mut watcher).is_err());
    assert!(reader.reselect(&different.resolver(), notify, &mut watcher).is_err());
    for step in [Step::Broken, Step::OutsideBatch, Step::Append] {
      stream.change(step);
      assert!(reader.poll().is_err());
      assert_eq!(reader.snapshot.revision, committed.revision);
      assert_eq!(reader.snapshot.generation, generation);
      assert_eq!(messages(&events(&reader.snapshot.records)), ["original", "external"]);
    }
    stream.change(Step::Replacement);
    assert!(reader.poll().unwrap());
    assert_ne!(reader.snapshot.generation, generation);
    assert_eq!(messages(&events(&reader.snapshot.records)), ["recovered"]);
    assert_eq!(messages(&events(&committed.records)), ["original", "external"]);
    stream.change(Step::Cancel);
    assert!(reader.poll().is_err());
    assert_eq!(messages(&events(&reader.snapshot.records)), ["recovered"]);
  }
}
