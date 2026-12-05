//! Private configuration for the next cold activation of a local ZCode session.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use tokn_interaction_core::{ErrorKind, InteractionError, McpServer, validate_zcode_mcp_servers};
use tokn_session_storage::{read_private_json, update_private_json};

const MAX_BYTES: u64 = 1024 * 1024;
const VERSION: u8 = 1;

#[derive(Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Identity {
  native_id: String,
  database: PathBuf,
  directory: PathBuf,
}

impl Identity {
  pub(crate) fn verified(native_id: &str, database: &Path, directory: &Path) -> Result<Self, InteractionError> {
    if native_id.is_empty()
      || native_id.len() > 1024
      || native_id.chars().any(char::is_control)
      || !database.is_absolute()
      || !directory.is_absolute()
    {
      return Err(unavailable());
    }
    let database = database.canonicalize().map_err(|_| unavailable())?;
    let directory = directory.canonicalize().map_err(|_| unavailable())?;
    if database.to_str().is_none() || !database.is_file() || directory.to_str().is_none() || !directory.is_dir() {
      return Err(unavailable());
    }
    Ok(Self {
      native_id: native_id.into(),
      database,
      directory,
    })
  }

  pub(crate) fn verify_database(&self, expected: &Path) -> Result<(), InteractionError> {
    if !expected.canonicalize().is_ok_and(|expected| expected == self.database) {
      return Err(InteractionError::new(
        ErrorKind::StaleTarget,
        "The selected ZCode session uses a different history database",
      ));
    }
    Ok(())
  }

  pub(super) fn verify_directory(&self, expected: &Path) -> Result<(), InteractionError> {
    if !expected.canonicalize().is_ok_and(|expected| expected == self.directory) {
      return Err(InteractionError::new(
        ErrorKind::StaleTarget,
        "The ZCode runtime uses a different working directory",
      ));
    }
    Ok(())
  }

  fn record_path(&self, storage: &Path) -> Result<PathBuf, InteractionError> {
    // Keep the working directory in the verified record, so moving a native
    // session to a different folder cannot silently drop its previous override.
    let identity = serde_json::to_vec(&(&self.native_id, &self.database)).map_err(|_| unavailable())?;
    let digest = Sha256::digest(identity);
    Ok(storage.join("zcode-session-mcp").join(format!("{digest:x}.json")))
  }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Config {
  version: u8,
  identity: Identity,
  revision: u64,
  servers: Vec<McpServer>,
}

impl Config {
  fn verify(&self, identity: &Identity) -> Result<(), String> {
    if self.version != VERSION || &self.identity != identity || self.revision == 0 && self.servers.is_empty() {
      return Err("Invalid saved ZCode session MCP configuration".into());
    }
    validate_zcode_mcp_servers(&self.servers).map_err(|_| "Invalid saved ZCode session MCP servers".into())
  }
}

fn unavailable() -> InteractionError {
  InteractionError::unavailable("The private ZCode MCP configuration is unavailable")
}

fn read(storage: &Path, identity: &Identity) -> Result<Option<Config>, InteractionError> {
  let config = read_private_json::<Config>(&identity.record_path(storage)?, MAX_BYTES).map_err(|_| unavailable())?;
  if let Some(config) = &config {
    config.verify(identity).map_err(|_| unavailable())?;
  }
  Ok(config)
}

pub(super) fn load(storage: &Path, identity: &Identity) -> Result<Vec<McpServer>, InteractionError> {
  Ok(read(storage, identity)?.map_or_else(Vec::new, |config| config.servers))
}

pub(crate) fn status(storage: &Path, identity: &Identity) -> Result<(u64, usize), InteractionError> {
  Ok(read(storage, identity)?.map_or((0, 0), |config| (config.revision, config.servers.len())))
}

/// Read settings only at the session's exact saved revision.
pub(crate) fn at_revision(
  storage: &Path,
  identity: &Identity,
  expected: u64,
) -> Result<Vec<McpServer>, InteractionError> {
  let config = read(storage, identity)?
    .filter(|config| config.revision == expected)
    .ok_or_else(|| {
      InteractionError::new(
        ErrorKind::Conflict,
        "The saved ZCode MCP revision is unavailable or changed. Refresh its configuration before applying.",
      )
    })?;
  Ok(config.servers)
}

pub(crate) fn compare(
  storage: &Path,
  identity: &Identity,
  servers: &[McpServer],
) -> Result<(u64, bool), InteractionError> {
  validate_zcode_mcp_servers(servers)?;
  Ok(read(storage, identity)?.map_or((0, false), |config| (config.revision, config.servers == servers)))
}

/// Record explicit startup intent before invoking the native create RPC.
pub(super) fn save_initial(
  storage: &Path,
  identity: Identity,
  servers: Vec<McpServer>,
) -> Result<(), InteractionError> {
  validate_zcode_mcp_servers(&servers)?;
  if servers.is_empty() {
    return Err(InteractionError::invalid(
      "Initial ZCode MCP replacement requires at least one server",
    ));
  }
  update_private_json::<Config>(&identity.record_path(storage)?, MAX_BYTES, |existing| {
    if let Some(config) = existing {
      config.verify(&identity)?;
      if config.revision != 0 || config.servers != servers {
        return Err("The saved ZCode MCP configuration differs from the original launch".into());
      }
      return Ok(config);
    }
    Ok(Config {
      version: VERSION,
      identity,
      revision: 0,
      servers,
    })
  })
  .map(|_| ())
  .map_err(|_| unavailable())
}

/// Set the next-activation override. An empty list restores native inheritance.
pub(crate) fn set(
  storage: &Path,
  identity: Identity,
  expected_revision: u64,
  servers: Vec<McpServer>,
) -> Result<(u64, usize), InteractionError> {
  validate_zcode_mcp_servers(&servers)?;
  let mut conflict = false;
  let result = update_private_json::<Config>(&identity.record_path(storage)?, MAX_BYTES, |existing| {
    if let Some(config) = &existing {
      config.verify(&identity)?;
    }
    let revision = existing.as_ref().map_or(0, |config| config.revision);
    if revision != expected_revision {
      conflict = true;
      return Err("The saved ZCode MCP configuration revision changed".into());
    }
    if let Some(config) = existing
      && config.servers == servers
    {
      return Ok(config);
    }
    Ok(Config {
      version: VERSION,
      identity,
      revision: revision
        .checked_add(1)
        .ok_or("ZCode MCP configuration revision exhausted")?,
      servers,
    })
  });
  if conflict {
    return Err(InteractionError::new(
      ErrorKind::Conflict,
      "The saved ZCode MCP configuration changed. Refresh it before saving new settings.",
    ));
  }
  let config = result.map_err(|_| {
    InteractionError::uncertain(
      "Could not confirm the saved ZCode MCP settings. Recheck the configuration before retrying.",
    )
  })?;
  Ok((config.revision, config.servers.len()))
}

#[cfg(test)]
mod tests {
  use super::*;
  use tokn_interaction_core::McpTransport;

