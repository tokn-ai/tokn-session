use std::{
  path::PathBuf,
  sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
  },
  time::SystemTime,
};

use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use tokn_session_core::{NormalizedRecord, Provider, SessionHeader, SessionRef};
use tokn_session_engine::{Events, PromptTracker};
use tokn_session_opencode::{CompactRecord, OpenCodeCompactCache, OpenCodeSessionSource};

use crate::{
  service_history::{History, SizedRecord, check_cancelled},
  service_protocol::CatalogEntry,
};
use tokn_session_relay::{JsonlReader as FileState, RecordOperation, RelayRecord, SessionContext};

#[cfg(test)]
mod tests;

#[derive(Clone)]
pub(crate) struct Snapshot {
  pub generation: String,
  pub revision: u64,
  pub records: History,
  pub entry: CatalogEntry,
  pub error: Option<String>,
  /// Opaque generation-scoped anchor, not a count of omitted events.
  pub event_base: usize,
  pub has_earlier: bool,
}

pub(crate) enum Expansion {
  Unchanged,
  Prepended(Vec<SizedRecord>),
  Rebuilt,
}

fn prompt_count(records: &[NormalizedRecord], limit: usize) -> usize {
  let mut prompts = PromptTracker::default();
  records
    .iter()
    .flat_map(|record| &record.events)
    .enumerate()
    .filter_map(|(index, event)| prompts.observe(event, index))
    .take(limit)
    .count()
}

fn codex_records(reference: &SessionRef, records: Vec<NormalizedRecord>) -> Vec<RelayRecord> {
  let context = SessionContext::from_session_ref(Provider::Codex, reference);
  let topic = format!("codex.{}", context.session_id);
  records
    .into_iter()
    .map(|record| RelayRecord {
      path: reference.path.clone(),
      topic: topic.clone(),
      session: context.clone(),
      operation: RecordOperation::Upsert,
      record,
    })
    .collect()
}

fn shapes(records: &[NormalizedRecord]) -> Vec<([u8; 32], usize)> {
  records
    .iter()
    .map(|record| (Sha256::digest(record.record_id.as_bytes()).into(), record.events.len()))
    .collect()
}

