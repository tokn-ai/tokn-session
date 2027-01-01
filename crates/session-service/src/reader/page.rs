//! Stage one provider page in small journal writes. Once a batch is stored
//! in the private prefix, only its presentation fields need to stay alive.
use super::*;
use crate::window::WindowSource;
use tokn_session_source::reader::RecordSink;

const BATCH_ROWS: usize = 64;
const BATCH_BYTES: usize = 256 * 1024;

struct RecordEnvelope {
  native: NativePayloads,
  path: PathBuf,
  topic: String,
  session: SessionContext,
}

impl RecordEnvelope {
  fn new(provider: Provider, reference: &SessionRef, native: NativePayloads) -> Self {
    let session = SessionContext::from_session_ref(provider, reference);
    Self {
      native,
      path: reference.path.clone(),
      topic: format!("{}.{}", provider.as_str(), session.session_id),
      session,
    }
  }

  pub fn wrap(&self, mut record: NormalizedRecord) -> SourceRecord {
    // Keep the record ID and position even for duplicate or filtered rows.
    // Their native bodies can individually exceed the journal record limit.
    if self.native == NativePayloads::Inspector {
      if record.events.is_empty() {
        record.native = None;
      } else {
        record.redact_native();
      }
    }
    SourceRecord {
      path: self.path.clone(),
      topic: self.topic.clone(),
      session: self.session.clone(),
      operation: RecordOperation::Upsert,
      record,
    }
  }
}

/// A live follower needs row positions for snapshot delivery and reconciliation.
/// A detached page can move trimmed rows directly into its immutable batch.
pub(super) trait PageOutput {
  fn opening_rows(self) -> OpeningRows
  where
    Self: Sized,
  {
    Vec::new()
  }
  fn reset(&mut self);
  fn append(&mut self, rows: Vec<SizedRecord>) -> Result<(), String>;
}

// A forward scan only keeps the verified journal. Its rows are delivered
// in bounded batches after all provider identity checks have passed.
impl PageOutput for () {
  fn reset(&mut self) {}
  fn append(&mut self, _rows: Vec<SizedRecord>) -> Result<(), String> {
    Ok(())
  }
}

impl PageOutput for OpeningRows {
  fn opening_rows(self) -> OpeningRows {
    self
  }
  fn reset(&mut self) {
    self.clear();
  }
  fn append(&mut self, rows: Vec<SizedRecord>) -> Result<(), String> {
    self.extend(rows.into_iter().map(|(mut row, start, _)| {
      WindowSource::trim_record(&mut row.record);
      (row.record, start)
    }));
    Ok(())
  }
}

pub(super) struct WindowPage<'a, T> {
  native: NativePayloads,
  previous: &'a Snapshot,
  cancel: Option<&'a CancellationToken>,
  draft: Option<(History, RecordEnvelope)>,
  batch: Vec<SourceRecord>,
  batch_bytes: usize,
  timing: tokn_session_source::timing::Total,
  output: T,
}

impl<'a, T: PageOutput> WindowPage<'a, T> {
  pub fn new(snapshot: &'a Snapshot, cancel: Option<&'a CancellationToken>, output: T) -> Self {
    Self {
      native: snapshot.native,
      previous: snapshot,
      cancel,
      draft: None,
      batch: Vec::new(),
      batch_bytes: 0,
      timing: tokn_session_source::timing::Total::new(if snapshot.revision == 0 {
        "journal_append"
      } else {
        "journal_page"
      }),
      output,
    }
  }

  fn flush(&mut self) -> Result<(), String> {
    if self.batch.is_empty() {
      return Ok(());
    }
    let (draft, _) = self.draft.as_mut().ok_or("Missing history page header")?;
    let rows = self
      .timing
      .measure(|| draft.stage_rows(std::mem::take(&mut self.batch), self.cancel))?;
    self.batch_bytes = 0;
    self.output.append(rows)
  }

  pub fn staged(&mut self) -> Result<&History, String> {
    self.flush()?;
    self
      .draft
      .as_ref()
      .map(|(history, _)| history)
      .ok_or_else(|| "Missing staged history page".to_owned())
  }

  pub fn commit(mut self) -> Result<(History, T), String> {
    self.flush()?;
    check_cancelled(self.cancel)?;
    let (history, _) = self.draft.ok_or("Missing staged history page")?;
    Ok((history, self.output))
  }
}

impl<T: PageOutput> RecordSink for WindowPage<'_, T> {
  fn needs_empty_native(&self) -> bool {
    self.native == NativePayloads::Records
  }

  fn begin(&mut self, reference: &SessionRef, reset: bool) -> Result<(), String> {
    if reference.id != self.previous.entry.header.id {
      return Err("Session identity changed while reading a history page".into());
    }
    // A missing tool or goal dependency can restart the range before
    // publication. Discard both the tentative extents and their positions.
    self.draft = None;
    self.output.reset();
    self.batch.clear();
    self.batch_bytes = 0;
    check_cancelled(self.cancel)?;
    let mut envelope = RecordEnvelope::new(self.previous.entry.provider, reference, self.native);
    envelope.path.clone_from(&self.previous.entry.header.path);
    let history = if reset {
      let mut history = History::new()?;
      history.model_baseline.clone_from(&reference.model_baseline);
      history
    } else {
      self.previous.records.clone()
    };
    self.draft = Some((history, envelope));
    Ok(())
  }

  fn push(&mut self, record: NormalizedRecord, source_bytes: usize) -> Result<(), String> {
    let (_, envelope) = self.draft.as_ref().ok_or("Missing history page header")?;
    self.batch.push(envelope.wrap(record));
    self.batch_bytes = self.batch_bytes.saturating_add(source_bytes);
    if self.batch.len() == BATCH_ROWS || self.batch_bytes >= BATCH_BYTES {
      self.flush()?;
    }
    Ok(())
  }
}
