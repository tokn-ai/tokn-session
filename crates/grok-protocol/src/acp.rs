//! Grok Build fields and identifiers on top of standard ACP.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

#[path = "acp/questions.rs"]
mod questions;

pub use questions::{
  ASK_USER_QUESTION_METHOD, AskUserQuestion, AskUserQuestionMode, AskUserQuestionOption, AskUserQuestionRequest,
  AskUserQuestionResponse, QuestionAnnotation, TESTED_QUESTION_VERSION,
};

pub const UPDATE_METHOD: &str = "_x.ai/session/update";
pub const ENABLE_ALWAYS_APPROVE_OPTION: &str = "enable-always-approve";
pub const SDK_MCP_CAPABILITY: &str = "x.ai/mcp/sdk";
pub const SDK_MCP_SERVERS: &str = "x.ai/mcp/servers";
pub const SDK_MCP_CALL_METHOD: &str = "_x.ai/mcp/sdk_call";

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SdkMcpServer<'a> {
  pub name: &'a str,
  pub server_id: &'a str,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SdkMcpCall {
  pub server_id: String,
  pub message: Value,
}

pub const LIST_MCP_METHOD: &str = "_x.ai/mcp/list";
pub const REPLACE_MCP_METHOD: &str = "_x.ai/session/update_mcp_servers";
pub const LIST_SUBAGENTS_METHOD: &str = "_x.ai/subagent/list_running";
pub const CANCEL_SUBAGENT_METHOD: &str = "_x.ai/subagent/cancel";
pub const QUEUE_CHANGED_METHOD: &str = "_x.ai/queue/changed";
pub const TESTED_QUEUE_VERSION: &str = "1.0.96";
pub const TESTED_CHILD_PERMISSION_VERSION: &str = "1.0.96";
pub const SESSION_NOTIFICATION_METHOD: &str = "_x.ai/session_notification";
pub const SESSION_PLUGIN_DIRS_CAPABILITY: &str = "x.ai/pluginDirs";
pub const LIST_PLUGINS_METHOD: &str = "_x.ai/plugins/list";
pub const TESTED_PROCESS_PLUGIN_VERSION: &str = "1.0.96";
pub const TESTED_WEB_POLICY_VERSION: &str = "1.0.96";

/// The tool origin can differ from the ACP session holding the permission manager.
pub fn permission_requesting_session(meta: Option<&Value>) -> Result<Option<&str>, &'static str> {
  let Some(meta) = meta else {
    return Ok(None);
  };
  let fields = meta.as_object().ok_or("Invalid Grok permission metadata")?;
  fields
    .get("x.ai/requestingSessionId")
    .map(|origin| origin.as_str().ok_or("Invalid Grok permission origin"))
    .transpose()
}

pub fn live_permission_prompt(params: &Value) -> Option<&str> {
  (!is_replay(params))
    .then(|| params.get("_meta")?.get("promptId")?.as_str())
    .flatten()
}

pub fn is_replay(params: &Value) -> bool {
  params["_meta"].get("isReplay").is_some_and(|value| value != false)
}

/// Identity-only view of Grok's transient child and pending-interaction events.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChildPermissionNotification {
  pub session_id: String,
  pub update: ChildPermissionUpdate,
}

#[derive(Deserialize)]
#[serde(tag = "sessionUpdate", rename_all = "snake_case")]
pub enum ChildPermissionUpdate {
  SubagentSpawned {
    parent_session_id: String,
    subagent_id: String,
    child_session_id: String,
    attempt_id: String,
  },
  SubagentFinished {
    subagent_id: String,
    child_session_id: String,
    attempt_id: String,
  },
  PendingInteraction {
    tool_call_id: String,
    kind: ChildInteractionKind,
  },
  InteractionResolved {
    tool_call_id: String,
  },
  #[serde(other)]
  Other,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildInteractionKind {
  Permission,
  Question,
  #[serde(other)]
  Other,
}

#[derive(Deserialize)]
pub struct SessionPluginCatalog {
  pub plugins: Vec<Value>,
}

/// The subset of Grok's plugin inventory needed to confirm the private package.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionPluginEntry {
  pub root: PathBuf,
  pub scope: String,
  pub enabled: bool,
  pub trusted: bool,
  pub agent_count: usize,
  pub agent_names: Vec<String>,
  pub skill_count: usize,
  pub hook_count: usize,
  pub mcp_server_count: usize,
  pub conflict: Option<String>,
}

