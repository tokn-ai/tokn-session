//! A verified Codex owner supplies both the live edge and older pages. The
//! host resolves the exact session key on every poll. Changing owners replaces
//! the whole generation, never splices RPC and file positions together.
use super::*;
use crate::watcher::SourceWatch;
use std::sync::Arc;
use tokio::sync::watch;
use tokn_session_codex::normalize::rpc::Transcript;
use tokn_session_codex::normalize::rpc::Turn;
pub use tokn_session_codex::normalize::rpc::{ThreadHistoryContext, ThreadTurnsPage};

#[cfg(test)]
mod tests;

pub type Lookup = Arc<dyn Fn(&SourceEntry) -> Result<Option<Arc<dyn Thread>>, String> + Send + Sync>;

/// Read-only access to one already bound runtime instance. The blocking
/// methods run on the same workers as file reads and page seeks.
pub trait Thread: Send + Sync {
  fn changes(&self) -> watch::Receiver<u64>;
  fn events_after(&self, revision: Option<u64>) -> Result<Batch, String>;
  fn turns(&self, cursor: Option<&str>, limit: usize) -> Result<ThreadTurnsPage, String>;
}

pub struct Batch {
  pub context: Option<ThreadHistoryContext>,
  pub revision: u64,
  pub requires_page: bool,
  pub events: Vec<Arc<[u8]>>,
}

pub(super) struct Live {
  thread: Arc<dyn Thread>,
  revision: Option<u64>,
  transcript: Transcript,
  pub(super) earlier: Option<String>,
  report: bool,
}

impl SessionReader {
  pub fn open_report(entry: SourceEntry, root: PathBuf, lookup: Option<&Lookup>) -> Result<Self, String> {
    let payloads = NativePayloads::Disabled;
    let input = match selected(&entry, lookup)? {
      Some(thread) => Input::ManagedCodex(Box::new(Live::new(&entry.header.id, payloads, thread, true))),
      None => Input::new(&entry, false, ReadMode::Report),
    };
    Self::with_input(
      entry,
      payloads,
      root,
      None,
      ReadMode::Report,
      PresentationSource::Provider,
      input,
    )
  }

  pub fn uses_managed_codex(&self) -> bool {
    matches!(self.input, Input::ManagedCodex(_))
  }

  pub fn open_watched(
    entry: SourceEntry,
    payloads: NativePayloads,
    root: PathBuf,
    cancel: CancellationToken,
    notify: watch::Sender<()>,
    presentation: PresentationSource,
    lookup: Option<&Lookup>,
  ) -> Result<(Self, Option<SourceWatch>), String> {
    let thread = selected(&entry, lookup)?;
    let (input, watcher) = input_for(&entry, payloads, thread, notify);
    let reader = Self::with_input(
      entry,
      payloads,
      root,
      Some(cancel),
      ReadMode::Window,
      presentation,
      input,
    )?;
    Ok((reader, watcher))
  }

  /// Install a fresh watcher before opening the replacement reader. A failed
  /// open cannot leak a mixed baseline or leave a cursor on another owner.
  pub fn reselect_codex(
    &mut self,
    lookup: &Lookup,
    notify: watch::Sender<()>,
    watcher: &mut Option<SourceWatch>,
  ) -> Result<bool, String> {
    let entry = &self.snapshot.entry;
    if entry.provider != Provider::Codex {
      return Ok(false);
    }
    let thread = lookup(entry)?;
    match (&self.input, &thread) {
      (Input::ManagedCodex(live), Some(thread)) if live.thread.changes().same_channel(&thread.changes()) => {
        return Ok(false);
      }
      (Input::Codex(_), None) => return Ok(false),
      _ => {}
    }
    let (input, next) = input_for(entry, self.snapshot.native, thread, notify);
    *self = Self::with_input(
      entry.clone(),
      self.snapshot.native,
      self.root.clone(),
      self.cancel.clone(),
      ReadMode::Window,
      self.presentation,
      input,
    )?;
    *watcher = next;
    Ok(true)
  }
}

fn selected(entry: &SourceEntry, lookup: Option<&Lookup>) -> Result<Option<Arc<dyn Thread>>, String> {
  match (entry.provider, lookup) {
    (Provider::Codex, Some(lookup)) => lookup(entry),
    _ => Ok(None),
  }
}

fn input_for(
  entry: &SourceEntry,
  native: NativePayloads,
  thread: Option<Arc<dyn Thread>>,
  notify: watch::Sender<()>,
) -> (Input, Option<SourceWatch>) {
  if let Some(thread) = thread {
    let watcher = SourceWatch::native(thread.changes(), notify);
    let input = Live::new(&entry.header.id, native, thread, false);
    (Input::ManagedCodex(Box::new(input)), Some(watcher))
  } else {
    (
      Input::new(entry, native != NativePayloads::Disabled, ReadMode::Window),
      SourceWatch::start(entry, notify),
    )
  }
}

