//! Local project registration and viewer-owned session contracts.
use serde::{Deserialize, Serialize};
pub use tokn_codex_protocol::rpc::{CodexDynamicTool, validate_codex_dynamic_tools};
pub use tokn_interaction_core::managed_sessions::{
  ManagedSessionDialog, ManagedSessionDialogResponse, ManagedSessionRequest, ManagedSessionStatus,
};

/// An omitted provider preserves the original Pi creation command.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CreateProjectSessionRequest {
  pub request_id: String,
  pub project_id: String,
  pub prompt: String,
  #[serde(default)]
  pub image_ids: Vec<String>,
  #[serde(default = "default_creation_provider")]
  pub provider: tokn_interaction_core::Provider,
  pub runtime_profile_id: Option<String>,
  pub runtime_revision: Option<u64>,
  pub runtime_plan_id: Option<String>,
  pub model: Option<SessionCreationModelSelection>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub coordinator_tools: Option<tokn_interaction_core::CoordinatorToolEndpoint>,
}

/// Authenticated native launch with session-specific MCP configuration.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CreateSessionWithMcpRequest {
  pub creation: CreateProjectSessionRequest,
  pub initial_mcp_servers: Vec<tokn_interaction_core::McpServer>,
}

/// Authenticated native launch with session-scoped provider configuration.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CreateSessionWithExtensionsRequest {
  pub creation: CreateProjectSessionRequest,
  #[serde(default)]
  pub initial_mcp_servers: Vec<tokn_interaction_core::McpServer>,
  #[serde(default)]
  pub initial_grok_subagents: Vec<tokn_grok_protocol::subagents::GrokSubagent>,
  #[serde(
    default,
    skip_serializing_if = "tokn_opencode_protocol::rpc::SessionToolDenials::is_empty"
  )]
  pub initial_opencode_tool_denials: tokn_opencode_protocol::rpc::SessionToolDenials,
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub initial_codex_dynamic_tools: Vec<CodexDynamicTool>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub initial_zcode_subagent_configuration: Option<tokn_zcode_protocol::subagent_config::ZCodeSubagentConfiguration>,
  #[serde(default, skip_serializing_if = "tokn_interaction_core::HiddenTools::is_empty")]
  pub initial_hidden_tools: tokn_interaction_core::HiddenTools,
}

impl From<CreateSessionWithMcpRequest> for CreateSessionWithExtensionsRequest {
  fn from(request: CreateSessionWithMcpRequest) -> Self {
    Self {
      creation: request.creation,
      initial_mcp_servers: request.initial_mcp_servers,
      initial_grok_subagents: Vec::new(),
      initial_opencode_tool_denials: Default::default(),
      initial_codex_dynamic_tools: Vec::new(),
      initial_zcode_subagent_configuration: None,
      initial_hidden_tools: Default::default(),
    }
  }
}

/// A draft choice is scoped to a verified catalog, not a live session revision.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SessionCreationModelSelection {
  pub model_provider: Option<String>,
  pub model_id: String,
  pub catalog_revision: String,
  pub runtime_profile_id: Option<String>,
  pub runtime_revision: Option<u64>,
  pub runtime_plan_id: Option<String>,
}

