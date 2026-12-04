//! Private configuration applied on new attachment of one native Grok session.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use tokn_interaction_core::{ErrorKind, InteractionError, McpServer, validate_mcp_servers};
use tokn_session_storage::{read_private_json, update_private_json};

const MAX_BYTES: u64 = 512 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Config {
  version: u8,
  native_id: String,
  history_path: PathBuf,
  #[serde(default)]
  revision: u64,
  servers: Vec<McpServer>,
}

pub(crate) fn directory(daemon_directory: &Path) -> PathBuf {
  daemon_directory.join("grok-session-mcp")
}

fn record_path(directory: &Path, native_id: &str) -> PathBuf {
  let digest = Sha256::digest(native_id.as_bytes());
  directory.join(format!("{digest:x}.json"))
}

impl Config {
  fn verify(&self, native_id: &str, history_path: &Path) -> Result<(), String> {
    if self.version != 1
      || self.native_id != native_id
      || self.history_path != history_path
      || (self.revision == 0 && self.servers.is_empty())
    {
      return Err("The private MCP configuration belongs to a different Grok session or format".into());
    }
    validate_mcp_servers(&self.servers).map_err(|error| error.message)
  }
}

pub(super) fn save(
  directory: &Path,
  native_id: &str,
  history_path: &Path,
  servers: Vec<McpServer>,
) -> Result<(), String> {
  update_private_json::<Config>(&record_path(directory, native_id), MAX_BYTES, |existing| {
    if let Some(current) = existing {
      current.verify(native_id, history_path)?;
      if current.revision != 0 || current.servers != servers {
        return Err("The Grok session already has a different private MCP launch configuration".into());
      }
      return Ok(current);
    }
    let config = Config {
      version: 1,
      native_id: native_id.to_owned(),
      history_path: history_path.to_owned(),
      revision: 0,
      servers,
    };
    config.verify(native_id, history_path)?;
    Ok(config)
  })
  .map(|_| ())
}

pub(super) fn load(directory: &Path, native_id: &str, history_path: &Path) -> Result<Option<Vec<McpServer>>, String> {
  let Some(config) = read_private_json::<Config>(&record_path(directory, native_id), MAX_BYTES)? else {
    return Ok(None);
  };
  config.verify(native_id, history_path)?;
  Ok(Some(config.servers))
}

pub(crate) fn status(directory: &Path, native_id: &str, history_path: &Path) -> Result<(u64, usize), InteractionError> {
  let current = read_private_json::<Config>(&record_path(directory, native_id), MAX_BYTES)
    .map_err(|_| InteractionError::unavailable("The private Grok MCP configuration is unavailable"))?;
  let Some(current) = current else {
    return Ok((0, 0));
  };
  current
    .verify(native_id, history_path)
    .map_err(InteractionError::unavailable)?;
  Ok((current.revision, current.servers.len()))
}

pub(crate) fn set(
  directory: &Path,
  native_id: &str,
  history_path: &Path,
  expected_revision: u64,
  servers: Vec<McpServer>,
) -> Result<(u64, usize), InteractionError> {
  validate_mcp_servers(&servers)?;
  let mut conflict = false;
  let saved = update_private_json::<Config>(&record_path(directory, native_id), MAX_BYTES, |existing| {
    let revision = if let Some(current) = existing {
      current.verify(native_id, history_path)?;
      if current.servers == servers {
        // Retry after an ambiguous response only observes this exact value.
        return Ok(current);
      }
      current.revision
    } else {
      0
    };
    if revision != expected_revision {
      conflict = true;
      return Err("Grok MCP settings revision changed".into());
    }
    Ok(Config {
      version: 1,
      native_id: native_id.to_owned(),
      history_path: history_path.to_owned(),
      revision: revision.checked_add(1).ok_or("Grok MCP settings revision exhausted")?,
      servers,
    })
  });
  if conflict {
    return Err(InteractionError::new(
      ErrorKind::Conflict,
      "The saved Grok MCP configuration changed. Refresh before saving new settings.",
    ));
  }
  let config = saved.map_err(|_| {
    InteractionError::uncertain(
      "Could not confirm the saved Grok MCP settings. Recheck the configuration before retrying.",
    )
  })?;
  Ok((config.revision, config.servers.len()))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn an_existing_grok_binding_is_exact_and_immutable() {
    let temporary = tempfile::tempdir().unwrap();
    let directory = temporary.path().join("tools");
    let history = temporary.path().join("project/session/updates.jsonl");
    let servers = vec![McpServer::stdio("workspace", "fixture-tools")];
    assert_eq!(load(&directory, "session-1", &history).unwrap(), None);
    save(&directory, "session-1", &history, servers.clone()).unwrap();
    save(&directory, "session-1", &history, servers.clone()).unwrap();
    assert!(
      save(
        &directory,
        "session-1",
        &history,
        vec![McpServer::stdio("other", "fixture-tools")]
      )
      .is_err()
    );
    assert!(load(&directory, "session-1", &history.with_file_name("another.jsonl")).is_err());
    assert_eq!(load(&directory, "session-2", &history).unwrap(), None);
    assert_eq!(load(&directory, "session-1", &history).unwrap(), Some(servers));
  }

  #[test]
  fn next_attachment_configuration_migrates_original_files_and_clears_durably() {
    let temporary = tempfile::tempdir().unwrap();
    let directory = temporary.path().join("tools");
    let history = temporary.path().join("project/session/updates.jsonl");
    let id = "session-1";
    let old = vec![McpServer::http("workspace", "https://localhost/initial")];
    let legacy = serde_json::json!({"version":1,"native_id":id,"history_path":history,"servers":old});
    update_private_json(
      &record_path(&directory, id),
      MAX_BYTES,
      |_: Option<serde_json::Value>| Ok(legacy),
    )
    .unwrap();
    assert_eq!(status(&directory, id, &history).unwrap(), (0, 1));

    let new = vec![McpServer::http("workspace", "https://localhost/replacement")];
    assert_eq!(set(&directory, id, &history, 0, new.clone()).unwrap(), (1, 1));
    assert_eq!(set(&directory, id, &history, 0, new).unwrap(), (1, 1));
    assert_eq!(
      set(&directory, id, &history, 0, Vec::new()).unwrap_err().kind,
      ErrorKind::Conflict
    );
    assert_eq!(set(&directory, id, &history, 1, Vec::new()).unwrap(), (2, 0));
    assert_eq!(set(&directory, id, &history, 1, Vec::new()).unwrap(), (2, 0));
    assert_eq!(status(&directory, id, &history).unwrap(), (2, 0));
    assert_eq!(load(&directory, id, &history).unwrap(), Some(Vec::new()));
    let saved = std::fs::read_to_string(record_path(&directory, id)).unwrap();
    assert!(!saved.contains("localhost"));
    assert!(save(&directory, id, &history, old).is_err());
  }
}
