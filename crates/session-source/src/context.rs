use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokn_session_core::{NormalizedRecord, Provider, SessionRef};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ProjectContext {
  pub id: Option<String>,
  pub name: Option<String>,
  pub project_name: Option<String>,
  pub folder: Option<String>,
  pub folder_name: Option<String>,
  pub repository_name: Option<String>,
  pub repository_url: Option<String>,
  pub branch: Option<String>,
  pub commit_hash: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionContext {
  pub provider: Provider,
  pub session_id: String,
  pub parent_session_id: Option<String>,
  pub agent_path: Option<String>,
  pub agent_nickname: Option<String>,
  pub agent_role: Option<String>,
  pub title: Option<String>,
  pub cwd: Option<String>,
  pub started_at: Option<String>,
  pub project: Option<ProjectContext>,
}

impl SessionContext {
  pub(crate) fn from_path(provider: Provider, path: &Path) -> Self {
    Self {
      provider,
      session_id: session_id_from_path(path),
      parent_session_id: None,
      agent_path: None,
      agent_nickname: None,
      agent_role: None,
      title: None,
      cwd: None,
      started_at: None,
      project: None,
    }
  }

  pub fn from_session_ref(provider: Provider, reference: &SessionRef) -> Self {
    let project = project_context(reference.cwd.as_deref(), None);
    Self {
      provider,
      session_id: reference.id.clone(),
      parent_session_id: reference.parent_session_id.clone(),
      agent_path: reference.agent_path.clone(),
      agent_nickname: reference.agent_nickname.clone(),
      agent_role: reference.agent_role.clone(),
      title: reference.title.clone(),
      cwd: reference.cwd.clone(),
      started_at: reference.timestamp.clone(),
      project,
    }
  }

  /// Resolve optional recorded metadata only for the requested, admitted
  /// session. Catalog scans and live appends never reopen a rollout for this.
  pub fn for_entry(entry: crate::SourceEntry) -> Self {
    let reference = entry.header.into_reference(None, 0);
    let mut context = Self::from_session_ref(entry.provider, &reference);
    if entry.provider == Provider::Codex {
      let repository_name =
        tokn_session_codex::session_source::recorded_repository_name(&reference.path, &reference.id);
      context.project = project_context(reference.cwd.as_deref(), repository_name);
    }
    context
  }

  pub(crate) fn update_pi(&mut self, value: &Value) {
    if value.get("type").and_then(Value::as_str) != Some("session") {
      return;
    }

    if let Some(id) = string_field(value, "id") {
      self.session_id = id;
    }
    self.title = string_field(value, "title");
    self.cwd = string_field(value, "cwd");
    self.started_at = string_field(value, "timestamp");
    self.project = project_context(self.cwd.as_deref(), None);
  }
}

fn project_context(cwd: Option<&str>, repository_name: Option<String>) -> Option<ProjectContext> {
  if cwd.is_none() && repository_name.is_none() {
    return None;
  }
  let folder_name = cwd.and_then(project_name_from_folder);
  Some(ProjectContext {
    name: repository_name.clone().or_else(|| folder_name.clone()),
    folder: cwd.map(str::to_owned),
    folder_name,
    repository_name,
    ..Default::default()
  })
}

fn project_name_from_folder(folder: &str) -> Option<String> {
  Path::new(folder)
    .file_name()
    .and_then(|name| name.to_str())
    .filter(|name| !name.is_empty())
    .map(str::to_string)
}

pub(crate) fn session_id_from_path(path: &Path) -> String {
  path
    .file_stem()
    .and_then(|value| value.to_str())
    .unwrap_or("unknown")
    .rsplit(['-', '_'])
    .next()
    .unwrap_or("unknown")
    .to_string()
}

fn string_field(value: &Value, field: &str) -> Option<String> {
  value
    .get(field)
    .and_then(Value::as_str)
    .filter(|value| !value.is_empty())
    .map(str::to_string)
}

/// One record in a committed history transaction. The snapshot protocol
/// carries the source identity independently of the normalized event batch.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SourceRecord {
  pub path: PathBuf,
  pub topic: String,
  pub session: SessionContext,
  pub operation: RecordOperation,
  #[serde(flatten)]
  pub record: NormalizedRecord,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordOperation {
  Upsert,
  Remove,
}
