use super::*;
use tokn_viewer_core::{
  service::{ReplaceSessionMcpServersRequest, SessionMcpCatalog},
  session_supervisor::SessionControlRequest,
};

pub use tokn_interaction_core::{
  McpServer, McpServerCatalog, McpServerState, McpServerStatus, McpToolStatus, McpTransport,
};

/// Observed server state from one native session and runtime instance.
#[derive(Clone, Debug)]
pub struct McpServers {
  pub catalog: McpServerCatalog,
  session_key: String,
  instance_id: String,
}

impl Session {
  /// Read MCP servers from an already bound native runtime.
  pub async fn mcp_servers(&self) -> Result<McpServers, Error> {
    let session_key = self.session_key().await?;
    let result: Result<SessionMcpCatalog, InteractionError> = self
      .client
      .request(
        "list_session_mcp_servers",
        SessionControlRequest {
          session_key: session_key.clone(),
        },
      )
      .await?;
    let observed = result?;
    Ok(McpServers {
      catalog: observed.mcp_servers,
      session_key,
      instance_id: observed.instance_id,
    })
  }

  /// Replace the session's configured MCP servers against the same observed
  /// runtime instance. An empty list clears the session override.
  pub async fn replace_mcp_servers(
    &self,
    expected: &McpServers,
    request_id: Uuid,
    servers: Vec<McpServer>,
  ) -> Result<(), Error> {
    let session_key = self.session_key().await?;
    if session_key != expected.session_key {
      return Err(Error::InvalidRequest(
        "This MCP catalog belongs to a different session.".into(),
      ));
    }
    let result: Result<(), InteractionError> = self
      .client
      .request(
        "replace_session_mcp_servers",
        ReplaceSessionMcpServersRequest {
          session_key,
          instance_id: expected.instance_id.clone(),
          request_id,
          servers,
        },
      )
      .await?;
    Ok(result?)
  }
}
