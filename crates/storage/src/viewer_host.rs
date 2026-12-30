//! Private same-user discovery of a running viewer supervisor.
use crate::{SessionPaths, private, read_private_json, update_private_json};
use serde::{Deserialize, Serialize};
use std::{
  fs::{self, File, TryLockError},
  io,
  path::{Path, PathBuf},
};

pub const BOOTSTRAP_VERSION: u8 = 1;
pub const VIEWER_PROTOCOL_VERSION: u32 = 10;
pub const MAX_ENDPOINT_BYTES: u64 = 1024;
const ENDPOINT_FILE: &str = "viewer-host.json";
const OWNER_LOCK: &str = "viewer-host-owner.lock";
const STARTUP_LOCK: &str = "viewer-host-startup.lock";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ViewerHostEndpoint {
  pub version: u8,
  pub port: u16,
  pub token: String,
  pub instance_id: String,
}

/// Stable identity fields in the private viewer's authenticated health reply.
#[derive(Deserialize)]
pub struct ViewerHostHealth {
  pub version: u32,
  pub instance_id: String,
}

impl ViewerHostEndpoint {
  pub fn validate(&self) -> Result<(), String> {
    if self.version != BOOTSTRAP_VERSION
      || self.port == 0
      || self.token.len() != 43
      || !self
        .token
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
      || self.instance_id.len() != 36
      || !self.instance_id.bytes().enumerate().all(|(i, byte)| {
        if matches!(i, 8 | 13 | 18 | 23) {
          byte == b'-'
        } else {
          byte.is_ascii_hexdigit()
        }
      })
    {
      return Err("Invalid private Tokn viewer host registration".into());
    }
    Ok(())
  }
}

pub fn read(paths: &SessionPaths) -> Result<Option<ViewerHostEndpoint>, String> {
  let path = paths.viewer_dir().join(ENDPOINT_FILE);
  let endpoint = match read_private_json::<ViewerHostEndpoint>(&path, MAX_ENDPOINT_BYTES) {
    // Shutdown can unlink the descriptor between open and validation.
    Err(_) if private::metadata(&path)?.is_none() => None,
    result => result?,
  };
  if let Some(endpoint) = &endpoint {
    endpoint.validate()?;
  }
  Ok(endpoint)
}

fn try_lock(paths: &SessionPaths, name: &str) -> Result<Option<ViewerHostLock>, String> {
  let directory = paths.viewer_dir();
  private::private_directory(&directory)?;
  let file = private::open_private(&directory.join(name), true)?.ok_or("Could not open viewer host lock")?;
  match file.try_lock() {
    Ok(()) => Ok(Some(ViewerHostLock(file))),
    Err(TryLockError::WouldBlock) => Ok(None),
    Err(TryLockError::Error(error)) => Err(format!("Could not acquire viewer host lock ({error})")),
  }
}

pub struct ViewerHostLock(File);

impl Drop for ViewerHostLock {
  fn drop(&mut self) {
    // Child creation can briefly inherit a descriptor from this process.
    let _ = self.0.unlock();
  }
}

pub fn try_start(paths: &SessionPaths) -> Result<Option<ViewerHostLock>, String> {
  try_lock(paths, STARTUP_LOCK)
}

pub fn owner_active(paths: &SessionPaths) -> Result<bool, String> {
  Ok(try_lock(paths, OWNER_LOCK)?.is_none())
}

/// Hold until the supervisor has stopped its workers and connections.
pub struct ViewerHostOwner {
  endpoint_path: PathBuf,
  _lease: ViewerHostLock,
}

impl ViewerHostOwner {
  pub fn try_claim(paths: &SessionPaths) -> Result<Option<Self>, String> {
    let Some(lease) = try_lock(paths, OWNER_LOCK)? else {
      return Ok(None);
    };
    let endpoint_path = paths.viewer_dir().join(ENDPOINT_FILE);
    remove_endpoint(&endpoint_path)?;
    Ok(Some(Self {
      endpoint_path,
      _lease: lease,
    }))
  }

  pub fn publish(&self, endpoint: &ViewerHostEndpoint) -> Result<(), String> {
    endpoint.validate()?;
    let value = serde_json::to_value(endpoint).map_err(|error| error.to_string())?;
    update_private_json(&self.endpoint_path, MAX_ENDPOINT_BYTES, |_| Ok(value))?;
    Ok(())
  }

  pub fn withdraw(&self) {
    let _ = remove_endpoint(&self.endpoint_path);
  }
}

fn remove_endpoint(path: &Path) -> Result<(), String> {
  match fs::remove_file(path) {
    Ok(()) => Ok(()),
    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
    Err(error) => Err(format!("Could not remove stale viewer host registration ({error})")),
  }
}

impl Drop for ViewerHostOwner {
  fn drop(&mut self) {
    self.withdraw();
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn endpoint(port: u16) -> ViewerHostEndpoint {
    ViewerHostEndpoint {
      version: BOOTSTRAP_VERSION,
      port,
      token: "x".repeat(43),
      instance_id: "9e7a30aa-62cc-4f6f-91d8-7bf0d66efe36".into(),
    }
  }

  #[test]
  fn claiming_owner_discards_stale_endpoint_and_preserves_exclusivity() {
    let directory = tempfile::tempdir().unwrap();
    let paths = SessionPaths::from_home(directory.path());
    let path = paths.viewer_dir().join(ENDPOINT_FILE);
    update_private_json(&path, MAX_ENDPOINT_BYTES, |_| {
      Ok(serde_json::to_value(endpoint(30000)).unwrap())
    })
    .unwrap();
    assert!(!owner_active(&paths).unwrap());
    let owner = ViewerHostOwner::try_claim(&paths).unwrap().unwrap();
    assert!(read(&paths).unwrap().is_none());
    assert!(owner_active(&paths).unwrap());
    assert!(ViewerHostOwner::try_claim(&paths).unwrap().is_none());
    owner.publish(&endpoint(30001)).unwrap();
    assert_eq!(read(&paths).unwrap().unwrap().port, 30001);
    owner.withdraw();
    assert!(owner_active(&paths).unwrap());
    assert!(read(&paths).unwrap().is_none());
    drop(owner);
    assert!(!owner_active(&paths).unwrap());
  }

  #[test]
  fn startup_and_ownership_leases_are_independent() {
    let directory = tempfile::tempdir().unwrap();
    let paths = SessionPaths::from_home(directory.path());
    let start = try_start(&paths).unwrap().unwrap();
    assert!(try_start(&paths).unwrap().is_none());
    let owner = ViewerHostOwner::try_claim(&paths).unwrap().unwrap();
    drop(start);
    assert!(try_start(&paths).unwrap().is_some());
    assert!(ViewerHostOwner::try_claim(&paths).unwrap().is_none());
    owner.publish(&endpoint(30000)).unwrap();
    drop(owner);
    assert!(read(&paths).unwrap().is_none());
  }
}
