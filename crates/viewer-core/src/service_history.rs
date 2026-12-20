//! Per-follow disk journal. Snapshots share immutable committed prefixes while
//! payloads stay on disk; the anonymous file disappears with the last snapshot.
use std::{
  collections::HashMap,
  fs::File,
  io::{BufWriter, Read, Seek, SeekFrom, Write},
  sync::{Arc, Mutex},
};

use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use tokn_session_core::{
  AgentEvent, LifecycleScope, ModelIdentity, ModelObservation, ModelOrigin, NormalizedRecord, Phase, Provider, Role,
  ToolRecordKind,
};
use tokn_session_engine::{PromptPosition, PromptTracker};
use tokn_session_relay::{RecordOperation, SessionContext};

use crate::RelayRecord;

mod budget;
mod prefix;
use budget::{Budget, Charge, Usage};
pub(crate) use prefix::Prefix;

pub(crate) const HISTORY_TURNS: usize = 3;
pub(crate) const INITIAL_HISTORY_TURNS: usize = 3;
const FALLBACK_EVENTS: usize = 300;

// A handful of prompts can span thousands of background executions. Page
// those at complete Codex execution boundaries, even without a new prompt.
pub(crate) const CODEX_PAGE: tokn_session_codex::CodexPageTarget = tokn_session_codex::CodexPageTarget {
  decoded_bytes: 4 * 1024 * 1024,
  records: 2048,
};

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

#[derive(serde::Deserialize)]
struct RecordIdentity {
  record_id: String,
}

pub(crate) type SizedRecord<T = RelayRecord> = (T, usize, usize);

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

/// Sparse boundaries for long stretches of Codex work between user prompts.
/// Count the bytes actually journaled, since live records can come from
/// multiple files and omitted provider bodies cost no display memory.
#[derive(Default)]
struct WorkPages {
  starts: Vec<usize>,
  records: u64,
  bytes: u64,
  started: bool,
}

impl WorkPages {
  fn append(&mut self, record: &RelayRecord, entry: &RecordIndex) {
    if record.session.provider != Provider::Codex {
      return;
    }
    if record.record.events.iter().any(|event| {
      matches!(event, AgentEvent::Lifecycle(life)
        if life.scope == LifecycleScope::Turn && life.phase == Phase::Started)
    }) {
      if self.started && (self.records >= CODEX_PAGE.records || self.bytes >= CODEX_PAGE.decoded_bytes) {
        self.starts.push(entry.event_start);
        self.records = 0;
        self.bytes = 0;
      }
      self.started = true;
    }
    self.records += 1;
    self.bytes += entry.length as u64;
  }

  fn join(&mut self, added: usize, suffix: &Self) {
    if !suffix.started {
      self.records += suffix.records;
      self.bytes += suffix.bytes;
      return;
    }
    // A verified prepend already ends at a provider boundary. Preserve all
    // subsequent breaks even though the journal extents are out of order.
    if self.started && added > 0 {
      self.starts.push(added);
    }
    self.starts.extend(suffix.starts.iter().map(|start| added + start));
    self.records = suffix.records;
    self.bytes = suffix.bytes;
    self.started = true;
  }

  fn before(&self, end: usize) -> &[usize] {
    &self.starts[..self.starts.partition_point(|&start| start < end)]
  }

  fn live_start(&self, end: usize) -> usize {
    // Hold the preceding page while the current execution is starting.
    self.before(end).iter().rev().nth(1).copied().unwrap_or(0)
  }
}

