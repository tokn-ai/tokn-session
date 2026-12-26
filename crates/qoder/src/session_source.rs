use crate::{normalize, storage};
use serde_json::Value;
use std::{
  collections::HashSet,
  fs::File,
  io::Read,
  path::{Path, PathBuf},
  time::UNIX_EPOCH,
};
use tokn_qoder_protocol::rollout::text_content;
use tokn_session_core::{
  FileSessionCatalog, NormalizedRecord, SessionHeader, SessionHistoryStatus, SessionRecords, SessionRef,
  SessionRelationCatalog, TranscriptCheckpoint, TranscriptDecoder,
};

pub struct QoderSessionSource {
  session_dir: Option<PathBuf>,
}

impl QoderSessionSource {
  pub fn new(session_dir: Option<PathBuf>) -> Self {
    Self { session_dir }
  }
  pub fn session_root(&self) -> Result<PathBuf, String> {
    self
      .session_dir
      .clone()
      .map(Ok)
      .unwrap_or_else(storage::default_session_root)
  }
  pub fn session_roots(&self) -> Result<Vec<PathBuf>, String> {
    Ok(vec![self.session_root()?])
  }
  pub fn session_path_catalog(&self) -> Result<FileSessionCatalog, String> {
    Ok(storage::catalog(&self.session_root()?))
  }
  pub fn session_paths(&self) -> Result<Vec<PathBuf>, String> {
    Ok(self.session_path_catalog()?.paths)
  }
  pub fn session_header_exact(&self, path: &Path, id: &str) -> Result<SessionHeader, String> {
    read_session_header_exact(path, id)
  }
  pub fn session_relation_at_path(&self, path: &Path) -> Result<SessionRef, String> {
    relation(path, &storage::first_identity(path)?)
  }

  pub fn list_session_relation_catalog(&self) -> Result<SessionRelationCatalog, String> {
    let paths = self.session_path_catalog()?;
    let mut catalog = SessionRelationCatalog {
      references: Vec::new(),
      complete: paths.complete,
    };
    for path in paths.paths {
      match self.session_relation_at_path(&path) {
        Ok(reference) => catalog.references.push(reference),
        Err(_) => catalog.complete = false,
      }
    }
    sort(&mut catalog.references);
    Ok(catalog)
  }
  pub fn list_session_relations(&self) -> Result<Vec<SessionRef>, String> {
    Ok(self.list_session_relation_catalog()?.references)
  }
  pub fn list_sessions(&self) -> Result<Vec<SessionRef>, String> {
    let mut sessions = Vec::new();
    for reference in self.list_session_relations()? {
      sessions.push(
        self
          .load_session_records_path(&reference.path, false, storage::MAX_SOURCE_BYTES)?
          .reference,
      );
    }
    sort(&mut sessions);
    Ok(sessions)
  }
  pub fn hydrate_session_header(&self, mut header: SessionHeader) -> Result<SessionHeader, String> {
    let loaded = self.load_session_records_path(&header.path, false, storage::MAX_SOURCE_BYTES)?;
    if loaded.reference.id != header.id {
      return Err("Qoder session identity changed".into());
    }
    header.title = loaded.reference.title;
    header.preview = loaded.reference.preview;
    header.cwd = loaded.reference.cwd;
    Ok(header)
  }
  pub fn load_session_records_path(
    &self,
    path: &Path,
    include_native: bool,
    max_bytes: usize,
  ) -> Result<SessionRecords, String> {
    let mut bytes = Vec::new();
    File::open(path)
      .map_err(|err| format!("failed to open {}: {err}", path.display()))?
      .take(max_bytes as u64 + 1)
      .read_to_end(&mut bytes)
      .map_err(|err| format!("failed to read Qoder transcript: {err}"))?;
    if bytes.len() > max_bytes {
      return Err("Qoder source exceeds the snapshot size limit".into());
    }
    let complete = bytes
      .iter()
      .rposition(|byte| *byte == b'\n')
      .map_or(0, |index| index + 1);
    QoderDecoder::new(path, include_native)
      .decode(&bytes[..complete])?
      .ok_or_else(|| "could not start Qoder reader".into())
  }
}

pub struct QoderDecoder {
  path: PathBuf,
  include_native: bool,
  checkpoint: TranscriptCheckpoint,
  line: usize,
  reference: Option<SessionRef>,
  chain: Chain,
  calls: normalize::Calls,
  titles: Titles,
}

impl QoderDecoder {
  pub fn new(path: &Path, include_native: bool) -> Self {
    Self {
      path: path.to_owned(),
      include_native,
      checkpoint: TranscriptCheckpoint::default(),
      line: 0,
      reference: None,
      chain: Chain::default(),
      calls: normalize::Calls::default(),
      titles: Titles::default(),
    }
  }
}

impl TranscriptDecoder for QoderDecoder {
  fn checkpoint(&self) -> TranscriptCheckpoint {
    self.checkpoint
  }

