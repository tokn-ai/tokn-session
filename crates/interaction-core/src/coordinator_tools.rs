//! Private local endpoint for the tools of one daemon-owned coordinator.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt;

const RUNTIME_PROFILE_PREFIX: &[u8; 6] = b"swarm\0";
const MAX_CERTIFICATE_DER_BYTES: usize = 4096;

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CoordinatorToolEndpoint {
  pub port: u16,
  pub token: String,
  /// Public certificate used to authenticate the listener before sending a bearer token.
  pub certificate_der: Vec<u8>,
}

impl fmt::Debug for CoordinatorToolEndpoint {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter
      .debug_struct("CoordinatorToolEndpoint")
      .finish_non_exhaustive()
  }
}

impl CoordinatorToolEndpoint {
  pub fn validate(&self) -> Result<(), String> {
    if self.port == 0
      || self.token.len() != 64
      || !self.token.bytes().all(|byte| byte.is_ascii_hexdigit())
      || !(4..=MAX_CERTIFICATE_DER_BYTES).contains(&self.certificate_der.len())
      || self.certificate_der.first() != Some(&0x30)
    {
      return Err("Invalid coordinator tool endpoint".into());
    }
    Ok(())
  }

  /// The creation UUID, not the endpoint credential, names a dedicated runtime.
  pub fn runtime_profile_id(request_id: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(b"tokn-swarm-coordinator-runtime-v1:");
    hash.update(request_id.as_bytes());
    let digest = hash.finalize();
    let mut bytes: [u8; 16] = digest[..16].try_into().expect("16-byte UUID prefix");
    bytes[..RUNTIME_PROFILE_PREFIX.len()].copy_from_slice(RUNTIME_PROFILE_PREFIX);
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(bytes).to_string()
  }

  pub fn is_runtime_profile_id(id: &str) -> bool {
    uuid::Uuid::parse_str(id)
      .is_ok_and(|id| id.get_version_num() == 8 && id.as_bytes().starts_with(RUNTIME_PROFILE_PREFIX))
  }
}
