use crate::{normalize, storage};
use serde_json::Value;
use std::path::{Path, PathBuf};
use tokn_grok_protocol::rollout::{self, Summary};
use tokn_session_core::*;

pub struct GrokSessionSource {
  session_dir: Option<PathBuf>,
}

impl GrokSessionSource {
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
    let path = storage::primary_path(path)?;
    Ok(reference(&path, &read_summary(&path)?))
  }
  pub fn list_session_header_catalog(&self) -> Result<SessionHeaderCatalog, String> {
    let paths = self.session_path_catalog()?;
    let mut catalog = SessionHeaderCatalog {
      headers: Vec::new(),
      complete: paths.complete,
    };
    for path in paths.paths {
      match read_summary(&path) {
        Ok(summary) => catalog.headers.push(header(&path, &summary)),
        Err(_) => catalog.complete = false,
      }
    }
    catalog.headers.sort_by(|left, right| {
      right
        .updated_at_ms
        .cmp(&left.updated_at_ms)
        .then_with(|| left.path.cmp(&right.path))
    });
    Ok(catalog)
  }
  pub fn list_session_headers(&self) -> Result<Vec<SessionHeader>, String> {
    Ok(self.list_session_header_catalog()?.headers)
  }
  pub fn list_session_relation_catalog(&self) -> Result<SessionRelationCatalog, String> {
    let catalog = self.list_session_header_catalog()?;
    let mut references = Vec::new();
    // Header catalog is metadata-only, including sessions whose first update is not yet written.
    for header in catalog.headers {
      references.push(from_header(header));
    }
    Ok(SessionRelationCatalog {
      references,
      complete: catalog.complete,
    })
  }
  pub fn list_session_relations(&self) -> Result<Vec<SessionRef>, String> {
    Ok(self.list_session_relation_catalog()?.references)
  }
  pub fn list_sessions(&self) -> Result<Vec<SessionRef>, String> {
    self
      .list_session_relations()?
      .into_iter()
      .map(|reference| {
        self
          .load_session_records_path(&reference.path, false, storage::MAX_SOURCE_BYTES)
          .map(|loaded| loaded.reference)
      })
      .collect()
  }
  pub fn hydrate_session_header(&self, header: SessionHeader) -> Result<SessionHeader, String> {
    let mut fresh = read_session_header_exact(&header.path, &header.id)?;
    fresh.preview = self
      .load_session_records_path(&header.path, false, storage::MAX_SOURCE_BYTES)?
      .reference
      .preview;
    Ok(fresh)
  }
  pub fn load_session_records_path(
    &self,
    path: &Path,
    include_native: bool,
    max_bytes: usize,
  ) -> Result<SessionRecords, String> {
    let path = storage::primary_path(path)?;
    let bytes = match storage::read_bounded(&path, max_bytes.min(storage::MAX_SOURCE_BYTES)) {
      Ok(bytes) => bytes,
      Err(_)
        if !path
          .try_exists()
          .map_err(|error| format!("could not inspect Grok transcript: {error}"))? =>
      {
        Vec::new()
      }
      Err(error) => return Err(error),
    };
    let end = bytes
      .iter()
      .rposition(|byte| *byte == b'\n')
      .map_or(0, |index| index + 1);
    GrokDecoder::new(&path, include_native)
      .decode(&bytes[..end])?
      .ok_or_else(|| "could not start Grok reader".into())
  }
}

pub struct GrokDecoder {
  path: PathBuf,
  include_native: bool,
  checkpoint: TranscriptCheckpoint,
  line: usize,
  prefix: Option<SessionRef>,
  sealed_tools: std::collections::HashSet<u64>,
}

impl GrokDecoder {
  pub fn new(path: &Path, include_native: bool) -> Self {
    Self {
      path: path.to_owned(),
      include_native,
      checkpoint: TranscriptCheckpoint::default(),
      line: 0,
      prefix: None,
      sealed_tools: Default::default(),
    }
  }
}

impl TranscriptDecoder for GrokDecoder {
  fn checkpoint(&self) -> TranscriptCheckpoint {
    self.checkpoint
  }

