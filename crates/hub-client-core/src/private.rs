//! Owner-managed Hub directory. The Hub approves devices and vouches
//! for initial machine pins. Clients must preserve pins across directory updates.
use crate::{
  address::{parse_machine_address, validate_machine_name},
  protocol::valid_host_uuid,
  secure::decode_noise_public_key,
};
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

pub const NATIVE_PATH: &str = "/hub/v1/private/native";
pub const MAX_MACHINES: usize = 64;
pub const MAX_MACHINE_PINS: usize = MAX_MACHINES + 1024;
pub const MAX_GRANTS: usize = 512;
pub const MAX_RESPONSE: usize = 96 * 1024;

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DeviceGrant {
  pub public_key: String,
  pub expires_at: u64,
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Machine {
  pub host_id: String,
  pub host_public_key: String,
  pub machine_address: String,
  pub name: String,
}

#[derive(Serialize, Deserialize)]
pub struct Roster {
  pub device_id: String,
  pub device_name: String,
  pub machines: Vec<Machine>,
}

impl Roster {
  pub fn validate(&self) -> Result<(), String> {
    if !valid_host_uuid(&self.device_id) || self.machines.len() > MAX_MACHINES {
      return Err("Invalid private Hub directory".into());
    }
    validate_machine_name(&self.device_name)?;
    let mut ids = std::collections::BTreeSet::new();
    let mut names = std::collections::BTreeSet::new();
    for machine in &self.machines {
      if !valid_host_uuid(&machine.host_id)
        || !ids.insert(&machine.host_id)
        || !names.insert(&machine.machine_address)
        || parse_machine_address(&machine.machine_address).is_err()
      {
        return Err("Invalid private Hub machine".into());
      }
      validate_machine_name(&machine.name)?;
      decode_noise_public_key(&machine.host_public_key)?;
    }
    Ok(())
  }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceRequest {
  pub public_key: String,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub code: Option<String>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub name: Option<String>,
}

impl Drop for DeviceRequest {
  fn drop(&mut self) {
    self.code.zeroize();
  }
}

/// The native bridge consumes the token before returning a roster to the UI.
#[derive(Deserialize, Serialize)]
pub struct NativeReply {
  pub roster: Roster,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub token: Option<String>,
}

/// A missing roster means this device needs approval.
#[derive(Serialize)]
pub struct Access {
  pub roster: Option<Roster>,
}
