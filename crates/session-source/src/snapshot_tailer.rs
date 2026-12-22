use std::collections::{HashMap, HashSet};

use tokn_session_client::AgentClient;
use tokn_session_core::Provider;

use crate::{
  NewFileReplay, ProviderRoot, SourceEntry, TailUpdate,
  file_version::{FileVersion, session_versions},
  record_index::{ActiveReaders, RecordIndex},
  tailer::apply_replay_policy,
  transcript::Transcript,
};

/// File snapshot adapters whose normalization can depend on future records.
pub(crate) struct SnapshotTailer {
  root: ProviderRoot,
  sessions: HashMap<String, Observation>,
  active: ActiveReaders<Transcript>,
}

struct Observation {
  version: Vec<Option<FileVersion>>,
  index: RecordIndex,
}

impl SnapshotTailer {
  pub fn new(root: ProviderRoot) -> Self {
    Self {
      root,
      sessions: HashMap::new(),
      active: ActiveReaders::default(),
    }
  }

  pub fn matches_path(&self, path: &std::path::Path) -> bool {
    !path.file_name().is_some_and(|name| name == "workbuddy.db-shm")
      && (path.starts_with(&self.root.path) || self.root.path.starts_with(path))
  }

  pub fn scan(&mut self, publish: bool, native: bool, replay: NewFileReplay) -> Result<TailUpdate, String> {
    let mut update = TailUpdate::default();
    let headers = match AgentClient::list_session_headers(self.root.provider, Some(self.root.path.clone())) {
      Ok(headers) => headers,
      Err(error) => {
        update.warnings.push(error);
        return Ok(update);
      }
    };
    let mut seen = HashSet::new();
    for header in headers {
      let entry = SourceEntry::new(self.root.provider, header)?;
      let key = entry.key.clone();
      if self.root.provider != Provider::Grok && !entry.header.path.is_file() {
        continue;
      }
      seen.insert(key.clone());
      let version = session_versions(&entry, &self.root.path)?;
      if self
        .sessions
        .get(&key)
        .is_some_and(|previous| previous.version == version)
      {
        continue;
      }
      let result = Transcript::read(&entry, &self.root.path, native, &version, self.active.take(&key));
      let read = match result {
        Ok(read) => read,
        Err(error) => {
          update.warnings.push(error);
          continue;
        }
      };
      let new = !self.sessions.contains_key(&key);
      let observation = self.sessions.entry(key.clone()).or_insert_with(|| Observation {
        version: Vec::new(),
        index: RecordIndex::default(),
      });
      let mut changed = observation.index.update(
        entry.provider,
        &read.batch.reference,
        read.first,
        read
          .batch
          .records
          .into_iter()
          .map(|row| tokn_session_opencode::CompactRecord::Changed(std::sync::Arc::new(row))),
        publish,
      )?;
      if new {
        apply_replay_policy(&mut changed, replay)
      }
      update.records.extend(changed);
      observation.version = version;
      if let Some(next) = read.next {
        self.active.keep(key, next)
      }
    }
    self.active.retain(|key| seen.contains(key));
    self.sessions.retain(|key, _| seen.contains(key));
    Ok(update)
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::io::Write;
  use tokn_session_core::AgentEvent;

  #[test]
  fn qoder_snapshots_follow_complete_appends_without_replaying_history() {
    let fixture = tempfile::tempdir().unwrap();
    let project = fixture.path().join("fixture-project");
    std::fs::create_dir(&project).unwrap();
    let path = project.join("session-main.jsonl");
    let user = serde_json::json!({
      "type": "user", "uuid": "user-1", "parentUuid": null,
      "sessionId": "session-main", "cwd": fixture.path(), "isSidechain": false,
      "timestamp": "2026-11-20T10:00:00Z",
      "message": {"role": "user", "content": "Hello"}
    });
    std::fs::write(&path, format!("{user}\n")).unwrap();
    let mut tailer = SnapshotTailer::new(ProviderRoot::new(Provider::Qoder, fixture.path().to_path_buf()));
    let seed = tailer.scan(false, false, NewFileReplay::All).unwrap();
    assert!(seed.warnings.is_empty(), "{:?}", seed.warnings);
    assert!(seed.records.is_empty());

    let assistant = serde_json::json!({
      "type": "assistant", "uuid": "assistant-1", "parentUuid": "user-1",
      "sessionId": "session-main", "cwd": fixture.path(), "isSidechain": false,
      "timestamp": "2026-11-20T10:00:01Z",
      "message": {"id": "message-1", "role": "assistant", "model": "fixture-model",
        "content": [{"type": "text", "text": "Hello back"}]}
    });
    let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(file, "{assistant}").unwrap();
    file.flush().unwrap();
    let update = tailer.scan(true, false, NewFileReplay::All).unwrap();
    assert!(update.warnings.is_empty(), "{:?}", update.warnings);
    let messages: Vec<_> = update
      .records
      .iter()
      .flat_map(|record| {
        assert_eq!(record.topic, "qoder.session-main");
        record.record.events.iter().filter_map(|event| match event {
          AgentEvent::Message(message) => Some(message.text.as_str()),
          _ => None,
        })
      })
      .collect();
    assert_eq!(messages, ["Hello back"]);
    assert!(tailer.scan(true, false, NewFileReplay::All).unwrap().records.is_empty());
  }
}
