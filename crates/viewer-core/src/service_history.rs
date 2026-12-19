//! Per-follow disk journal. Snapshots share immutable committed prefixes while
//! payloads stay on disk; the anonymous file disappears with the last snapshot.
use std::{
  collections::HashMap,
  fs::File,
  io::{BufWriter, Read, Seek, SeekFrom, Write},
  sync::{Arc, Mutex},
};

use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use tokn_session_core::{AgentEvent, NormalizedRecord, Phase, Provider, Role, ToolRecordKind};
use tokn_session_engine::{PromptPosition, PromptTracker};
use tokn_session_relay::{RecordOperation, SessionContext};

use crate::RelayRecord;

mod budget;
use budget::{Budget, Charge, Usage};

pub(crate) const HISTORY_TURNS: usize = 3;
pub(crate) const INITIAL_HISTORY_TURNS: usize = 3;
const FALLBACK_EVENTS: usize = 300;

// Mutable rows share the base journal. Charge their encoded replacement
// against the shared memory budget and rebuild on large structural edits.
const MAX_PATCH_BYTES: usize = 4 * 1024 * 1024;
const MAX_PATCH_RECORDS: usize = 128;
struct Patch {
  revision: u64,
  bytes: Vec<u8>,
  fingerprint: [u8; 32],
  _charge: Charge,
}

#[derive(Clone)]
struct RecordIndex {
  offset: u64,
  length: usize,
  event_start: usize,
  events: usize,
  fingerprint: Option<[u8; 32]>,
}

pub(crate) type SizedRecord = (RelayRecord, usize, usize);

type EncodedRecord = (Vec<u8>, Option<[u8; 32]>);

type ToolKey = (Provider, String, Option<String>, String);
type CompactionKey = (Provider, Option<String>, String);

struct ToolAnchor {
  first: usize,
  ambiguous: bool,
}

// Physical order is append-only. A wider logical index can put new rows
// before older ones without copying the bytes or invalidating old snapshots.
struct Storage {
  file: File,
  bytes: usize,
  charge: Charge,
}

struct Journal {
  storage: Arc<Mutex<Storage>>,
  charge: Charge,
  index: Vec<RecordIndex>,
  turns: Vec<PromptPosition>,
  prompts: PromptTracker,
  tools: HashMap<ToolKey, ToolAnchor>,
  compactions: HashMap<CompactionKey, usize>,
  // (later observation, original context); no event bodies are retained.
  dependencies: Vec<(usize, usize)>,
}

#[derive(Clone)]
pub(crate) struct History {
  journal: Arc<Mutex<Journal>>,
  patches: imbl::OrdMap<usize, Arc<Patch>>,
  patch_bytes: usize,
  length: usize,
  pub events: usize,
  pub bytes: usize,
  questions: Arc<tokn_session_engine::Questions>,
}

impl History {
  pub fn new() -> Result<Self, String> {
    Self::with_budget(Budget::shared())
  }

  fn with_budget(budget: Budget) -> Result<Self, String> {
    let storage = Arc::new(Mutex::new(Storage {
      file: tempfile::tempfile().map_err(|e| format!("Cannot create session history journal: {e}"))?,
      bytes: 0,
      charge: budget.reserve(Usage::default())?,
    }));
    let charge = budget.reserve(Usage::default())?;
    Ok(Self {
      journal: Arc::new(Mutex::new(Journal::new(storage, charge))),
      patches: Default::default(),
      patch_bytes: 0,
      length: 0,
      events: 0,
      bytes: 0,
      questions: Default::default(),
    })
  }

  pub fn len(&self) -> usize {
    self.length
  }

  #[cfg(test)]
  pub fn same_journal(&self, other: &Self) -> bool {
    Arc::ptr_eq(&self.journal, &other.journal)
  }

  pub fn fingerprint(record: &NormalizedRecord) -> Result<[u8; 32], String> {
    Ok(Sha256::digest(encode_bounded(record, budget::MAX_RECORD_BYTES)?).into())
  }

