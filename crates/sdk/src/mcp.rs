use super::*;
use serde::Deserialize;
use tokn_viewer_core::{
  service::{
    CodexMcpServerStatusRequest, CompareSessionMcpConfigurationRequest, ReplaceSessionMcpServersRequest,
    SessionMcpCatalog, SetSessionMcpConfigurationRequest,
  },
  session_supervisor::SessionControlRequest,
};

pub use tokn_interaction_core::{
  CodexMcpServerState, McpReplacementReceiptStatus, McpServer, McpServerCatalog, McpServerState, McpServerStatus,
  McpToolStatus, McpTransport,
};
pub use tokn_viewer_core::service::{
  CodexMcpServerStatus, SessionAttachment, SessionMcpConfiguration, SessionMcpConfigurationMatch,
  SessionMcpReplacementReceipt,
};

/// Observed server state from one native session and runtime instance.
/// Retain this value if the application needs to recover a live replacement.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct McpServers {
  pub catalog: McpServerCatalog,
  session_key: String,
  instance_id: String,
}

impl Session {
  /// Bind this verified RPC session without sending a message to the model.
  pub async fn attach(&self) -> Result<SessionAttachment, Error> {
    let session_key = self.session_key().await?;
    let result: Result<SessionAttachment, InteractionError> = self
      .client
      .request(
        "attach_session",
        SessionControlRequest {
          session_key: session_key.clone(),
        },
      )
      .await
      .map_err(|error| match error {
        Error::Daemon(DaemonError::Rejected { status: 404, .. }) => {
          InteractionError::unsupported("This daemon version does not expose explicit session attachment").into()
        }
        error => error,
      })?;
    let attached = result?;
    if attached.session_key != session_key || attached.instance_id.is_empty() {
      return Err(Error::InvalidResponse(
        "The daemon returned a different or unverified session attachment.".into(),
      ));
    }
    Ok(attached)
  }

  /// Query one named MCP server on an already bound Codex thread.
  /// Codex may apply a pending native MCP configuration refresh. Tokn never
  /// opens or resumes a thread or sends model input on this path.
  pub async fn codex_mcp_server_status(
    &self,
    observed: &SessionAttachment,
    server_name: &str,
  ) -> Result<CodexMcpServerStatus, Error> {
    tokn_interaction_core::validate_codex_mcp_server_name(server_name)?;
    let session_key = self.published_session_key().await?;
    if session_key != observed.session_key {
      return Err(Error::InvalidRequest(
        "This attachment belongs to a different session.".into(),
      ));
    }
    let result: Result<CodexMcpServerStatus, InteractionError> = self
      .client
      .request(
        "get_codex_mcp_server_status",
        CodexMcpServerStatusRequest {
          session_key,
          instance_id: observed.instance_id.clone(),
          server_name: server_name.into(),
        },
      )
      .await?;
    let status = result?;
    if status.session_key != observed.session_key
      || status.instance_id != observed.instance_id
      || status.server_name != server_name
    {
      return Err(Error::InvalidResponse(
        "The daemon returned MCP status for a different Codex thread or server.".into(),
      ));
    }
    Ok(status)
  }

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

  /// Read the saved configuration revision for a future Grok attachment.
  /// The daemon returns no commands, arguments, URLs, environment or headers.
  pub async fn mcp_configuration(&self) -> Result<SessionMcpConfiguration, Error> {
    let session_key = self.session_key().await?;
    let result: Result<SessionMcpConfiguration, InteractionError> = self
      .client
      .request(
        "session_mcp_configuration",
        SessionControlRequest {
          session_key: session_key.clone(),
        },
      )
      .await?;
    checked_configuration(&session_key, result?)
  }

  /// Check an exact Grok MCP configuration at the observed saved revision.
  /// A candidate empty list matches only an explicit clear. This read never
  /// refreshes session history, starts a runtime, or saves configuration.
  pub async fn compare_mcp_configuration(&self, servers: &[McpServer]) -> Result<SessionMcpConfigurationMatch, Error> {
    tokn_interaction_core::validate_mcp_servers(servers)?;
    let session_key = self.published_session_key().await?;
    let result: Result<SessionMcpConfigurationMatch, InteractionError> = self
      .client
      .request(
        "compare_session_mcp_configuration",
        CompareSessionMcpConfigurationRequest {
          session_key: session_key.clone(),
          servers: servers.to_vec(),
        },
      )
      .await?;
    let comparison = result?;
    if comparison.session_key != session_key {
      return Err(Error::InvalidResponse(
        "The daemon returned an MCP configuration comparison for a different session.".into(),
      ));
    }
    Ok(comparison)
  }

  /// Save the desired server list for the next new Grok runtime attachment.
  /// An empty list durably clears the session override. Existing runtimes
  /// retain their live configuration. Repeating the current value is safe.
  pub async fn set_mcp_configuration(
    &self,
    expected: &SessionMcpConfiguration,
    servers: Vec<McpServer>,
  ) -> Result<SessionMcpConfiguration, Error> {
    let session_key = self.session_key().await?;
    if session_key != expected.session_key {
      return Err(Error::InvalidRequest(
        "This MCP configuration belongs to a different session.".into(),
      ));
    }
    let server_count = servers.len();
    let result: Result<SessionMcpConfiguration, InteractionError> = self
      .client
      .request(
        "set_session_mcp_configuration",
        SetSessionMcpConfigurationRequest {
          session_key: session_key.clone(),
          expected_revision: expected.revision,
          servers,
        },
      )
      .await?;
    let saved = checked_configuration(&session_key, result?)?;
    if saved.server_count != server_count {
      return Err(Error::InvalidResponse(
        "The daemon returned a different saved MCP server count.".into(),
      ));
    }
    Ok(saved)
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

  /// Read the retained outcome of an exact live replacement on the observed
  /// instance. The daemon checks the original UUID and complete server list
  /// without contacting the agent or reapplying the operation.
  pub async fn mcp_replacement_receipt(
    &self,
    expected: &McpServers,
    request_id: Uuid,
    servers: &[McpServer],
  ) -> Result<SessionMcpReplacementReceipt, Error> {
    tokn_interaction_core::validate_mcp_servers(servers)?;
    let session_key = self.published_session_key().await?;
    if session_key != expected.session_key {
      return Err(Error::InvalidRequest(
        "This MCP catalog belongs to a different session.".into(),
      ));
    }
    let result: Result<SessionMcpReplacementReceipt, InteractionError> = self
      .client
      .request(
        "get_session_mcp_replacement_receipt",
        ReplaceSessionMcpServersRequest {
          session_key,
          instance_id: expected.instance_id.clone(),
          request_id,
          servers: servers.to_vec(),
        },
      )
      .await?;
    let receipt = result?;
    if receipt.session_key != expected.session_key
      || receipt.instance_id != expected.instance_id
      || receipt.request_id != request_id
    {
      return Err(Error::InvalidResponse(
        "The daemon returned a receipt for a different MCP replacement.".into(),
      ));
    }
    Ok(receipt)
  }
}

fn checked_configuration(
  session_key: &str,
  configuration: SessionMcpConfiguration,
) -> Result<SessionMcpConfiguration, Error> {
  if configuration.session_key != session_key {
    return Err(Error::InvalidResponse(
      "The daemon returned MCP configuration for a different session.".into(),
    ));
  }
  Ok(configuration)
}