struct Journal {
  storage: Arc<Mutex<Storage>>,
  charge: Charge,
  index: Vec<RecordIndex>,
  turns: Vec<PromptPosition>,
  work: WorkPages,
  models: Vec<(usize, ModelObservation)>,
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
  pub model_baseline: Option<ModelObservation>,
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
      model_baseline: None,
      bytes: 0,
      questions: Default::default(),
    })
  }

  /// Codex omits duplicate requests. Carry the last configured model
  /// into a slice so its first change has the same meaning after eviction.
  pub fn model_before(&self, start: usize) -> Option<ModelObservation> {
    let journal = self.journal.lock().unwrap_or_else(|error| error.into_inner());
    let end = journal
      .models
      .partition_point(|(position, _)| *position < start.min(self.events));
    journal.models[..end]
      .last()
      .map(|(_, model)| model)
      .or(self.model_baseline.as_ref())
      .cloned()
  }

  pub fn len(&self) -> usize {
    self.length
  }

  pub fn first_record_id(&self) -> Result<Option<String>, String> {
    if self.length == 0 {
      return Ok(None);
    }
    Ok(Some(self.read_row::<RecordIdentity>(0)?.0.record_id))
  }

  /// A wider normalization pass can deduplicate a model or usage row
  /// differently. Only a source-verified rebuild needs to reconcile this
  /// overlap. Read the IDs in batches instead of keeping another live index.
  pub fn restore_event_slots(
    &self,
    records: &mut [NormalizedRecord],
    cancel: Option<&CancellationToken>,
  ) -> Result<bool, String> {
    if self.length == 0 || records.len() < self.length {
      return Ok(false);
    }
    let mut position = 0;
    let mut changed = Vec::new();
    while position < self.length {
      check_cancelled(cancel)?;
      let ids = self.read_rows::<RecordIdentity>(position, self.length)?;
      let journal = self.journal.lock().map_err(|e| e.to_string())?;
      for (id, _, _) in ids {
        let record = &records[position];
        if record.record_id != id.record_id {
          return Ok(false);
        }
        if record.events.len() != journal.index[position].events {
          changed.push(position);
        }
        position += 1;
      }
    }
    // Never mix generations if even the final ID disagrees.
    for index in changed {
      check_cancelled(cancel)?;
      records[index].events = self.read_row::<NormalizedRecord>(index)?.0.events;
    }
    Ok(true)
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
    let (bytes, fingerprint) = encode_fingerprinted(record, budget::MAX_RECORD_BYTES, Vec::new())?;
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
    let _stage = crate::timing::stage("journal_append");
    self.append_batch(records, cancel)
  }

  fn append_batch(&mut self, records: &[RelayRecord], cancel: Option<&CancellationToken>) -> Result<(), String> {
    self.append_encoded(records, budget::MAX_RECORD_BYTES, cancel, |record, buffer| {
      encode_record(record, budget::MAX_RECORD_BYTES, buffer)
    })
  }

  #[cfg(test)]
  pub fn with_prefix(
    &self,
    prefix: Vec<RelayRecord>,
    retained: Option<&tokn_session_engine::Events>,
    cancel: Option<&CancellationToken>,
  ) -> Result<(Self, Vec<SizedRecord>), String> {
    let mut draft = Prefix::new(self)?;
    let page = draft.append(prefix, cancel)?;
    let widened = draft.commit(retained, cancel)?;
    Ok((widened, page))
  }

  fn append_encoded(
    &mut self,
    records: &[RelayRecord],
    max_record_bytes: usize,
    cancel: Option<&CancellationToken>,
    encode: impl FnMut(&RelayRecord, Vec<u8>) -> Result<EncodedRecord, String>,
  ) -> Result<(), String> {
    let mut journal = self.journal.lock().map_err(|e| e.to_string())?;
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
    for (record, entry) in records.iter().zip(&additions) {
      journal.work.append(record, entry);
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
      self
        .start_for_span(&journal, INITIAL_HISTORY_TURNS, FALLBACK_EVENTS)
        .max(journal.work.live_start(self.events))
    };
    self.complete_context(&journal, start)
  }

  pub fn retained_turns(&self, start: usize) -> usize {
    let journal = self.journal.lock().unwrap_or_else(|e| e.into_inner());
    let turns = &journal.turns[..journal.turns.partition_point(|turn| turn.user_event < self.events)];
    turns.len() - turns.partition_point(|turn| turn.start < start)
  }

  /// Roll the live follower a page at a time. An open turn and its context
  /// are never cut just to meet a count.
  pub fn live_start(&self, previous: usize) -> usize {
    let start = {
      let journal = self.journal.lock().unwrap_or_else(|e| e.into_inner());
      self.complete_context(&journal, previous.max(journal.work.live_start(self.events)))
    };
    let turns = self.retained_turns(start);
    if turns > INITIAL_HISTORY_TURNS + HISTORY_TURNS
      || (turns == 0 && self.events.saturating_sub(start) > 2 * FALLBACK_EVENTS)
    {
      self.window_start(None, None)
    } else {
      start
    }
  }

  /// A detached window needs only the dependencies of the selected rows.
  /// An open question at the live edge must not pull intervening turns in.
  pub fn page_before(&self, before: usize) -> usize {
    let journal = self.journal.lock().unwrap_or_else(|e| e.into_inner());
    let turns = &journal.turns[..journal.turns.partition_point(|turn| turn.user_event < before)];
    let start = if turns.is_empty() {
      before.saturating_sub(FALLBACK_EVENTS)
    } else if turns.len() <= HISTORY_TURNS {
      0
    } else {
      turns[turns.len() - HISTORY_TURNS].start
    };
    let work = journal.work.before(before).last().copied().unwrap_or(0);
    self.record_start(&journal, start.max(work))
  }

  /// Count forward from the reader's anchor. Appending a new turn must
  /// never shorten an existing page or split a provider record.
  pub fn page_end(&self, start: usize) -> usize {
    let journal = self.journal.lock().unwrap_or_else(|e| e.into_inner());
    let turns = &journal.turns[..journal.turns.partition_point(|turn| turn.user_event < self.events)];
    let first = turns.partition_point(|turn| turn.user_event < start);
    let pages = journal.work.before(self.events);
    let limit = pages
      .get(pages.partition_point(|&edge| edge <= start))
      .copied()
      .unwrap_or(self.events);
    if turns.is_empty() {
      let end = start.saturating_add(FALLBACK_EVENTS).min(limit);
      let position = journal.index[..self.length].partition_point(|row| row.event_start + row.events < end);
      return journal.index[..self.length]
        .get(position)
        .map_or(self.events, |row| row.event_start + row.events);
    }
    turns
      .iter()
      .skip(first + HISTORY_TURNS)
      .map(|turn| self.record_start(&journal, turn.start))
      .find(|&end| end > start)
      .unwrap_or(self.events)
      .min(limit)
  }

  pub fn page_context(&self, start: usize, end: usize) -> usize {
    let journal = self.journal.lock().unwrap_or_else(|e| e.into_inner());
    self.dependencies_start(&journal, start, end)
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
    self.dependencies_start(journal, start, self.events)
  }

  fn record_start(&self, journal: &Journal, start: usize) -> usize {
    let rows = &journal.index[..self.length];
    let position = rows.partition_point(|record| record.event_start + record.events <= start);
    rows.get(position).map_or(start, |record| start.min(record.event_start))
  }

  fn dependencies_start(&self, journal: &Journal, mut start: usize, end: usize) -> usize {
    let dependencies = &journal.dependencies[..journal
      .dependencies
      .partition_point(|&(observation, _)| observation < end)];
    loop {
      let before = start;
      start = self.record_start(journal, start);
      // Edges are appended in source order. Scanning backwards also closes
      // transitive dependencies as the retained start moves backwards.
      for &(observation, source) in dependencies.iter().rev() {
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

  /// The normalized fields are flattened into the journal envelope. Inspector
  /// reads can skip its path, topic and session context entirely.
  pub fn observations(&self, event: usize, sequential: bool) -> Result<Vec<SizedRecord<NormalizedRecord>>, String> {
    let position = self.record_at_event(event);
    if !sequential {
      return self.read_rows(position, position + 1);
    }
    let mut rows = self.read_rows(position, self.length)?;
    // All walks the same events again for tool operations and trajectories.
    // Keep small requests in one pass, limiting the encoded input and the
    // number of objects independently. Large histories use one batch.
    const INSPECTION_ROWS: usize = 4096;
    const INSPECTION_BYTES: usize = 16 * 1024 * 1024;
    if self.length <= INSPECTION_ROWS && self.bytes.saturating_add(self.patch_bytes) <= INSPECTION_BYTES {
      while position + rows.len() < self.length {
        rows.extend(self.read_rows(position + rows.len(), self.length)?);
      }
    }
    Ok(rows)
  }

  pub fn read_batch_until(&self, position: usize, end: usize) -> Result<Vec<SizedRecord>, String> {
    self.read_rows(position, end)
  }

  /// Read adjacent committed entries in a single bounded I/O. Patches have
  /// independent storage and a different encoded length. A large first row
  /// is always eligible so callers can advance even past the batch target.
  fn read_rows<T: DeserializeOwned>(&self, position: usize, end: usize) -> Result<Vec<SizedRecord<T>>, String> {
    const BATCH_BYTES: usize = 256 * 1024;
    const BATCH_RECORDS: usize = 128;
    if position >= end || end > self.length {
      return Err("History record outside committed snapshot".into());
    }
    if end - position == 1 || self.patches.contains_key(&position) {
      return self.read_row(position).map(|row| vec![row]);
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
    self.read_row(position)
  }

  fn read_row<T: DeserializeOwned>(&self, position: usize) -> Result<SizedRecord<T>, String> {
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

fn sized_records(records: Vec<RelayRecord>, index: &[RecordIndex]) -> Vec<SizedRecord> {
  debug_assert_eq!(records.len(), index.len());
  records
    .into_iter()
    .zip(index)
    .map(|(record, entry)| (record, entry.event_start, entry.length))
    .collect()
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
    // A Codex rebuild reads one anchor ID from the head of the committed
    // range. Any batch may become that head when loading an earlier prefix.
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
        AgentEvent::ProviderChanged(event) if event.provider == Provider::Codex => {
          identity(event.model_provider.as_deref())?;
          identity(event.model_id.as_deref())?;
        }
        AgentEvent::SessionSettingsApplied(event) if event.provider == Provider::Codex => {
          identity(event.model_provider.as_deref())?;
          identity(event.model_id.as_deref())?;
        }
        AgentEvent::Lifecycle(event) => {
          identity(Some(&event.turn_id))?;
          if event.provider == Provider::Codex && event.scope == LifecycleScope::Turn {
            charge(2 * std::mem::size_of::<usize>())?;
          }
        }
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
  encode_into(value, limit, Vec::new())
}

fn encode_into(value: &impl serde::Serialize, limit: usize, mut bytes: Vec<u8>) -> Result<Vec<u8>, String> {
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
  bytes.clear();
  let mut writer = BoundedBytes { bytes, limit };
  serde_json::to_writer(&mut writer, value).map_err(|error| error.to_string())?;
  Ok(writer.bytes)
}

fn encode_record(record: &RelayRecord, max_bytes: usize, buffer: Vec<u8>) -> Result<EncodedRecord, String> {
  if matches!(
    record.session.provider,
    Provider::Codex | Provider::Pi | Provider::OpenCode | Provider::ZCode
  ) {
    // File cursors verify appends. SQLite checkpoints already fingerprint
    // source rows and return the previous journal positions for unchanged data.
    return Ok((encode_into(record, max_bytes, buffer)?, None));
  }
  let (bytes, fingerprint) = encode_fingerprinted(record, max_bytes, buffer)?;
  Ok((bytes, Some(fingerprint)))
}

fn encode_fingerprinted(
  record: &RelayRecord,
  max_bytes: usize,
  buffer: Vec<u8>,
) -> Result<(Vec<u8>, [u8; 32]), String> {
  let normalized = encode_bounded(&record.record, max_bytes)?;
  let fingerprint = Sha256::digest(&normalized).into();
  let mut bytes = encode_into(
    &RecordEnvelope {
      path: &record.path,
      topic: &record.topic,
      session: &record.session,
      operation: record.operation,
    },
    max_bytes,
    buffer,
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
    mut encode: impl FnMut(&RelayRecord, Vec<u8>) -> Result<EncodedRecord, String>,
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
      let mut buffer = Vec::new();
      for record in records {
        check_cancelled(cancel)?;
        // Bound encoding before allocation and charge the actual bytes before
        // writing them. No transcript-sized buffer or session-size gate exists.
        let (bytes, fingerprint) = encode(record, buffer)?;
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
        buffer = bytes;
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

fn codex_model(event: &AgentEvent) -> Option<ModelObservation> {
  let (provider, id, origin) = match event {
    AgentEvent::ProviderChanged(row) if row.provider == Provider::Codex => (
      &row.model_provider,
      row.model_id.as_deref()?,
      row.model_origin.unwrap_or(ModelOrigin::Selection),
    ),
    AgentEvent::SessionSettingsApplied(row) if row.provider == Provider::Codex => {
      (&row.model_provider, row.model_id.as_deref()?, ModelOrigin::Selection)
    }
    _ => return None,
  };
  if !matches!(origin, ModelOrigin::Selection | ModelOrigin::Request)
    || event.is_hidden()
    || !crate::models::valid_identity(id)
  {
    return None;
  }
  Some(ModelObservation {
    model: ModelIdentity {
      model_provider: provider
        .as_ref()
        .filter(|value| crate::models::valid_identity(value))
        .cloned(),
      model_id: id.into(),
    },
    origin,
  })
}

impl Journal {
  fn new(storage: Arc<Mutex<Storage>>, charge: Charge) -> Self {
    Self {
      storage,
      charge,
      index: Vec::new(),
      turns: Vec::new(),
      work: WorkPages::default(),
      models: Vec::new(),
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
    if let Some(model) = codex_model(event)
      && self.models.last().is_none_or(|(_, last)| *last != model)
    {
      self.models.push((position, model));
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