  pub fn matches(&self, position: usize, record: &NormalizedRecord) -> Result<bool, String> {
    if position >= self.length {
      return Ok(false);
    }
    let fingerprint = Self::fingerprint(record)?;
    if let Some(patch) = self.patches.get(&position) {
      return Ok(patch.fingerprint == fingerprint);
    }
    let stored = self.journal.lock().map_err(|e| e.to_string())?.index[position].fingerprint;
    let stored = if let Some(stored) = stored {
      stored
    } else {
      // Populate this only when the native reader reports a changed row.
      // A second comparison, including during patch admission, reuses it.
      let stored = Self::fingerprint(&self.read(position)?.0.record)?;
      self.journal.lock().map_err(|e| e.to_string())?.index[position].fingerprint = Some(stored);
      stored
    };
    Ok(stored == fingerprint)
  }

  /// Replacements preserve all compact journal indexes. Only edits that
  /// keep record identity, layout and dependency edges qualify.
  pub fn replace(&mut self, position: usize, record: &RelayRecord, revision: u64) -> Result<bool, String> {
    let (previous, start) = self.read(position)?;
    if !tokn_session_engine::can_replace_record(&previous.record, &record.record) {
      return Ok(false);
    }
    // Closing the mutable assistant row retires outstanding questions. Only
    // advance that state at the tail. A later question or turn would require
    // replaying the intervening records in their original order.
    let completed = previous
      .record
      .events
      .iter()
      .zip(&record.record.events)
      .rposition(|(old, new)| !old.is_final_reply() && new.is_final_reply());
    if let Some(i) = completed
      && (position + 1 != self.length
        || record.record.events[i + 1..].iter().any(|event| {
          matches!(
            event,
            AgentEvent::Lifecycle(_) | AgentEvent::QuestionRequest(_) | AgentEvent::QuestionReply(_)
          )
        }))
    {
      return Ok(false);
    }
    if matches!(record.session.provider, Provider::Codex | Provider::Pi) {
      return Ok(false);
    }
    let (bytes, fingerprint) = encode_fingerprinted(record, budget::MAX_RECORD_BYTES)?;
    let old = self.patches.get(&position);
    let size = self.patch_bytes - old.map_or(0, |p| p.bytes.capacity()) + bytes.capacity();
    if size > MAX_PATCH_BYTES || (old.is_none() && self.patches.len() >= MAX_PATCH_RECORDS) {
      return Ok(false);
    }
    let Ok(charge) = self.journal.lock().map_err(|e| e.to_string())?.charge.reserve(Usage {
      index_bytes: bytes.capacity() + 256,
      ..Usage::default()
    }) else {
      return Ok(false);
    };
    self.patches.insert(
      position,
      Arc::new(Patch {
        revision,
        bytes,
        fingerprint,
        _charge: charge,
      }),
    );
    self.patch_bytes = size;
    if let Some(i) = completed {
      Arc::make_mut(&mut self.questions).observe(&record.record.events[i], start + i);
    }
    Ok(true)
  }

