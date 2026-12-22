use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Prefer exact matches, including when an ID is a prefix of a second
/// session. Duplicate exact IDs must be disambiguated with a path.
pub fn select_session<'a, T>(
  provider: crate::Provider,
  items: &'a [T],
  selector: &str,
  id: impl Fn(&T) -> &str,
) -> Result<&'a T, String> {
  if selector.is_empty() {
    return Err("Missing session id or path".into());
  }
  let exact = items.iter().any(|item| id(item) == selector);
  let mut matches = items.iter().filter(|item| {
    if exact {
      id(item) == selector
    } else {
      id(item).starts_with(selector)
    }
  });
  let selected = matches
    .next()
    .ok_or_else(|| format!("no {} session found for `{selector}`", provider.as_str()))?;
  if matches.next().is_some() {
    return Err(format!("multiple {} sessions match `{selector}`", provider.as_str()));
  }
  Ok(selected)
}

/// Metadata used to discover a session without reading its conversation body.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SessionHeader {
  pub id: String,
  pub parent_session_id: Option<String>,
  pub agent_path: Option<String>,
  pub agent_nickname: Option<String>,
  pub agent_role: Option<String>,
  /// Provider-native user-facing title, when the provider persists one.
  pub title: Option<String>,
  /// Best available first-message preview. This remains separate from
  /// `title` so clients can choose an explicit title before prompt text.
  pub preview: Option<String>,
  pub path: PathBuf,
  pub cwd: Option<String>,
  /// Provider-native session creation time, retained without reinterpretation.
  pub timestamp: Option<String>,
  /// Last-update time. File-backed providers expose file mtime as Unix
  /// milliseconds; catalog-backed providers retain their native update value.
  pub updated_at: Option<String>,
  /// Canonical Unix milliseconds used for cross-provider ordering.
  pub updated_at_ms: Option<i64>,
}

impl From<SessionRef> for SessionHeader {
  fn from(reference: SessionRef) -> Self {
    SessionHeader {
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
      updated_at: None,
      updated_at_ms: None,
    }
  }
}

impl SessionHeader {
  pub fn into_reference(self, model_baseline: Option<crate::ModelObservation>, message_count: usize) -> SessionRef {
    SessionRef {
      model_baseline,
      id: self.id,
      parent_session_id: self.parent_session_id,
      agent_path: self.agent_path,
      agent_nickname: self.agent_nickname,
      agent_role: self.agent_role,
      title: self.title,
      preview: self.preview,
      path: self.path,
      cwd: self.cwd,
      timestamp: self.timestamp,
      message_count,
    }
  }
}

/// The discovery tree contains no session bodies. Each selected node can
/// be followed or exported independently through the session service.
#[derive(Debug, Clone)]
pub struct SessionTree {
  pub header: SessionHeader,
  pub children: Vec<SessionTree>,
}

/// A metadata-only observation of a provider's session inventory.
///
/// Incomplete observations still contain useful discoveries, but omitted
/// sessions must not be interpreted as removed from the provider. Completeness
/// proves membership only in the observed storage scope; it does not certify
/// that every conversation body or project directory is readable.
#[derive(Clone, Debug, Default)]
pub struct SessionHeaderCatalog {
  pub headers: Vec<SessionHeader>,
  pub complete: bool,
}

/// File membership without reading session bodies or unchanged headers.
#[derive(Clone, Debug, Default)]
pub struct FileSessionCatalog {
  pub paths: Vec<PathBuf>,
  pub complete: bool,
}

/// Provider-native header relations before file metadata is attached.
#[derive(Clone, Debug, Default)]
pub struct SessionRelationCatalog {
  pub references: Vec<SessionRef>,
  pub complete: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionRef {
  /// Model immediately before a retained history window; absent for a full
  /// transcript. This checkpoint is state, never a synthetic history record.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub model_baseline: Option<crate::ModelObservation>,
  pub id: String,
  pub parent_session_id: Option<String>,
  pub agent_path: Option<String>,
  pub agent_nickname: Option<String>,
  pub agent_role: Option<String>,
  pub title: Option<String>,
  pub preview: Option<String>,
  pub path: PathBuf,
  pub cwd: Option<String>,
  pub timestamp: Option<String>,
  pub message_count: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionHistoryStatus {
  Complete,
  FilteredSubagent,
  SubagentBodyUnavailable,
}
