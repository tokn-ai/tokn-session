use crate::{normalize, storage};
use serde::Deserialize;
use serde_json::Value;
use std::path::{Path, PathBuf};
use tokn_session_core::*;

#[derive(Deserialize)]
pub(crate) struct Summary {
  pub info: Info,
  pub created_at: String,
  pub updated_at: String,
  #[serde(default)]
  pub generated_title: Option<String>,
  #[serde(default)]
  pub session_summary: String,
  #[serde(default)]
  pub parent_session_id: Option<String>,
  #[serde(default)]
  pub session_kind: Option<String>,
  #[serde(default)]
  pub num_messages: usize,
}

#[derive(Deserialize)]
pub(crate) struct Info {
  pub id: String,
  pub cwd: String,
}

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
      .map(|reference| self.load_session_path(&reference.path).map(|loaded| loaded.reference))
      .collect()
  }
  pub fn hydrate_session_header(&self, header: SessionHeader) -> Result<SessionHeader, String> {
    let mut fresh = read_session_header_exact(&header.path, &header.id)?;
    fresh.preview = self.load_session_path(&header.path)?.reference.preview;
    Ok(fresh)
  }
  pub fn load_session(&self, id_or_path: &str) -> Result<LoadedSession, String> {
    if Path::new(id_or_path).exists() {
      return self.load_session_path(Path::new(id_or_path));
    }
    self.find_session(id_or_path, true)
  }
  pub fn load_session_exact(&self, id: &str) -> Result<LoadedSession, String> {
    self.find_session(id, false)
  }
  fn find_session(&self, id: &str, prefix: bool) -> Result<LoadedSession, String> {
    let references = self.list_session_relations()?;
    let exact: Vec<_> = references.iter().filter(|reference| reference.id == id).collect();
    let matches = if exact.is_empty() && prefix {
      references
        .iter()
        .filter(|reference| reference.id.starts_with(id))
        .collect()
    } else {
      exact
    };
    match matches.as_slice() {
      [reference] => self.load_session_path(&reference.path),
      [] => Err(format!("no Grok session found for `{id}`")),
      _ => Err(format!("multiple Grok sessions match `{id}`; use an exact path")),
    }
  }
  pub fn load_session_path(&self, path: &Path) -> Result<LoadedSession, String> {
    Ok(
      self
        .load_session_records_path(path, false, storage::MAX_SOURCE_BYTES)?
        .into(),
    )
  }
  pub fn load_session_records_path(
    &self,
    path: &Path,
    include_native: bool,
    max_bytes: usize,
  ) -> Result<LoadedSessionRecords, String> {
    let path = storage::primary_path(path)?;
    let summary = read_summary(&path)?;
    let mut reference = reference(&path, &summary);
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
    let mut rows = Vec::new();
    let mut positions = Vec::new();
    for (position, bytes) in bytes[..end].split(|byte| *byte == b'\n').enumerate() {
      if bytes.iter().all(u8::is_ascii_whitespace) {
        continue;
      }
      if rows.len() >= 1_000_000 {
        return Err("Grok transcript exceeds the record limit".into());
      }
      let row: Value =
        serde_json::from_slice(bytes).map_err(|error| format!("invalid Grok row {}: {error}", position + 1))?;
      let params = normalize::params(&row);
      if params
        .get("sessionId")
        .is_some_and(|id| id.as_str() != Some(&reference.id))
      {
        return Err("Grok transcript contains a conflicting session identity".into());
      }
      rows.push(row);
      positions.push(position + 1);
    }
    let batches = normalize::normalize(&reference, &rows, &positions);
    let mut records = vec![NormalizedRecord {
      record_id: "session".into(),
      native: None,
      events: vec![AgentEvent::SessionStarted(SessionStarted {
        provider: Provider::Grok,
        session_id: reference.id.clone(),
        cwd: reference.cwd.clone(),
        timestamp: reference.timestamp.clone(),
      })],
    }];
    reference.message_count = 0;
    for ((row, position), events) in rows.into_iter().zip(positions).zip(batches) {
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
      records.push(NormalizedRecord {
        record_id: format!("row:{position}"),
        native: include_native.then_some(row),
        events,
      });
    }
    Ok(LoadedSessionRecords {
      reference,
      records,
      history_status: SessionHistoryStatus::Complete,
    })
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
