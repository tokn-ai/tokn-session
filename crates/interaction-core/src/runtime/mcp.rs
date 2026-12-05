//! Bounded runtime status reads without profile resolution or native activation.
use super::*;
use std::time::Duration;

const STATUS_TIMEOUT: Duration = Duration::from_secs(25);
const ZCODE_MCP_APPLY_SCOPE: &str = "zcode_session_mcp_apply";

/// Identifies one saved MCP revision and one existing native activation.
/// It contains no server settings and can be retained for passive receipt lookup.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PreparedSessionMcpApply {
  pub session_key: String,
  pub runtime_id: String,
  pub instance_id: String,
  pub request_id: uuid::Uuid,
  pub expected_generation: u64,
  pub expected_revision: u64,
}

impl PreparedSessionMcpApply {
  fn fingerprint(&self) -> Result<[u8; 32], InteractionError> {
    let valid_id = |id: &str| !id.is_empty() && id.len() <= 512 && id.trim() == id && !id.chars().any(char::is_control);
    if self.session_key.is_empty()
      || self.session_key.len() > 8192
      || !valid_id(&self.runtime_id)
      || !valid_id(&self.instance_id)
      || self.request_id.is_nil()
      || self.expected_generation == 0
      || self.expected_generation == u64::MAX
    {
      return Err(InteractionError::invalid("Invalid prepared ZCode MCP activation"));
    }
    let encoded =
      serde_json::to_vec(self).map_err(|_| InteractionError::invalid("Invalid prepared ZCode MCP activation"))?;
    Ok(Sha256::digest(encoded).into())
  }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SessionMcpApplyStatus {
  Pending,
  Applied { generation: u64 },
  NotApplied { error: InteractionError },
  Unknown,
}

fn stale_runtime() -> InteractionError {
  InteractionError::new(
    ErrorKind::StaleTarget,
    "The selected runtime instance is no longer connected; refresh its status",
  )
}

fn status_result<T>(
  result: Result<Result<T, InteractionError>, tokio::time::error::Elapsed>,
) -> Result<T, InteractionError> {
  result
    .map_err(|_| InteractionError::unavailable("MCP server status request timed out"))?
    .map_err(|error| match error.kind {
      ErrorKind::Unsupported => InteractionError::unsupported("This runtime cannot inspect MCP server status"),
      ErrorKind::StaleTarget => stale_runtime(),
      _ => InteractionError::unavailable("Could not read MCP server status from the runtime"),
    })
}

impl<H: RuntimeHost> RuntimeCoordinator<H> {
  /// Retain an exact application outcome even if the requesting client drops
  /// its response. The host operation owns the saved-revision and input gates.
  pub async fn run_zcode_mcp_apply(
    &self,
    prepared: &PreparedSessionMcpApply,
    operation: impl std::future::Future<Output = SessionMcpApplyStatus> + Send + 'static,
  ) -> Result<SessionMcpApplyStatus, InteractionError> {
    let fingerprint = prepared.fingerprint()?;
    let status = self
      .action_with_pending(
        &prepared.request_id.to_string(),
        ZCODE_MCP_APPLY_SCOPE,
        fingerprint,
        Ok(ActionReply::ZCodeMcpApply(SessionMcpApplyStatus::Pending)),
        async move { Ok(ActionReply::ZCodeMcpApply(operation.await)) },
      )
      .await;
    match status {
      Ok(Ok(ActionReply::ZCodeMcpApply(status))) => Ok(status),
      Ok(_) | Err(ActionAdmissionError::Interrupted) => Ok(SessionMcpApplyStatus::Unknown),
      Err(ActionAdmissionError::Conflict) => Err(mcp_apply_receipt_conflict()),
      Err(ActionAdmissionError::Unavailable(message)) => Err(InteractionError::unavailable(message)),
    }
  }

  /// Observe a retained outcome without waiting for it or touching the runtime.
  pub fn zcode_mcp_apply_receipt(
    &self,
    prepared: &PreparedSessionMcpApply,
  ) -> Result<SessionMcpApplyStatus, InteractionError> {
    let fingerprint = prepared.fingerprint()?;
    let retained = self
      .0
      .state
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .receipts
      .lookup(&prepared.request_id.to_string(), ZCODE_MCP_APPLY_SCOPE, &fingerprint)
      .map_err(|_| mcp_apply_receipt_conflict())?;
    match retained {
      Some(Ok(ActionReply::ZCodeMcpApply(status))) => Ok(status),
      _ => Ok(SessionMcpApplyStatus::Unknown),
    }
  }

