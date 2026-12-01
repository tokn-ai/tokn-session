//! Qoder-specific metadata and compatibility extensions to standard ACP.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokn_acp_protocol as standard;

pub const SET_MODEL_METHOD: &str = "session/set_model";

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetModelParams<'a> {
  pub session_id: &'a str,
  pub model_id: &'a str,
}

#[derive(Clone, Debug, Deserialize)]
pub struct SessionResult {
  #[serde(flatten)]
  pub standard: standard::SessionResult,
  #[serde(rename = "models")]
  legacy_models: Option<Value>,
}

impl SessionResult {
  /// Decode the legacy catalog on demand. The standard `configOptions` remain
  /// usable when a Qoder version supplies an incompatible legacy catalog.
  pub fn legacy_models(&self) -> Result<Option<LegacyModels>, serde_json::Error> {
    self.legacy_models.as_ref().map(LegacyModels::deserialize).transpose()
  }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyModels {
  pub current_model_id: String,
  pub available_models: Vec<LegacyModel>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyModel {
  pub model_id: String,
  pub name: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptResult {
  #[serde(flatten)]
  pub standard: standard::PromptResult,
  pub user_message_id: Option<String>,
}

pub fn tool_name(call: &standard::ToolCall) -> Option<&str> {
  call.meta.as_ref()?.get("qoder")?.get("toolName")?.as_str()
}
