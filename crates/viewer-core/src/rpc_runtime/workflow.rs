//! Explicit-input workflow over saved host runtime configuration. Inspection
//! never calls this activation path.
use super::*;
use std::path::Path;
use tokn_interaction_core::app_tools::{AppToolCall, AppToolReceiptStatus, AppToolResult};
use tokn_interaction_core::runtime::{PreparedSessionMcpApply, SessionMcpApplyStatus};

impl RpcRuntimeManager {
  pub(crate) fn app_tool_binding(&self, key: &str) -> Result<Option<RpcSessionBinding>, InteractionError> {
    self
      .0
      .runtimes
      .app_tool_binding(key)
      .map(|binding| binding.map(Into::into))
  }

  pub(crate) async fn pending_app_tool_calls(
    &self,
    binding: &RpcSessionBinding,
  ) -> Result<Vec<AppToolCall>, InteractionError> {
    self.0.runtimes.pending_app_tool_calls(&binding.into()).await
  }

  pub(crate) async fn respond_to_app_tool_call(
    &self,
    binding: &RpcSessionBinding,
    call_id: &str,
    request_id: &str,
    result: &AppToolResult,
  ) -> Result<AppToolReceiptStatus, InteractionError> {
    self
      .0
      .runtimes
      .respond_to_app_tool_call(&binding.into(), call_id, request_id, result)
      .await
  }

  pub(crate) async fn app_tool_receipt(
    &self,
    binding: &RpcSessionBinding,
    call_id: &str,
    request_id: &str,
    result: &AppToolResult,
  ) -> Result<AppToolReceiptStatus, InteractionError> {
    self
      .0
      .runtimes
      .app_tool_receipt(&binding.into(), call_id, request_id, result)
      .await
  }
  pub(crate) async fn run_zcode_mcp_apply(
    &self,
    prepared: &PreparedSessionMcpApply,
    operation: impl std::future::Future<Output = SessionMcpApplyStatus> + Send + 'static,
  ) -> Result<SessionMcpApplyStatus, InteractionError> {
    self.0.runtimes.run_zcode_mcp_apply(prepared, operation).await
  }

  pub(crate) fn zcode_mcp_apply_receipt(
    &self,
    prepared: &PreparedSessionMcpApply,
  ) -> Result<SessionMcpApplyStatus, InteractionError> {
    self.0.runtimes.zcode_mcp_apply_receipt(prepared)
  }

  pub(crate) async fn inspect_zcode_mcp_activation(
    &self,
    binding: &RpcSessionBinding,
  ) -> Result<u64, InteractionError> {
    self.0.runtimes.inspect_zcode_mcp_activation(&binding.into()).await
  }

  pub(crate) async fn apply_zcode_mcp_configuration(
    &self,
    binding: &RpcSessionBinding,
    expected_generation: u64,
    servers: &[McpServer],
  ) -> Result<u64, InteractionError> {
    self
      .0
      .runtimes
      .apply_zcode_mcp_configuration(&binding.into(), expected_generation, servers)
      .await
  }

  pub(crate) async fn zcode_subagent_configuration_status(
    &self,
    binding: &RpcSessionBinding,
    saved: Option<&zcode_subagent_config::Saved>,
  ) -> Result<tokn_zcode_adapter::ZCodeSubagentConfigurationStatus, InteractionError> {
    self
      .0
      .runtimes
      .with_managed_session(&binding.into(), Provider::ZCode, |handle| {
        let adapter = factory::zcode_adapter(handle)?;
        if let Some(saved) = saved {
          adapter.publish_session_subagent_configuration(&binding.target, saved.revision, &saved.configuration)
        } else {
          adapter.inspect_session_subagent_configuration(&binding.target)
        }
      })
      .await
  }

  pub(crate) async fn ensure_session(
    &self,
    request_id: &str,
    session_key: &str,
    provider: Provider,
    native_id: &str,
    cwd: &Path,
  ) -> Result<RpcSessionBinding, String> {
    self
      .0
      .runtimes
      .ensure_session(request_id, session_key, provider, native_id, cwd)
      .await
      .map(Into::into)
  }

  pub(crate) async fn ensure_verified_session(
    &self,
    request_id: &str,
    session_key: &str,
    plan: tokn_interaction_core::runtime_plan::RuntimePlan,
    descriptor: tokn_interaction_core::runtime_plan::VerifiedSessionDescriptor,
  ) -> Result<RpcSessionBinding, String> {
    self
      .0
      .runtimes
      .ensure_session_with_plan(request_id, session_key, plan, descriptor)
      .await
      .map(Into::into)
  }

  pub(crate) async fn activate_for_input(
    &self,
    request_id: &str,
    session_key: &str,
    plan: tokn_interaction_core::runtime_plan::RuntimePlan,
    descriptor: tokn_interaction_core::runtime_plan::VerifiedSessionDescriptor,
    queue_text: String,
  ) -> Result<tokn_interaction_core::runtime::SessionInputActivation, InteractionError> {
    self
      .0
      .runtimes
      .activate_with_plan(request_id, session_key, plan, descriptor, Some(queue_text))
      .await
  }

  pub(crate) async fn execute_binding(
    &self,
    binding: &RpcSessionBinding,
    request_id: String,
    command: Command,
  ) -> Result<Reply, InteractionError> {
    self
      .0
      .runtimes
      .execute_binding(&binding.into(), request_id, command)
      .await
  }

  pub(crate) fn binding_snapshot(&self, key: &str) -> Option<RuntimeSnapshot> {
    self.0.runtimes.binding_snapshot(key)
  }

  pub(crate) async fn recover_binding_baseline(&self, binding: &RpcSessionBinding) -> Result<(), InteractionError> {
    self.0.runtimes.recover_binding_baseline(&binding.into()).await
  }

  pub(crate) async fn recover_suspended_session(
    &self,
    key: &str,
    provider: Provider,
    native_id: &str,
  ) -> Result<Option<RpcSessionBinding>, InteractionError> {
    self
      .0
      .runtimes
      .recover_suspended_session(key, provider, native_id)
      .await
      .map(|binding| binding.map(Into::into))
  }

  pub(crate) fn subagent_cancellation_receipt(
    &self,
    target: &SessionTarget,
    request_id: &str,
    subagent_id: &str,
    child_session_id: &str,
    execution_id: Option<&str>,
  ) -> Result<MutationReceiptStatus, InteractionError> {
    self
      .0
      .runtimes
      .subagent_cancellation_receipt(target, request_id, subagent_id, child_session_id, execution_id)
  }

  pub(crate) async fn codex_mcp_server_status(
    &self,
    binding: &RpcSessionBinding,
    server_name: &str,
  ) -> Result<CodexMcpServerState, InteractionError> {
    self
      .0
      .runtimes
      .codex_mcp_server_status(&binding.into(), server_name)
      .await
  }

  /// The viewer has already verified that this native ID belongs to the
  /// requested Grok history. Use the identified owner even after a disconnect.
  pub(crate) fn mcp_replacement_receipt(
    &self,
    native_id: &str,
    expected_instance_id: &str,
    request_id: &str,
    servers: &[McpServer],
  ) -> Result<McpReplacementReceiptStatus, InteractionError> {
    self
      .0
      .runtimes
      .mcp_replacement_receipt(Provider::Grok, native_id, expected_instance_id, request_id, servers)
  }

  pub(crate) async fn release_binding(&self, key: &str) -> Result<(), String> {
    self.0.runtimes.release_binding(key).await
  }
}
