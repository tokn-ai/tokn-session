//! Incremental, forward-only scans for consumers that can discard each row.
//! Unlike a window reader this cursor never needs a seek index or a journal.
use crate::{
  JsonlReader, MAX_MATERIALIZED_SOURCE_BYTES,
  file_version::{FileVersion, versions},
  identity::SessionLocator,
  native::RecordVisitor,
};
use std::time::SystemTime;
use tokn_session_core::Provider;

enum Decoder {
  Codex(Box<tokn_session_codex::CodexHistoryProjectionReader>),
  Pi(Box<JsonlReader>),
}

pub struct ProjectionReader {
  locator: SessionLocator,
  decoder: Decoder,
  version: Option<FileVersion>,
}

/// Metadata supplied by the source, if any. A missing update leaves the
/// previous metadata alone. A reset also resets the consumer's metadata.
pub struct ProjectionHeader {
  pub title: Option<String>,
  pub preview: Option<String>,
}

impl ProjectionReader {
  pub fn supports(provider: Provider) -> bool {
    matches!(provider, Provider::Codex | Provider::Pi)
  }

  pub fn open(locator: &SessionLocator) -> Result<Self, String> {
    Self::with_record_limit(
      locator,
      tokn_session_codex::CodexHistoryLimits::default().max_record_bytes,
    )
  }

  pub fn with_record_limit(locator: &SessionLocator, max_record_bytes: usize) -> Result<Self, String> {
    let decoder = match locator.provider {
      Provider::Codex => Decoder::Codex(Box::new(tokn_session_codex::CodexHistoryProjectionReader::new(
        locator.source_path.clone(),
        max_record_bytes,
      ))),
      Provider::Pi => Decoder::Pi(Self::pi(locator)?),
      _ => return Err("This source does not support a streaming projection".into()),
    };
    Ok(Self {
      locator: locator.clone(),
      decoder,
      version: None,
    })
  }

  fn pi(locator: &SessionLocator) -> Result<Box<JsonlReader>, String> {
    JsonlReader::for_snapshot(
      locator.source_path.clone(),
      Provider::Pi,
      false,
      locator.source_path.parent().unwrap_or(std::path::Path::new(".")),
    )
    .map(Box::new)
  }

  pub fn modified(&self) -> Option<SystemTime> {
    self.version.as_ref().map(|v| v.modified)
  }

  pub fn rows_parsed(&self) -> Option<u64> {
    match &self.decoder {
      Decoder::Codex(reader) => Some(reader.stats().rows_parsed),
      Decoder::Pi(_) => None,
    }
  }

  /// Discard both the reader and staged projection on a failed scan.
  pub fn poll(&mut self, sink: &mut dyn RecordVisitor) -> Result<Option<ProjectionHeader>, String> {
    let version = versions(&self.locator.source_path, false).into_iter().next().flatten();
    let header = match &mut self.decoder {
      Decoder::Codex(reader) => {
        let mut result = Ok(());
        let mut first = true;
        let update = reader.poll(&tokn_session_codex::CodexSessionSource::new(None), |reset, record| {
          if result.is_err() {
            return;
          }
          if first || reset {
            result = sink.begin(reset);
            first = false;
          }
          if result.is_ok() {
            result = sink.record(record);
          }
        })?;
        result?;
        if let Some(update) = update {
          if update.reference.id != self.locator.session_id {
            return Err("Session activity owner changed".into());
          }
          Some(ProjectionHeader {
            title: update.reference.title,
            preview: update.reference.preview,
          })
        } else {
          None
        }
      }
      Decoder::Pi(reader) => {
        // Pi materializes one changed batch. Codex streams individual records.
        if version
          .as_ref()
          .is_some_and(|v| v.length > MAX_MATERIALIZED_SOURCE_BYTES as u64)
        {
          return Err("Pi activity exceeds the buffered source budget".into());
        }
        let replaced = self.version.is_some()
          && version != self.version
          && version
            .as_ref()
            .zip(self.version.as_ref())
            .is_none_or(|(after, before)| {
              #[cfg(unix)]
              if after.identity != before.identity {
                return true;
              }
              after.length <= before.length
            });
        if replaced {
          *reader = Self::pi(&self.locator)?;
        }
        let (update, reset) = reader.follow_snapshot()?;
        if !update.warnings.is_empty() {
          return Err(update.warnings.join("; "));
        }
        sink.begin(replaced || reset)?;
        let header = update.records.last().map(|last| ProjectionHeader {
          title: last.session.title.clone(),
          preview: None,
        });
        for row in update.records {
          if row.session.session_id != self.locator.session_id {
            return Err("Session activity owner changed".into());
          }
          sink.record(row.record)?;
        }
        header
      }
    };
    self.version = version;
    Ok(header)
  }
}