impl SessionCreationModelSelection {
  pub(crate) fn identity(&self) -> tokn_interaction_core::ModelIdentity {
    tokn_interaction_core::ModelIdentity {
      model_provider: self.model_provider.clone(),
      model_id: self.model_id.clone(),
      display_name: None,
    }
  }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ListSessionCreationModelsRequest {
  pub project_id: String,
  pub provider: tokn_interaction_core::Provider,
  pub runtime_profile_id: Option<String>,
  pub runtime_revision: Option<u64>,
  pub runtime_plan_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SessionCreationModels {
  pub models: Vec<tokn_interaction_core::ModelChoice>,
  pub catalog_revision: Option<String>,
  pub runtime_profile_id: Option<String>,
  pub runtime_revision: Option<u64>,
  pub runtime_plan_id: Option<String>,
  pub reason: Option<String>,
}

fn default_creation_provider() -> tokn_interaction_core::Provider {
  tokn_interaction_core::Provider::Pi
}

impl CreateProjectSessionRequest {
  pub(crate) fn pi_request(&self) -> tokn_interaction_core::managed_sessions::CreateProjectSessionRequest {
    tokn_interaction_core::managed_sessions::CreateProjectSessionRequest {
      request_id: self.request_id.clone(),
      project_id: self.project_id.clone(),
      prompt: self.prompt.clone(),
      image_ids: self.image_ids.clone(),
      model: self.model.as_ref().map(SessionCreationModelSelection::identity),
      runtime_plan_id: self.runtime_plan_id.clone(),
    }
  }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SessionCreationOptionsRequest {
  pub project_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionCreationRuntime {
  pub profile_id: String,
  pub revision: u64,
  pub name: String,
  pub available: bool,
  pub reason: Option<String>,
  pub runtime_plan_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionCreationProvider {
  pub provider: tokn_interaction_core::Provider,
  pub available: bool,
  pub reason: Option<String>,
  pub supports_images: bool,
  pub default_profile_id: Option<String>,
  pub runtimes: Vec<SessionCreationRuntime>,
  pub runtime_plan_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionCreationOptions {
  pub project_id: String,
  pub providers: Vec<SessionCreationProvider>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectOrigin {
  Manual,
  Discovered,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectDiscoveryState {
  Present,
  Absent,
  Unknown,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RegisteredProject {
  pub project_id: String,
  pub group_key: String,
  pub folder_path: String,
  pub name: String,
  pub created_at_ms: i64,
  pub available: bool,
  pub origin: ProjectOrigin,
  pub discovery_state: ProjectDiscoveryState,
  pub unavailable_reason: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProjectWorkspaceSnapshot {
  pub available: bool,
  pub unavailable_reason: Option<String>,
  pub projects: Vec<RegisteredProject>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RegisterProjectRequest {
  pub folder_path: String,
  pub name: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionCreationError {
  pub message: String,
  pub may_have_started: bool,
}

impl SessionCreationError {
  pub(crate) fn not_started(message: impl Into<String>) -> Self {
    Self {
      message: message.into(),
      may_have_started: false,
    }
  }

  pub(crate) fn uncertain(message: impl Into<String>) -> Self {
    Self {
      message: message.into(),
      may_have_started: true,
    }
  }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ManagedSessionSnapshot {
  pub revision: u64,
  pub request_id: String,
  pub project_id: String,
  pub provider: String,
  pub status: ManagedSessionStatus,
  pub session_id: Option<String>,
  pub session_key: Option<String>,
  /// Present only after validating and indexing the provider's native history.
  pub session: Option<crate::model::SessionSummary>,
  pub message: Option<String>,
  /// Latest settled provider-turn failure; the owned runtime can remain ready.
  pub last_turn_error: Option<String>,
  pub pending_dialog: Option<ManagedSessionDialog>,
  pub creation_input_state: Option<tokn_interaction_core::creation::FirstInputState>,
  pub creation_phase: Option<tokn_interaction_core::creation::CreationPhase>,
}

impl From<tokn_interaction_core::managed_sessions::ManagedSessionSnapshot> for ManagedSessionSnapshot {
  fn from(snapshot: tokn_interaction_core::managed_sessions::ManagedSessionSnapshot) -> Self {
    Self {
      revision: snapshot.revision,
      request_id: snapshot.request_id,
      project_id: snapshot.project_id,
      provider: snapshot.provider,
      status: snapshot.status,
      session_id: snapshot.session_id,
      session_key: snapshot.session_key,
      session: None,
      message: snapshot.message,
      last_turn_error: snapshot.last_turn_error,
      pending_dialog: snapshot.pending_dialog,
      creation_phase: None,
      creation_input_state: snapshot.creation_input_state,
    }
  }
}