  /// A watch receiver can skip any number of commits. The latest edit at
  /// each position is sufficient to bring its retained image up to date.
  pub fn replacements_after(&self, revision: u64) -> impl Iterator<Item = usize> + '_ {
    self
      .patches
      .iter()
      .filter_map(move |(&position, patch)| (patch.revision > revision).then_some(position))
  }

  #[cfg(test)]
  pub fn append(&mut self, records: &[RelayRecord]) -> Result<(), String> {
    self.append_cancellable(records, None)
  }

  pub fn append_cancellable(
    &mut self,
    records: &[RelayRecord],
    cancel: Option<&CancellationToken>,
  ) -> Result<(), String> {
    self.append_encoded(records, budget::MAX_RECORD_BYTES, cancel, |record| {
      encode_record(record, budget::MAX_RECORD_BYTES)
    })
  }

  /// A widened journal is private until its new prefix and the complete
  /// previous range commit. Reuse the exact bytes already on disk. Replaying
  /// only the index operations closes dependencies across the new boundary.
  /// Hand the freshly decoded rows and their exact charges to the caller.
  /// No snapshot keeps a second copy of their bodies.
  pub fn with_prefix(
    &self,
    prefix: Vec<RelayRecord>,
    retained: Option<&tokn_session_engine::Events>,
    cancel: Option<&CancellationToken>,
  ) -> Result<(Self, Vec<SizedRecord>), String> {
    let _stage = crate::timing::stage("journal_prepend");
    check_cancelled(cancel)?;
    let (mut target, suffix) = {
      let source = self.journal.lock().map_err(|e| e.to_string())?;
      if !self.patches.is_empty() || self.length != source.index.len() {
        return Err("Only a current append-only journal can be widened".into());
      }
      let mut charge = source.charge.duplicate()?;
      charge.merge(source.reserve_index(&prefix)?);
      (Journal::new(source.storage.clone(), charge), source.index.clone())
    };
    let mut questions = tokn_session_engine::Questions::default();
    let mut position = 0;
    let mut observe = |event: &AgentEvent| {
      target.observe(&mut questions, event, position);
      position += 1;
    };
    for row in &prefix {
      for event in &row.record.events {
        observe(event);
      }
    }
    let added = prefix.iter().map(|row| row.record.events.len()).sum::<usize>();
    let read_until = self
      .length
      .checked_sub(retained.map_or(0, |events| events.records().len()))
      .ok_or("Invalid retained history length")?;
    let mut cursor = 0;
    while cursor < read_until {
      check_cancelled(cancel)?;
      let rows = self.read_batch_until(cursor, read_until)?;
      cursor += rows.len();
      for (record, _, _) in rows {
        for event in &record.record.events {
          observe(event);
        }
      }
    }
    if let Some(retained) = retained {
      for event in retained.iter() {
        observe(event);
      }
    }
    if position != added + self.events {
      return Err("Invalid retained history layout".into());
    }
    // Finish all fallible work before advancing the shared file cursor.
    let (mut index, bytes) = target.storage.lock().map_err(|e| e.to_string())?.write(
      self.bytes,
      0,
      &prefix,
      budget::MAX_RECORD_BYTES,
      cancel,
      |record| encode_record(record, budget::MAX_RECORD_BYTES),
    )?;
    let fresh = prefix
      .into_iter()
      .zip(&index)
      .map(|(record, entry)| (record, entry.event_start, entry.length))
      .collect();
    index.extend(suffix.into_iter().map(|mut record| {
      record.event_start += added;
      record
    }));
    target.index = index;
    let widened = Self {
      length: target.index.len(),
      journal: Arc::new(Mutex::new(target)),
      patches: Default::default(),
      patch_bytes: 0,
      events: position,
      bytes,
      questions: Arc::new(questions),
    };
    Ok((widened, fresh))
  }

  fn append_encoded(
    &mut self,
    records: &[RelayRecord],
    max_record_bytes: usize,
    cancel: Option<&CancellationToken>,
    encode: impl FnMut(&RelayRecord) -> Result<EncodedRecord, String>,
  ) -> Result<(), String> {
    let mut journal = self.journal.lock().map_err(|e| e.to_string())?;
    let _stage = crate::timing::stage("journal_append");
    // A snapshot may share an older immutable prefix. It cannot overwrite a
    // newer committed suffix belonging to the same physical journal.
    if self.length != journal.index.len() {
      return Err("Cannot append to an older history snapshot".into());
    }
    check_cancelled(cancel)?;
    let charge = journal.reserve_index(records)?;
    let (additions, bytes) = journal.storage.lock().map_err(|e| e.to_string())?.write(
      self.bytes,
      self.events,
      records,
      max_record_bytes,
      cancel,
      encode,
    )?;
    let mut event_position = self.events;
    for record in records {
      for event in &record.record.events {
        journal.observe(Arc::make_mut(&mut self.questions), event, event_position);
        event_position += 1;
      }
    }
    journal.charge.merge(charge);
    journal.index.extend(additions);
    self.length += records.len();
    self.events = event_position;
    self.bytes = bytes;
    Ok(())
  }

  /// Open at the latest three turns. Earlier requests extend by three user turns.
  /// Reconnect offsets are snapped backwards to a complete turn/record.
  pub fn window_start(&self, retain_from: Option<usize>, before_event: Option<usize>) -> usize {
    let journal = self.journal.lock().unwrap_or_else(|e| e.into_inner());
    let turns = &journal.turns[..journal.turns.partition_point(|turn| turn.user_event < self.events)];
    let start = if let Some(before) = before_event {
      if turns.is_empty() {
        before.min(self.events).saturating_sub(FALLBACK_EVENTS)
      } else {
        let count = turns.partition_point(|turn| turn.start < before);
        if count <= HISTORY_TURNS {
          0
        } else {
          turns[count - HISTORY_TURNS].start
        }
      }
    } else if let Some(start) = retain_from.filter(|start| *start < self.events || *start == 0) {
      if turns.is_empty() || start == 0 {
        start
      } else {
        turns[..turns.partition_point(|turn| turn.start <= start)]
          .last()
          .map_or(0, |turn| turn.start)
      }
    } else {
      self.start_for_span(&journal, INITIAL_HISTORY_TURNS, FALLBACK_EVENTS)
    };
    self.complete_context(&journal, start)
  }

  pub fn retained_turns(&self, start: usize) -> usize {
    let journal = self.journal.lock().unwrap_or_else(|e| e.into_inner());
    let turns = &journal.turns[..journal.turns.partition_point(|turn| turn.user_event < self.events)];
    turns.len() - turns.partition_point(|turn| turn.start < start)
  }

  /// A replacement retains the number of loaded turns, rather than applying
  /// an unrelated old absolute offset or shrinking an expanded window to one.
  pub fn replacement_start(&self, turns: usize, events: usize) -> usize {
    let journal = self.journal.lock().unwrap_or_else(|e| e.into_inner());
    let start = self.start_for_span(&journal, turns.max(INITIAL_HISTORY_TURNS), events.max(FALLBACK_EVENTS));
    self.complete_context(&journal, start)
  }

  fn start_for_span(&self, journal: &Journal, count: usize, fallback: usize) -> usize {
    let turns = &journal.turns[..journal.turns.partition_point(|turn| turn.user_event < self.events)];
    if turns.is_empty() {
      self.events.saturating_sub(fallback)
    } else if turns.len() <= count {
      0
    } else {
      turns[turns.len() - count].start
    }
  }

  /// Late tool results may depend on an invocation before the loaded range.
  /// Include that context atomically, preserving the assembler's identities.
  pub fn context_start(&self, start: usize) -> usize {
    let journal = self.journal.lock().unwrap_or_else(|e| e.into_inner());
    self.complete_context(&journal, start)
  }

  fn complete_context(&self, journal: &Journal, mut start: usize) -> usize {
    if let Some(question) = self.questions.first_index() {
      start = start.min(question);
    }
    loop {
      let before = start;
      let position = journal.index[..self.length].partition_point(|record| record.event_start + record.events <= start);
      if let Some(record) = journal.index[..self.length].get(position) {
        start = start.min(record.event_start);
      }
      // Edges are appended in source order. Scanning backwards also closes
      // transitive dependencies as the retained start moves backwards.
      for &(observation, source) in journal.dependencies.iter().rev() {
        if observation >= self.events {
          continue;
        }
        if observation < start {
          break;
        }
        start = start.min(source);
      }
      if start == before {
        return start;
      }
    }
  }

  pub fn record_at_event(&self, event: usize) -> usize {
    let journal = self.journal.lock().unwrap_or_else(|e| e.into_inner());
    journal.index[..self.length].partition_point(|record| record.event_start + record.events <= event)
  }

  pub fn read(&self, position: usize) -> Result<(RelayRecord, usize), String> {
    self.read_sized(position).map(|(record, start, _)| (record, start))
  }

  /// Read adjacent committed entries in a single bounded I/O. Patches have
  /// independent storage and a different encoded length. A large first row
  /// is always eligible so callers can advance even past the batch target.
  pub fn read_batch_until(&self, position: usize, end: usize) -> Result<Vec<SizedRecord>, String> {
    const BATCH_BYTES: usize = 256 * 1024;
    const BATCH_RECORDS: usize = 128;
    if position >= end || end > self.length {
      return Err("History record outside committed snapshot".into());
    }
    if self.patches.contains_key(&position) {
      return self.read_sized(position).map(|row| vec![row]);
    }
    let journal = self.journal.lock().map_err(|e| e.to_string())?;
    let offset = journal.index[position].offset;
    let mut indices = Vec::new();
    let mut length = 0usize;
    for (i, entry) in journal.index[position..end].iter().take(BATCH_RECORDS).enumerate() {
      if i > 0
        && (entry.offset != offset + length as u64
          || length.saturating_add(entry.length) > BATCH_BYTES
          || self.patches.contains_key(&(position + i)))
      {
        break;
      }
      length += entry.length;
      indices.push((entry.event_start, entry.length));
    }
    let mut bytes = vec![0; length];
    journal
      .storage
      .lock()
      .map_err(|e| e.to_string())?
      .read(offset, &mut bytes)?;
    drop(journal);
    let mut remaining = bytes.as_slice();
    indices
      .into_iter()
      .map(|(event_start, length)| {
        let (row, rest) = remaining.split_at(length);
        remaining = rest;
        let record = serde_json::from_slice(row).map_err(|e| e.to_string())?;
        Ok((record, event_start, length))
      })
      .collect()
  }

  pub fn read_sized(&self, position: usize) -> Result<SizedRecord, String> {
    if position >= self.length {
      return Err("History record outside committed snapshot".into());
    }
    let journal = self.journal.lock().map_err(|e| e.to_string())?;
    let index = &journal.index[position];
    let (offset, length, event_start) = (index.offset, index.length, index.event_start);
    if let Some(patch) = self.patches.get(&position) {
      drop(journal);
      return Ok((
        serde_json::from_slice(&patch.bytes).map_err(|e| e.to_string())?,
        event_start,
        patch.bytes.len(),
      ));
    }
    let mut bytes = vec![0; length];
    journal
      .storage
      .lock()
      .map_err(|e| e.to_string())?
      .read(offset, &mut bytes)?;
    drop(journal);
    Ok((
      serde_json::from_slice(&bytes).map_err(|e| e.to_string())?,
      event_start,
      length,
    ))
  }

  #[cfg(test)]
  pub fn iter(&self) -> impl Iterator<Item = RelayRecord> + '_ {
    (0..self.length).map(|position| self.read(position).unwrap().0)
  }
}

