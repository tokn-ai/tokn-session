//! The named, thread-scoped projection of Codex's MCP status API.
use serde::{Deserialize, Serialize};

pub const MCP_SERVER_STATUS_LIST: &str = "mcpServerStatus/list";
pub const CONFIG_READ: &str = "config/read";

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EffectiveConfigReadParams<'a> {
  pub cwd: &'a str,
  pub include_layers: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NamedMcpServerStatusParams<'a> {
  thread_id: &'a str,
  server_name: &'a str,
  detail: McpServerStatusDetail,
  limit: u8,
}

impl<'a> NamedMcpServerStatusParams<'a> {
  pub fn new(thread_id: &'a str, server_name: &'a str) -> Self {
    Self {
      thread_id,
      server_name,
      detail: McpServerStatusDetail::ToolsAndAuthOnly,
      limit: 1,
    }
  }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
enum McpServerStatusDetail {
  ToolsAndAuthOnly,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NamedMcpServerStatusPage {
  pub data: Vec<NamedMcpServerStatus>,
  pub next_cursor: Option<String>,
}

/// Only the name and runtime connection state are kept. Native tools,
/// authentication details, endpoints and error diagnostics are ignored.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NamedMcpServerStatus {
  pub name: String,
  pub runtime_status: Option<McpServerConnectionStatus>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum McpServerConnectionStatus {
  NotStarted,
  Starting,
  Connected,
  AuthenticationRequired,
  Failed,
  Cancelled,
  Disabled,
  #[serde(other)]
  Unknown,
}
