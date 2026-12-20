//! Earlier rows are written at the physical end of the same anonymous file.
//! Only this private index can see them before publication. The session reader
//! serializes writers while older snapshots continue reading committed extents.
use super::*;
use tokn_session_engine::Events;

pub(crate) struct Prefix {
  previous: History,
  draft: History,
  published: bool,
}

impl Prefix {
  pub fn new(previous: &History) -> Result<Self, String> {
    let source = previous.journal.lock().map_err(|e| e.to_string())?;
    if !previous.patches.is_empty() || previous.length != source.index.len() {
      return Err("Only a current append-only journal can be widened".into());
    }
    // Reserve the suffix's index, but leave its bytes and rows in place.
    let journal = Journal::new(source.storage.clone(), source.charge.duplicate()?);
    Ok(Self {
      previous: previous.clone(),
      draft: History {
        journal: Arc::new(Mutex::new(journal)),
        length: 0,
        events: 0,
        model_baseline: None,
        bytes: previous.bytes,
        patches: Default::default(),
        patch_bytes: 0,
        questions: Default::default(),
      },
      published: false,
    })
  }

  pub fn seed_model(&mut self, baseline: &Option<ModelObservation>) {
    self.draft.model_baseline.clone_from(baseline);
  }

  pub fn append(
    &mut self,
    rows: Vec<RelayRecord>,
    cancel: Option<&CancellationToken>,
  ) -> Result<Vec<SizedRecord>, String> {
    let first = self.draft.length;
    self.draft.append_batch(&rows, cancel)?;
    let target = self.draft.journal.lock().map_err(|e| e.to_string())?;
    Ok(sized_records(rows, &target.index[first..]))
  }

  pub fn prompts(&self) -> usize {
    self.draft.retained_turns(0)
  }

  pub fn events(&self) -> usize {
    self.draft.events
  }

  /// Replay just the suffix's index operations so a dependency crossing the
  /// join has the same anchor as in one uninterrupted chronological read.
  pub fn commit(mut self, retained: Option<&Events>, cancel: Option<&CancellationToken>) -> Result<History, String> {
    check_cancelled(cancel)?;
    let added = self.draft.events;
    let mut position = added;
    let mut target = self.draft.journal.lock().map_err(|e| e.to_string())?;
    let questions = Arc::make_mut(&mut self.draft.questions);
    let mut observe = |event: &AgentEvent| {
      target.observe(questions, event, position);
      position += 1;
    };
    let read_until = self
      .previous
      .length
      .checked_sub(retained.map_or(0, |events| events.records().len()))
      .ok_or("Invalid retained history length")?;
    let mut cursor = 0;
    while cursor < read_until {
      check_cancelled(cancel)?;
      let rows = self.previous.read_batch_until(cursor, read_until)?;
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
    if position != added + self.previous.events {
      return Err("Invalid retained history layout".into());
    }
    let source = self.previous.journal.lock().map_err(|e| e.to_string())?;
    if source.index.len() != self.previous.length {
      return Err("History changed while reading an earlier page".into());
    }
    target.work.join(added, &source.work);
    target.index.extend(source.index.iter().cloned().map(|mut record| {
      record.event_start += added;
      record
    }));
    check_cancelled(cancel)?;
    self.draft.length = target.index.len();
    self.draft.events = position;
    self.published = true;
    Ok(self.draft.clone())
  }
}

impl Drop for Prefix {
  fn drop(&mut self) {
    if self.published || self.draft.bytes == self.previous.bytes {
      return;
    }
    // Rejection, dependency retry, cancellation and parse failures all leave
    // the live cursor at the original end. Never truncate another writer's
    // bytes, or release credits for space we couldn't actually reclaim.
    let journal = self.draft.journal.lock().unwrap_or_else(|e| e.into_inner());
    let mut storage = journal.storage.lock().unwrap_or_else(|e| e.into_inner());
    if storage.bytes == self.draft.bytes && storage.file.set_len(self.previous.bytes as u64).is_ok() {
      storage.bytes = self.previous.bytes;
      storage.charge.release_disk(self.draft.bytes - self.previous.bytes);
    }
  }
}