pub(crate) fn check_cancelled(cancel: Option<&CancellationToken>) -> Result<(), String> {
  if cancel.is_some_and(CancellationToken::is_cancelled) {
    Err("Session snapshot read cancelled".into())
  } else {
    Ok(())
  }
}

/// Keep the private journal's flattened Relay encoding while serializing its
/// large normalized payload only once. The small envelope contains no bodies.
#[derive(serde::Serialize)]
struct RecordEnvelope<'a> {
  path: &'a std::path::Path,
  topic: &'a str,
  session: &'a SessionContext,
  operation: RecordOperation,
}

/// Conservative admission for compact indexes, including identities retained
/// by turn, dependency, and question correlation. Payload text stays on disk.
/// Charge each potentially indexed observation, even if its identity is later
/// retired. Text, usage and similar bodies never grow a per-event index.
fn index_cost(records: &[RelayRecord]) -> Result<usize, String> {
  let mut bytes = records
    .len()
    .checked_mul(2 * std::mem::size_of::<RecordIndex>())
    .ok_or("History index memory budget exhausted")?;
  let mut charge = |length: usize| -> Result<(), String> {
    bytes = bytes
      .checked_add(length)
      .ok_or("History index memory budget exhausted")?;
    Ok(())
  };
  for (position, record) in records.iter().enumerate() {
    // The Codex reader retains one full anchor and a digest/count per row.
    // Charge vector growth and one anchor per batch, including appends.
    if record.session.provider == Provider::Codex {
      charge(2 * std::mem::size_of::<([u8; 32], usize)>())?;
    }
    if record.session.provider != Provider::Codex || position == 0 {
      charge(
        record
          .record
          .record_id
          .len()
          .checked_mul(4)
          .ok_or("History index memory budget exhausted")?,
      )?;
    }
    for event in &record.record.events {
      let mut identity = |text: Option<&str>| -> Result<(), String> {
        charge(
          text
            .map_or(0, str::len)
            .checked_mul(4)
            .ok_or("History index memory budget exhausted")?,
        )
      };
      match event {
        AgentEvent::Lifecycle(event) => identity(Some(&event.turn_id))?,
        AgentEvent::Message(message) if message.role == Role::User => identity(message.message_id.as_deref())?,
        AgentEvent::ToolCall(tool) => {
          identity(tool.session_id.as_deref())?;
          identity(tool.turn_id.as_deref())?;
          identity(tool.tool_call_id.as_deref())?;
        }
        AgentEvent::Compaction(compaction) => {
          identity(compaction.session_id.as_deref())?;
          identity(compaction.compaction_id.as_deref())?;
        }
        AgentEvent::QuestionRequest(request) => {
          identity(request.request_id.as_deref())?;
          identity(request.turn_id.as_deref())?;
          for question in &request.questions {
            identity(question.id.as_deref())?;
          }
          charge(
            request
              .questions
              .len()
              .checked_mul(256)
              .ok_or("History index memory budget exhausted")?,
          )?;
        }
        _ => continue,
      }
      charge(512)?;
    }
  }
  Ok(bytes)
}

