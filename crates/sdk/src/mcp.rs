use super::*;
use serde::Deserialize;
use tokn_viewer_core::{
  service::{
    CodexMcpServerStatusRequest, CompareSessionMcpConfigurationRequest, PrepareSessionMcpApplyRequest,
    ReplaceSessionMcpServersRequest, SessionMcpCatalog, SetSessionMcpConfigurationRequest,
  },
  session_supervisor::SessionControlRequest,
};

pub use tokn_interaction_core::{
  CodexMcpServerState, McpReplacementReceiptStatus, McpServer, McpServerCatalog, McpServerState, McpServerStatus,
  McpToolStatus, McpTransport,
};
pub use tokn_viewer_core::service::{
  CodexMcpServerStatus, PreparedSessionMcpApply, SessionAttachment, SessionMcpApplyReceipt, SessionMcpApplyStatus,
  SessionMcpAvailability, SessionMcpCapabilities, SessionMcpConfiguration, SessionMcpConfigurationMatch,
  SessionMcpReplacementReceipt, SessionMcpRuntime,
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
  /// On an existing connected binding, this can refresh the same session's
  /// live observations after an event gap. For an already owned managed
  /// Codex thread withdrawn after event overflow, this can restore its
  /// attachment on the same runtime after verifying it is still resident.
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

  /// Discover which MCP configuration and inspection operations this session supports.
  /// Live support describes the daemon's current binding. This read sends no
  /// native request and does not open or resume a session.
  pub async fn mcp_capabilities(&self) -> Result<SessionMcpCapabilities, Error> {
    let session_key = self.published_session_key().await?;
    let result: Result<SessionMcpCapabilities, InteractionError> = self
      .client
      .request(
        "session_mcp_capabilities",
        SessionControlRequest {
          session_key: session_key.clone(),
        },
      )
      .await?;
    let capabilities = result?;
    let live_available = [
      capabilities.live_catalog,
      capabilities.named_server_status,
      capabilities.live_replacement,
      capabilities.apply_saved_configuration,
    ]
    .contains(&SessionMcpAvailability::Available);
    if capabilities.session_key != session_key
      || capabilities
        .runtime
        .as_ref()
        .is_some_and(|runtime| runtime.runtime_id.is_empty() || runtime.instance_id.is_empty())
      || (live_available && capabilities.runtime.is_none())
    {
      return Err(Error::InvalidResponse(
        "The daemon returned MCP capabilities for a different session or without a verified binding.".into(),
      ));
    }
    Ok(capabilities)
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

  /// Read the saved configuration revision for a future Grok or ZCode attachment.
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

  /// Check an exact Grok or ZCode MCP configuration at the observed saved revision.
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

  /// Save the server list for the next cold Grok or ZCode attachment.
  /// An empty list durably clears the session override. A resident runtime
  /// continues on the settings read during its activation.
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

  /// Observe the exact ZCode session generation for an explicit apply of the
  /// saved revision. Keep the prepared request for exact receipt lookup.
  pub async fn prepare_mcp_configuration_apply(
    &self,
    expected: &SessionMcpConfiguration,
    request_id: Uuid,
  ) -> Result<PreparedSessionMcpApply, Error> {
    let session_key = self.published_session_key().await?;
    if session_key != expected.session_key || request_id.is_nil() {
      return Err(Error::InvalidRequest(
        "Select this session's saved MCP configuration and a non-nil request ID.".into(),
      ));
    }
    let result: Result<PreparedSessionMcpApply, InteractionError> = self
      .client
      .request(
        "prepare_session_mcp_apply",
        PrepareSessionMcpApplyRequest {
          session_key: session_key.clone(),
          request_id,
          expected_revision: expected.revision,
        },
      )
      .await?;
    let prepared = result?;
    if prepared.session_key != session_key
      || prepared.request_id != request_id
      || prepared.expected_revision != expected.revision
      || prepared.expected_generation == 0
      || prepared.expected_generation == u64::MAX
      || prepared.runtime_id.is_empty()
      || prepared.instance_id.is_empty()
    {
      return Err(Error::InvalidResponse(
        "The daemon returned an MCP apply plan for a different session or revision.".into(),
      ));
    }
    Ok(prepared)
  }

  /// Apply the saved MCP configuration by reactivating one idle ZCode session
  /// within its current managed runtime.
  pub async fn apply_mcp_configuration(
    &self,
    prepared: &PreparedSessionMcpApply,
  ) -> Result<SessionMcpApplyReceipt, Error> {
    self
      .mcp_apply_request("apply_session_mcp_configuration", prepared)
      .await
  }

  /// Check admission of the exact prepared apply after a client reconnects.
  pub async fn mcp_configuration_apply_receipt(
    &self,
    prepared: &PreparedSessionMcpApply,
  ) -> Result<SessionMcpApplyReceipt, Error> {
    self.mcp_apply_request("get_session_mcp_apply_receipt", prepared).await
  }

  async fn mcp_apply_request(
    &self,
    command: &'static str,
    prepared: &PreparedSessionMcpApply,
  ) -> Result<SessionMcpApplyReceipt, Error> {
    if self.published_session_key().await? != prepared.session_key {
      return Err(Error::InvalidRequest(
        "This MCP apply plan belongs to a different session.".into(),
      ));
    }
    let result: Result<SessionMcpApplyReceipt, InteractionError> = self.client.request(command, prepared).await?;
    let receipt = result?;
    if receipt.prepared != *prepared
      || matches!(
        &receipt.status,
        SessionMcpApplyStatus::Applied { generation }
          if prepared.expected_generation.checked_add(1) != Some(*generation)
      )
    {
      return Err(Error::InvalidResponse(
        "The daemon returned an MCP apply receipt for a different request or generation.".into(),
      ));
    }
    Ok(receipt)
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
