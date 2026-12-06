//! Machine-facing RPC configuration and runtime composition; transport auth is
//! enforced by the desktop/HTTP/Hub command adapters before these methods run.
use super::*;
use crate::{
  rpc_profiles::*,
  rpc_runtime::*,
  runtimes::{RuntimeRestartRequest, RuntimeRestartResponse},
};
use tokn_interaction_core::InteractionError;

impl ViewerService {
  pub async fn get_rpc_runtime_profiles(&self) -> Result<RpcRuntimeProfilesSnapshot, String> {
    self.check_managed_workspace()?;
    let profiles = self.sessions.runtimes.profiles()?;
    tokio::task::spawn_blocking(move || profiles.snapshot())
      .await
      .map_err(|_| "Could not read runtime profiles")?
  }
  pub async fn validate_rpc_runtime_profile(
    &self,
    request: RpcRuntimeProfileInput,
  ) -> Result<RpcProfileValidation, String> {
    self.check_managed_workspace()?;
    let profiles = self.sessions.runtimes.profiles()?;
    tokio::task::spawn_blocking(move || profiles.validate(request))
      .await
      .map_err(|_| "Could not validate runtime profile")?
  }
  pub async fn save_rpc_runtime_profile(
    &self,
    request: RpcSaveProfileRequest,
  ) -> Result<RpcRuntimeProfilesSnapshot, String> {
    self.check_managed_workspace()?;
    let profiles = self.sessions.runtimes.profiles()?;
    let snapshot = tokio::task::spawn_blocking(move || profiles.save(request))
      .await
      .map_err(|_| "Could not save runtime profile")??;
    self.sessions.runtimes.changed();
    Ok(snapshot)
  }
  pub async fn save_grok_runtime_profile(
    &self,
    request: RpcSaveGrokProfileRequest,
  ) -> Result<RpcRuntimeProfilesSnapshot, String> {
    self.check_managed_workspace()?;
    let profiles = self.sessions.runtimes.profiles()?;
    let snapshot = tokio::task::spawn_blocking(move || profiles.save_grok_profile(request))
      .await
      .map_err(|_| "Could not save Grok runtime profile")??;
    self.sessions.runtimes.changed();
    Ok(snapshot)
  }
  pub async fn save_codex_runtime_profile(
    &self,
    request: RpcSaveCodexProfileRequest,
  ) -> Result<RpcRuntimeProfilesSnapshot, String> {
    self.check_managed_workspace()?;
    let profiles = self.sessions.runtimes.profiles()?;
    let snapshot = tokio::task::spawn_blocking(move || profiles.save_codex_profile(request))
      .await
      .map_err(|_| "Could not save Codex runtime profile")??;
    self.sessions.runtimes.changed();
    Ok(snapshot)
  }
  pub async fn set_codex_web_search_policy(
    &self,
    request: RpcSetCodexWebSearchPolicyRequest,
  ) -> Result<RpcRuntimeProfilesSnapshot, String> {
    self.check_managed_workspace()?;
    let profiles = self.sessions.runtimes.profiles()?;
    let snapshot = tokio::task::spawn_blocking(move || profiles.set_codex_web_search_policy(request))
      .await
      .map_err(|_| "Could not save the Codex web search policy")??;
    self.sessions.runtimes.changed();
    Ok(snapshot)
  }
  pub async fn set_codex_view_image_policy(
    &self,
    request: RpcSetCodexViewImagePolicyRequest,
  ) -> Result<RpcRuntimeProfilesSnapshot, String> {
    self.check_managed_workspace()?;
    let profiles = self.sessions.runtimes.profiles()?;
    let snapshot = tokio::task::spawn_blocking(move || profiles.set_codex_view_image_policy(request))
      .await
      .map_err(|_| "Could not save the Codex view_image policy")??;
    self.sessions.runtimes.changed();
    Ok(snapshot)
  }
  pub async fn set_codex_mcp_servers(
    &self,
    request: RpcSetCodexMcpServersRequest,
  ) -> Result<RpcRuntimeProfilesSnapshot, String> {
    self.check_managed_workspace()?;
    let profiles = self.sessions.runtimes.profiles()?;
    let snapshot = tokio::task::spawn_blocking(move || profiles.set_codex_mcp_servers(request))
      .await
      .map_err(|_| "Could not save managed Codex MCP servers")??;
    self.sessions.runtimes.changed();
    Ok(snapshot)
  }
  pub async fn compare_codex_mcp_servers(
    &self,
    request: RpcCompareCodexMcpServersRequest,
  ) -> Result<CodexMcpConfigurationMatch, String> {
    self.check_managed_workspace()?;
    let profiles = self.sessions.runtimes.profiles()?;
    tokio::task::spawn_blocking(move || profiles.compare_codex_mcp_servers(request))
      .await
      .map_err(|_| "Could not compare saved Codex MCP servers")?
  }
  pub async fn set_codex_subagents(
    &self,
    request: RpcSetCodexSubagentsRequest,
  ) -> Result<RpcRuntimeProfilesSnapshot, String> {
    self.check_managed_workspace()?;
    let profiles = self.sessions.runtimes.profiles()?;
    let snapshot = tokio::task::spawn_blocking(move || profiles.set_codex_subagents(request))
      .await
      .map_err(|_| "Could not save managed Codex subagents")??;
    self.sessions.runtimes.changed();
    Ok(snapshot)
  }
  pub async fn compare_codex_subagents(
    &self,
    request: RpcCompareCodexSubagentsRequest,
  ) -> Result<CodexSubagentConfigurationMatch, String> {
    self.check_managed_workspace()?;
    let profiles = self.sessions.runtimes.profiles()?;
    tokio::task::spawn_blocking(move || profiles.compare_codex_subagents(request))
      .await
      .map_err(|_| "Could not compare saved Codex subagents")?
  }
  pub async fn set_grok_web_policy(
    &self,
    request: RpcSetGrokWebPolicyRequest,
  ) -> Result<RpcRuntimeProfilesSnapshot, String> {
    self.check_managed_workspace()?;
    let profiles = self.sessions.runtimes.profiles()?;
    let snapshot = tokio::task::spawn_blocking(move || profiles.set_grok_web_policy(request))
      .await
      .map_err(|_| "Could not save the Grok web policy")??;
    self.sessions.runtimes.changed();
    Ok(snapshot)
  }
  pub async fn set_opencode_runtime_extensions(
    &self,
    request: RpcSetOpenCodeExtensionsRequest,
  ) -> Result<RpcRuntimeProfilesSnapshot, String> {
    self.check_managed_workspace()?;
    let profiles = self.sessions.runtimes.profiles()?;
    let snapshot = tokio::task::spawn_blocking(move || profiles.set_opencode_extensions(request))
      .await
      .map_err(|_| "Could not save OpenCode runtime extensions")??;
    self.sessions.runtimes.changed();
    Ok(snapshot)
  }
  pub async fn compare_opencode_runtime_extensions(
    &self,
    request: RpcCompareOpenCodeExtensionsRequest,
  ) -> Result<RpcOpenCodeExtensionsMatch, String> {
    self.check_managed_workspace()?;
    let profiles = self.sessions.runtimes.profiles()?;
    tokio::task::spawn_blocking(move || profiles.compare_opencode_extensions(request))
      .await
      .map_err(|_| "Could not compare saved OpenCode runtime extensions")?
  }
  pub async fn list_opencode_runtime_mcp_servers(
    &self,
    request: RpcOpenCodeMcpStatusRequest,
  ) -> Result<RpcOpenCodeMcpStatus, InteractionError> {
    self.check_managed_workspace().map_err(InteractionError::unavailable)?;
    self.sessions.runtimes.opencode_mcp_status(request).await
  }
  pub async fn delete_rpc_runtime_profile(
    &self,
    request: RpcRemoveProfileRequest,
  ) -> Result<RpcRuntimeProfilesSnapshot, String> {
    self.check_managed_workspace()?;
    self.sessions.runtimes.remove_profile(request).await
  }
  pub async fn list_rpc_runtimes(&self) -> Result<RpcRuntimeInventory, String> {
    self.check_managed_workspace()?;
    let mut inventory = self.sessions.runtimes.inventory();
    inventory.session_workers = self.session_workers();
    Ok(inventory)
  }
  /// Local inspection targets the exact live instance, including session-scoped Pi workers.
  pub fn runtime_instance_status(&self, instance_id: &str) -> Result<serde_json::Value, String> {
    self.check_managed_workspace()?;
    if let Some(status) = self.sessions.runtimes.instance_status(instance_id) {
      return Ok(status);
    }
    let (worker, session) = self
      .sessions
      .managed
      .worker_instance(instance_id, self.runtime_owner)
      .ok_or("No runtime has that instance ID. Refresh the runtime inventory.")?;
    let pending: Vec<_> = session
      .pending_dialog
      .into_iter()
      .map(|dialog| {
        serde_json::json!({
          "interaction_id": dialog.dialog_id, "kind": dialog.kind, "title": dialog.title
        })
      })
      .collect();
    Ok(serde_json::json!({"runtime": worker, "sessions": [{
      "session_id": session.session_id, "state": {"status": session.status}, "pending_interactions": pending
    }]}))
  }