  fn decode(&mut self, bytes: &[u8]) -> Result<Option<SessionRecords>, String> {
    let mut rows = Vec::new();
    let mut positions = Vec::new();
    for row in bytes.split_inclusive(|byte| *byte == b'\n') {
      self.line += 1;
      if row.iter().all(u8::is_ascii_whitespace) {
        continue;
      }
      rows.push(serde_json::from_slice::<Value>(row).map_err(|err| format!("invalid Qoder row {}: {err}", self.line))?);
      positions.push(self.line);
    }
    let opening = self.reference.is_none();
    let mut reference = match self.reference.take() {
      Some(reference) => reference,
      None => {
        let identity = rows
          .iter()
          .find(|row| row["sessionId"].as_str().is_some() && row["cwd"].as_str().is_some())
          .ok_or("Qoder transcript has no completed identity record")?;
        relation(&self.path, identity)?
      }
    };
    let native_id = reference.parent_session_id.as_ref().unwrap_or(&reference.id);
    if rows
      .iter()
      .any(|row| row["sessionId"].as_str().is_some_and(|id| id != native_id))
    {
      return Err("Qoder transcript contains conflicting session identities".into());
    }
    let agent = reference
      .parent_session_id
      .as_ref()
      .and_then(|_| reference.id.rsplit('/').next());
    let Some(active) = self.chain.extend(&rows, agent, opening)? else {
      return Ok(None);
    };
    let previous_cwd = reference.cwd.clone();
    self.titles.presentation(&mut reference, &rows, &active);
    if !opening && previous_cwd != reference.cwd {
      return Ok(None);
    }
    let batches = normalize::normalize(&mut self.calls, &reference, &rows, &active);
    if !self.calls.finish(&batches) && !opening {
      return Ok(None);
    }
    let mut records = Vec::new();
    if opening {
      records.push(NormalizedRecord {
        record_id: "session".into(),
        native: None,
        events: vec![normalize::session_started(&reference)],
      });
    }
    for ((position, row), events) in positions.into_iter().zip(rows).zip(batches) {
      records.push(NormalizedRecord {
        record_id: format!("row:{position}"),
        native: self.include_native.then_some(row),
        events,
      });
    }
    let history_status = if reference.parent_session_id.is_some() {
      SessionHistoryStatus::FilteredSubagent
    } else {
      SessionHistoryStatus::Complete
    };

    self.checkpoint.records += records.len();
    self.checkpoint.offset += bytes.len();
    self.reference = Some(reference.clone());
    Ok(Some(SessionRecords {
      reference,
      records,
      history_status,
    }))
  }
}

pub fn read_session_header_exact(path: &Path, expected_id: &str) -> Result<SessionHeader, String> {
  let identity = storage::first_identity(path)?;
  let mut reference = relation(path, &identity)?;
  if reference.id != expected_id {
    return Err("Qoder transcript does not match the expected session ID".into());
  }
  reference.cwd = Some(storage::effective_cwd(
    path,
    identity["sessionId"].as_str().expect("verified identity"),
    reference.cwd.take().expect("verified directory"),
  )?);
  let modified = std::fs::metadata(path)
    .ok()
    .and_then(|metadata| metadata.modified().ok())
    .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
    .and_then(|duration| i64::try_from(duration.as_millis()).ok());
  Ok(SessionHeader {
    id: reference.id,
    parent_session_id: reference.parent_session_id,
    agent_path: reference.agent_path,
    agent_nickname: reference.agent_nickname,
    agent_role: reference.agent_role,
    title: reference.title,
    preview: reference.preview,
    path: reference.path,
    cwd: reference.cwd,
    timestamp: reference.timestamp,
    updated_at: modified.map(|time| time.to_string()),
    updated_at_ms: modified,
  })
}

fn relation(path: &Path, row: &Value) -> Result<SessionRef, String> {
  let native_id = row["sessionId"]
    .as_str()
    .filter(|id| storage::valid_id(id))
    .ok_or("invalid Qoder session ID")?;
  let cwd = row["cwd"]
    .as_str()
    .filter(|cwd| storage::native_absolute_path(cwd))
    .ok_or("Qoder transcript requires an absolute working directory")?;
  let stem = path
    .file_stem()
    .and_then(|stem| stem.to_str())
    .ok_or("Qoder transcript filename is not UTF-8")?;
  let is_child = path
    .parent()
    .and_then(Path::file_name)
    .is_some_and(|name| name == "subagents");
  let (id, parent, agent_path) = if is_child {
    let agent = stem
      .strip_prefix("agent-")
      .filter(|id| storage::valid_id(id))
      .ok_or("invalid Qoder subagent filename")?;
    if row["isSidechain"] != true
      || row["agentId"] != agent
      || path
        .parent()
        .and_then(Path::parent)
        .and_then(Path::file_name)
        .is_none_or(|name| name != native_id)
    {
      return Err("Qoder subagent identity does not match its transcript path".into());
    }
    (
      format!("{native_id}/agent/{agent}"),
      Some(native_id.to_owned()),
      Some(format!("/root/{agent}")),
    )
  } else {
    if stem != native_id || row["isSidechain"] == true {
      return Err("Qoder session identity does not match its transcript filename".into());
    }
    (native_id.to_owned(), None, None)
  };
  Ok(SessionRef {
    model_baseline: None,
    id,
    parent_session_id: parent,
    agent_path,
    agent_nickname: None,
    agent_role: None,
    title: None,
    preview: None,
    path: path.to_path_buf(),
    cwd: Some(cwd.to_owned()),
    timestamp: row["timestamp"].as_str().map(str::to_owned),
    message_count: 0,
  })
}

