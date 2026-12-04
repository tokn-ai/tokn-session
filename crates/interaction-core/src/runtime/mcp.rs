//! Bounded runtime status reads without profile resolution or native activation.
use super::*;
use std::time::Duration;

const STATUS_TIMEOUT: Duration = Duration::from_secs(25);

fn stale_runtime() -> InteractionError {
  InteractionError::new(
    ErrorKind::StaleTarget,
    "The selected runtime instance is no longer connected; refresh its status",
  )
}

impl<H: RuntimeHost> RuntimeCoordinator<H> {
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
    let status = result
      .map_err(|_| InteractionError::unavailable("MCP server status request timed out"))?
      .map_err(|error| match error.kind {
        ErrorKind::Unsupported => InteractionError::unsupported("This runtime cannot inspect MCP server status"),
        ErrorKind::StaleTarget => stale_runtime(),
        _ => InteractionError::unavailable("Could not read MCP server status from the runtime"),
      })?;
    status.validate()?;
    Ok(status)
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
