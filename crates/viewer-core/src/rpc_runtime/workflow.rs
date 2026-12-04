//! Explicit-input workflow over saved host runtime configuration. Inspection
//! never calls this activation path.
use super::*;
use std::path::Path;

impl RpcRuntimeManager {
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

  pub(crate) async fn release_binding(&self, key: &str) -> Result<(), String> {
    self.0.runtimes.release_binding(key).await
  }
}