fn envelope(snapshot: &Snapshot) -> CodexEnvelope {
  CodexEnvelope::new(&snapshot.entry.header.clone().into_reference(None, 0), snapshot.native)
}

impl Live {
  fn new(id: &str, native: NativePayloads, thread: Arc<dyn Thread>, report: bool) -> Self {
    Self {
      thread,
      revision: None,
      transcript: Transcript::new(id, native != NativePayloads::Disabled),
      earlier: None,
      report,
    }
  }

  pub(super) fn invalidate(&mut self) {
    self.revision = None;
  }

  fn changes(&self) -> Result<Option<(Batch, bool)>, String> {
    let batch = self.thread.events_after(self.revision)?;
    if Some(batch.revision) == self.revision && !batch.requires_page {
      return Ok(None);
    }
    let reset = self.revision.is_none() || batch.requires_page;
    Ok(Some((batch, reset)))
  }

  pub(super) fn poll(&mut self, snapshot: &mut Snapshot, cancel: Option<&CancellationToken>) -> Result<bool, String> {
    let Some((batch, reset)) = self.changes()? else {
      return Ok(false);
    };
    let mut history = if reset {
      History::new()?
    } else {
      snapshot.records.clone()
    };
    let output = envelope(snapshot);
    let mut rows = Vec::new();
    self.consume(batch, reset, cancel, &mut |record| {
      rows.push(output.wrap(record));
      if rows.len() >= 64 {
        history.append_cancellable(&rows, cancel)?;
        rows.clear();
      }
      Ok(())
    })?;
    history.append_cancellable(&rows, cancel)?;
    check_cancelled(cancel)?;
    if reset {
      // The server does not disclose the number of preceding observations.
      // Reserve opaque generation-local positions for backward page seeks.
      snapshot.generation = generation();
      snapshot.event_base = if self.earlier.is_some() { 1 << 30 } else { 0 };
      snapshot.has_earlier = self.earlier.is_some();
    }
    snapshot.records = history;
    snapshot.revision += 1;
    snapshot.error = None;
    Ok(true)
  }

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
          let mut page = self.thread.turns(None, crate::journal::INITIAL_HISTORY_TURNS)?;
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
              .context(context, self.report || page.next_cursor.is_none())?,
          )?;
        }
        if self.report {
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

  pub(super) fn previous(
    &self,
    snapshot: &Snapshot,
    cursor: &str,
    cancel: Option<&CancellationToken>,
  ) -> Result<(History, Option<String>, [u8; 32]), String> {
    use sha2::{Digest, Sha256};
    check_cancelled(cancel)?;
    let page = self.thread.turns(Some(cursor), crate::journal::HISTORY_TURNS)?;
    let mut hash = Sha256::new();
    serde_json::to_writer(&mut hash, &page.data).map_err(|e| e.to_string())?;
    let mut history = History::new()?;
    let mut transcript = Transcript::new(&snapshot.entry.header.id, snapshot.native != NativePayloads::Disabled);
    let output = envelope(snapshot);
    let mut rows = Vec::new();
    visit_turns(&mut transcript, page.data, cancel, &mut |row| {
      rows.push(output.wrap(row));
      Ok(())
    })?;
    history.append_cancellable(&rows, cancel)?;
    Ok((history, page.next_cursor, hash.finalize().into()))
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

/// Fold the same observations for sidebar attention without retaining a
/// journal. A new activation or a replay gap replaces the entire projection.
pub struct ActivityReader {
  live: Live,
  activity: tokn_session_engine::Activity,
}

impl ActivityReader {
  pub fn new(id: &str, thread: Arc<dyn Thread>) -> Self {
    Self {
      live: Live::new(id, NativePayloads::Disabled, thread, true),
      activity: Default::default(),
    }
  }

  pub fn same_owner(&self, thread: &dyn Thread) -> bool {
    self.live.thread.changes().same_channel(&thread.changes())
  }

  pub fn read(&mut self, header: &SessionHeader) -> Result<tokn_session_engine::Activity, String> {
    let activity = &mut self.activity;
    if let Some((batch, reset)) = self.live.changes()? {
      if reset {
        *activity = Default::default();
      }
      self.live.consume(batch, reset, None, &mut |row| {
        for event in row.events {
          if activity.presentation.preview.is_none()
            && let tokn_session_core::AgentEvent::Message(message) = &event
            && message.role == tokn_session_core::Role::User
            && !event.is_hidden()
          {
            activity.presentation.preview = Some(message.text.chars().take(240).collect());
          }
          activity.observe(&event);
        }
        if activity.questions().retained_bytes() > crate::activity::MAX_QUESTION_STATE_BYTES {
          return Err("Codex question attention exceeds the retained state budget".into());
        }
        Ok(())
      })?;
    }
    let mut result = activity.clone();
    result.presentation.title = header.title.clone();
    result.presentation.preview = result.presentation.preview.or_else(|| header.preview.clone());
    Ok(result)
  }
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
