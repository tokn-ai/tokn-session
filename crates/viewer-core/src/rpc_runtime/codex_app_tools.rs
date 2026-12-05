//! Immutable host authorization for one Codex thread's app-owned tools.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Component, Path, PathBuf};
use tokn_codex_protocol::rpc::{CodexDynamicTool, validate_codex_dynamic_tools};
use tokn_session_storage::{read_private_json, update_private_json};

const VERSION: u8 = 1;
const MAX_RECORD_BYTES: u64 = 256 * 1024;

#[derive(Clone)]
pub(super) struct Store {
  directory: PathBuf,
  profile_id: String,
}

#[derive(Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Authorization {
  version: u8,
  native_id: String,
  profile_id: String,
  working_directory: PathBuf,
  history_path: PathBuf,
  tools: Vec<CodexDynamicTool>,
}

impl Store {
  pub(super) fn new(directory: PathBuf, profile_id: String) -> Self {
    Self {
      directory: directory.join("codex-app-tools"),
      profile_id,
    }
  }

  fn record_path(&self, native_id: &str) -> Result<PathBuf, String> {
    if native_id.is_empty()
      || native_id.len() > 512
      || native_id.trim() != native_id
      || native_id.chars().any(char::is_control)
    {
      return Err("Invalid native Codex tool authorization identity".into());
    }
    Ok(
      self
        .directory
        .join(format!("{:x}.json", Sha256::digest(native_id.as_bytes()))),
    )
  }

  pub(super) fn read(&self, native_id: &str) -> Result<Option<Authorization>, String> {
    let record = read_private_json::<Authorization>(&self.record_path(native_id)?, MAX_RECORD_BYTES)
      .map_err(|_| "Could not read private Codex app tool authorization")?;
    if let Some(record) = &record {
      record.check_owner(native_id, &self.profile_id)?;
    }
    Ok(record)
  }

  pub(super) fn save_initial(
    &self,
    native_id: &str,
    cwd: &Path,
    history: &Path,
    tools: Vec<CodexDynamicTool>,
  ) -> Result<(), String> {
    let path = self.record_path(native_id)?;
    let record = Authorization {
      version: VERSION,
      native_id: native_id.to_owned(),
      profile_id: self.profile_id.clone(),
      working_directory: canonical_directory(cwd)?,
      history_path: logical_history(history)?,
      tools,
    };
    record.check_owner(native_id, &self.profile_id)?;
    update_private_json(&path, MAX_RECORD_BYTES, |current: Option<Authorization>| {
      if let Some(current) = current {
        if current != record {
          return Err("This native Codex thread already has a different app tool authorization".into());
        }
        return Ok(current);
      }
      Ok(record)
    })
    .map(|_| ())
  }
}

impl Authorization {
  fn check_owner(&self, native_id: &str, profile_id: &str) -> Result<(), String> {
    if self.version != VERSION
      || self.native_id != native_id
      || self.profile_id != profile_id
      || !self.working_directory.is_absolute()
      || !self.history_path.is_absolute()
      || self.tools.is_empty()
    {
      return Err("The saved app tool authorization does not match this Codex thread and runtime profile".into());
    }
    validate_codex_dynamic_tools(&self.tools).map_err(|_| "The saved Codex app tool authorization is invalid".into())
  }

  pub(super) fn tools_for(&self, cwd: &Path, history: &Path) -> Result<&[CodexDynamicTool], String> {
    if canonical_directory(cwd)? != self.working_directory || logical_history(history)? != self.history_path {
      return Err("The saved app tool authorization does not match this Codex session history".into());
    }
    Ok(&self.tools)
  }
}

fn canonical_directory(path: &Path) -> Result<PathBuf, String> {
  if !path.is_absolute() {
    return Err("Codex app tools require an absolute verified working directory".into());
  }
  path
    .canonicalize()
    .ok()
    .filter(|path| path.is_dir())
    .ok_or_else(|| "Could not verify the Codex app tool working directory".into())
}

fn logical_history(path: &Path) -> Result<PathBuf, String> {
  let invalid = || "Could not verify the Codex app tool history location".to_owned();
  if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
    return Err(invalid());
  }
  // Codex may defer creating the rollout until its first turn. Verify the
  // canonical location of the existing ancestor plus the reserved suffix.
  for ancestor in path.ancestors() {
    match ancestor.canonicalize() {
      Ok(canonical) => {
        let suffix = path.strip_prefix(ancestor).map_err(|_| invalid())?;
        let mut logical = if suffix.as_os_str().is_empty() {
          canonical
        } else if canonical.is_dir() {
          canonical.join(suffix)
        } else {
          return Err(invalid());
        };
        if logical.extension().is_some_and(|ext| ext == "zst") {
          logical.set_extension("");
        }
        if logical.extension().is_some_and(|ext| ext == "jsonl") {
          return Ok(logical);
        }
        return Err(invalid());
      }
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
      Err(_) => return Err(invalid()),
    }
  }
  Err(invalid())
}

#[cfg(test)]
mod tests {
  use super::*;

  fn tool() -> CodexDynamicTool {
    CodexDynamicTool {
      namespace: "fixture_app".into(),
      name: "inspect_item".into(),
      description: "Read a fixture item".into(),
      input_schema: serde_json::json!({"type": "object", "properties": {}, "additionalProperties": false}),
    }
  }

  #[test]
  fn codex_app_tool_authorization_uses_exact_history_working_directory_and_profile() {
    let private = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let store = Store::new(private.path().to_path_buf(), "managed-profile".into());
    let history = private.path().join("sessions/day/thread.jsonl");
    assert!(store.read("thread").unwrap().is_none());
    assert!(!private.path().join("codex-app-tools").exists());
    store
      .save_initial("thread", project.path(), &history, vec![tool()])
      .unwrap();
    assert!(
      !history.exists(),
      "authorizing the tool must not create the native rollout"
    );
    store
      .save_initial("thread", project.path(), &history, vec![tool()])
      .unwrap();

    let mut replaced = tool();
    replaced.description = "Use a different fixture handler".into();
    assert!(
      store
        .save_initial("thread", project.path(), &history, vec![replaced])
        .is_err()
    );
    assert!(
      Store::new(private.path().to_path_buf(), "another-profile".into())
        .read("thread")
        .is_err()
    );
    let record = Store::new(private.path().to_path_buf(), "managed-profile".into())
      .read("thread")
      .unwrap()
      .unwrap();
    std::fs::create_dir_all(history.parent().unwrap()).unwrap();
    let compressed = history.with_extension("jsonl.zst");
    std::fs::write(&compressed, []).unwrap();
    assert_eq!(record.tools_for(project.path(), &compressed).unwrap(), &[tool()]);
    assert!(record.tools_for(private.path(), &compressed).is_err());
    assert!(
      record
        .tools_for(project.path(), &compressed.with_file_name("copied-thread.jsonl.zst"))
        .is_err()
    );
    assert!(store.read("another-thread").unwrap().is_none());
  }
}
