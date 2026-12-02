//! Same-user discovery for the daemon's private agent runtime API.
use crate::{SessionPaths, read_private_json, try_acquire_private_lock, update_private_json};
use serde::{Deserialize, Serialize};
use std::{
  fs::{self, File},
  path::PathBuf,
};

const VERSION: u8 = 2;
const MAX_BYTES: u64 = 1024;
const ENDPOINT_FILE: &str = "daemon-control.json";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeControlEndpoint {
  version: u8,
  pub port: u16,
  pub pid: u32,
  pub token: String,
}

impl RuntimeControlEndpoint {
  fn validate(&self) -> Result<(), String> {
    if self.version != VERSION
      || self.pid == 0
      || self.port == 0
      || self.token.len() != 43
      || !self
        .token
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
      return Err("Invalid daemon runtime control registration".into());
    }
    Ok(())
  }
}

/// Read the current daemon registration. A crash can leave an unreachable
/// entry until the next daemon process acquires the owner lock and replaces it.
pub fn read() -> Result<Option<RuntimeControlEndpoint>, String> {
  read_from(&SessionPaths::discover()?)
}

pub fn read_from(paths: &SessionPaths) -> Result<Option<RuntimeControlEndpoint>, String> {
  let endpoint = read_private_json::<RuntimeControlEndpoint>(&paths.viewer_dir().join(ENDPOINT_FILE), MAX_BYTES)?;
  if let Some(endpoint) = &endpoint {
    endpoint.validate()?;
  }
  Ok(endpoint)
}

/// Keep the published endpoint exclusive to its owning daemon process.
pub struct RuntimeControlOwner {
  path: PathBuf,
  owner: File,
}

pub struct RuntimeControlRegistration {
  path: PathBuf,
  owner: File,
}

impl RuntimeControlOwner {
  /// Acquire before initializing any service or starting native processes. This
  /// is also the old Desktop owner lock, so an older live host fences migration.
  pub fn acquire(paths: &SessionPaths) -> Result<Self, String> {
    Self::try_acquire(paths)?.ok_or_else(|| "Another Tokn daemon or an older Desktop owns the runtime registry".into())
  }

  pub fn try_acquire(paths: &SessionPaths) -> Result<Option<Self>, String> {
    let directory = paths.viewer_dir();
    Ok(
      try_acquire_private_lock(&directory.join("runtime-control-owner.lock"))?.map(|owner| Self {
        path: directory.join(ENDPOINT_FILE),
        owner,
      }),
    )
  }

  pub fn publish(self, port: u16, token: String) -> Result<RuntimeControlRegistration, String> {
    let endpoint = RuntimeControlEndpoint {
      version: VERSION,
      pid: std::process::id(),
      port,
      token,
    };
    endpoint.validate()?;
    let Self { path, owner } = self;
    let value = serde_json::to_value(endpoint).map_err(|error| error.to_string())?;
    update_private_json(&path, MAX_BYTES, |_| Ok(value))?;
    Ok(RuntimeControlRegistration { path, owner })
  }
}

impl Drop for RuntimeControlRegistration {
  fn drop(&mut self) {
    let _ = fs::remove_file(&self.path);
    // An inherited descriptor in a child must not keep ownership after exit.
    let _ = self.owner.unlock();
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn only_the_owner_can_advertise_and_drop_unpublishes() {
    let home = tempfile::tempdir().unwrap();
    let paths = SessionPaths::from_home(home.path());
    assert!(read_from(&paths).unwrap().is_none());
    assert!(!paths.viewer_dir().exists());
    let first = RuntimeControlOwner::acquire(&paths)
      .and_then(|owner| owner.publish(34000, "x".repeat(43)))
      .unwrap();
    assert!(
      RuntimeControlOwner::acquire(&paths)
        .and_then(|owner| owner.publish(34001, "y".repeat(43)))
        .is_err()
    );
    assert_eq!(read_from(&paths).unwrap().unwrap().port, 34000);
    drop(first);
    assert!(read_from(&paths).unwrap().is_none());
    let _second = RuntimeControlOwner::acquire(&paths)
      .and_then(|owner| owner.publish(34001, "y".repeat(43)))
      .unwrap();
    assert_eq!(read_from(&paths).unwrap().unwrap().port, 34001);
  }

  #[test]
  fn replaces_a_stale_entry_and_rejects_invalid_ports_and_secrets() {
    let home = tempfile::tempdir().unwrap();
    let paths = SessionPaths::from_home(home.path());
    let path = paths.viewer_dir().join(ENDPOINT_FILE);
    update_private_json(&path, MAX_BYTES, |_: Option<serde_json::Value>| {
      Ok(serde_json::json!({"version": VERSION, "port": 0, "token": "invalid"}))
    })
    .unwrap();
    assert!(read_from(&paths).is_err());
    let _registration = RuntimeControlOwner::acquire(&paths)
      .and_then(|owner| owner.publish(34000, "z".repeat(43)))
      .unwrap();
    assert_eq!(read_from(&paths).unwrap().unwrap().token, "z".repeat(43));
  }
}
