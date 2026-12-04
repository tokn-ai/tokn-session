//! Inspect an exact thread's MCP state and preflight managed MCP settings.
use super::*;

impl CodexAdapter {
  pub(super) fn validate_managed_mcp(&self, servers: &BTreeMap<String, Value>) -> Result<(), InteractionError> {
    if self.inner.descriptor.ownership != Ownership::Managed {
      return Err(InteractionError::unsupported(
        "Managed Codex MCP servers require a locally managed app-server",
      ));
    }
    let verified = Version::parse("0.163.0-alpha.11").expect("valid Codex version");
    if !self.inner.server_version().is_some_and(|version| version >= verified) {
      return Err(unsupported_managed_mcp());
    }
    if servers
      .iter()
      .any(|(name, server)| !managed_mcp_name(name) || !managed_mcp_table(server))
    {
      return Err(InteractionError::invalid("Invalid managed Codex MCP configuration"));
    }
    Ok(())
  }

  pub(super) async fn preflight_managed_mcp(
    &self,
    cwd: &str,
    servers: &BTreeMap<String, Value>,
  ) -> Result<(), InteractionError> {
    let params = json!(wire::EffectiveConfigReadParams {
      cwd,
      include_layers: false,
    });
    let response = self
      .inner
      .transport
      .rpc_private(wire::CONFIG_READ, params)
      .await
      .map_err(|error| {
        if error.kind == ErrorKind::Rejected && error.message.starts_with("Codex RPC -32601: ") {
          return unsupported_managed_mcp();
        }
        InteractionError::unavailable("Could not verify Codex MCP configuration for the selected working directory")
      })?;
    let native = response["config"]["mcp_servers"]
      .as_object()
      .filter(|servers| servers.values().all(Value::is_object))
      .ok_or_else(|| InteractionError::unavailable("Codex returned an incompatible MCP configuration"))?;
    if servers.keys().any(|name| native.contains_key(name)) {
      return Err(InteractionError::invalid(
        "A managed Codex MCP server name collides with existing native configuration. Remove the conflicting native entry or clear and re-add the managed registration.",
      ));
    }
    self.inner.ensure_open()
  }

  pub(super) async fn read_managed_mcp_thread_cwd(&self, id: &str) -> Result<PathBuf, InteractionError> {
    let response = self
      .inner
      .transport
      .rpc_private("thread/read", json!({"threadId":id,"includeTurns":false}))
      .await
      .map_err(|_| {
        InteractionError::unavailable("Could not verify the working directory of the selected Codex thread")
      })?;
    let thread = &response["thread"];
    if thread["id"].as_str() != Some(id) {
      return Err(InteractionError::unavailable(
        "Could not verify the working directory of the selected Codex thread",
      ));
    }
    Ok(PathBuf::from(managed_mcp_cwd(thread["cwd"].as_str().map(Path::new))?))
  }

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
    let supports_named_status = self
      .inner
      .server_version()
      .is_some_and(|version| version >= Version::new(0, 159, 0));
    if !supports_named_status {
      return Err(unsupported_named_status());
    }

    let params = serde_json::to_value(wire::NamedMcpServerStatusParams::new(thread_id, server_name))
      .map_err(|_| InteractionError::invalid("Invalid Codex MCP status request"))?;
    let response = self
      .inner
      .transport
      .rpc_private(wire::MCP_SERVER_STATUS_LIST, params)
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

pub(super) fn managed_mcp_cwd(path: Option<&Path>) -> Result<&str, InteractionError> {
  path
    .filter(|path| path.is_absolute())
    .and_then(Path::to_str)
    .filter(|cwd| !cwd.contains('\0'))
    .ok_or_else(|| InteractionError::invalid("Managed Codex MCP requires a verified absolute working directory"))
}

fn managed_mcp_name(name: &str) -> bool {
  name.strip_prefix("tokn_").is_some_and(|raw| {
    uuid::Uuid::parse_str(raw).is_ok_and(|id| {
      id.get_version_num() == 4 && id.get_variant() == uuid::Variant::RFC4122 && id.simple().to_string() == raw
    })
  })
}

fn managed_mcp_table(server: &Value) -> bool {
  let Some(table) = server.as_object() else {
    return false;
  };
  let strings = |key| {
    table
      .get(key)
      .and_then(Value::as_array)
      .is_some_and(|values| values.iter().all(Value::is_string))
  };
  let string = |key| {
    table
      .get(key)
      .and_then(Value::as_str)
      .is_some_and(|value| !value.is_empty())
  };
  (table.len() == 3 && string("command") && strings("args") && strings("env_vars"))
    || (table.len() == 2
      && string("url")
      && table
        .get("env_http_headers")
        .and_then(Value::as_object)
        .is_some_and(|headers| headers.values().all(Value::is_string)))
}

fn unsupported_managed_mcp() -> InteractionError {
  InteractionError::unsupported("This Codex app-server does not support managed MCP configuration")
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
