//! The raw feed retains record coordinates and fixed-size digests. The same
//! decoder checkpoints as the windowed reader handle changes to active files.
use crate::{RecordOperation, SessionContext, SourceRecord, journal::History};
use std::{
  collections::{HashMap, VecDeque},
  sync::Arc,
};
use tokn_session_core::{NormalizedRecord, Provider, SessionRef};
use tokn_session_opencode::CompactRecord;

#[derive(Default)]
pub(crate) struct RecordIndex(Vec<(String, [u8; 32])>);

impl RecordIndex {
  pub fn update(
    &mut self,
    provider: Provider,
    reference: &SessionRef,
    first: usize,
    records: impl IntoIterator<Item = CompactRecord>,
    publish: bool,
  ) -> Result<Vec<SourceRecord>, String> {
    let Some(prior) = self.0.get(first..) else {
      return Err("Invalid feed checkpoint".into());
    };
    let mut old: HashMap<_, _> = prior.iter().map(|(id, digest)| (id.as_str(), *digest)).collect();
    let mut next = Vec::new();
    let mut changes = Vec::new();
    let session = SessionContext::from_session_ref(provider, reference);
    let topic = format!("{}.{}", provider.as_str(), session.session_id);
    let envelope = |operation, record| SourceRecord {
      path: reference.path.clone(),
      topic: topic.clone(),
      session: session.clone(),
      operation,
      record,
    };
    for record in records {
      match record {
        CompactRecord::Reused(position) => {
          let row = self.0.get(position).ok_or("Missing feed row")?;
          old.remove(row.0.as_str());
          next.push(row.clone());
        }
        CompactRecord::Changed(row) => {
          let digest = History::fingerprint(&row)?;
          let previous = old.remove(row.record_id.as_str());
          next.push((row.record_id.clone(), digest));
          if publish && previous != Some(digest) {
            changes.push(envelope(RecordOperation::Upsert, Arc::unwrap_or_clone(row)));
          }
        }
      }
    }
    if publish {
      let mut removed: Vec<_> = old.into_keys().collect();
      removed.sort_unstable();
      changes.extend(removed.into_iter().map(|id| {
        envelope(
          RecordOperation::Remove,
          NormalizedRecord {
            record_id: id.to_owned(),
            native: None,
            events: Vec::new(),
          },
        )
      }));
    }
    self.0.truncate(first);
    self.0.extend(next);
    Ok(changes)
  }
}

/// A provider-wide feed may track thousands of cold sessions. Keep resumable
/// decoders only for the most recently active sessions. A cache miss affects
/// decoding work, never which rows are published.
pub(crate) struct ActiveReaders<T>(VecDeque<(String, T)>);

impl<T> Default for ActiveReaders<T> {
  fn default() -> Self {
    Self(VecDeque::new())
  }
}

impl<T> ActiveReaders<T> {
  pub fn take(&mut self, key: &str) -> Option<T> {
    let index = self.0.iter().position(|(id, _)| id == key)?;
    self.0.remove(index).map(|(_, reader)| reader)
  }
  pub fn keep(&mut self, key: String, reader: T) {
    self.0.push_front((key, reader));
    self.0.truncate(8);
  }
  pub fn retain(&mut self, mut seen: impl FnMut(&str) -> bool) {
    self.0.retain(|(id, _)| seen(id))
  }
}
