//! Source-specific decoding lives with the provider. The same file cursor
//! drives local reads, daemon subscriptions, activity indexing and raw feeds.
use std::{
  fs::File,
  io::{Read, Seek, SeekFrom},
  path::Path,
};

use sha2::{Digest, Sha256};
use tokn_session_core::{Provider, SessionRecords, TranscriptDecoder};

use crate::{MAX_MATERIALIZED_SOURCE_BYTES, SourceEntry, file_version::FileVersion};

pub(crate) struct Transcript {
  decoder: Box<dyn TranscriptDecoder>,
  stamp: Option<FileVersion>,
  guard: [u8; 32],
}

pub(crate) struct Update {
  pub first: usize,
  pub batch: SessionRecords,
  pub next: Option<Transcript>,
}

impl Transcript {
  fn decoder(entry: &SourceEntry, root: &Path, native: bool) -> Result<Box<dyn TranscriptDecoder>, String> {
    let path = &entry.header.path;
    Ok(match entry.provider {
      Provider::Dsh => Box::new(tokn_session_dsh::DshDecoder::new(path, native)),
      Provider::Grok => Box::new(tokn_session_grok::GrokDecoder::new(path, native)),
      Provider::WorkBuddy => {
        Box::new(tokn_session_workbuddy::WorkBuddySessionSource::new(Some(root.to_owned())).decoder(path, native)?)
      }
      Provider::Qoder => Box::new(tokn_session_qoder::QoderDecoder::new(path, native)),
      _ => return Err("Expected a transcript provider".into()),
    })
  }

  pub fn read(
    entry: &SourceEntry,
    root: &Path,
    native: bool,
    version: &[Option<FileVersion>],
    previous: Option<Self>,
  ) -> Result<Update, String> {
    let path = &entry.header.path;
    if entry.provider == Provider::Dsh
      && (version.len() > 1 || path.extension().is_some_and(|ext| ext == "zstd" || ext == "zst"))
    {
      let batch = tokn_session_dsh::DshSessionSource::new(Some(root.to_owned())).load_session_records_path_with_id(
        path,
        &entry.header.id,
        native,
        MAX_MATERIALIZED_SOURCE_BYTES,
      )?;
      return Ok(Update {
        first: 0,
        batch,
        next: None,
      });
    }
    let stamp = version[0].clone();
    let mut file = match File::open(path) {
      Ok(file) => Some(file),
      Err(error)
        if error.kind() == std::io::ErrorKind::NotFound && entry.provider == Provider::Grok && stamp.is_none() =>
      {
        None
      }
      Err(error) => return Err(format!("Could not open transcript: {error}")),
    };
    let length = stamp.as_ref().map_or(0, |v| v.length);
    if length > MAX_MATERIALIZED_SOURCE_BYTES as u64 {
      return Err("Transcript exceeds the buffered read budget".into());
    }
    let mut decoder = match previous {
      Some(prior) if prior.matches(&mut file, &stamp)? => prior.decoder,
      _ => Self::decoder(entry, root, native)?,
    };
    loop {
      let before = decoder.checkpoint();
      let mut lines = Vec::new();
      if let Some(file) = file.as_mut() {
        let length = length as usize;
        let amount = length
          .checked_sub(before.offset)
          .ok_or("Transcript checkpoint outside file")?;
        file
          .seek(SeekFrom::Start(before.offset as u64))
          .map_err(|e| e.to_string())?;
        lines.resize(amount, 0);
        file
          .read_exact(&mut lines)
          .map_err(|e| format!("Transcript changed during read: {e}"))?;
        let end = lines.iter().rposition(|b| *b == b'\n').map_or(0, |last| last + 1);
        lines.truncate(end);
      }
      if let Some(batch) = decoder.decode(&lines)? {
        if batch.reference.id != entry.header.id {
          return Err("Session identity changed. Refresh the session list.".into());
        }
        let after = decoder.checkpoint();
        if after.offset < before.offset
          || after.offset > before.offset + lines.len()
          || after.records < before.records
          || after.records > before.records + batch.records.len()
        {
          return Err("Invalid transcript checkpoint".into());
        }
        let guard = Self::guard(&mut file, after.offset)?;
        // A racing append will be picked up by the next poll. Reject a
        // replacement or truncation before allowing a new checkpoint.
        let current = crate::file_version::versions(path, false);
        if !continues(stamp.as_ref(), current[0].as_ref()) {
          return Err("Transcript changed during read".into());
        }
        return Ok(Update {
          first: before.records,
          batch,
          next: Some(Self { decoder, stamp, guard }),
        });
      }
      if before.records == 0 {
        return Err("Could not open transcript".into());
      }
      // A branch change, rewind, or revision across a sealed turn requires
      // a fresh provider view. Do not advance the caller's commit on failure.
      decoder = Self::decoder(entry, root, native)?;
    }
  }

