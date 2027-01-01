//! Connector configuration and independent local runtime policy.
use serde::{Deserialize, Serialize};
use std::path::Path;
pub(crate) use tokn_hub_remote::persistence::{lock, lock_held};
use tokn_hub_remote::persistence::{read_required, write_atomic};
pub use tokn_hub_remote::{
  persistence::{read_optional, save_configuration},
  store::{ClientStore, SavedHost, canonical_hub, validate_uuid},
};

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostProfile {
  pub version: u8,
  pub host_id: String,
  pub hub_url: String,
  pub name: String,
  pub viewer_url: String,
  pub allow_control: bool,
  pub insecure_loopback: bool,
  /// Optional STUN services for direct WebRTC candidate discovery.
  #[serde(default)]
  pub ice_servers: Vec<String>,
}

impl HostProfile {
  pub fn load(path: &Path) -> Result<Option<Self>, String> {
    let value = read_optional::<Self>(path)?;
    if let Some(value) = &value {
      validate_uuid(&value.host_id)?;
      tokn_hub_transport::validate_stun_urls(&value.ice_servers)?;
      if value.version != 2 {
        return Err("Unsupported host configuration version".into());
      }
    }
    Ok(value)
  }

  pub fn save(&self, path: &Path) -> Result<(), String> {
    validate_uuid(&self.host_id)?;
    tokn_hub_transport::validate_stun_urls(&self.ice_servers)?;
    let _lock = lock(path)?;
    if let Some(previous) = Self::load(path)? {
      if previous.host_id != self.host_id {
        return Err("Cannot replace the saved host identity".into());
      }
    }
    write_atomic(path, self)
  }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HostAccess {
  version: u8,
  runtime_management: bool,
}

fn host_access(path: &Path) -> Result<HostAccess, String> {
  let state: HostAccess = read_required(path)?;
  if state.version != 3 {
    return Err("Unsupported host access file. Enroll this machine with a fresh Hub profile.".into());
  }
  Ok(state)
}

pub fn initialize_host_access(path: &Path) -> Result<(), String> {
  let _lock = lock(path)?;
  if read_optional::<serde_json::Value>(path)?.is_some() {
    return Err("Host access is already configured".into());
  }
  write_atomic(
    path,
    &HostAccess {
      version: 3,
      runtime_management: false,
    },
  )
}

pub fn runtime_management_enabled(path: &Path) -> Result<bool, String> {
  Ok(host_access(path)?.runtime_management)
}

/// This setting is provisioned on the host only. Existing connector requests
/// re-read it, so revocation takes effect without reconnecting or restarting.
pub fn set_runtime_management_enabled(path: &Path, enabled: bool) -> Result<(), String> {
  let _lock = lock(path)?;
  let mut state = host_access(path)?;
  state.runtime_management = enabled;
  write_atomic(path, &state)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn runtime_management_requires_an_explicit_local_opt_in() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("host-access.json");
    assert!(runtime_management_enabled(&path).is_err());
    initialize_host_access(&path).unwrap();
    assert!(!runtime_management_enabled(&path).unwrap());
    set_runtime_management_enabled(&path, true).unwrap();
    assert!(initialize_host_access(&path).is_err());
    assert!(runtime_management_enabled(&path).unwrap());
    set_runtime_management_enabled(&path, false).unwrap();
    assert!(!runtime_management_enabled(&path).unwrap());
    let json: serde_json::Value = read_required(&path).unwrap();
    assert_eq!(json, serde_json::json!({"version":3,"runtime_management":false}));
  }

  #[test]
  fn retired_pairing_files_never_grant_access_or_get_rewritten() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("host-access.json");
    let old = serde_json::json!({"version":2,"devices":{},"runtime_management":true});
    write_atomic(&path, &old).unwrap();
    assert!(runtime_management_enabled(&path).is_err());
    assert!(set_runtime_management_enabled(&path, true).is_err());
    assert_eq!(read_required::<serde_json::Value>(&path).unwrap(), old);
  }
}