  fn decode(&mut self, bytes: &[u8]) -> Result<Option<SessionRecords>, String> {
    use std::hash::BuildHasher;
    let mut reference = reference(&self.path, &read_summary(&self.path)?);
    let mut records = Vec::new();
    if let Some(original) = &self.prefix {
      if original.id != reference.id || original.cwd != reference.cwd || original.timestamp != reference.timestamp {
        return Ok(None);
      }
      reference.message_count = original.message_count;
      reference.preview.clone_from(&original.preview);
    } else {
      records.push(NormalizedRecord {
        record_id: "session".into(),
        native: None,
        events: vec![AgentEvent::SessionStarted(SessionStarted {
          provider: Provider::Grok,
          session_id: reference.id.clone(),
          cwd: reference.cwd.clone(),
          timestamp: reference.timestamp.clone(),
        })],
      });

      self.prefix = Some(reference.clone());
      self.checkpoint.records = 1;
    }
    let mut rows = Vec::new();
    let mut ends = Vec::new();
    let mut positions = Vec::new();
    let mut offset = 0;
    let mut last_rewind = 0;
    for (index, bytes) in bytes.split_inclusive(|b| *b == b'\n').enumerate() {
      offset += bytes.len();
      let position = self.line + index + 1;
      if bytes.iter().all(u8::is_ascii_whitespace) {
        continue;
      }
      if self.checkpoint.records.saturating_sub(1) + rows.len() >= 1_000_000 {
        return Err("Grok transcript exceeds the record limit".into());
      }
      let row: Value =
        serde_json::from_slice(bytes).map_err(|error| format!("invalid Grok row {}: {error}", position))?;
      let params = rollout::params(&row);
      if params
        .get("sessionId")
        .is_some_and(|id| id.as_str() != Some(&reference.id))
      {
        return Err("Grok transcript contains a conflicting session identity".into());
      }

      if rollout::is_provider_update(&row) && rollout::tag(&row) == Some("rewind_marker") {
        if self.checkpoint.records > 1 {
          return Ok(None);
        }
        last_rewind = rows.len() + 1;
      }
      // A late update can still refer to an invocation in a sealed turn.
      if let Some(id) = rollout::update(&row)["toolCallId"].as_str()
        && self.sealed_tools.contains(&self.sealed_tools.hasher().hash_one(id))
      {
        return Ok(None);
      }
      rows.push(row);
      positions.push(position);
      ends.push(offset);
    }
    let (batches, mut sealed) = normalize::normalize(&reference, &rows, &positions);
    if sealed < last_rewind {
      sealed = 0
    }
    for (index, ((row, position), events)) in rows.into_iter().zip(positions).zip(batches).enumerate() {
      for event in &events {
        if let AgentEvent::Message(message) = event {
          reference.message_count += 1;
          if reference.preview.is_none()
            && !event.is_hidden()
            && message.role == Role::User
            && !message.text.trim().is_empty()
          {
            reference.preview = Some(message.text.chars().take(160).collect());
          }
        }
      }

      if index < sealed
        && let Some(id) = rollout::update(&row)["toolCallId"].as_str()
      {
        self.sealed_tools.insert(self.sealed_tools.hasher().hash_one(id));
      }
      if index + 1 == sealed {
        self.checkpoint.offset += ends[index];
        self.checkpoint.records += sealed;
        self.line = position;
        self.prefix = Some(reference.clone());
      }
      records.push(NormalizedRecord {
        record_id: format!("row:{position}"),
        native: self.include_native.then_some(row),
        events,
      });
    }
    Ok(Some(SessionRecords {
      reference,
      records,
      history_status: SessionHistoryStatus::Complete,
    }))
  }
}

pub(crate) fn read_summary(path: &Path) -> Result<Summary, String> {
  let primary = storage::primary_path(path)?;
  let bytes = storage::read_bounded(&primary.with_file_name("summary.json"), storage::MAX_SUMMARY_BYTES)?;
  let summary: Summary = serde_json::from_slice(&bytes).map_err(|error| format!("invalid Grok summary: {error}"))?;
  if !storage::valid_id(&summary.info.id)
    || summary.info.cwd.is_empty()
    || primary.parent().and_then(Path::file_name).and_then(|id| id.to_str()) != Some(&summary.info.id)
    || chrono::DateTime::parse_from_rfc3339(&summary.created_at).is_err()
    || chrono::DateTime::parse_from_rfc3339(&summary.updated_at).is_err()
  {
    return Err("Grok summary has invalid session identity or timestamps".into());
  }
  Ok(summary)
}

