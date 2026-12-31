//! Reconcile a read-only Codex app-server stream with its paginated turns.
//! No runtime command, ownership lookup or history journal lives here.
use crate::{
  identity::SessionLocator,
  native::{HistoryHandle, NativeCursor, NativeHistory, RecordVisitor},
  reader::check_cancelled,
};
use std::sync::Arc;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tokn_session_codex::normalize::rpc::Transcript;
use tokn_session_codex::normalize::rpc::Turn;
pub use tokn_session_codex::normalize::rpc::{ThreadHistoryContext, ThreadTurnsPage};
use tokn_session_core::{NormalizedRecord, Provider};

/// Read-only access to one verified native thread stream. The blocking
/// methods run on the same workers as file reads and page seeks.
pub trait Thread: Send + Sync {
  fn changes(&self) -> watch::Receiver<u64>;
  fn events_after(&self, revision: Option<u64>) -> Result<Batch, String>;
  fn turns(&self, cursor: Option<&str>, limit: usize) -> Result<ThreadTurnsPage, String>;
}

pub struct Batch {
  pub context: Option<ThreadHistoryContext>,
  /// A mid-turn app-server snapshot immediately preceding the first event.
  pub initial_turn: Option<Arc<[u8]>>,
  pub revision: u64,
  pub requires_page: bool,
  pub events: Vec<Arc<[u8]>>,
}

struct CodexHistory {
  locator: SessionLocator,
  thread: Arc<dyn Thread>,
}

pub fn history(locator: SessionLocator, thread: Arc<dyn Thread>) -> Result<HistoryHandle, String> {
  if locator.provider != Provider::Codex {
    return Err("Expected a Codex history locator".into());
  }
  Ok(Arc::new(CodexHistory { locator, thread }))
}

impl NativeHistory for CodexHistory {
  fn locator(&self) -> &SessionLocator {
    &self.locator
  }
  fn changes(&self) -> watch::Receiver<u64> {
    self.thread.changes()
  }
  fn open(&self, include_native: bool, recent_turns: Option<usize>) -> Box<dyn NativeCursor> {
    Box::new(Live {
      thread: self.thread.clone(),
      revision: None,
      transcript: Transcript::new(&self.locator.session_id, include_native),
      earlier: None,
      recent_turns,
      id: self.locator.session_id.clone(),
      include_native,
    })
  }
}

struct Live {
  thread: Arc<dyn Thread>,
  revision: Option<u64>,
  transcript: Transcript,
  earlier: Option<String>,
  recent_turns: Option<usize>,
  id: String,
  include_native: bool,
}

impl NativeCursor for Live {
  fn poll(&mut self, cancel: Option<&CancellationToken>, sink: &mut dyn RecordVisitor) -> Result<(), String> {
    let batch = self.thread.events_after(self.revision)?;
    if Some(batch.revision) == self.revision && !batch.requires_page {
      return Ok(());
    }
    let reset = self.revision.is_none() || batch.requires_page;
    sink.begin(reset)?;
    self.consume(batch, reset, cancel, &mut |row| sink.record(row))
  }

  fn earlier(&self) -> Option<&str> {
    self.earlier.as_deref()
  }

  fn previous(
    &self,
    cursor: &str,
    limit: usize,
    cancel: Option<&CancellationToken>,
    visit: &mut Visitor<'_>,
  ) -> Result<(Option<String>, [u8; 32]), String> {
    use sha2::{Digest, Sha256};
    check_cancelled(cancel)?;
    let page = self.thread.turns(Some(cursor), limit)?;
    let mut hash = Sha256::new();
    serde_json::to_writer(&mut hash, &page.data).map_err(|e| e.to_string())?;
    let mut transcript = Transcript::new(&self.id, self.include_native);
    visit_turns(&mut transcript, page.data, cancel, visit)?;
    Ok((page.next_cursor, hash.finalize().into()))
  }
}