  pub async fn start_rpc_runtime(&self, request: RpcStartRuntimeRequest) -> Result<RpcRuntimeInfo, String> {
    self.check_managed_workspace()?;
    self.sessions.runtimes.start(request).await
  }
  pub async fn close_rpc_runtime(&self, request: RpcCloseRuntimeRequest) -> Result<RpcCloseRuntimeResponse, String> {
    self.check_managed_workspace()?;
    self.sessions.runtimes.close(request).await
  }

  pub async fn restart_rpc_session_worker(
    &self,
    request: RuntimeRestartRequest,
  ) -> Result<RuntimeRestartResponse, String> {
    self.check_managed_workspace()?;
    if !request.runtime_id.starts_with("pi:") {
      return Err("Unknown Pi session worker".into());
    }
    self.sessions.managed.restart_worker(request).await
  }
  /// Internal composition API for a host-verified history selection. Session
  /// controls will consume these bindings without replacing historical readers.
  pub async fn bind_rpc_session(&self, request: RpcBindSessionRequest) -> Result<RpcSessionBinding, String> {
    self.check_managed_workspace()?;
    uuid::Uuid::parse_str(&request.request_id).map_err(|_| "Invalid binding request ID")?;
    let service = self.clone();
    let key = encode_session_key(&decode_session_key(&request.session_key)?)?;
    let canonical_key = key.clone();
    let (provider, native_id) = tokio::task::spawn_blocking(move || service.verify_rpc_history(&key))
      .await
      .map_err(|_| "Could not verify session history")??;
    if tokn_interaction_core::CoordinatorToolEndpoint::is_runtime_profile_id(&request.profile_id)
      || (tokn_interaction_core::creation::supports_coordinator_tools(provider)
        && self
          .creation_manager()?
          .coordinator_for_native(provider, &native_id)?
          .is_some())
    {
      return Err("Coordinator runtimes bind only through their verified creation receipt".into());
    }
    self
      .sessions
      .runtimes
      .bind(
        request.request_id,
        canonical_key,
        request.profile_id,
        request.expected_instance_id,
        native_id,
        provider,
      )
      .await
  }
  pub async fn get_rpc_session_binding(
    &self,
    request: RpcSessionBindingRequest,
  ) -> Result<Option<RpcSessionBinding>, String> {
    self.check_managed_workspace()?;
    self.validate_session_key(&request.session_key)?;
    let key = encode_session_key(&decode_session_key(&request.session_key)?)?;
    Ok(self.sessions.runtimes.binding(&key))
  }
  pub(super) fn verify_opencode_control(&self, locator: &SessionLocator) -> Result<(), String> {
    use tokn_session_opencode::{OpenCodeHistoryFormat, OpenCodeSessionSource};
    // The creation catalog also holds the scope for an explicit resume.
    let creations = self.creation_manager().ok();
    match OpenCodeSessionSource::new(Some(locator.source_path.clone())).history_format_exact(&locator.session_id)? {
      OpenCodeHistoryFormat::V2 => Ok(()),
      OpenCodeHistoryFormat::Empty
        if creations.is_some_and(|manager| {
          manager.list().iter().any(|receipt| {
            receipt.provider == tokn_interaction_core::Provider::OpenCode
              && receipt
                .session_key
                .as_deref()
                .and_then(|key| decode_session_key(key).ok())
                .as_ref()
                == Some(locator)
          })
        }) =>
      {
        Ok(())
      }
      _ => Err(
        "Only verified OpenCode V2 history can use an OpenCode RPC runtime; V1 and mixed histories remain read-only"
          .into(),
      ),
    }
  }
  fn verify_rpc_history(&self, key: &str) -> Result<(tokn_interaction_core::Provider, String), String> {
    let locator = decode_session_key(key)?;
    let provider = match locator.provider {
      ViewerProvider::Codex => tokn_interaction_core::Provider::Codex,
      ViewerProvider::Pi => tokn_interaction_core::Provider::Pi,
      ViewerProvider::Dsh => tokn_interaction_core::Provider::Dsh,
      ViewerProvider::ZCode => tokn_interaction_core::Provider::ZCode,
      ViewerProvider::Grok => tokn_interaction_core::Provider::Grok,
      ViewerProvider::OpenCode => {
        self.verify_opencode_control(&locator)?;
        tokn_interaction_core::Provider::OpenCode
      }
      _ => return Err("This provider has no RPC runtime adapter".into()),
    };
    let catalog = self
      .indexed_session_inventory(locator.provider)?
      .ok_or("Session catalog is not ready")?;
    let header = catalog
      .headers
      .into_iter()
      .find(|header| locator_for_header(locator.provider, header) == locator)
      .ok_or("Session is not in this machine's catalog")?;
    let current = self
      .repository
      .session_header_exact(locator.provider, &header.path, &locator.session_id)
      .map_err(|_| "Session history is unavailable")?;
    if current.id != locator.session_id {
      return Err("Session history identity changed; refresh the catalog".into());
    }
    if locator.provider == ViewerProvider::Dsh
      && (current.parent_session_id.is_some() || current.agent_role.as_deref() == Some("subagent"))
    {
      return Err("Control DSH subagents through their parent session".into());
    }
    if locator.provider == ViewerProvider::ZCode && !super::input::zcode_is_directly_controllable(&current) {
      return Err("Control ZCode subagents through their parent session".into());
    }
    if locator.provider == ViewerProvider::Grok && !tokn_session_grok::is_root_session(&current) {
      return Err("Grok Build only supports direct control of independent sessions".into());
    }
    if locator.provider == ViewerProvider::Codex
      && (current.parent_session_id.is_some()
        || current
          .agent_path
          .as_deref()
          .is_some_and(|path| path != "/root" && !path.is_empty()))
    {
      return Err("Control Codex subagents through their parent thread".into());
    }
    Ok((provider, current.id))
  }
}
