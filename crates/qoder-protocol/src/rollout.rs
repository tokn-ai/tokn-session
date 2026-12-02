//! Projections of native Qoder JSONL records.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The identity fields of a Qoder record. Transcripts have no dedicated header.
/// Decoding just this projection allows a stream reader to skip large messages.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Identity {
  #[serde(rename = "type")]
  pub kind: Option<String>,
  pub session_id: Option<String>,
  pub cwd: Option<String>,
  pub timestamp: Option<Value>,
  pub agent_id: Option<String>,
  pub is_sidechain: Option<bool>,
}

/// Get display text from either a string or mixed native content blocks.
pub fn text_content(value: &Value) -> Option<String> {
  if let Some(text) = value.as_str() {
    return Some(text.to_owned());
  }
  let blocks = value.as_array()?;
  let texts: Vec<_> = blocks
    .iter()
    .filter(|block| block["type"] == "text")
    .filter_map(|block| block["text"].as_str())
    .collect();
  (!texts.is_empty()).then(|| texts.join("\n"))
}
