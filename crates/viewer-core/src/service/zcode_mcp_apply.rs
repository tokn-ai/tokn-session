//! Apply saved settings in place to one exact managed ZCode activation.
use super::{
  ViewerService,
  session_extensions::{exact_zcode_session_identity, live_binding},
};
use crate::{
  model::{ViewerProvider, decode_session_key},
  rpc_runtime::{RpcSessionBinding, zcode_session_mcp},
  session_supervisor::VerifiedSession,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
pub use tokn_interaction_core::runtime::{PreparedSessionMcpApply, SessionMcpApplyStatus};
use tokn_interaction_core::{ErrorKind, InteractionError};
use uuid::Uuid;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PrepareSessionMcpApplyRequest {
  pub session_key: String,
  pub request_id: Uuid,
  pub expected_revision: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SessionMcpApplyReceipt {
  pub prepared: PreparedSessionMcpApply,
  pub status: SessionMcpApplyStatus,
}

impl ViewerService {
  /// Inspect the exact live activation and the caller's observed saved revision.
  /// Preparing does not reserve the runtime, send input, or start a session.
  pub async fn prepare_session_mcp_apply(
    &self,
    request: PrepareSessionMcpApplyRequest,
  ) -> Result<PreparedSessionMcpApply, InteractionError> {
    self.check_zcode_mcp_apply_scope(&request.session_key)?;
    if request.request_id.is_nil() {
      return Err(InteractionError::invalid("Use a nonzero request ID"));
    }
    let target = self.zcode_mcp_apply_target(&request.session_key).await?;
    let _guard = self.sessions.gate(&target).await;
    let storage = self.zcode_mcp_configuration_storage()?;
    let binding = self.zcode_mcp_apply_binding(&target, None)?;
    let expected_revision = request.expected_revision;
    tokio::task::spawn_blocking(move || {
      let identity = exact_zcode_session_identity(&target)?;
      let (revision, _) = zcode_session_mcp::status(&storage, &identity)?;
      if revision != expected_revision {
        return Err(InteractionError::new(
          ErrorKind::Conflict,
          "The saved ZCode MCP revision changed. Refresh its configuration before preparing.",
        ));
      }
      Ok(())
    })
    .await
    .map_err(|_| InteractionError::unavailable("Could not verify the saved ZCode MCP revision"))??;
    let expected_generation = self.sessions.runtimes.inspect_zcode_mcp_activation(&binding).await?;
    Ok(PreparedSessionMcpApply {
      session_key: request.session_key,
      runtime_id: binding.target.runtime_id,
      instance_id: binding.target.instance_id,
      request_id: request.request_id,
      expected_generation,
      expected_revision,
    })
  }

  pub async fn apply_session_mcp_configuration(
    &self,
    prepared: PreparedSessionMcpApply,
  ) -> Result<SessionMcpApplyReceipt, InteractionError> {
    self.check_zcode_mcp_apply_scope(&prepared.session_key)?;
    let service = self.clone();
    let request = prepared.clone();
    let status = self
      .sessions
      .runtimes
      .run_zcode_mcp_apply(&prepared, async move {
        match service.apply_prepared_zcode_mcp(&request).await {
          Ok(generation) => SessionMcpApplyStatus::Applied { generation },
          Err(error) if error.kind == ErrorKind::Uncertain => SessionMcpApplyStatus::Unknown,
          Err(error) => SessionMcpApplyStatus::NotApplied { error },
        }
      })
      .await?;
    Ok(SessionMcpApplyReceipt { prepared, status })
  }

  /// Return exact retained evidence, or Unknown without contacting a runtime.
  pub async fn get_session_mcp_apply_receipt(
    &self,
    prepared: PreparedSessionMcpApply,
  ) -> Result<SessionMcpApplyReceipt, InteractionError> {
    self.check_zcode_mcp_apply_scope(&prepared.session_key)?;
    let status = self.sessions.runtimes.zcode_mcp_apply_receipt(&prepared)?;
    Ok(SessionMcpApplyReceipt { prepared, status })
  }

  async fn apply_prepared_zcode_mcp(&self, prepared: &PreparedSessionMcpApply) -> Result<u64, InteractionError> {
    let target = self.zcode_mcp_apply_target(&prepared.session_key).await?;
    let _guard = self.sessions.gate(&target).await;
    let binding = self.zcode_mcp_apply_binding(&target, Some(prepared))?;
    // This blocks actor ingress after the idle preflight and rejects any
    // already pending or uncertain message/control on this exact session.
    let _transition = self
      .input_broker
      .0
      .begin_transition(&target.input.identity())
      .map_err(|_| {
        InteractionError::new(
          ErrorKind::Conflict,
          "ZCode input or another session transition is pending or uncertain",
        )
      })?;
    let storage = self.zcode_mcp_configuration_storage()?;
    let expected_revision = prepared.expected_revision;
    let servers = tokio::task::spawn_blocking(move || {
      let identity = exact_zcode_session_identity(&target)?;
      zcode_session_mcp::at_revision(&storage, &identity, expected_revision)
    })
    .await
    .map_err(|_| InteractionError::unavailable("Could not verify the saved ZCode MCP revision"))??;
    self
      .sessions
      .runtimes
      .apply_zcode_mcp_configuration(&binding, prepared.expected_generation, &servers)
      .await
  }

  fn check_zcode_mcp_apply_scope(&self, session_key: &str) -> Result<(), InteractionError> {
    self.check_managed_workspace().map_err(InteractionError::unsupported)?;
    if decode_session_key(session_key)
      .map_err(InteractionError::invalid)?
      .provider
      != ViewerProvider::ZCode
    {
      return Err(InteractionError::unsupported(
        "Applying saved MCP settings in place requires a managed ZCode session",
      ));
    }
    Ok(())
  }

  async fn zcode_mcp_apply_target(&self, session_key: &str) -> Result<VerifiedSession, InteractionError> {
    let target = self
      .control_target(session_key.into())
      .await
      .map_err(InteractionError::unavailable)?;
    if target.session_key != session_key {
      return Err(InteractionError::invalid(
        "Use the exact session key reported by the daemon",
      ));
    }
    Ok(target)
  }

  fn zcode_mcp_apply_binding(
    &self,
    target: &VerifiedSession,
    prepared: Option<&PreparedSessionMcpApply>,
  ) -> Result<RpcSessionBinding, InteractionError> {
    let binding = live_binding(
      &self.sessions.runtimes,
      &target.session_key,
      prepared.map(|request| request.instance_id.as_str()),
    )?;
    if binding.target.session_id.as_deref() != Some(target.input.session_id.as_str())
      || prepared.is_some_and(|request| request.runtime_id != binding.target.runtime_id)
    {
      return Err(InteractionError::new(
        ErrorKind::StaleTarget,
        "The observed ZCode session runtime changed",
      ));
    }
    Ok(binding)
  }

  fn zcode_mcp_configuration_storage(&self) -> Result<PathBuf, InteractionError> {
    self
      .sessions
      .creation_path
      .as_deref()
      .and_then(Path::parent)
      .map(Path::to_path_buf)
      .ok_or_else(|| InteractionError::unavailable("The private session configuration directory is unavailable"))
  }
}