impl Live {
  fn consume(
    &mut self,
    mut batch: Batch,
    reset: bool,
    cancel: Option<&CancellationToken>,
    visit: &mut Visitor<'_>,
  ) -> Result<(), String> {
    let mut first = 0;
    let mut earlier = self.earlier.clone();
    if reset {
      self.transcript.reset();
      earlier = None;
      if batch.requires_page {
        // A resume or a gap requires a native baseline. Take the replay cut
        // after the RPC so turns that began during the read are not missed.
        let mut attempts = 0;
        let page = loop {
          let before = batch.revision;
          let mut page = self.thread.turns(None, self.recent_turns.unwrap_or(16))?;
          check_cancelled(cancel)?;
          batch = self.thread.events_after(None)?;
          if batch.base()? <= before {
            first = reconcile(&mut page, &batch, before)?;
            break page;
          }
          // The entire post-request suffix was evicted during the RPC.
          // A fresh page is the only safe way to span that gap.
          attempts += 1;
          if attempts == 3 {
            return Err("Codex history changed too quickly to read a consistent page".into());
          }
        };
        if let Some(context) = batch.context.take() {
          visit(
            self
              .transcript
              .context(context, self.recent_turns.is_none() || page.next_cursor.is_none())?,
          )?;
        }
        if self.recent_turns.is_none() {
          self.prepend_history(visit, page.next_cursor, cancel)?;
        } else {
          earlier = page.next_cursor;
        }
        visit_turns(&mut self.transcript, page.data, cancel, visit)?;
      } else if let Some(context) = batch.context.take() {
        visit(self.transcript.context(context, true)?)?;
      }
    }
    let base = batch.base()?;
    for (i, bytes) in batch.events.iter().enumerate().skip(first) {
      check_cancelled(cancel)?;
      let frame = serde_json::from_slice(bytes).map_err(|_| "Invalid Codex event")?;
      let row = self.transcript.notification(base + i as u64 + 1, frame)?;
      visit(row)?;
    }
    check_cancelled(cancel)?;
    self.earlier = earlier;
    self.revision = Some(batch.revision);
    Ok(())
  }

  /// Full exports visit Codex's descending pages once. Spool older pages
  /// privately and replay them in forward order, keeping a single page in RAM.
  fn prepend_history(
    &mut self,
    visit: &mut Visitor<'_>,
    mut next: Option<String>,
    cancel: Option<&CancellationToken>,
  ) -> Result<(), String> {
    use sha2::{Digest, Sha256};
    use std::io::{Read, Seek, SeekFrom, Write};
    if next.is_none() {
      return Ok(());
    }
    let mut spool = tempfile::tempfile().map_err(|e| e.to_string())?;
    let mut pages = Vec::new();
    let mut seen = std::collections::HashSet::new();
    while let Some(cursor) = next {
      check_cancelled(cancel)?;
      if !seen.insert(Sha256::digest(cursor.as_bytes())) {
        return Err("Repeated Codex history cursor".into());
      }
      let page = self.thread.turns(Some(&cursor), 16)?;
      let start = spool.stream_position().map_err(|e| e.to_string())?;
      let bytes = serde_json::to_vec(&page.data).map_err(|e| e.to_string())?;
      spool.write_all(&bytes).map_err(|e| e.to_string())?;
      pages.push((start, bytes.len()));
      next = page.next_cursor;
    }
    for (start, size) in pages.into_iter().rev() {
      check_cancelled(cancel)?;
      spool.seek(SeekFrom::Start(start)).map_err(|e| e.to_string())?;
      let mut bytes = vec![0; size];
      spool.read_exact(&mut bytes).map_err(|e| e.to_string())?;
      let turns = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
      visit_turns(&mut self.transcript, turns, cancel, visit)?;
    }
    Ok(())
  }
}
type Visitor<'a> = dyn FnMut(NormalizedRecord) -> Result<(), String> + 'a;

fn visit_turns(
  transcript: &mut Transcript,
  turns: Vec<Turn>,
  cancel: Option<&CancellationToken>,
  visit: &mut Visitor<'_>,
) -> Result<(), String> {
  for turn in turns.into_iter().rev() {
    check_cancelled(cancel)?;
    for row in transcript.turn(turn)? {
      visit(row)?;
    }
  }
  Ok(())
}

impl Batch {
  fn base(&self) -> Result<u64, String> {
    self
      .revision
      .checked_sub(self.events.len() as u64)
      .ok_or_else(|| "Invalid Codex event revision".into())
  }
}