  fn matches(&self, file: &mut Option<File>, stamp: &Option<FileVersion>) -> Result<bool, String> {
    Ok(
      continues(self.stamp.as_ref(), stamp.as_ref())
        && self.guard == Self::guard(file, self.decoder.checkpoint().offset)?,
    )
  }

  fn guard(file: &mut Option<File>, end: usize) -> Result<[u8; 32], String> {
    let mut hash = Sha256::new();
    if let Some(file) = file {
      let mut buf = [0u8; 4096];
      let head = end.min(buf.len());
      let tail = (end - head).min(buf.len());
      for (start, count) in [(0, head), (end - tail, tail)] {
        file.seek(SeekFrom::Start(start as u64)).map_err(|e| e.to_string())?;
        file.read_exact(&mut buf[..count]).map_err(|e| e.to_string())?;
        hash.update(&buf[..count]);
      }
    }
    Ok(hash.finalize().into())
  }
}

fn continues(old: Option<&FileVersion>, new: Option<&FileVersion>) -> bool {
  let (Some(old), Some(new)) = (old, new) else {
    return old == new;
  };
  #[cfg(unix)]
  if old.identity != new.identity {
    return false;
  }
  old == new || new.length > old.length
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::file_version::session_versions;
  use serde_json::{Value, json};
  use std::io::Write;

  struct Log {
    dir: tempfile::TempDir,
    entry: SourceEntry,
    pending: Option<Transcript>,
    records: Vec<Value>,
  }

  impl Log {
    fn new(provider: Provider) -> Self {
      let dir = tempfile::tempdir().unwrap();
      let path = if provider == Provider::Grok {
        let path = dir.path().join("one/updates.jsonl");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
          path.with_file_name("summary.json"),
          json!({
            "info":{"id":"one","cwd":dir.path()},
            "created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:01Z"
          })
          .to_string(),
        )
        .unwrap();
        path
      } else {
        dir.path().join("one.jsonl")
      };
      let header = serde_json::from_value(json!({"id":"one","path":path})).unwrap();
      Self {
        dir,
        entry: SourceEntry::new(provider, header).unwrap(),
        pending: None,
        records: Vec::new(),
      }
    }

    fn append(&mut self, rows: &[Value]) -> usize {
      let path = &self.entry.header.path;
      let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
      for row in rows {
        writeln!(file, "{row}").unwrap();
      }
      file.flush().unwrap();
      let root = self.dir.path();
      let version = session_versions(&self.entry, root).unwrap();
      let update = Transcript::read(&self.entry, root, true, &version, self.pending.take()).unwrap();
      let fresh = Transcript::read(&self.entry, root, true, &version, None).unwrap();
      self.records.truncate(update.first);
      self
        .records
        .extend(update.batch.records.iter().map(|r| serde_json::to_value(r).unwrap()));
      assert_eq!(
        &self.records,
        serde_json::to_value(fresh.batch.records).unwrap().as_array().unwrap()
      );
      assert_eq!(
        serde_json::to_value(update.batch.reference).unwrap(),
        serde_json::to_value(fresh.batch.reference).unwrap()
      );
      assert_eq!(update.batch.history_status, fresh.batch.history_status);
      self.pending = update.next;
      update.first
    }
  }

  #[test]
  fn qoder_resumes_the_active_chain_and_revisits_an_old_branch() {
    let mut log = Log::new(Provider::Qoder);
    let row = |id: &str, parent: Option<&str>| json!({"type":"user","sessionId":"one","cwd":"/project","uuid":id,"parentUuid":parent,"message":{"role":"user","content":id}});
    assert_eq!(log.append(&[row("a", None)]), 0);
    assert_eq!(log.append(&[row("b", Some("a"))]), 2);
    assert_eq!(log.append(&[row("c", Some("a"))]), 0);
    assert_eq!(log.append(&[row("d", Some("c"))]), 4);
    assert_eq!(
      log.append(&[json!({"type":"active-leaf","leafUuid":"b","explicit":true})]),
      0
    );
    assert_eq!(log.append(&[json!({"type":"custom-title","customTitle":"new"})]), 6);
  }

  #[test]
  fn grok_reopens_the_last_turn_until_completion_and_replays_on_rewind() {
    let mut log = Log::new(Provider::Grok);
    let row = |update: Value, method: &str| json!({"method":method,"params":{"sessionId":"one","update":update}});
    let user = |index: u64| {
      row(
        json!({"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"hello"},"_meta":{"promptIndex":index}}),
        "session/update",
      )
    };
    let chunk = || {
      row(
        json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"abc"}}),
        "session/update",
      )
    };
    let done = || {
      row(
        json!({"sessionUpdate":"turn_completed","prompt_id":"p","stop_reason":"end_turn"}),
        "_x.ai/session/update",
      )
    };
    assert_eq!(log.append(&[user(0), chunk(), done()]), 0);
    assert_eq!(log.append(&[user(1), chunk()]), 4);
    assert_eq!(log.append(&[chunk(), done()]), 4);
    assert_eq!(log.append(&[user(2)]), 8);
    let rewind = row(
      json!({"sessionUpdate":"rewind_marker","target_prompt_index":1}),
      "_x.ai/session/update",
    );
    assert_eq!(log.append(&[rewind, user(1)]), 0);
  }

  #[test]
  fn dsh_resumes_the_last_turn_with_packed_event_coordinates() {
    let mut log = Log::new(Provider::Dsh);
    let header = json!({"type":"session","version":2,"id":"one","createdAt":1,"delegationDepth":0,"isSeeded":false});
    let turn = |seq, turn| json!({"type":"turn/start","seq":seq,"time":1,"data":{"turn":turn}});
    let packed = json!({"type":"text-chunks","seq0":1,"time0":1,"data":{"turn":1,"step":1,"index":0,"dt":[1,1],"texts":["a","b","c"]}});
    assert_eq!(log.append(&[header, turn(0, 1), packed]), 0);
    assert_eq!(log.append(&[turn(4, 2)]), 1);
    assert_eq!(log.append(&[turn(5, 3)]), 3);
    assert_eq!(log.append(&[turn(6, 1)]), 0);
  }

  #[test]
  fn workbuddy_resumes_after_complete_rows_and_rebuilds_on_rewrite_with_growth() {
    let mut log = Log::new(Provider::WorkBuddy);
    let row = |id: &str| json!({"type":"message","id":id,"sessionId":"one","role":"user","content":id,"timestamp":1});
    assert_eq!(log.append(&[row("a")]), 0);
    assert_eq!(log.append(&[row("b")]), 2);
    std::fs::write(&log.entry.header.path, format!("{}\n{}\n", row("z"), row("b"))).unwrap();
    assert_eq!(log.append(&[row("c")]), 0);
  }
}
