//! Local daemon routes for structured app callbacks; never human approvals.
use super::ViewerService;
use crate::{
  model::{ViewerProvider, decode_session_key},
  rpc_runtime::RpcSessionBinding,
  session_supervisor::{SessionControlRequest, VerifiedSession},
};
use serde::{Deserialize, Serialize};
use tokn_interaction_core::{
  ErrorKind, InteractionError,
  app_tools::{AppToolCall, AppToolReceiptStatus, AppToolResult},
};

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionAppToolCalls {
  pub session_key: String,
  pub runtime_id: Option<String>,
  pub instance_id: Option<String>,
  pub calls: Vec<AppToolCall>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RespondSessionAppToolCallRequest {
  pub session_key: String,
  pub runtime_id: String,
  pub instance_id: String,
  pub call_id: String,
  pub request_id: String,
  pub result: AppToolResult,
}

impl ViewerService {
  /// Read the existing exact binding's pending app calls. This cannot start or attach a runtime.
  pub async fn list_session_app_tool_calls(
    &self,
    request: SessionControlRequest,
  ) -> Result<SessionAppToolCalls, InteractionError> {
    let target = self.app_tool_target(&request.session_key).await?;
    let Some(binding) = self.sessions.runtimes.app_tool_binding(&target.session_key)? else {
      return Ok(SessionAppToolCalls {
        session_key: target.session_key,
        runtime_id: None,
        instance_id: None,
        calls: Vec::new(),
      });
    };
    if binding.target.session_id.as_deref() != Some(target.input.session_id.as_str()) {
      return Err(stale_app_tool_binding());
    }
    let calls = self.sessions.runtimes.pending_app_tool_calls(&binding).await?;
    Ok(SessionAppToolCalls {
      session_key: target.session_key,
      runtime_id: Some(binding.target.runtime_id),
      instance_id: Some(binding.target.instance_id),
      calls,
    })
  }

  pub async fn respond_session_app_tool_call(
    &self,
    request: RespondSessionAppToolCallRequest,
  ) -> Result<AppToolReceiptStatus, InteractionError> {
    let binding = self.app_tool_response_binding(&request).await?;
    let manager = self.sessions.runtimes.clone();
    // A lost HTTP reply must not cancel or repeat the reverse RPC write.
    tokio::spawn(async move {
      manager
        .respond_to_app_tool_call(&binding, &request.call_id, &request.request_id, &request.result)
        .await
    })
    .await
    .unwrap_or(Ok(AppToolReceiptStatus::Unknown))
  }

  pub async fn get_session_app_tool_receipt(
    &self,
    request: RespondSessionAppToolCallRequest,
  ) -> Result<AppToolReceiptStatus, InteractionError> {
    let binding = self.app_tool_response_binding(&request).await?;
    self
      .sessions
      .runtimes
      .app_tool_receipt(&binding, &request.call_id, &request.request_id, &request.result)
      .await
  }

  async fn app_tool_target(&self, key: &str) -> Result<VerifiedSession, InteractionError> {
    self.check_managed_workspace().map_err(InteractionError::unsupported)?;
    let locator = decode_session_key(key).map_err(InteractionError::invalid)?;
    if locator.provider != ViewerProvider::Codex {
      return Err(InteractionError::unsupported(
        "App tool calls require a managed Codex session",
      ));
    }
    let target = self
      .control_target(key.to_owned())
      .await
      .map_err(|_| InteractionError::unavailable("Could not verify the selected Codex session history"))?;
    if target.session_key != key {
      return Err(InteractionError::invalid(
        "Use the exact session key reported by the daemon",
      ));
    }
    Ok(target)
  }

  async fn app_tool_response_binding(
    &self,
    request: &RespondSessionAppToolCallRequest,
  ) -> Result<RpcSessionBinding, InteractionError> {
    let target = self.app_tool_target(&request.session_key).await?;
    self
      .sessions
      .runtimes
      .app_tool_binding(&target.session_key)?
      .filter(|binding| {
        binding.target.runtime_id == request.runtime_id
          && binding.target.instance_id == request.instance_id
          && binding.target.session_id.as_deref() == Some(target.input.session_id.as_str())
      })
      .ok_or_else(stale_app_tool_binding)
  }
}

fn stale_app_tool_binding() -> InteractionError {
  InteractionError::new(ErrorKind::StaleTarget, "The selected Codex app tool binding changed")
}