/// A native page can already include the entire recent notification suffix.
/// Prefer complete live turns (including deltas and usage) at the overlap.
/// Never infer identity from prompt text, timestamps or a repeated item ID.
fn reconcile(page: &mut ThreadTurnsPage, batch: &Batch, before: u64) -> Result<usize, String> {
  let base = batch.base()?;
  // A normal turns/list page may omit the in-flight assistant item, or
  // already include some later deltas. The resume snapshot and its complete
  // suffix share a wire boundary. Use the pair only for that exact live turn.
  if let Some(bytes) = &batch.initial_turn {
    let initial: Turn = serde_json::from_slice(bytes).map_err(|_| "Invalid Codex initial turn")?;
    if let Some(latest) = page.data.first_mut()
      && latest.status == "inProgress"
      && latest.id == initial.id
    {
      *latest = initial;
      return Ok(0);
    }
    if page.data.is_empty() {
      page.data.push(initial);
      return Ok(0);
    }
  }
  let mut overlap = None;
  let mut after = 0;
  for (i, bytes) in batch.events.iter().enumerate() {
    let frame: serde_json::Value = serde_json::from_slice(bytes).map_err(|_| "Invalid Codex event")?;
    let params = &frame["params"];
    let turn = params["turn"]["id"].as_str().or_else(|| params["turnId"].as_str());
    let Some(index) = page.data.iter().position(|row| Some(row.id.as_str()) == turn) else {
      continue;
    };
    if frame["method"] == "turn/started" {
      overlap = Some((index, i));
      break;
    }
    // If only the middle of an active turn is retained, the page is our
    // baseline. Keep completions and new items received during the read.
    if base + (i as u64) < before || page.data[index].status != "inProgress" {
      after = i + 1;
    }
  }
  if let Some((index, first)) = overlap {
    page.data.drain(..=index);
    return Ok(first);
  }
  Ok(after)
}

#[test]
fn resume_snapshot_and_deltas_replace_only_the_same_in_flight_turn() {
  use serde_json::json;
  let turn =
    |id, status, text| json!({"id": id, "status": status, "items":[{"id":"answer","type":"agentMessage","text":text}]});
  let mut page: ThreadTurnsPage = serde_json::from_value(json!({"data":[
    turn("A", "inProgress", "hello world"),
    turn("older", "completed", "before")
  ]}))
  .unwrap();
  let delta = json!({"method":"item/agentMessage/delta","params":{
    "threadId":"ours","turnId":"A","itemId":"answer","delta":"world"
  }});
  let batch = Batch {
    context: None,
    initial_turn: Some(serde_json::to_vec(&turn("A", "inProgress", "hello ")).unwrap().into()),
    revision: 2,
    requires_page: true,
    events: vec![serde_json::to_vec(&delta).unwrap().into()],
  };
  // The page already includes the delta. Replay it once against the
  // resume snapshot, keeping older turns in their original order.
  assert_eq!(reconcile(&mut page, &batch, 2).unwrap(), 0);
  assert_eq!(page.data[0].items[0]["text"], "hello ");
  assert_eq!(page.data[1].id, "older");

  page.data[0] = serde_json::from_value(turn("A", "completed", "hello world!")).unwrap();
  assert_eq!(reconcile(&mut page, &batch, 2).unwrap(), 1);
  assert_eq!(page.data[0].items[0]["text"], "hello world!");
  page
    .data
    .insert(0, serde_json::from_value(turn("B", "inProgress", "next")).unwrap());
  assert_eq!(reconcile(&mut page, &batch, 2).unwrap(), 1);
  assert_eq!(page.data[0].items[0]["text"], "next");
}

#[test]
fn completion_during_a_page_read_survives_a_gap_in_the_active_turn() {
  use serde_json::json;
  let prompt = json!({"id":"q","type":"userMessage","content":[{"type":"text","text":"A","text_elements":[]}]});
  let answer = json!({"id":"a","type":"agentMessage","text":"answer A","phase":"final_answer"});
  let mut page: ThreadTurnsPage = serde_json::from_value(json!({"data":[
    {"id":"A","status":"inProgress","items":[prompt]}
  ]}))
  .unwrap();
  let completed = json!({"id":"A","status":"completed","items":[prompt,answer]});
  let events = [
    json!({"method":"item/started","params":{"threadId":"ours","turnId":"A","item":prompt}}),
    json!({"method":"item/completed","params":{"threadId":"ours","turnId":"A","item":prompt}}),
    json!({"method":"item/completed","params":{"threadId":"ours","turnId":"A","item":answer}}),
    json!({"method":"turn/completed","params":{"threadId":"ours","turn":completed}}),
  ]
  .into_iter()
  .map(|v| serde_json::to_vec(&v).unwrap().into())
  .collect();
  let batch = Batch {
    context: None,
    initial_turn: None,
    revision: 5,
    requires_page: true,
    events,
  };
  assert_eq!(reconcile(&mut page, &batch, 3).unwrap(), 2);
  assert_eq!(page.data.len(), 1);
}
