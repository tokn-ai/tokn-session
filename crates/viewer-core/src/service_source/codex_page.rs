//! Stage one provider page in small journal writes. Once a batch is stored
//! in the private prefix, only its presentation fields need to stay alive.
use super::*;
use crate::{display_session::WindowSource, service_history::Prefix};
use tokn_session_codex::CodexHistoryPage;

const BATCH_ROWS: usize = 64;
const BATCH_BYTES: usize = 256 * 1024;

pub(super) struct CodexEnvelope {
  native: NativePayloads,
  path: PathBuf,
  topic: String,
  session: SessionContext,
}

impl CodexEnvelope {
  pub fn new(reference: &SessionRef, native: NativePayloads) -> Self {
    let session = SessionContext::from_session_ref(Provider::Codex, reference);
    Self {
      native,
      path: reference.path.clone(),
      topic: format!("codex.{}", session.session_id),
      session,
    }
  }

  pub fn wrap(&self, mut record: NormalizedRecord) -> RelayRecord {
    // Keep the record ID and position even for duplicate or filtered rows.
    // Their native bodies can individually exceed the journal record limit.
    if self.native == NativePayloads::Inspector {
      if record.events.is_empty() {
        record.native = None;
      } else {
        record.redact_native();
      }
    }
    RelayRecord {
      path: self.path.clone(),
      topic: self.topic.clone(),
      session: self.session.clone(),
      operation: RecordOperation::Upsert,
      record,
    }
  }
}

/// A live follower needs row positions for Relay delivery and reconciliation.
/// A detached page can move trimmed rows directly into its immutable batch.
pub(super) trait PageOutput {
  fn reset(&mut self);
  fn append(&mut self, rows: Vec<SizedRecord>) -> Result<(), String>;
}

impl PageOutput for WindowRows {
  fn reset(&mut self) {
    match self {
      WindowRows::Full(rows) => rows.clear(),
      WindowRows::Display(rows) => rows.clear(),
    }
  }

  fn append(&mut self, mut rows: Vec<SizedRecord>) -> Result<(), String> {
    match self {
      WindowRows::Full(full) => full.append(&mut rows),
      WindowRows::Display(display) => display.extend(rows.into_iter().map(|(mut row, start, _)| {
        WindowSource::trim_record(&mut row.record);
        (row.record, start)
      })),
    }
    Ok(())
  }
}

pub(super) struct WindowPage<'a, T = WindowRows> {
  previous: History,
  native: NativePayloads,
  session_id: String,
  path: PathBuf,
  retained: Option<&'a RetainedWindow>,
  cancel: Option<&'a CancellationToken>,
  draft: Option<(Prefix, CodexEnvelope)>,
  batch: Vec<RelayRecord>,
  batch_bytes: usize,
  timing: crate::timing::Total,
  output: T,
}

impl<'a> WindowPage<'a> {
  pub fn new(
    snapshot: &Snapshot,
    retained: Option<&'a RetainedWindow>,
    cancel: Option<&'a CancellationToken>,
    display_only: bool,
  ) -> Self {
    let output = if display_only {
      WindowRows::Display(Vec::new())
    } else {
      WindowRows::default()
    };
    Self::stage(snapshot, snapshot.records.clone(), retained, cancel, output)
  }
}

impl<'a, T: PageOutput> WindowPage<'a, T> {
  pub fn detached(snapshot: &Snapshot, cancel: Option<&'a CancellationToken>, output: T) -> Result<Self, String> {
    Ok(Self::stage(snapshot, History::new()?, None, cancel, output))
  }

  fn stage(
    snapshot: &Snapshot,
    previous: History,
    retained: Option<&'a RetainedWindow>,
    cancel: Option<&'a CancellationToken>,
    output: T,
  ) -> Self {
    Self {
      previous,
      native: snapshot.native,
      session_id: snapshot.entry.header.id.clone(),
      path: snapshot.entry.header.path.clone(),
      retained,
      cancel,
      draft: None,
      batch: Vec::new(),
      batch_bytes: 0,
      timing: crate::timing::Total::new(if snapshot.revision == 0 {
        "journal_append"
      } else {
        "journal_prepend"
      }),
      output,
    }
  }

  fn flush(&mut self) -> Result<(), String> {
    if self.batch.is_empty() {
      return Ok(());
    }
    let (draft, _) = self.draft.as_mut().expect("begin precedes the first batch");
    let rows = self
      .timing
      .measure(|| draft.append(std::mem::take(&mut self.batch), self.cancel))?;
    self.batch_bytes = 0;
    self.output.append(rows)
  }

  pub fn staged_prefix(&mut self) -> Result<&Prefix, String> {
    self.flush()?;
    self
      .draft
      .as_ref()
      .map(|(prefix, _)| prefix)
      .ok_or_else(|| "Missing staged Codex page".to_owned())
  }

  pub fn commit(mut self) -> Result<(History, T), String> {
    self.flush()?;
    let (prefix, _) = self.draft.ok_or("Missing staged Codex page")?;
    let history = self
      .timing
      .measure(|| prefix.commit(self.retained.map(|view| &view.events), self.cancel))?;
    Ok((history, self.output))
  }
}

impl<T: PageOutput> CodexHistoryPage for WindowPage<'_, T> {
  fn needs_empty_native(&self) -> bool {
    self.native == NativePayloads::Records
  }

  fn begin(&mut self, reference: &SessionRef) -> Result<(), String> {
    if reference.id != self.session_id {
      return Err("Codex session identity changed while reading a history page".into());
    }
    // A missing tool or goal dependency can restart the range before
    // publication. Discard both the tentative extents and their positions.
    self.draft = None;
    self.output.reset();
    self.batch.clear();
    self.batch_bytes = 0;
    check_cancelled(self.cancel)?;
    let mut envelope = CodexEnvelope::new(reference, self.native);
    envelope.path.clone_from(&self.path);
    let mut prefix = Prefix::new(&self.previous)?;
    prefix.seed_model(&reference.model_baseline);
    self.draft = Some((prefix, envelope));
    Ok(())
  }

  fn push_record(&mut self, record: NormalizedRecord, source_bytes: usize) -> Result<(), String> {
    let (_, envelope) = self.draft.as_ref().expect("begin precedes each row");
    self.batch.push(envelope.wrap(record));
    self.batch_bytes = self.batch_bytes.saturating_add(source_bytes);
    if self.batch.len() == BATCH_ROWS || self.batch_bytes >= BATCH_BYTES {
      self.flush()?;
    }
    Ok(())
  }
}
