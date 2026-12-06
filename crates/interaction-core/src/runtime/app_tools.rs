//! Exact managed Codex app callback routes without native activation.
use super::*;
use crate::app_tools::{AppToolCall, AppToolReceiptStatus, AppToolResult, validate_response, validate_roster};
use std::time::Duration;
use tokio::sync::watch;

const APP_TOOL_TIMEOUT: Duration = Duration::from_secs(25);

impl<H: RuntimeHost> RuntimeCoordinator<H> {
  /// Distinguish an exact suspended session from an ordinary cold session.
  pub fn app_tool_binding(&self, key: &str) -> Result<Option<SessionBinding>, InteractionError> {
    let state = self.0.state.lock().unwrap_or_else(|error| error.into_inner());
    if state.suspended_bindings.contains_key(key) {
      return Err(InteractionError::unavailable(
        "Attach this suspended session to recover its app tool calls",
      ));
    }
    Ok(state.bindings.get(key).cloned())
  }

  pub fn subscribe_app_tool_invalidations(&self) -> watch::Receiver<()> {
    self.0.interactions.subscribe_app_tool_invalidations()
  }

  /// Resolve a validated hint to published keys on the exact managed Codex thread.
  pub fn app_tool_notification_keys(&self, event: &RuntimeEvent) -> Vec<String> {
    let RuntimeEventKind::AppToolCallsChanged = event.kind else {
      return Vec::new();
    };
    let Some(native_id) = event.session_id.as_deref() else {
      return Vec::new();
    };
    let state = self.0.state.lock().unwrap_or_else(|error| error.into_inner());
    let current = state.runtimes.get(&event.runtime_id).is_some_and(|record| {
      record.info.instance_id == event.instance_id
        && record.info.provider == Provider::Codex
        && record.info.ownership == Ownership::Managed
        && matches!(record.info.status.as_str(), "connected" | "recovery_required")
    });
    if !current {
      return Vec::new();
    }
    state.runtime_session_keys(&event.runtime_id, &event.instance_id, |binding| {
      binding.target.session_id.as_deref() == Some(native_id)
    })
  }

  pub async fn pending_app_tool_calls(&self, binding: &SessionBinding) -> Result<Vec<AppToolCall>, InteractionError> {
    let adapter = self.app_tool_adapter(binding)?;
    let epoch = self.app_tool_baseline_epoch(binding)?;
    let calls = tokio::time::timeout(APP_TOOL_TIMEOUT, adapter.pending_app_tool_calls(&binding.target)).await;
    self.recheck_app_tool_adapter(binding, &adapter, Some(epoch))?;
    let calls = calls.map_err(|_| InteractionError::unavailable("App tool call inspection timed out"))??;
    validate_roster(&calls)?;
    Ok(calls)
  }

  pub async fn respond_to_app_tool_call(
    &self,
    binding: &SessionBinding,
    call_id: &str,
    request_id: &str,
    result: &AppToolResult,
  ) -> Result<AppToolReceiptStatus, InteractionError> {
    validate_response(call_id, request_id, result)?;
    let adapter = self.app_tool_adapter(binding)?;
    let epoch = self.app_tool_baseline_epoch(binding)?;
    let receipt = tokio::time::timeout(
      APP_TOOL_TIMEOUT,
      adapter.respond_to_app_tool_call(&binding.target, call_id, request_id, result),
    )
    .await;
    if self.recheck_app_tool_adapter(binding, &adapter, Some(epoch)).is_err() {
      return Ok(AppToolReceiptStatus::Unknown);
    }
    receipt.unwrap_or(Ok(AppToolReceiptStatus::Unknown))
  }

  pub async fn app_tool_receipt(
    &self,
    binding: &SessionBinding,
    call_id: &str,
    request_id: &str,
    result: &AppToolResult,
  ) -> Result<AppToolReceiptStatus, InteractionError> {
    validate_response(call_id, request_id, result)?;
    let adapter = self.app_tool_adapter(binding)?;
    let receipt = tokio::time::timeout(
      APP_TOOL_TIMEOUT,
      adapter.app_tool_receipt(&binding.target, call_id, request_id, result),
    )
    .await;
    self.recheck_app_tool_adapter(binding, &adapter, None)?;
    receipt.map_err(|_| InteractionError::unavailable("App tool receipt inspection timed out"))?
  }

  fn app_tool_adapter(&self, binding: &SessionBinding) -> Result<Arc<dyn InteractionAdapter>, InteractionError> {
    if binding.target.session_id.is_none() {
      return Err(stale_app_tool_target());
    }
    let target = RuntimeTarget {
      runtime_id: binding.target.runtime_id.clone(),
      expected_instance_id: binding.target.instance_id.clone(),
      provider: Provider::Codex,
    };
    let handle = self.app_tool_handle(binding)?;
    let adapter = handle.adapter();
    let descriptor = adapter.descriptor();
    if !target.matches(&descriptor) || descriptor.ownership != Ownership::Managed {
      return Err(stale_app_tool_target());
    }
    if !Arc::ptr_eq(&handle, &self.app_tool_handle(binding)?) {
      return Err(stale_app_tool_target());
    }
    Ok(adapter)
  }

  fn app_tool_handle(&self, binding: &SessionBinding) -> Result<Arc<dyn RuntimeHandle>, InteractionError> {
    self.ensure_open().map_err(InteractionError::unavailable)?;
    let state = self.0.state.lock().unwrap_or_else(|error| error.into_inner());
    if !state
      .bindings
      .get(&binding.session_key)
      .is_some_and(|current| current.target == binding.target && current.profile_id == binding.profile_id)
    {
      return Err(stale_app_tool_target());
    }
    let record = state
      .runtimes
      .get(&binding.target.runtime_id)
      .filter(|record| {
        record.info.instance_id == binding.target.instance_id
          && record.info.provider == Provider::Codex
          && matches!(record.info.status.as_str(), "connected" | "recovery_required")
      })
      .ok_or_else(stale_app_tool_target)?;
    if record.info.ownership != Ownership::Managed {
      return Err(InteractionError::unsupported(
        "App tool calls require a managed Codex runtime",
      ));
    }
    Ok(record.handle.clone())
  }

  fn app_tool_baseline_epoch(&self, binding: &SessionBinding) -> Result<u64, InteractionError> {
    let baseline = self.0.interactions.session_baseline(&binding.target)?;
    baseline
      .recovered
      .then_some(baseline.epoch)
      .ok_or_else(|| InteractionError::unavailable("The Codex app tool connection needs recovery for this session"))
  }

  fn recheck_app_tool_adapter(
    &self,
    binding: &SessionBinding,
    adapter: &Arc<dyn InteractionAdapter>,
    epoch: Option<u64>,
  ) -> Result<(), InteractionError> {
    let current = self.app_tool_adapter(binding)?;
    if !Arc::ptr_eq(adapter, &current) {
      return Err(stale_app_tool_target());
    }
    if let Some(epoch) = epoch
      && self.app_tool_baseline_epoch(binding)? != epoch
    {
      return Err(InteractionError::unavailable(
        "The Codex app tool connection changed during the request",
      ));
    }
    Ok(())
  }
}

fn stale_app_tool_target() -> InteractionError {
  InteractionError::new(ErrorKind::StaleTarget, "The selected Codex app tool binding changed")
}