#[derive(Default)]
struct Chain {
  // A collision only triggers a conservative rebuild.
  seen: HashSet<u64>,
  leaf: Option<String>,
  explicit: bool,
}

impl Chain {
  fn extend(&mut self, rows: &[Value], agent: Option<&str>, opening: bool) -> Result<Option<HashSet<usize>>, String> {
    use std::hash::BuildHasher;
    let in_scope = |row: &Value| match agent {
      Some(agent) => row["agentId"] == agent && row["isSidechain"] == true,
      None => row["isSidechain"] != true,
    };
    let mut by_id = std::collections::HashMap::new();
    let mut latest = None;
    let mut explicit = None;
    for (index, row) in rows.iter().enumerate() {
      if !in_scope(row) {
        continue;
      }
      if let Some(id) = row["uuid"].as_str() {
        let fingerprint = self.seen.hasher().hash_one(id);
        if !self.seen.insert(fingerprint) && !opening {
          return Ok(None);
        }
        by_id.insert(id, index);
        if matches!(row["type"].as_str(), Some("user" | "assistant"))
          && row["isMeta"] != true
          && row.get("teamName").is_none()
          && matches!(row["message"]["role"].as_str(), Some("user" | "assistant"))
          && (row["message"]["content"].is_string() || row["message"]["content"].is_array())
        {
          latest = Some(id);
        }
      }
      if agent.is_none()
        && row["type"] == "active-leaf"
        && row.get("leafUuid").is_some_and(Value::is_null)
        && row["explicit"].is_boolean()
      {
        explicit = Some(None);
      } else if agent.is_none()
        && row["type"] == "active-leaf"
        && row["explicit"].is_boolean()
        && let Some(id) = row["leafUuid"].as_str()
      {
        explicit = Some(Some(id));
      }
    }
    let mut active = HashSet::new();
    let prior = self.leaf.as_deref();
    let leaf = match explicit {
      Some(id) => {
        self.explicit = true;
        id
      }
      None if self.explicit => prior,
      None => latest.or(prior),
    };
    let mut next = leaf;
    while let Some(id) = next {
      if Some(id) == prior {
        break;
      }
      let Some(index) = by_id.get(id).copied() else {
        if !opening {
          return Ok(None);
        }
        return Err("Qoder active transcript chain references a missing record".into());
      };
      if !active.insert(index) {
        return Err("Qoder transcript contains a parent cycle".into());
      }
      let row = &rows[index];
      next = if row["type"] == "system" && row["subtype"] == "compact_boundary" {
        row["logicalParentUuid"].as_str().or_else(|| row["parentUuid"].as_str())
      } else {
        row["parentUuid"].as_str()
      };
    }
    // A different root or a clear of the active leaf invalidates the prefix.
    if next != prior {
      return Ok(None);
    }
    self.leaf = leaf.map(str::to_owned);
    Ok(Some(active))
  }
}

#[derive(Default)]
struct Titles {
  ai: Option<String>,
  custom: Option<String>,
}
impl Titles {
  fn presentation(&mut self, reference: &mut SessionRef, rows: &[Value], active: &HashSet<usize>) {
    for (index, row) in rows.iter().enumerate() {
      match row["type"].as_str() {
        Some("custom-title") => {
          self.custom = row["customTitle"]
            .as_str()
            .filter(|title| !title.is_empty())
            .map(str::to_owned)
        }
        Some("ai-title") => {
          self.ai = row["aiTitle"]
            .as_str()
            .filter(|title| !title.is_empty())
            .map(str::to_owned)
        }
        Some("relocated") if row["relocatedCwd"].as_str().is_some_and(storage::native_absolute_path) => {
          reference.cwd = row["relocatedCwd"].as_str().map(str::to_owned)
        }
        Some("user" | "assistant") if active.contains(&index) => {
          reference.message_count += 1;
          if reference.preview.is_none() && row["type"] == "user" && row["isMeta"] != true {
            reference.preview = text_content(&row["message"]["content"]).filter(|text| !text.is_empty());
          }
        }
        _ => {}
      }
    }
    reference.title = self.custom.clone().or_else(|| self.ai.clone());
  }
}

fn sort(references: &mut [SessionRef]) {
  references.sort_by(|left, right| {
    right
      .timestamp
      .cmp(&left.timestamp)
      .then_with(|| right.path.cmp(&left.path))
  });
}