fn generation() -> String {
  static COUNTER: AtomicU64 = AtomicU64::new(0);
  format!(
    "{}-{}-{}",
    std::process::id(),
    SystemTime::now()
      .duration_since(SystemTime::UNIX_EPOCH)
      .unwrap_or_default()
      .as_nanos(),
    COUNTER.fetch_add(1, Ordering::Relaxed)
  )
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PresentationSource {
  Provider,
  Index,
}

pub(crate) struct SessionReader {
  file: Option<FileState>,
  database: Option<OpenCodeSessionSource>,
  database_cache: OpenCodeCompactCache,
  #[cfg(test)]
  database_reads: usize,
  native: bool,
  presentation: PresentationSource,
  root: PathBuf,
  version: Vec<Option<FileVersion>>,
  codex_history: Option<tokn_session_codex::CodexHistoryReader>,
  window_anchor: Option<(String, usize)>,
  // One full anchor per window. Compare the remaining identities without
  // retaining the same source path thousands of times.
  window_shapes: Vec<([u8; 32], usize)>,
  cancel: Option<CancellationToken>,
  pub snapshot: Snapshot,
}

impl SessionReader {
  #[cfg(test)]
  pub fn new(entry: CatalogEntry, native: bool, root: PathBuf) -> Result<Self, String> {
    Self::open(entry, native, root, None, false, PresentationSource::Provider)
  }

  pub fn open(
    entry: CatalogEntry,
    native: bool,
    root: PathBuf,
    cancel: Option<CancellationToken>,
    window: bool,
    presentation: PresentationSource,
  ) -> Result<Self, String> {
    check_cancelled(cancel.as_ref())?;
    let mut reader = Self {
      file: if entry.provider == Provider::Pi {
        Some(FileState::for_snapshot(
          entry.header.path.clone(),
          entry.provider,
          native,
          &root,
        )?)
      } else {
        None
      },
      database: matches!(entry.provider, Provider::OpenCode | Provider::ZCode)
        .then(|| tokn_session_relay::providers::database(entry.provider, Some(entry.header.path.clone()))),
      database_cache: OpenCodeCompactCache::with_max_source_bytes(
        crate::service_protocol::MAX_MATERIALIZED_SOURCE_BYTES,
      ),
      #[cfg(test)]
      database_reads: 0,
      native,
      presentation,
      root,
      version: Vec::new(),
      codex_history: (entry.provider == Provider::Codex).then(|| {
        if window {
          tokn_session_codex::CodexHistoryReader::new_window(
            entry.header.path.clone(),
            native,
            crate::service_protocol::MAX_MATERIALIZED_SOURCE_BYTES,
            crate::service_history::INITIAL_HISTORY_TURNS,
          )
          .with_scratch_reuse()
        } else {
          tokn_session_codex::CodexHistoryReader::new(
            entry.header.path.clone(),
            native,
            crate::service_protocol::MAX_MATERIALIZED_SOURCE_BYTES,
          )
        }
      }),
      window_anchor: None,
      window_shapes: Vec::new(),
      cancel,
      snapshot: Snapshot {
        generation: generation(),
        revision: 0,
        records: History::new()?,
        entry,
        error: None,
        event_base: 0,
        has_earlier: false,
      },
    };
    let _stage = crate::timing::stage("initial_read");
    reader.poll()?;
    Ok(reader)
  }

  pub fn poll(&mut self) -> Result<bool, String> {
    check_cancelled(self.cancel.as_ref())?;
    let result = self.poll_source();
    check_cancelled(self.cancel.as_ref())?;
    result
  }

  #[cfg(test)]
  fn ensure_history(&mut self, window: Option<(Option<usize>, Option<usize>)>) -> Result<bool, String> {
    self
      .ensure_window(window, None)
      .map(|expansion| !matches!(expansion, Expansion::Unchanged))
  }

  pub fn ensure_window(
    &mut self,
    window: Option<(Option<usize>, Option<usize>)>,
    retained_events: Option<&Events>,
  ) -> Result<Expansion, String> {
    if !self.snapshot.has_earlier {
      return Ok(Expansion::Unchanged);
    }
    let retained = self.snapshot.records.retained_turns(0);
    let needed = match window {
      Some((_, Some(before))) => {
        let local = before.saturating_sub(self.snapshot.event_base);
        let available = retained - self.snapshot.records.retained_turns(local);
        crate::service_history::HISTORY_TURNS.saturating_sub(available)
      }
      Some(_) => crate::service_history::INITIAL_HISTORY_TURNS.saturating_sub(retained),
      None => usize::MAX,
    };
    if needed == 0 {
      return Ok(Expansion::Unchanged);
    }
    let _stage = crate::timing::stage("expand_history");
    if needed != usize::MAX
      && let Some(prefix) = self.prepend_history(needed, retained_events)?
    {
      return Ok(Expansion::Prepended(prefix));
    }
    self.expand_history(needed)?;
    Ok(Expansion::Rebuilt)
  }

  fn prepend_history(&mut self, needed: usize, retained: Option<&Events>) -> Result<Option<Vec<SizedRecord>>, String> {
    check_cancelled(self.cancel.as_ref())?;
    let source = tokn_session_codex::CodexSessionSource::new(Some(self.root.clone()));
    let reader = self.codex_history.as_mut().ok_or("Missing lazy Codex reader")?;
    let mut prompts = needed;
    let mut turns = crate::service_history::HISTORY_TURNS;
    loop {
      check_cancelled(self.cancel.as_ref())?;
      let mut missing = 0;
      let mut fresh = None;
      reader.try_prepend(&source, prompts, turns, |mut reference, records, start| {
        if start > 0 {
          missing = needed - prompt_count(&records, needed);
          if missing > 0 {
            return Ok(false);
          }
        }
        let snapshot = &mut self.snapshot;
        if reference.id != snapshot.entry.header.id {
          return Err("Codex session identity changed while reading an earlier page".into());
        }
        reference.path = snapshot.entry.header.path.clone();
        let mut prefix = shapes(&records);
        let base = snapshot
          .event_base
          .checked_sub(prefix.iter().map(|(_, events)| events).sum::<usize>())
          .ok_or("Codex history position overflow")?;
        let anchor = records.first().map(|record| (record.record_id.clone(), base));
        let records = codex_records(&reference, records);
        let (history, page) = snapshot.records.with_prefix(records, retained, self.cancel.as_ref())?;
        fresh = Some(page);
        prefix.append(&mut self.window_shapes);
        self.window_shapes = prefix;
        self.window_anchor = anchor;
        snapshot.records = history;
        snapshot.event_base = base;
        snapshot.has_earlier = start > 0;
        snapshot.revision += 1;
        snapshot.error = None;
        Ok(true)
      })?;
      if missing == 0 {
        return Ok(fresh);
      }
      // A canonical provider item can normalize to hidden context. Retry
      // against the original anchor, still omitting the entire loaded suffix.
      prompts = prompts.saturating_add(missing);
      turns = turns.saturating_mul(2);
    }
  }

  fn expand_history(&mut self, needed: usize) -> Result<(), String> {
    let source = tokn_session_codex::CodexSessionSource::new(Some(self.root.clone()));
    let mut reader = self
      .codex_history
      .as_mut()
      .ok_or("Missing lazy Codex reader")?
      .staged_window();
    let mut batch = crate::service_history::HISTORY_TURNS;
    let mut missing = needed;
    let mut retains_source = true;
    // Probe candidates against the last published anchor. Never replace the
    // journal or rotate the generation for an intermediate work-only range.
    let update = loop {
      check_cancelled(self.cancel.as_ref())?;
      if needed == usize::MAX {
        reader.expand(None);
      } else {
        reader.expand_before_prompts(missing, batch);
      }
      let update = reader.poll(&source)?.ok_or("Missing expanded Codex window")?;
      retains_source &= update.retains_source;
      check_cancelled(self.cancel.as_ref())?;
      if update.source_start.is_none_or(|start| start == 0) {
        break update;
      }
      let Some((anchor, _)) = &self.window_anchor else {
        break update;
      };
      let Some(prefix) = update.records.iter().position(|record| record.record_id == *anchor) else {
        // A replaced source must publish its new generation.
        break update;
      };
      let added = prompt_count(&update.records[..prefix], needed);
      missing = needed - added;
      if missing == 0 {
        break update;
      }
      batch = batch.saturating_mul(2);
    };
    self.commit_codex_history(update, retains_source)?;
    self.codex_history = Some(reader);
    Ok(())
  }

  fn poll_source(&mut self) -> Result<bool, String> {
    if self.codex_history.is_some() {
      return self.poll_codex_history();
    }
    let path = &self.snapshot.entry.header.path;
    let mut version = versions(path, self.database.is_some());
    let mut is_database = self.database.is_some();
    if self.snapshot.entry.provider == Provider::Dsh {
      for dependency in tokn_session_dsh::storage_dependency_paths(path)? {
        if dependency != *path {
          is_database = true;
          version.extend(versions(&dependency, false));
        }
      }
    }
    if self.snapshot.entry.provider == Provider::Grok {
      for dependency in tokn_session_grok::storage_dependency_paths(path)? {
        if dependency != *path {
          version.extend(versions(&dependency, false));
        }
      }
    }
    if self.snapshot.entry.provider == Provider::WorkBuddy {
      let database = tokn_session_workbuddy::WorkBuddySessionSource::new(Some(self.root.clone())).database_path()?;
      version.extend(versions(&database, true));
    }
    if !is_database
      && version[0]
        .as_ref()
        .is_some_and(|v| v.length > crate::service_protocol::MAX_MATERIALIZED_SOURCE_BYTES as u64)
    {
      return Err("Relay source exceeds the buffered read budget".into());
    }
    if version == self.version && self.snapshot.error.is_none() {
      return Ok(false);
    }
    if self.database.is_some() {
      return self.poll_database(version);
    }
    if matches!(
      self.snapshot.entry.provider,
      Provider::WorkBuddy | Provider::Dsh | Provider::Qoder | Provider::Grok
    ) {
      return self.poll_grouped_file(version);
    }
    let result = self.poll_file(version);
    if result.is_err() {
      // Decoding may advance the source before a malformed batch or journal
      // limit is rejected. Rebuild on retry without losing unpublished rows.
      self.file = None;
    }
    result
  }

  fn poll_file(&mut self, version: Vec<Option<FileVersion>>) -> Result<bool, String> {
    let path = &self.snapshot.entry.header.path;
    let was_grouped = self.file.is_none();
    if was_grouped && self.snapshot.entry.provider == Provider::Pi {
      self.file = Some(FileState::for_snapshot(
        path.clone(),
        self.snapshot.entry.provider,
        self.native,
        &self.root,
      )?);
    }
    let (records, reset) = if let Some(file) = &mut self.file {
      // Same-length rewrites need a fresh reader; truncation/replacement is
      // also detected inside FileState before its next append read.
      let same_length_edit =
        !self.version.is_empty() && self.version[0].as_ref().map(|v| v.length) == version[0].as_ref().map(|v| v.length);
      if same_length_edit {
        *file = FileState::for_snapshot(path.clone(), self.snapshot.entry.provider, self.native, &self.root)?;
      }
      let (update, reset) = file.follow_snapshot()?;
      if !update.warnings.is_empty() {
        return Err(update.warnings.join("; "));
      }
      (update.records, reset || same_length_edit || was_grouped)
    } else {
      return Err("Provider does not support snapshot/follow".into());
    };
    if records
      .iter()
      .any(|record| record.session.session_id != self.snapshot.entry.header.id)
    {
      return Err("Relay session identity changed; refresh the catalog".into());
    }
    if records.is_empty() && !reset {
      self.version = version;
      return Ok(false);
    }
    self.commit_records(&records, reset)?;
    self.version = version;
    self.snapshot.revision += 1;
    self.snapshot.error = None;
    Ok(true)
  }

  fn commit_records(&mut self, records: &[RelayRecord], reset: bool) -> Result<(), String> {
    let mut history = if reset {
      History::new()?
    } else {
      self.snapshot.records.clone()
    };
    history.append_cancellable(records, self.cancel.as_ref())?;
    self.snapshot.records = history;
    if reset {
      self.snapshot.generation = generation();
    }
    Ok(())
  }

  fn poll_database(&mut self, version: Vec<Option<FileVersion>>) -> Result<bool, String> {
    #[cfg(test)]
    {
      self.database_reads += 1;
    }
    let read = crate::timing::stage("database_read");
    let loaded = self.database.as_ref().unwrap().load_session_records_compact_exact(
      &self.snapshot.entry.header.id,
      self.native,
      &mut self.database_cache,
    )?;
    drop(read);
    let result = self.reconcile(loaded.reference, loaded.header, loaded.records, version, false);
    if result.is_err() {
      self.database_cache.invalidate();
    }
    result
  }

  fn poll_codex_history(&mut self) -> Result<bool, String> {
    let source = tokn_session_codex::CodexSessionSource::new(Some(self.root.clone()));
    let Some(update) = self.codex_history.as_mut().unwrap().poll(&source)? else {
      return Ok(false);
    };
    let result = self.commit_codex_history(update, false);
    if result.is_err() {
      // Publication limits/identity checks can fail after decoding. Rebuild on
      // retry rather than losing this batch behind an advanced source cursor.
      self.codex_history.as_mut().unwrap().invalidate();
    }
    result
  }

  fn commit_codex_history(
    &mut self,
    mut update: tokn_session_codex::CodexHistoryUpdate,
    retained: bool,
  ) -> Result<bool, String> {
    if update.reference.id != self.snapshot.entry.header.id {
      return Err("Relay session identity changed; refresh the catalog".into());
    }
    // The provider may resolve a selected plain path to a compressed sibling.
    // Keep the selected source identity on the wire across that transition.
    update.reference.path = self.snapshot.entry.header.path.clone();
    let mut shapes = if update.source_start.is_some() || self.window_anchor.is_some() {
      shapes(&update.records)
    } else {
      Vec::new()
    };
    let mut base = self.snapshot.event_base;
    let mut anchor = self.window_anchor.clone();
    let mut preserve = false;
    if update.reset {
      if retained
        && let Some((id, position)) = &anchor
        && let Some(index) = update.records.iter().position(|record| record.record_id == *id)
        && let Some(overlap) = shapes[index..].get_mut(..self.window_shapes.len())
        && overlap.iter().zip(&self.window_shapes).all(|(new, old)| new.0 == old.0)
      {
        // A bounded opening probe can miss the preceding model or usage.
        // Keep the published event slots when wider context changes a row's
        // deduplication. Both file guards and every overlapping ID must agree.
        for (offset, (new, old)) in overlap.iter_mut().zip(&self.window_shapes).enumerate() {
          if new.1 != old.1 {
            let (original, _) = self.snapshot.records.read(offset)?;
            update.records[index + offset].events = original.record.events;
            new.1 = old.1;
          }
        }
        base = position
          .checked_sub(shapes[..index].iter().map(|(_, events)| events).sum::<usize>())
          .ok_or("Codex history position overflow")?;
        preserve = true;
      } else {
        base = usize::try_from(update.source_start.unwrap_or(0)).map_err(|_| "Codex history position overflow")?;
      }
      anchor = update.records.first().map(|record| (record.record_id.clone(), base));
    }
    let records = codex_records(&update.reference, update.records);
    let generation = self.snapshot.generation.clone();
    self.commit_records(&records, update.reset)?;
    if preserve {
      self.snapshot.generation = generation;
    }
    self.snapshot.event_base = base;
    self.snapshot.has_earlier = update.source_start.is_some_and(|start| start > 0);
    self.window_anchor = anchor;
    if update.reset {
      self.window_shapes = shapes;
    } else {
      self.window_shapes.extend(shapes);
    }
    if self.presentation == PresentationSource::Provider {
      self.snapshot.entry.header.title = update.reference.title;
      self.snapshot.entry.header.preview = update.reference.preview;
    }
    self.snapshot.entry.header.cwd = update.reference.cwd;
    self.snapshot.entry.header.parent_session_id = update.reference.parent_session_id;
    self.snapshot.revision += 1;
    self.snapshot.error = None;
    self.file = None;
    Ok(true)
  }

  fn poll_grouped_file(&mut self, version: Vec<Option<FileVersion>>) -> Result<bool, String> {
    let entry = &self.snapshot.entry;
    let max_bytes = crate::service_protocol::MAX_MATERIALIZED_SOURCE_BYTES;
    let loaded =
      match entry.provider {
        Provider::WorkBuddy => tokn_session_workbuddy::WorkBuddySessionSource::new(Some(self.root.clone()))
          .load_session_records_path(&entry.header.path, self.native, max_bytes)?,
        Provider::Dsh => tokn_session_dsh::DshSessionSource::new(Some(self.root.clone()))
          .load_session_records_path_with_id(&entry.header.path, &entry.header.id, self.native, max_bytes)?,
        Provider::Qoder => tokn_session_qoder::QoderSessionSource::new(Some(self.root.clone()))
          .load_session_records_path(&entry.header.path, self.native, max_bytes)?,
        Provider::Grok => tokn_session_grok::GrokSessionSource::new(Some(self.root.clone()))
          .load_session_records_path(&entry.header.path, self.native, max_bytes)?,
        _ => unreachable!(),
      };
    if loaded.reference.id != entry.header.id {
      return Err("Relay session identity changed; refresh the catalog".into());
    }
    let mut header = entry.header.clone();
    header.title = loaded.reference.title.clone();
    header.preview = loaded.reference.preview.clone();
    header.cwd = loaded.reference.cwd.clone();
    header.parent_session_id = loaded.reference.parent_session_id.clone();
    let changed = self.reconcile(
      loaded.reference,
      header,
      loaded
        .records
        .into_iter()
        .map(|record| CompactRecord::Changed(Arc::new(record)))
        .collect(),
      version,
      self.file.is_some(),
    )?;
    self.file = None;
    Ok(changed)
  }

  fn reconcile(
    &mut self,
    reference: SessionRef,
    mut header: SessionHeader,
    records: Vec<CompactRecord>,
    version: Vec<Option<FileVersion>>,
    force_reset: bool,
  ) -> Result<bool, String> {
    let _stage = crate::timing::stage("reconcile");
    let mut prefix = 0;
    for (position, record) in records.iter().enumerate().take(self.snapshot.records.len()) {
      let unchanged = match record {
        CompactRecord::Reused(previous) => *previous == position,
        CompactRecord::Changed(record) => self.snapshot.records.matches(position, record)?,
      };
      if !unchanged {
        break;
      }
      prefix += 1;
    }
    #[cfg(unix)]
    let replaced = self.version.first().and_then(Option::as_ref).map(|v| v.identity)
      != version.first().and_then(Option::as_ref).map(|v| v.identity);
    #[cfg(not(unix))]
    let replaced = false;
    let original_len = self.snapshot.records.len();
    let edited = prefix < original_len;
    let mut reset = force_reset || replaced || records.len() < original_len || (edited && self.database.is_none());
    if self.presentation == PresentationSource::Index {
      header.title.clone_from(&self.snapshot.entry.header.title);
      header.preview.clone_from(&self.snapshot.entry.header.preview);
    }
    let header_changed = header != self.snapshot.entry.header;
    let changed = reset || edited || records.len() != original_len || header_changed || self.snapshot.error.is_some();
    if !changed {
      self.version = version;
      return Ok(false);
    }
    let context = SessionContext::from_session_ref(self.snapshot.entry.provider, &reference);
    let envelope = |record| RelayRecord {
      path: reference.path.clone(),
      topic: format!(
        "{}.{}",
        tokn_session_relay::providers::source(context.provider).as_str(),
        context.session_id
      ),
      session: context.clone(),
      operation: RecordOperation::Upsert,
      record,
    };
    let mut staged = self.snapshot.records.clone();
    if edited && !reset {
      for (position, record) in records.iter().enumerate().take(original_len).skip(prefix) {
        check_cancelled(self.cancel.as_ref())?;
        let compatible = match record {
          CompactRecord::Reused(old) => *old == position,
          CompactRecord::Changed(row) => {
            staged.matches(position, row)?
              || staged.replace(position, &envelope(row.as_ref().clone()), self.snapshot.revision + 1)?
          }
        };
        if !compatible {
          reset = true;
          break;
        }
      }
    }
    if reset {
      staged = History::new()?;
    }
    let start = if reset { 0 } else { original_len };
    let mut additions = Vec::with_capacity(records.len() - start);
    for record in records.into_iter().skip(start) {
      let normalized = match record {
        CompactRecord::Reused(previous) => self.snapshot.records.read(previous)?.0.record,
        CompactRecord::Changed(record) => Arc::unwrap_or_clone(record),
      };
      additions.push(envelope(normalized));
    }
    staged.append_cancellable(&additions, self.cancel.as_ref())?;
    if reset {
      self.snapshot.generation = generation();
    }
    self.snapshot.records = staged;
    self.snapshot.entry.header = header;
    self.snapshot.revision += 1;
    self.snapshot.error = None;
    self.version = version;
    Ok(true)
  }
}

pub(crate) use tokn_session_relay::file_version::{FileVersion, versions};
