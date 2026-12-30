use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tokn_session_core::Provider as Source;

const MAX_SESSION_KEY_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub struct SessionLocator {
  pub version: u8,
  pub provider: Source,
  pub session_id: String,
  pub source_path: PathBuf,
}

pub fn encode_session_key(locator: &SessionLocator) -> Result<String, String> {
  let bytes = serde_json::to_vec(locator).map_err(|error| format!("failed to encode session key: {error}"))?;
  if bytes.len() > MAX_SESSION_KEY_BYTES {
    return Err("session source identity is too large".to_string());
  }
  Ok(format!("session.v1.{}", hex_encode(&bytes)))
}

pub fn decode_session_key(key: &str) -> Result<SessionLocator, String> {
  let encoded = key
    .strip_prefix("session.v1.")
    .ok_or_else(|| "unsupported session key".to_string())?;
  let bytes = hex_decode(encoded)?;
  let locator: SessionLocator =
    serde_json::from_slice(&bytes).map_err(|_| "invalid session key payload".to_string())?;
  if locator.version != 1 || locator.session_id.is_empty() || locator.source_path.as_os_str().is_empty() {
    return Err("invalid session key payload".to_string());
  }
  Ok(locator)
}

pub fn hex_encode(bytes: &[u8]) -> String {
  const HEX: &[u8; 16] = b"0123456789abcdef";
  let mut encoded = String::with_capacity(bytes.len() * 2);
  for byte in bytes {
    encoded.push(HEX[(byte >> 4) as usize] as char);
    encoded.push(HEX[(byte & 0x0f) as usize] as char);
  }
  encoded
}

pub fn hex_decode(value: &str) -> Result<Vec<u8>, String> {
  if value.len() & 1 == 1 || value.len() / 2 > MAX_SESSION_KEY_BYTES {
    return Err("invalid session key encoding".to_string());
  }
  value
    .as_bytes()
    .as_chunks::<2>()
    .0
    .iter()
    .map(|pair| {
      let high = hex_nibble(pair[0]).ok_or_else(|| "invalid session key encoding".to_string())?;
      let low = hex_nibble(pair[1]).ok_or_else(|| "invalid session key encoding".to_string())?;
      Ok(high << 4 | low)
    })
    .collect()
}

fn hex_nibble(value: u8) -> Option<u8> {
  match value {
    b'0'..=b'9' => Some(value - b'0'),
    b'a'..=b'f' => Some(value - b'a' + 10),
    b'A'..=b'F' => Some(value - b'A' + 10),
    _ => None,
  }
}