fn encode_bounded(value: &impl serde::Serialize, limit: usize) -> Result<Vec<u8>, String> {
  struct BoundedBytes {
    bytes: Vec<u8>,
    limit: usize,
  }
  impl Write for BoundedBytes {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
      if bytes.len() > self.limit.saturating_sub(self.bytes.len()) {
        return Err(std::io::Error::other("History record exceeds the encoding size limit"));
      }
      self.bytes.extend_from_slice(bytes);
      Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
      Ok(())
    }
  }
  let mut writer = BoundedBytes {
    bytes: Vec::new(),
    limit,
  };
  serde_json::to_writer(&mut writer, value).map_err(|error| error.to_string())?;
  Ok(writer.bytes)
}

fn encode_record(record: &RelayRecord, max_bytes: usize) -> Result<EncodedRecord, String> {
  if matches!(
    record.session.provider,
    Provider::Codex | Provider::Pi | Provider::OpenCode | Provider::ZCode
  ) {
    // File cursors verify appends. SQLite checkpoints already fingerprint
    // source rows and return the previous journal positions for unchanged data.
    return Ok((encode_bounded(record, max_bytes)?, None));
  }
  let (bytes, fingerprint) = encode_fingerprinted(record, max_bytes)?;
  Ok((bytes, Some(fingerprint)))
}

