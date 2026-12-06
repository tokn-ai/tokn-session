//! Public live interaction views. Native callback envelopes stay with their adapter.
use serde::{Deserialize, Serialize};
use tokn_interaction_core::{InteractionKind, QuestionItem, mcp_forms::McpForm, runtime::RuntimeRecovery};

pub use tokn_interaction_core::{InteractionResponse, PermissionDecision};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionInteractionsRequest {
  pub session_key: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SessionInteraction {
  pub interaction_id: String,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub child_session_id: Option<String>,
  pub kind: InteractionKind,
  pub title: String,
  pub details: Option<String>,
  pub questions: Vec<QuestionItem>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub mcp_form: Option<McpForm>,
  pub permission_decisions: Vec<PermissionDecision>,
  pub response_pending: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SessionInteractions {
  pub session_key: String,
  pub runtime_id: Option<String>,
  pub instance_id: Option<String>,
  pub interactions: Vec<SessionInteraction>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub runtime_recovery: Option<RuntimeRecovery>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RespondSessionInteractionRequest {
  pub session_key: String,
  pub request_id: String,
  pub runtime_id: String,
  pub instance_id: String,
  pub interaction_id: String,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub child_session_id: Option<String>,
  pub response: InteractionResponse,
}