fn title(summary: &Summary) -> Option<String> {
  summary
    .generated_title
    .as_deref()
    .filter(|text| !text.trim().is_empty())
    .or_else(|| (!summary.session_summary.trim().is_empty()).then_some(summary.session_summary.as_str()))
    .map(|text| {
      text
        .chars()
        .filter(|c| {
          !c.is_control() && !matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .take(100)
        .collect::<String>()
        .trim()
        .to_owned()
    })
    .filter(|text| !text.is_empty())
}
fn reference(path: &Path, summary: &Summary) -> SessionRef {
  let mut reference = from_header(header(path, summary));
  reference.message_count = summary.num_messages;
  reference
}
fn from_header(header: SessionHeader) -> SessionRef {
  SessionRef {
    model_baseline: None,
    id: header.id,
    parent_session_id: header.parent_session_id,
    agent_path: header.agent_path,
    agent_nickname: header.agent_nickname,
    agent_role: header.agent_role,
    title: header.title,
    preview: header.preview,
    path: header.path,
    cwd: header.cwd,
    timestamp: header.timestamp,
    message_count: 0,
  }
}
fn header(path: &Path, summary: &Summary) -> SessionHeader {
  SessionHeader {
    id: summary.info.id.clone(),
    parent_session_id: summary.parent_session_id.clone(),
    agent_path: None,
    agent_nickname: None,
    agent_role: summary.session_kind.clone(),
    title: title(summary),
    preview: None,
    path: path.to_owned(),
    cwd: Some(summary.info.cwd.clone()),
    timestamp: Some(summary.created_at.clone()),
    updated_at: Some(summary.updated_at.clone()),
    updated_at_ms: chrono::DateTime::parse_from_rfc3339(&summary.updated_at)
      .ok()
      .map(|time| time.timestamp_millis()),
  }
}
pub fn read_session_header_exact(path: &Path, expected_id: &str) -> Result<SessionHeader, String> {
  let path = storage::primary_path(path)?;
  let summary = read_summary(&path)?;
  if summary.info.id != expected_id {
    return Err("Grok summary does not match the expected session ID".into());
  }
  Ok(header(&path, &summary))
}

/// Native child tasks remain readable but must never become independent managed roots.
pub fn is_root_session(header: &SessionHeader) -> bool {
  match header.agent_role.as_deref() {
    Some("fork" | "worktree") => true,
    None | Some("headless") => header.parent_session_id.is_none(),
    _ => false,
  }
}

/// Verifies exact native ownership without activating, resuming, or creating a session.
pub fn verify_session_path(root: &Path, cwd: &Path, id: &str, path: &Path) -> Result<(), String> {
  let root = root
    .canonicalize()
    .map_err(|error| format!("could not resolve Grok sessions root: {error}"))?;
  let cwd = cwd
    .canonicalize()
    .map_err(|error| format!("could not resolve Grok working directory: {error}"))?;
  let expected = storage::session_path(&root, &cwd, id)?;
  let primary = storage::primary_path(path)?;
  let directory = primary
    .parent()
    .ok_or("invalid Grok session path")?
    .canonicalize()
    .map_err(|error| format!("could not resolve Grok session directory: {error}"))?;
  if directory.join("updates.jsonl") != expected {
    return Err("Grok session is outside the exact native project/session path".into());
  }
  if let Ok(metadata) = std::fs::symlink_metadata(&primary) {
    if !metadata.file_type().is_file() {
      return Err("Grok transcript must be a regular file".into());
    }
  }
  let header = read_session_header_exact(&primary, id)?;
  if !is_root_session(&header) {
    return Err("Grok session is an owned child or unsupported session kind".into());
  }
  let native_cwd = Path::new(header.cwd.as_deref().ok_or("Grok session has no working directory")?)
    .canonicalize()
    .map_err(|error| format!("could not resolve recorded Grok working directory: {error}"))?;
  if native_cwd != cwd {
    return Err("Grok session working directory does not match this project".into());
  }
  Ok(())
}
