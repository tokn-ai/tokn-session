use super::ViewerClient;
use crate::Error;
use serde_json::json;

pub use tokn_session_tools::{ExternalEndpoint, ToolCopy, ToolEntry, ToolGroup, ToolInventory, ToolSource};
pub use tokn_viewer_core::{
  model::{
    BodyIndexProgress, CatalogIndexProgress, CatalogRefreshScope, IndexActivity, IndexWorkerError, ProviderBody,
    SessionIndexProgress,
  },
  relay::{RelayMode, RelaySettings, RelayStatus},
  rpc_profiles::{
    RpcProfileValidation, RpcProfileValidationIssue, RpcRemoveProfileRequest, RpcRuntimeProfile,
    RpcRuntimeProfileInput, RpcRuntimeProfilesSnapshot, RpcSaveProfileRequest,
  },
  rpc_runtime::{
    RpcCloseRuntimeRequest, RpcCloseRuntimeResponse, RpcRuntimeInfo, RpcRuntimeInventory, RpcStartRuntimeRequest,
  },
  runtimes::{
    RuntimeExecutionKind, RuntimeInfo, RuntimeKind, RuntimeOwnership, RuntimeRestartRequest, RuntimeRestartResponse,
  },
  settings::{
    MachineHostingCapability, MachineReaderSettings, MachineSettingsSnapshot, MachineSourceLocation,
    MachineSourceSettings, SourceLocationKind,
  },
};

impl ViewerClient<'_> {
  pub async fn get_session_index_progress(&self) -> Result<SessionIndexProgress, Error> {
    self.client.command("get_session_index_progress", json!({})).await
  }

  pub async fn retry_session_index(&self) -> Result<SessionIndexProgress, Error> {
    self.client.command("retry_session_index", json!({})).await
  }

  pub async fn get_relay_status(&self) -> Result<RelayStatus, Error> {
    self.client.command("get_relay_status", json!({})).await
  }

  pub async fn configure_relay(&self, settings: RelaySettings) -> Result<RelayStatus, Error> {
    self
      .client
      .command("configure_relay", json!({ "settings": settings }))
      .await
  }

  pub async fn get_machine_settings(&self) -> Result<MachineSettingsSnapshot, Error> {
    self.client.command("get_machine_settings", json!({})).await
  }

  pub async fn get_tool_inventory(&self) -> Result<ToolInventory, Error> {
    self.client.command("get_tool_inventory", json!({})).await
  }

  pub async fn get_rpc_runtime_profiles(&self) -> Result<RpcRuntimeProfilesSnapshot, Error> {
    self.client.runtime_profiles().await
  }

  pub async fn validate_rpc_runtime_profile(
    &self,
    request: RpcRuntimeProfileInput,
  ) -> Result<RpcProfileValidation, Error> {
    self.client.request("validate_rpc_runtime_profile", request).await
  }

  pub async fn save_rpc_runtime_profile(
    &self,
    request: RpcSaveProfileRequest,
  ) -> Result<RpcRuntimeProfilesSnapshot, Error> {
    self
      .client
      .save_runtime_profile(request.expected_revision, request.profile)
      .await
  }

  pub async fn delete_rpc_runtime_profile(
    &self,
    request: RpcRemoveProfileRequest,
  ) -> Result<RpcRuntimeProfilesSnapshot, Error> {
    self.client.request("delete_rpc_runtime_profile", request).await
  }

  pub async fn list_rpc_runtimes(&self) -> Result<RpcRuntimeInventory, Error> {
    self.client.runtime_inventory().await
  }

  pub async fn start_rpc_runtime(&self, request: RpcStartRuntimeRequest) -> Result<RpcRuntimeInfo, Error> {
    self.client.request("start_rpc_runtime", request).await
  }

  pub async fn close_rpc_runtime(&self, request: RpcCloseRuntimeRequest) -> Result<RpcCloseRuntimeResponse, Error> {
    let response: RpcCloseRuntimeResponse = self.client.request("close_rpc_runtime", &request).await?;
    if response.runtime_id != request.runtime_id || response.instance_id != request.expected_instance_id {
      return Err(Error::InvalidResponse(
        "The daemon returned a close receipt for a different runtime".into(),
      ));
    }
    Ok(response)
  }

  pub async fn restart_rpc_session_worker(
    &self,
    request: RuntimeRestartRequest,
  ) -> Result<RuntimeRestartResponse, Error> {
    let response: RuntimeRestartResponse = self.client.request("restart_rpc_session_worker", &request).await?;
    if response.runtime_id != request.runtime_id || response.request_id != request.request_id {
      return Err(Error::InvalidResponse(
        "The daemon returned a restart receipt for a different worker".into(),
      ));
    }
    Ok(response)
  }

  pub async fn list_reader_runtimes(&self) -> Result<Vec<RuntimeInfo>, Error> {
    self.client.command("list_reader_runtimes", json!({})).await
  }

  pub async fn restart_reader_runtime(&self, request: RuntimeRestartRequest) -> Result<(), Error> {
    self.client.request("restart_reader_runtime", request).await
  }
}