  /// Read the native generation from an existing exact binding.
  pub async fn inspect_zcode_mcp_activation(&self, binding: &SessionBinding) -> Result<u64, InteractionError> {
    let handle = self.connected_zcode_mcp_session(binding)?;
    let result = tokio::time::timeout(STATUS_TIMEOUT, handle.inspect_zcode_mcp_activation(&binding.target)).await;
    let current = self.connected_zcode_mcp_session(binding)?;
    if !Arc::ptr_eq(&current, &handle) {
      return Err(stale_runtime());
    }
    result.map_err(|_| InteractionError::unavailable("The ZCode activation check timed out"))?
  }

  /// Apply the already revision-fenced configuration to exactly this binding.
  /// Hold the runtime's profile gate so close cannot race native replacement.
  pub async fn apply_zcode_mcp_configuration(
    &self,
    binding: &SessionBinding,
    expected_generation: u64,
    servers: &[McpServer],
  ) -> Result<u64, InteractionError> {
    let next_generation = expected_generation
      .checked_add(1)
      .filter(|_| expected_generation != 0)
      .ok_or_else(|| InteractionError::invalid("Invalid ZCode session generation"))?;
    validate_zcode_mcp_servers(servers)?;
    let gate = self.gate(&binding.profile_id);
    let _guard = gate.lock().await;
    let handle = self.connected_zcode_mcp_session(binding)?;
    let verified = handle
      .apply_zcode_mcp_configuration(&binding.target, expected_generation, servers)
      .await?;
    if verified != next_generation
      || !self
        .connected_zcode_mcp_session(binding)
        .is_ok_and(|current| Arc::ptr_eq(&current, &handle))
    {
      return Err(InteractionError::uncertain(
        "Could not confirm the applied ZCode session generation",
      ));
    }
    Ok(verified)
  }

  fn connected_zcode_mcp_session(&self, binding: &SessionBinding) -> Result<Arc<dyn RuntimeHandle>, InteractionError> {
    self.check_binding(binding, Some(Provider::ZCode))?;
    let native_id = binding.target.session_id.as_deref().ok_or_else(stale_runtime)?;
    let target = RuntimeTarget {
      runtime_id: binding.target.runtime_id.clone(),
      expected_instance_id: binding.target.instance_id.clone(),
      provider: Provider::ZCode,
    };
    let handle = self.connected_mcp_runtime(&target)?;
    let snapshot = self
      .0
      .interactions
      .snapshot(&target.runtime_id)
      .filter(|snapshot| target.matches(&snapshot.descriptor))
      .ok_or_else(stale_runtime)?;
    if snapshot.descriptor.ownership != Ownership::Managed
      || !snapshot.connected
      || snapshot.recovery_required
      || snapshot.reattach_required
      || !snapshot
        .states
        .iter()
        .any(|state| state.session_id.as_deref() == Some(native_id))
    {
      return Err(InteractionError::unavailable(
        "The ZCode session has no verified live activation",
      ));
    }
    self.check_binding(binding, Some(Provider::ZCode))?;
    Ok(handle)
  }

  /// Inspect the retained receipt for a verified native session on its exact
  /// owning instance. The owner can survive loss of a published live binding.
  pub fn mcp_replacement_receipt(
    &self,
    provider: Provider,
    native_id: &str,
    expected_instance_id: &str,
    request_id: &str,
    servers: &[McpServer],
  ) -> Result<McpReplacementReceiptStatus, InteractionError> {
    self.ensure_open().map_err(InteractionError::unavailable)?;
    let target = {
      let state = self.0.state.lock().unwrap_or_else(|error| error.into_inner());
      let owner = state
        .binding_owners
        .get(&format!("{provider:?}:{native_id}"))
        .filter(|owner| owner.instance_id == expected_instance_id)
        .filter(|owner| {
          state
            .runtimes
            .get(&owner.runtime_id)
            .is_some_and(|record| record.info.instance_id == owner.instance_id && record.info.provider == provider)
        })
        .ok_or_else(|| {
          InteractionError::new(
            ErrorKind::StaleTarget,
            "The selected runtime no longer owns this session",
          )
        })?;
      SessionTarget {
        runtime_id: owner.runtime_id.clone(),
        instance_id: owner.instance_id.clone(),
        session_id: Some(native_id.to_owned()),
      }
    };
    self
      .0
      .interactions
      .mcp_replacement_receipt(&target, request_id, servers)
  }

