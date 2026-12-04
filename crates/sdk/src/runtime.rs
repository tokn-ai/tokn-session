use crate::{Client, Error, Uuid};
use serde_json::json;
use tokn_viewer_core::rpc_runtime::{RpcCloseRuntimeRequest, RpcCloseRuntimeResponse, RpcStartRuntimeRequest};

pub use tokn_viewer_core::{
  rpc_profiles::{
    RpcCredentials as RuntimeCredentials, RpcRuntimeMode as RuntimeMode, RpcRuntimeProfile as RuntimeProfile,
    RpcRuntimeProfileInput as RuntimeProfileInput, RpcRuntimeProfilesSnapshot as RuntimeProfiles,
  },
  rpc_runtime::{RpcRuntimeInfo as AgentRuntime, RpcRuntimeInventory as AgentRuntimeInventory},
};

impl Client {
  /// Read the daemon's runtime profiles and the revision used for configuration changes.
  pub async fn runtime_profiles(&self) -> Result<RuntimeProfiles, Error> {
    self.command("get_rpc_runtime_profiles", json!({})).await
  }

  /// Save a profile if the configuration revision still matches.
  pub async fn save_runtime_profile(
    &self,
    expected_revision: u64,
    profile: RuntimeProfileInput,
  ) -> Result<RuntimeProfiles, Error> {
    self
      .request(
        "save_rpc_runtime_profile",
        tokn_viewer_core::rpc_profiles::RpcSaveProfileRequest {
          expected_revision,
          profile,
        },
      )
      .await
  }

  /// Read connected runtimes and daemon-owned session workers.
  pub async fn runtime_inventory(&self) -> Result<AgentRuntimeInventory, Error> {
    self.command("list_rpc_runtimes", json!({})).await
  }

  /// Start a managed runtime or connect to an attached one using the selected profile revision.
  pub async fn start_runtime(
    &self,
    request_id: Uuid,
    profile_id: &str,
    expected_revision: u64,
  ) -> Result<AgentRuntime, Error> {
    self
      .request(
        "start_rpc_runtime",
        RpcStartRuntimeRequest {
          request_id: request_id.to_string(),
          profile_id: profile_id.into(),
          expected_revision,
        },
      )
      .await
  }

  /// Close the exact observed instance. Attached runtimes retain their external process.
  pub async fn close_runtime(&self, request_id: Uuid, runtime: &AgentRuntime) -> Result<bool, Error> {
    let response: RpcCloseRuntimeResponse = self
      .request(
        "close_rpc_runtime",
        RpcCloseRuntimeRequest {
          request_id: request_id.to_string(),
          runtime_id: runtime.runtime_id.clone(),
          expected_instance_id: runtime.instance_id.clone(),
        },
      )
      .await?;
    if response.runtime_id != runtime.runtime_id || response.instance_id != runtime.instance_id {
      return Err(Error::InvalidResponse(
        "The daemon returned a close receipt for a different runtime".into(),
      ));
    }
    Ok(response.closed)
  }
}
