//! Private launch configuration for one native Grok session. Live overrides
//! belong to the current runtime instance, while this config survives restart.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use tokn_interaction_core::{McpServer, validate_mcp_servers};
use tokn_session_storage::{read_private_json, update_private_json};

const MAX_BYTES: u64 = 512 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Config {
  version: u8,
  native_id: String,
  history_path: PathBuf,
  servers: Vec<McpServer>,
}

fn record_path(directory: &Path, native_id: &str) -> PathBuf {
  let digest = Sha256::digest(native_id.as_bytes());
  directory.join(format!("{digest:x}.json"))
}

impl Config {
  fn verify(&self, native_id: &str, history_path: &Path) -> Result<(), String> {
    if self.version != 1 || self.native_id != native_id || self.history_path != history_path || self.servers.is_empty()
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
      if current.servers != servers {
        return Err("The Grok session already has a different private MCP launch configuration".into());
      }
      return Ok(current);
    }
    let config = Config {
      version: 1,
      native_id: native_id.to_owned(),
      history_path: history_path.to_owned(),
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
}
