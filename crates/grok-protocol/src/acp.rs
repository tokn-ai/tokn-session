//! Grok Build fields and identifiers on top of standard ACP.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;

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

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionParams<'a> {
  pub cwd: &'a Path,
  pub mcp_servers: &'a [Value],
  #[serde(skip_serializing_if = "Option::is_none")]
  pub session_id: Option<&'a str>,
  #[serde(rename = "_meta")]
  pub options: SessionOptions,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionOptions {
  pub yolo_mode: bool,
  pub auto_mode: bool,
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