  #[test]
  fn revisioned_replacement_and_clear_retain_exact_evidence() {
    let fixture = tempfile::tempdir().unwrap();
    let database = fixture.path().join("history.sqlite");
    std::fs::write(&database, []).unwrap();
    let storage = fixture.path().join("private");
    let identity = || Identity::verified("sess_fixture", &database, fixture.path()).unwrap();
    let original = McpServer::stdio("lookup", std::env::current_exe().unwrap());
    let mut changed = original.clone();
    if let McpTransport::Stdio { args, env, .. } = &mut changed.transport {
      args.push("test_argument".into());
      env.insert("FIXTURE_ENV".into(), "test secret".into());
    }

    assert_eq!(status(&storage, &identity()).unwrap(), (0, 0));
    assert_eq!(compare(&storage, &identity(), &[]).unwrap(), (0, false));
    assert_eq!(
      at_revision(&storage, &identity(), 0).unwrap_err().kind,
      ErrorKind::Conflict
    );
    assert!(!storage.exists());
    save_initial(&storage, identity(), vec![original.clone()]).unwrap();
    assert_eq!(status(&storage, &identity()).unwrap(), (0, 1));
    assert_eq!(
      compare(&storage, &identity(), std::slice::from_ref(&original)).unwrap(),
      (0, true)
    );
    assert_eq!(
      compare(&storage, &identity(), std::slice::from_ref(&changed)).unwrap(),
      (0, false)
    );
    assert_eq!(set(&storage, identity(), 0, vec![changed.clone()]).unwrap(), (1, 1));
    assert_eq!(load(&storage, &identity()).unwrap(), [changed.clone()]);
    assert_eq!(
      at_revision(&storage, &identity(), 0).unwrap_err().kind,
      ErrorKind::Conflict
    );
    assert_eq!(at_revision(&storage, &identity(), 1).unwrap(), [changed.clone()]);
    assert_eq!(
      set(&storage, identity(), 0, vec![changed]).unwrap_err().kind,
      ErrorKind::Conflict
    );
    assert!(save_initial(&storage, identity(), vec![original]).is_err());
    assert_eq!(set(&storage, identity(), 1, Vec::new()).unwrap(), (2, 0));
    assert!(load(&storage, &identity()).unwrap().is_empty());
    assert!(at_revision(&storage, &identity(), 2).unwrap().is_empty());
    assert_eq!(compare(&storage, &identity(), &[]).unwrap(), (2, true));
  }

  #[test]
  fn exact_native_id_database_and_working_directory_scope_the_saved_policy() {
    let fixture = tempfile::tempdir().unwrap();
    let storage = fixture.path().join("private");
    let database = fixture.path().join("history.sqlite");
    let other_database = fixture.path().join("alternate.sqlite");
    let other_cwd = fixture.path().join("other");
    std::fs::write(&database, []).unwrap();
    std::fs::write(&other_database, []).unwrap();
    std::fs::create_dir(&other_cwd).unwrap();
    let identity = || Identity::verified("sess_fixture", &database, fixture.path()).unwrap();
    save_initial(
      &storage,
      identity(),
      vec![McpServer::stdio("lookup", std::env::current_exe().unwrap())],
    )
    .unwrap();
    let record = identity().record_path(&storage).unwrap();
    for unrelated in [
      Identity::verified("sess_other", &database, fixture.path()).unwrap(),
      Identity::verified("sess_fixture", &other_database, fixture.path()).unwrap(),
    ] {
      let other_record = unrelated.record_path(&storage).unwrap();
      assert_ne!(other_record, record);
      assert_eq!(status(&storage, &unrelated).unwrap(), (0, 0));
    }
    let moved = Identity::verified("sess_fixture", &database, &other_cwd).unwrap();
    assert_eq!(moved.record_path(&storage).unwrap(), record);
    assert_eq!(load(&storage, &moved).unwrap_err().kind, ErrorKind::Unavailable);
    assert_eq!(
      identity().verify_database(&other_database).unwrap_err().kind,
      ErrorKind::StaleTarget
    );
    assert_eq!(
      identity().verify_directory(&other_cwd).unwrap_err().kind,
      ErrorKind::StaleTarget
    );
    let unrelated = Identity::verified("sess_other", &database, fixture.path()).unwrap();
    std::fs::rename(&record, unrelated.record_path(&storage).unwrap()).unwrap();
    assert_eq!(status(&storage, &unrelated).unwrap_err().kind, ErrorKind::Unavailable);
  }
}