fn encode_fingerprinted(record: &RelayRecord, max_bytes: usize) -> Result<(Vec<u8>, [u8; 32]), String> {
  let normalized = encode_bounded(&record.record, max_bytes)?;
  let fingerprint = Sha256::digest(&normalized).into();
  let mut bytes = encode_bounded(
    &RecordEnvelope {
      path: &record.path,
      topic: &record.topic,
      session: &record.session,
      operation: record.operation,
    },
    max_bytes,
  )?;
  if bytes.len().saturating_add(normalized.len()).saturating_sub(1) > max_bytes {
    return Err("History record exceeds the encoding size limit".into());
  }
  // Both encodings are nonempty JSON objects produced from known structs.
  // Merge their members without parsing or encoding the payload again.
  bytes.pop();
  bytes.push(b',');
  bytes.extend_from_slice(&normalized[1..]);
  Ok((bytes, fingerprint))
}

impl Storage {
  fn read(&mut self, offset: u64, bytes: &mut [u8]) -> Result<(), String> {
    self.file.seek(SeekFrom::Start(offset)).map_err(|e| e.to_string())?;
    self.file.read_exact(bytes).map_err(|e| e.to_string())
  }

  fn write(
    &mut self,
    expected_bytes: usize,
    mut events: usize,
    records: &[RelayRecord],
    max_record_bytes: usize,
    cancel: Option<&CancellationToken>,
    mut encode: impl FnMut(&RelayRecord) -> Result<EncodedRecord, String>,
  ) -> Result<(Vec<RecordIndex>, usize), String> {
    if expected_bytes != self.bytes {
      return Err("Cannot append to an older history snapshot".into());
    }
    let mut charge = self.charge.reserve(Usage::default())?;
    let mut additions = Vec::with_capacity(records.len());
    let mut offset = self.bytes as u64;

    self.file.seek(SeekFrom::Start(offset)).map_err(|e| e.to_string())?;
    let write_result = (|| -> Result<(), String> {
      // Flush before publishing the new index. On failure the writer drops
      // before rollback, so no buffered suffix can reappear after truncation.
      let file = &mut self.file;
      let capacity = if records.len() > 1 { 64 * 1024 } else { 0 };
      let mut writer = BufWriter::with_capacity(capacity, file);
      for record in records {
        check_cancelled(cancel)?;
        // Bound encoding before allocation and charge the actual bytes before
        // writing them. No transcript-sized buffer or session-size gate exists.
        let (bytes, fingerprint) = encode(record)?;
        if bytes.len() > max_record_bytes {
          return Err("History record exceeds the encoding size limit".into());
        }
        charge.merge(self.charge.reserve(Usage {
          disk_bytes: bytes.len(),
          ..Usage::default()
        })?);
        writer.write_all(&bytes).map_err(|e| e.to_string())?;
        additions.push(RecordIndex {
          offset,
          length: bytes.len(),
          event_start: events,
          events: record.record.events.len(),
          fingerprint,
        });
        offset += bytes.len() as u64;
        events = events
          .checked_add(record.record.events.len())
          .ok_or("History event index overflow")?;
      }
      writer.flush().map_err(|e| e.to_string())?;
      check_cancelled(cancel)
    })();
    if let Err(error) = write_result {
      if let Err(rollback) = self.file.set_len(self.bytes as u64) {
        // If truncation fails, keep credits until the physical journal drops;
        // releasing them would allow unaccounted scratch storage to accumulate.
        self.charge.merge(charge);
        return Err(format!("{error}; failed to roll back history journal: {rollback}"));
      }
      return Err(error);
    }
    self.charge.merge(charge);
    self.bytes = offset as usize;
    Ok((additions, self.bytes))
  }
}