/// Queue snapshots also carry prompt text and client attribution. Decode
/// only the session and prompt identities needed by the adapter.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueChanged {
  pub session_id: String,
  pub entries: Vec<QueueEntry>,
  pub running_prompt_id: Option<String>,
}

#[derive(Deserialize)]
pub struct QueueEntry {
  pub id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptCompletionMetadata {
  pub session_id: String,
  pub prompt_id: String,
  pub completion_kind: Option<String>,
}

pub const REMOVED_FROM_QUEUE: &str = "removedFromQueue";

/// Grok wraps extension values one level inside ACP's JSON-RPC result.
#[derive(Deserialize)]
pub struct ExtensionResult<T> {
  pub result: Option<T>,
  pub error: Option<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpCatalog {
  pub session_mcp_resolved: Option<bool>,
  pub servers: Vec<McpCatalogEntry>,
}

#[derive(Deserialize)]
pub struct McpCatalogEntry {
  pub name: String,
  pub session: Option<McpEntryState>,
  #[serde(flatten)]
  pub endpoint: Option<McpCatalogEndpoint>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum McpCatalogEndpoint {
  Stdio {
    command: std::path::PathBuf,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: Vec<McpEnvironmentEntry>,
  },
  Http {
    url: String,
  },
  #[serde(other)]
  Other,
}

#[derive(Deserialize)]
pub struct McpEnvironmentEntry {
  pub name: String,
  pub value: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpEntryState {
  pub enabled: bool,
  pub status: Option<String>,
  #[serde(default)]
  pub auth_required: bool,
  #[serde(default)]
  pub setup_required: bool,
  #[serde(default)]
  pub tools: Vec<McpTool>,
}

#[derive(Deserialize)]
pub struct McpTool {
  pub name: String,
  pub enabled: bool,
}

#[derive(Deserialize)]
pub struct SubagentRoster {
  pub subagents: Vec<SubagentSummary>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentSummary {
  pub subagent_id: String,
  pub parent_session_id: String,
  pub child_session_id: String,
  pub subagent_type: String,
  pub description: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentCancelResult {
  pub subagent_id: String,
  pub cancelled: bool,
  pub outcome: Option<SubagentCancelOutcome>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum SubagentCancelOutcome {
  Cancelled,
  AlreadyFinished,
  NotFound,
  #[serde(other)]
  Unknown,
}
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionParams<'a, T = Value> {
  pub cwd: &'a Path,
  pub mcp_servers: &'a [T],
  #[serde(skip_serializing_if = "Option::is_none")]
  pub session_id: Option<&'a str>,
  #[serde(rename = "_meta")]
  pub options: SessionOptions<'a>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionOptions<'a> {
  pub yolo_mode: bool,
  pub auto_mode: bool,
  #[serde(skip_serializing_if = "<[PathBuf]>::is_empty")]
  pub plugin_dirs: &'a [PathBuf],
}

/// Borrowed projection that lets the caller distinguish absent metadata from
/// a present field with an unexpected native shape.
#[derive(Clone, Copy, Debug)]
pub struct ResponseMetadata<'a> {
  pub current_working_directory: Option<&'a Value>,
  pub agent_version: Option<&'a str>,
  pub session_id: Option<&'a Value>,
  pub session_detail: Option<SessionDetail<'a>>,
  pub running_prompt_id: Option<&'a Value>,
}

impl<'a> ResponseMetadata<'a> {
  pub fn from_response(response: &'a Value) -> Self {
    let meta = &response["_meta"];
    Self {
      current_working_directory: meta.get("currentWorkingDirectory"),
      agent_version: meta["agentVersion"].as_str(),
      session_id: meta.get("sessionId"),
      session_detail: meta.get("x.ai/sessionDetail").map(|detail| SessionDetail {
        cwd: detail["cwd"].as_str(),
        session_id: detail["sessionId"].as_str(),
        kind: detail["kind"].as_str(),
      }),
      running_prompt_id: meta.get("x.ai/runningPromptId"),
    }
  }
}

#[derive(Clone, Copy, Debug)]
pub struct SessionDetail<'a> {
  pub cwd: Option<&'a str>,
  pub session_id: Option<&'a str>,
  pub kind: Option<&'a str>,
}
