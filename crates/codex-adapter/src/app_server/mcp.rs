//! Inspect a single MCP server on an already bound Codex thread.
use super::*;
use semver::Version;

impl CodexAdapter {
  pub(super) async fn named_mcp_server_status(
    &self,
    target: &SessionTarget,
    server_name: &str,
  ) -> Result<CodexMcpServerState, InteractionError> {
    validate_codex_mcp_server_name(server_name)?;
    let thread_id = target
      .session_id
      .as_deref()
      .ok_or_else(|| InteractionError::invalid("Codex MCP readiness requires an explicit thread ID"))?;
    self.check_mcp_status_thread(target, thread_id)?;

    // Older servers can ignore serverName and run a broad discovery request.
    // Check the negotiated app-server version before sending anything.
    let supports_named_status = self.inner.initialize.lock().unwrap_or_else(|error| error.into_inner())["userAgent"]
      .as_str()
      .is_some_and(supports_named_status);
    if !supports_named_status {
      return Err(unsupported_named_status());
    }

    let params = serde_json::to_value(wire::NamedMcpServerStatusParams::new(thread_id, server_name))
      .map_err(|_| InteractionError::invalid("Invalid Codex MCP status request"))?;
    let response = self
      .inner
      .transport
      .rpc(wire::MCP_SERVER_STATUS_LIST, params, false)
      .await;
    self.check_mcp_status_thread(target, thread_id)?;
    let response = response.map_err(|error| {
      if error.kind == ErrorKind::Rejected && error.message.starts_with("Codex RPC -32601: ") {
        return unsupported_named_status();
      }
      InteractionError::unavailable("Could not read MCP readiness from the Codex thread")
    })?;
    let page: wire::NamedMcpServerStatusPage = serde_json::from_value(response).map_err(|_| incompatible_status())?;
    if page.next_cursor.is_some() {
      return Err(incompatible_status());
    }
    match page.data.as_slice() {
      [] => Ok(CodexMcpServerState::NotReported),
      [row] if row.name == server_name => Ok(normalized_state(row.runtime_status)),
      _ => Err(incompatible_status()),
    }
  }

  fn check_mcp_status_thread(&self, target: &SessionTarget, id: &str) -> Result<(), InteractionError> {
    self.inner.check_target(target)?;
    if self.inner.disconnected.load(Ordering::Acquire)
      || !self
        .inner
        .snapshot
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .bound
        .contains(id)
    {
      return Err(InteractionError::new(
        ErrorKind::StaleTarget,
        "Codex MCP readiness requires the exact bound thread",
      ));
    }
    Ok(())
  }
}

fn supports_named_status(user_agent: &str) -> bool {
  let Some((prefix, _)) = user_agent.split_once(" (") else {
    return false;
  };
  let Some((_, version)) = prefix.rsplit_once('/') else {
    return false;
  };
  version.len() <= 128 && Version::parse(version).is_ok_and(|version| version >= Version::new(0, 159, 0))
}

fn unsupported_named_status() -> InteractionError {
  InteractionError::unsupported("This Codex app-server does not support named thread MCP readiness")
}

fn incompatible_status() -> InteractionError {
  InteractionError::unavailable("Codex returned an incompatible named MCP status response")
}

fn normalized_state(status: Option<wire::McpServerConnectionStatus>) -> CodexMcpServerState {
  use wire::McpServerConnectionStatus as Native;
  match status {
    Some(Native::NotStarted) => CodexMcpServerState::NotStarted,
    Some(Native::Starting) => CodexMcpServerState::Starting,
    Some(Native::Connected) => CodexMcpServerState::Connected,
    Some(Native::AuthenticationRequired) => CodexMcpServerState::AuthenticationRequired,
    Some(Native::Failed) => CodexMcpServerState::Failed,
    Some(Native::Cancelled) => CodexMcpServerState::Cancelled,
    Some(Native::Disabled) => CodexMcpServerState::Disabled,
    None | Some(Native::Unknown) => CodexMcpServerState::Unknown,
  }
}
