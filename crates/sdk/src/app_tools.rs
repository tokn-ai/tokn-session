use serde::{Deserialize, Serialize};
use tokn_interaction_core::app_tools::validate_roster;
use tokn_session_service::interaction::SessionControlRequest;
use tokn_viewer_core::service::{RespondSessionAppToolCallRequest, SessionAppToolCalls};

use crate::{Error, InteractionError, Session, Uuid};

pub use tokn_interaction_core::app_tools::{AppToolCall, AppToolReceiptStatus, AppToolResult};

/// A tool call observed on one exact session and runtime instance. Treat a
/// serialized observation as private because it contains the call arguments.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PendingAppToolCall {
  call: AppToolCall,
  session_key: String,
  runtime_id: String,
  instance_id: String,
}

impl PendingAppToolCall {
  pub fn call(&self) -> &AppToolCall {
    &self.call
  }
}

impl Session {
  /// Inspect live app-owned calls without starting or resuming a runtime.
  /// A managed launch must have published its session key first.
  pub async fn pending_app_tool_calls(&self) -> Result<Vec<PendingAppToolCall>, Error> {
    let session_key = self.published_session_key().await?;
    let response: Result<SessionAppToolCalls, InteractionError> = self
      .client
      .request(
        "list_session_app_tool_calls",
        SessionControlRequest {
          session_key: session_key.clone(),
        },
      )
      .await?;
    observed_calls(session_key, response?)
  }

  /// Submit a result for the observed native call. Retry with the original
  /// observation, request ID, and result after an ambiguous outcome.
  pub async fn respond_to_app_tool_call(
    &self,
    observed: &PendingAppToolCall,
    request_id: Uuid,
    result: AppToolResult,
  ) -> Result<AppToolReceiptStatus, Error> {
    let request = self.app_tool_request(observed, request_id, result).await?;
    let status: Result<AppToolReceiptStatus, InteractionError> =
      self.client.request("respond_session_app_tool_call", request).await?;
    Ok(status?)
  }

  /// Read evidence of the exact native write without sending it again.
  /// `Sent` confirms a write to the runtime, while native events report
  /// whether the turn continued.
  pub async fn app_tool_receipt(
    &self,
    observed: &PendingAppToolCall,
    request_id: Uuid,
    result: &AppToolResult,
  ) -> Result<AppToolReceiptStatus, Error> {
    let request = self.app_tool_request(observed, request_id, result.clone()).await?;
    let status: Result<AppToolReceiptStatus, InteractionError> =
      self.client.request("get_session_app_tool_receipt", request).await?;
    Ok(status?)
  }

  async fn app_tool_request(
    &self,
    observed: &PendingAppToolCall,
    request_id: Uuid,
    result: AppToolResult,
  ) -> Result<RespondSessionAppToolCallRequest, Error> {
    if request_id.is_nil() {
      return Err(Error::InvalidRequest(
        "Use a non-nil app tool result request ID.".into(),
      ));
    }
    if self.published_session_key().await? != observed.session_key {
      return Err(Error::InvalidRequest(
        "This tool call belongs to a different session.".into(),
      ));
    }
    Ok(RespondSessionAppToolCallRequest {
      session_key: observed.session_key.clone(),
      runtime_id: observed.runtime_id.clone(),
      instance_id: observed.instance_id.clone(),
      call_id: observed.call.id.clone(),
      request_id: request_id.to_string(),
      result,
    })
  }
}

fn observed_calls(session_key: String, response: SessionAppToolCalls) -> Result<Vec<PendingAppToolCall>, Error> {
  if response.session_key != session_key {
    return Err(Error::InvalidResponse(
      "The daemon returned tool calls for a different session.".into(),
    ));
  }
  if response.calls.is_empty() {
    return Ok(Vec::new());
  }
  let (Some(runtime_id), Some(instance_id)) = (
    response.runtime_id.filter(|id| !id.is_empty()),
    response.instance_id.filter(|id| !id.is_empty()),
  ) else {
    return Err(Error::InvalidResponse(
      "The daemon returned tool calls without an exact runtime instance.".into(),
    ));
  };
  validate_roster(&response.calls).map_err(|error| Error::InvalidResponse(error.message))?;
  Ok(
    response
      .calls
      .into_iter()
      .map(|call| PendingAppToolCall {
        call,
        session_key: session_key.clone(),
        runtime_id: runtime_id.clone(),
        instance_id: instance_id.clone(),
      })
      .collect(),
  )
}
