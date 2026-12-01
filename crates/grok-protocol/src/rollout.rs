//! Stored Grok Build summaries and update envelopes.

use serde::Deserialize;
use serde_json::Value;

#[derive(Clone, Debug, Deserialize)]
pub struct Summary {
  pub info: Info,
  pub created_at: String,
  pub updated_at: String,
  #[serde(default)]
  pub generated_title: Option<String>,
  #[serde(default)]
  pub session_summary: String,
  #[serde(default)]
  pub parent_session_id: Option<String>,
  #[serde(default)]
  pub session_kind: Option<String>,
  #[serde(default)]
  pub num_messages: usize,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Info {
  pub id: String,
  pub cwd: String,
}

/// Update parameters are found inside live-style envelopes and may also be
/// stored directly as the record itself.
pub fn params(row: &Value) -> &Value {
  row.get("params").unwrap_or(row)
}

pub fn update(row: &Value) -> &Value {
  &params(row)["update"]
}

pub fn tag(row: &Value) -> Option<&str> {
  update(row)["sessionUpdate"].as_str()
}

pub fn is_provider_update(row: &Value) -> bool {
  row["method"] == crate::acp::UPDATE_METHOD
}