impl Journal {
  fn new(storage: Arc<Mutex<Storage>>, charge: Charge) -> Self {
    Self {
      storage,
      charge,
      index: Vec::new(),
      turns: Vec::new(),
      prompts: PromptTracker::default(),
      tools: HashMap::new(),
      compactions: HashMap::new(),
      dependencies: Vec::new(),
    }
  }

  fn reserve_index(&self, records: &[RelayRecord]) -> Result<Charge, String> {
    self.charge.reserve(Usage {
      records: records.len(),
      index_bytes: index_cost(records)?,
      disk_bytes: 0,
    })
  }

  #[cfg(test)]
  fn disk_bytes(&self) -> u64 {
    self.storage.lock().unwrap().file.metadata().unwrap().len()
  }

  fn observe(&mut self, questions: &mut tokn_session_engine::Questions, event: &AgentEvent, position: usize) {
    questions.observe(event, position);
    if let Some(prompt) = self.prompts.observe(event, position) {
      self.turns.push(prompt);
    }
    self.observe_dependency(event, position);
  }

  fn observe_dependency(&mut self, event: &AgentEvent, position: usize) {
    match event {
      AgentEvent::ToolCall(tool) => {
        let Some((session, call)) = tool.session_id.as_deref().zip(tool.tool_call_id.as_deref()) else {
          return;
        };
        if session.trim().is_empty() || call.trim().is_empty() {
          return;
        }
        let key = (
          tool.provider,
          session.trim().to_owned(),
          tool.turn_id.clone(),
          call.trim().to_owned(),
        );
        let terminal = matches!(tool.record_kind, ToolRecordKind::Result)
          || tool.is_error == Some(true)
          || (matches!(tool.record_kind, ToolRecordKind::Snapshot) && tool.phase == Phase::Finished);
        if let Some(anchor) = self.tools.get_mut(&key) {
          self.dependencies.push((position, anchor.first));
          if matches!(tool.record_kind, ToolRecordKind::Invocation) {
            if !terminal {
              anchor.ambiguous = true;
            }
          } else if terminal && !anchor.ambiguous {
            self.tools.remove(&key);
          }
        } else if !terminal {
          self.tools.insert(
            key,
            ToolAnchor {
              first: position,
              ambiguous: false,
            },
          );
        }
      }
      AgentEvent::Compaction(compaction) => {
        let Some(id) = compaction.compaction_id.as_ref().filter(|id| !id.is_empty()) else {
          return;
        };
        let key = (compaction.provider, compaction.session_id.clone(), id.clone());
        if let Some(first) = self.compactions.get(&key) {
          self.dependencies.push((position, *first));
        } else {
          self.compactions.insert(key, position);
        }
      }
      _ => {}
    }
  }
}

#[cfg(test)]
mod tests;
