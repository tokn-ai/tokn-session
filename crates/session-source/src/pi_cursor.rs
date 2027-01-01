//! One Pi file, one decoder. Only complete JSONL lines advance the checkpoint.
//! Callers discard the cursor if staging or publishing a batch fails.
use std::{
  fs::File,
  io::{BufRead, BufReader, Read, Seek, SeekFrom},
  path::PathBuf,
};
use tokn_session_core::{NormalizedRecord, Provider};
use tokn_session_pi::{
  event::{PiSessionItem, PiSessionLine},
  normalize::PiNormalizer,
};

use crate::{
  MAX_MATERIALIZED_SOURCE_BYTES, MAX_NORMALIZED_RECORD_BYTES, RecordOperation, SessionContext, SourceRecord,
  file_version::FileVersion,
};

pub(crate) struct PiCursor {
  path: PathBuf,
  version: Option<FileVersion>,
  offset: u64,
  normalizer: PiNormalizer,
  context: SessionContext,
  native: bool,
}

impl PiCursor {
  pub fn new(path: PathBuf, native: bool) -> Self {
    Self {
      context: SessionContext::from_path(Provider::Pi, &path),
      path,
      version: None,
      offset: 0,
      normalizer: PiNormalizer::new(),
      native,
    }
  }

  pub fn read(&mut self, current: Option<&FileVersion>) -> Result<(Vec<SourceRecord>, bool), String> {
    let current = current.ok_or("Pi source is unavailable")?;
    if current.length > MAX_MATERIALIZED_SOURCE_BYTES as u64 {
      return Err("Pi source exceeds the size limit".into());
    }
    let replaced = self.version.as_ref().is_some_and(|old| {
      #[cfg(unix)]
      if old.identity != current.identity {
        return true;
      }
      current.length < old.length || (current.length == old.length && current != old)
    });
    if replaced {
      *self = Self::new(self.path.clone(), self.native);
    }
    let mut file = File::open(&self.path).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
      use std::os::unix::fs::MetadataExt;
      let opened = file.metadata().map_err(|e| e.to_string())?;
      if (opened.dev(), opened.ino()) != current.identity {
        return Err("Pi source changed before reading".into());
      }
    }
    file.seek(SeekFrom::Start(self.offset)).map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(file.take(current.length - self.offset));
    let mut rows = Vec::new();
    let mut line = Vec::new();
    while self.offset < current.length {
      line.clear();
      (&mut reader)
        .take(MAX_NORMALIZED_RECORD_BYTES as u64 + 1)
        .read_until(b'\n', &mut line)
        .map_err(|e| e.to_string())?;
      if line.len() > MAX_NORMALIZED_RECORD_BYTES {
        return Err("Pi record exceeds the size limit".into());
      }
      if line.last() != Some(&b'\n') {
        // Leave the offset at the incomplete line, including split UTF-8.
        break;
      }
      let start = self.offset;
      self.offset += line.len() as u64;
      if line.iter().all(u8::is_ascii_whitespace) {
        continue;
      }
      let text = std::str::from_utf8(&line).map_err(|e| {
        format!(
          "Invalid UTF-8 in {} at byte {}: {e}",
          self.path.display(),
          start + e.valid_up_to() as u64
        )
      })?;
      let item: PiSessionLine = serde_json::from_str(text)
        .map_err(|e| format!("Invalid Pi record in {} at byte {start}: {e}", self.path.display()))?;
      self.context.update_pi(item.native());
      if let PiSessionItem::SessionInfo(info) = item.item() {
        self.context.title = info.display_name().map(str::to_owned);
      }
      rows.push(SourceRecord {
        topic: format!("pi.{}", self.context.session_id),
        path: self.path.clone(),
        session: self.context.clone(),
        operation: RecordOperation::Upsert,
        record: NormalizedRecord {
          record_id: format!("jsonl:{start}"),
          native: self.native.then(|| item.native().clone()),
          events: self.normalizer.normalize(item),
        },
      });
    }
    self.version = Some(current.clone());
    Ok((rows, replaced))
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::io::Write;

  fn read(cursor: &mut PiCursor) -> (Vec<SourceRecord>, bool) {
    let versions = crate::file_version::versions(&cursor.path, false);
    cursor.read(versions[0].as_ref()).unwrap()
  }

  #[test]
  fn partial_rows_retain_byte_identity_and_replacement_resets_the_decoder() {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    let header = "{\"type\":\"session\",\"id\":\"first\"}\n";
    let info = "{\"type\":\"session_info\",\"name\":\"新的\"}\n";
    let cut = info.find('新').unwrap() + 1;
    file.write_all(header.as_bytes()).unwrap();
    file.write_all(&info.as_bytes()[..cut]).unwrap();
    let mut cursor = PiCursor::new(file.path().into(), true);
    let (first, reset) = read(&mut cursor);
    assert!(!reset);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].session.session_id, "first");
    assert!(read(&mut cursor).0.is_empty());
    file.write_all(&info.as_bytes()[cut..]).unwrap();
    let (next, reset) = read(&mut cursor);
    assert!(!reset);
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].record.record_id, format!("jsonl:{}", header.len()));
    assert_eq!(next[0].record.native.as_ref().unwrap()["name"], "新的");
    assert_eq!(next[0].session.title.as_deref(), Some("新的"));
    std::fs::write(file.path(), header.replace("first", "other")).unwrap();
    let (replaced, reset) = read(&mut cursor);
    assert!(reset);
    assert_eq!(replaced[0].session.session_id, "other");
    assert!(replaced[0].session.title.is_none());
  }
}