  /// Inspect the selected live runtime before or after session creation. A
  /// disconnected, replaced, or unknown instance never triggers activation.
  pub async fn runtime_mcp_status(&self, target: &RuntimeTarget) -> Result<RuntimeMcpStatus, InteractionError> {
    let valid_id = |id: &str| !id.is_empty() && id.len() <= 512 && id.trim() == id && !id.chars().any(char::is_control);
    if !valid_id(&target.runtime_id) || !valid_id(&target.expected_instance_id) {
      return Err(InteractionError::invalid("Invalid runtime identity"));
    }
    let handle = self.connected_mcp_runtime(target)?;
    let adapter = handle.adapter();
    if !target.matches(&adapter.descriptor()) {
      return Err(stale_runtime());
    }

    let result = tokio::time::timeout(STATUS_TIMEOUT, adapter.runtime_mcp_status(target)).await;

    let current = self.connected_mcp_runtime(target)?;
    if !Arc::ptr_eq(&current, &handle) || !target.matches(&adapter.descriptor()) {
      return Err(stale_runtime());
    }
    let status = status_result(result)?;
    status.validate()?;
    Ok(status)
  }

  /// Read one named server on the exact existing Codex thread and runtime.
  /// This does not acquire a binding or start a process when the thread is unavailable.
  pub async fn codex_mcp_server_status(
    &self,
    binding: &SessionBinding,
    server_name: &str,
  ) -> Result<CodexMcpServerState, InteractionError> {
    validate_codex_mcp_server_name(server_name)?;
    let native_id = binding.target.session_id.as_deref().ok_or_else(stale_runtime)?;
    let target = RuntimeTarget {
      runtime_id: binding.target.runtime_id.clone(),
      expected_instance_id: binding.target.instance_id.clone(),
      provider: Provider::Codex,
    };
    let handle = self.connected_codex_mcp_thread(binding, &target, native_id)?;
    let adapter = handle.adapter();
    if !target.matches(&adapter.descriptor()) {
      return Err(stale_runtime());
    }

    let result = tokio::time::timeout(
      STATUS_TIMEOUT,
      adapter.codex_mcp_server_status(&binding.target, server_name),
    )
    .await;

    let current = self.connected_codex_mcp_thread(binding, &target, native_id)?;
    if !Arc::ptr_eq(&current, &handle) || !target.matches(&adapter.descriptor()) {
      return Err(stale_runtime());
    }
    status_result(result)
  }

  fn connected_codex_mcp_thread(
    &self,
    binding: &SessionBinding,
    target: &RuntimeTarget,
    native_id: &str,
  ) -> Result<Arc<dyn RuntimeHandle>, InteractionError> {
    self.check_binding(binding, Some(Provider::Codex))?;
    let handle = self.connected_mcp_runtime(target)?;
    let snapshot = self
      .0
      .interactions
      .snapshot(&target.runtime_id)
      .filter(|snapshot| target.matches(&snapshot.descriptor))
      .ok_or_else(stale_runtime)?;
    if !snapshot.connected
      || snapshot.recovery_required
      || snapshot.reattach_required
      || !snapshot
        .states
        .iter()
        .any(|state| state.session_id.as_deref() == Some(native_id))
    {
      return Err(InteractionError::unavailable(
        "The Codex thread has no recovered MCP status connection",
      ));
    }
    self.check_binding(binding, Some(Provider::Codex))?;
    Ok(handle)
  }

  fn connected_mcp_runtime(&self, target: &RuntimeTarget) -> Result<Arc<dyn RuntimeHandle>, InteractionError> {
    self.ensure_open().map_err(InteractionError::unavailable)?;
    let state = self.0.state.lock().unwrap_or_else(|error| error.into_inner());
    state
      .runtimes
      .get(&target.runtime_id)
      .filter(|record| {
        record.info.instance_id == target.expected_instance_id
          && record.info.provider == target.provider
          && record.info.status == "connected"
      })
      .map(|record| record.handle.clone())
      .ok_or_else(stale_runtime)
  }
}

fn mcp_apply_receipt_conflict() -> InteractionError {
  InteractionError::new(
    ErrorKind::Conflict,
    "This request ID was already used for another runtime action or prepared MCP activation",
  )
}
