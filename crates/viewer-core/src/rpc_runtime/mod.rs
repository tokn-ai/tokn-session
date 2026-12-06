//! Host configuration, adapter factories and viewer DTO mapping for shared runtimes.
mod codex_app_tools;
pub(crate) mod discovery;
mod factory;
mod resolver;
pub(crate) mod session_mcp;
#[cfg(test)]
pub(crate) mod tests;
mod workflow;
pub(crate) mod zcode_session_identity;
pub(crate) mod zcode_session_mcp;
pub(crate) mod zcode_subagent_config;

use crate::rpc_profiles::*;
use serde::{Deserialize, Serialize};
#[cfg(test)]
use std::sync::atomic::Ordering;
use std::{
  collections::BTreeMap,
  path::PathBuf,
  sync::{Arc, Mutex, Weak},
};
use tokio::sync::{broadcast, watch};
use tokn_interaction_core::runtime as core_runtime;
use tokn_interaction_core::*;

pub use discovery::tool_id;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RpcStartRuntimeRequest {
  pub request_id: String,
  pub profile_id: String,
  pub expected_revision: u64,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RpcCloseRuntimeRequest {
  pub request_id: String,
  pub runtime_id: String,
  pub expected_instance_id: String,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RpcCloseRuntimeResponse {
  pub runtime_id: String,
  pub instance_id: String,
  pub closed: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RpcOpenCodeMcpStatusRequest {
  pub runtime_id: String,
  pub expected_instance_id: String,
}

/// Native MCP connection states for one observed OpenCode runtime.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RpcOpenCodeMcpStatus {
  pub runtime_id: String,
  pub instance_id: String,
  pub servers: Vec<RuntimeMcpServerStatus>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RpcRuntimeInfo {
  pub runtime_id: String,
  pub instance_id: String,
  pub profile_id: String,
  pub profile_revision: u64,
  pub name: String,
  pub provider: Provider,
  pub ownership: Ownership,
  pub status: String,
  pub capabilities: Capabilities,
  pub session_count: usize,
  pub last_error: Option<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RpcRuntimeInventory {
  pub version: u32,
  pub runtimes: Vec<RpcRuntimeInfo>,
  pub session_workers: Vec<crate::runtimes::RuntimeInfo>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RpcBindSessionRequest {
  pub request_id: String,
  pub session_key: String,
  pub profile_id: String,
  pub expected_instance_id: String,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RpcSessionBindingRequest {
  pub session_key: String,
}
#[derive(Clone, Debug, Serialize)]
pub struct RpcSessionBinding {
  pub session_key: String,
  pub profile_id: String,
  pub target: SessionTarget,
  pub capabilities: Capabilities,
}

#[derive(Clone)]
pub(crate) struct RpcRuntimeManager(Arc<Inner>);
struct Inner {
  resolver: resolver::RuntimeResolver,
  runtimes: core_runtime::RuntimeCoordinator<Host>,
  live_output: Mutex<crate::live_output::LiveOutputProjection>,
  #[cfg(test)]
  interactions: InteractionService,
}

#[derive(Clone)]
struct Host {
  resolver: resolver::RuntimeResolver,
  creation_path: Option<PathBuf>,
  creations: Weak<crate::session_supervisor::CreationManagerSlot>,
  session_configuration_directory: Option<PathBuf>,
  codex_human_command_reviewer: Option<crate::CodexHumanCommandReviewer>,
  uncertain_tool_leases: Arc<Mutex<Vec<Arc<tokn_session_tools::ToolLease>>>>,
}

#[derive(Clone)]
pub(crate) struct CoordinatorScope {
  endpoint: CoordinatorToolEndpoint,
  planned_native_id: Option<String>,
  native: Arc<Mutex<CoordinatorNative>>,
}

#[derive(Clone, Copy)]
pub(crate) enum CoordinatorTarget<'a> {
  Create { planned_id: Option<&'a str> },
  Restore { native_id: &'a str },
}

enum CoordinatorNative {
  New,
  Creating,
  Known(String),
}

impl CoordinatorScope {
  fn new(endpoint: CoordinatorToolEndpoint, target: CoordinatorTarget<'_>) -> Self {
    let (planned_native_id, native) = match target {
      CoordinatorTarget::Create { planned_id } => (planned_id.map(str::to_owned), CoordinatorNative::New),
      CoordinatorTarget::Restore { native_id } => (None, CoordinatorNative::Known(native_id.into())),
    };
    Self {
      endpoint,
      planned_native_id,
      native: Arc::new(Mutex::new(native)),
    }
  }

  fn expected_native_id(&self) -> Option<String> {
    match &*self.native.lock().unwrap_or_else(|error| error.into_inner()) {
      CoordinatorNative::Known(id) => Some(id.clone()),
      _ => self.planned_native_id.clone(),
    }
  }

  fn check_target(&self, target: CoordinatorTarget<'_>) -> bool {
    let mut native = self.native.lock().unwrap_or_else(|error| error.into_inner());
    match target {
      CoordinatorTarget::Create { planned_id } => {
        matches!(*native, CoordinatorNative::New) && self.planned_native_id.as_deref() == planned_id
      }
      CoordinatorTarget::Restore { native_id } => match &*native {
        CoordinatorNative::Known(known) => known == native_id,
        _ if self.planned_native_id.as_deref() == Some(native_id) => {
          *native = CoordinatorNative::Known(native_id.into());
          true
        }
        _ => false,
      },
    }
  }

  fn begin_creation(&self, planned_id: Option<&str>) -> Result<(), InteractionError> {
    let mut native = self.native.lock().unwrap_or_else(|error| error.into_inner());
    if !matches!(*native, CoordinatorNative::New) || self.planned_native_id.as_deref() != planned_id {
      return Err(InteractionError::invalid(
        "Coordinator tools already belong to a session or require a different reserved identity",
      ));
    }
    *native = CoordinatorNative::Creating;
    Ok(())
  }

  fn created(&self, id: &str) -> Result<(), InteractionError> {
    let mut native = self.native.lock().unwrap_or_else(|error| error.into_inner());
    if !matches!(*native, CoordinatorNative::Creating)
      || self.planned_native_id.as_deref().is_some_and(|planned| planned != id)
    {
      return Err(InteractionError::uncertain(
        "Native creation did not confirm the coordinator identity",
      ));
    }
    *native = CoordinatorNative::Known(id.into());
    Ok(())
  }

  fn owns(&self, id: &str) -> bool {
    matches!(
      &*self.native.lock().unwrap_or_else(|error| error.into_inner()),
      CoordinatorNative::Known(known) if known == id
    )
  }
}

impl RpcRuntimeManager {
  pub(crate) fn coordinator_plan(
    &self,
    base: &runtime_plan::RuntimePlan,
    request_id: &str,
    endpoint: &CoordinatorToolEndpoint,
    target: CoordinatorTarget<'_>,
  ) -> Result<runtime_plan::RuntimePlan, String> {
    self.0.resolver.coordinator_plan(base, request_id, endpoint, target)
  }

  pub(crate) fn resolve_plan(
    &self,
    provider: Provider,
    cwd: &std::path::Path,
    selected: Option<&core_runtime::RuntimeSelection>,
  ) -> Result<tokn_interaction_core::runtime_plan::RuntimePlan, String> {
    self.0.resolver.resolve_plan(provider, cwd, selected)
  }

  /// Resolve a runtime plan for verified history without starting a process.
  pub(crate) fn resolve_resume_plan(
    &self,
    provider: Provider,
    cwd: &std::path::Path,
    recorded_profile_id: Option<&str>,
  ) -> Result<tokn_interaction_core::runtime_plan::RuntimePlan, String> {
    self.ensure_open()?;
    if provider == Provider::Pi {
      return Err("Pi continuation requires its verified owned-session runtime".into());
    }
    if !cwd.is_absolute() {
      return Err("This session has no verified working directory for RPC activation".into());
    }
    match recorded_profile_id {
      Some(profile_id) => self.0.resolver.resolve_recorded_plan(provider, cwd, profile_id),
      None => self.0.resolver.resolve_plan(provider, cwd, None),
    }
  }

  pub(crate) fn creation_selection(
    &self,
    provider: Provider,
    cwd: &std::path::Path,
    selected: Option<&core_runtime::RuntimeSelection>,
  ) -> Result<Option<core_runtime::RuntimeSelection>, String> {
    let plan = self.resolve_plan(provider, cwd, selected)?;
    let selection = plan.shared_runtime_selection()?;
    let resolved = self
      .0
      .resolver
      .resolve_profile(&selection.profile_id, selection.expected_revision)?;
    crate::service::validate_creation_profile(&resolved, cwd)?;
    // Existing unpinned/default receipts retain their original fingerprint.
    Ok(
      if selected.is_none() && self.0.resolver.is_discovered(&selection.profile_id) {
        None
      } else {
        Some(selection)
      },
    )
  }

  #[cfg(test)]
  pub(crate) fn set_discovery_environment(&self, environment: discovery::DiscoveryEnvironment) {
    *self
      .0
      .resolver
      .discovery_environment
      .lock()
      .unwrap_or_else(|error| error.into_inner()) = Some(environment);
  }

  #[cfg(test)]
  pub(crate) async fn create_native_session(
    &self,
    provider: Provider,
    cwd: PathBuf,
    selection: Option<core_runtime::RuntimeSelection>,
    native_id: Option<String>,
    model: Option<ModelIdentity>,
  ) -> Result<core_runtime::CreatedNativeSession, InteractionError> {
    self
      .0
      .runtimes
      .create_native(provider, cwd, selection, native_id, model)
      .await
  }
  pub(crate) async fn create_native_session_with_options(
    &self,
    provider: Provider,
    selection: Option<core_runtime::RuntimeSelection>,
    request: core_runtime::CreateNativeSessionRequest,
  ) -> Result<core_runtime::CreatedNativeSession, InteractionError> {
    self
      .0
      .runtimes
      .create_native_with_options(provider, selection, request)
      .await
  }
  pub(crate) async fn creation_models(
    &self,
    provider: Provider,
    cwd: PathBuf,
    selection: Option<core_runtime::RuntimeSelection>,
  ) -> Result<Vec<ModelChoice>, InteractionError> {
    if provider == Provider::Pi {
      return Err(InteractionError::unsupported(
        "Use the managed Pi driver to discover creation models",
      ));
    }
    self.0.runtimes.creation_models(provider, cwd, selection).await
  }
  pub(crate) async fn execute_created(
    &self,
    created: &core_runtime::CreatedNativeSession,
    request_id: String,
    command: Command,
  ) -> Result<Reply, InteractionError> {
    self.0.runtimes.execute_created(created, request_id, command).await
  }
  pub(crate) async fn adopt_created(
    &self,
    created: &core_runtime::CreatedNativeSession,
    key: String,
  ) -> Result<RpcSessionBinding, InteractionError> {
    self.0.runtimes.adopt_created(created, key).await.map(Into::into)
  }
  pub(crate) async fn adopt_verified_creation(
    &self,
    provider: Provider,
    native_id: &str,
    cwd: PathBuf,
    key: String,
  ) -> Result<Option<core_runtime::CreatedNativeSession>, InteractionError> {
    self
      .0
      .runtimes
      .adopt_verified_creation(provider, native_id, cwd, key)
      .await
  }

  #[cfg(test)]
  pub(crate) fn new(path: Option<PathBuf>, interactions: InteractionService) -> Self {
    Self::new_with_tool_store(path, interactions, None, None, Weak::new())
  }

  pub(crate) fn new_with_codex_human_command_reviewer(
    path: Option<PathBuf>,
    interactions: InteractionService,
    reviewer: Option<crate::CodexHumanCommandReviewer>,
    creations: Weak<crate::session_supervisor::CreationManagerSlot>,
  ) -> Self {
    Self::new_with_tool_store(
      path,
      interactions,
      reviewer,
      tokn_session_tools::ToolStore::for_host().ok(),
      creations,
    )
  }

  fn new_with_tool_store(
    path: Option<PathBuf>,
    interactions: InteractionService,
    reviewer: Option<crate::CodexHumanCommandReviewer>,
    tool_store: Option<tokn_session_tools::ToolStore>,
    creations: Weak<crate::session_supervisor::CreationManagerSlot>,
  ) -> Self {
    let parent = path.as_ref().and_then(|path| path.parent());
    let lease_directory = parent.map(|path| path.join("rpc-leases"));
    let creation_path = parent.map(|path| path.join("session-creations.json"));
    let session_configuration_directory = parent.map(PathBuf::from);
    let ownership = crate::session_ownership::SessionOwnership::new(parent.map(|path| path.join("session-leases")));
    let profiles = Arc::new(RpcProfileStore::configured(path));
    let resolver = resolver::RuntimeResolver {
      profiles,
      transient_profiles: Arc::new(Mutex::new(BTreeMap::new())),
      coordinator_profiles: Arc::new(Mutex::new(BTreeMap::new())),
      discovery_environment: Arc::new(Mutex::new(None)),
      tool_store,
    };
    let host = Host {
      resolver: resolver.clone(),
      creation_path,
      creations,
      codex_human_command_reviewer: reviewer,
      uncertain_tool_leases: Arc::new(Mutex::new(Vec::new())),
      session_configuration_directory,
    };
    Self(Arc::new(Inner {
      resolver,
      live_output: Mutex::new(crate::live_output::LiveOutputProjection::default()),
      #[cfg(test)]
      interactions: interactions.clone(),
      runtimes: core_runtime::RuntimeCoordinator::new(host, interactions, lease_directory, ownership),
    }))
  }

  pub(crate) fn with_session_ownership(
    mut self,
    ownership: crate::session_ownership::SessionOwnership,
  ) -> Result<Self, String> {
    Arc::get_mut(&mut self.0)
      .ok_or("Session ownership must be configured before sharing the runtime manager")?
      .runtimes
      .with_session_ownership(ownership)?;
    Ok(self)
  }

  pub(crate) fn profiles(&self) -> Result<Arc<RpcProfileStore>, String> {
    Ok(self.0.resolver.profiles.clone())
  }

  pub(crate) fn subscribe(&self) -> broadcast::Receiver<()> {
    self.0.runtimes.subscribe()
  }

  pub(crate) fn subscribe_events(&self) -> broadcast::Receiver<RuntimeEvent> {
    self.0.runtimes.subscribe_events()
  }

  pub(crate) fn subscribe_app_tool_invalidations(&self) -> watch::Receiver<()> {
    self.0.runtimes.subscribe_app_tool_invalidations()
  }

  pub(crate) fn app_tool_notification_keys(&self, event: &RuntimeEvent) -> Vec<String> {
    self.0.runtimes.app_tool_notification_keys(event)
  }

  pub(crate) fn interaction_notification_keys(&self, event: &RuntimeEvent) -> Vec<String> {
    self
      .0
      .runtimes
      .interaction_notification_keys(&event.runtime_id, &event.instance_id, event.session_id.as_deref())
  }

  pub(crate) fn record_live_output(&self, event: &RuntimeEvent) -> bool {
    if !matches!(event.kind, RuntimeEventKind::Disconnected { .. })
      && !self.inventory().runtimes.iter().any(|runtime| {
        matches!(runtime.provider, Provider::Qoder | Provider::Grok)
          && runtime.runtime_id == event.runtime_id
          && runtime.instance_id == event.instance_id
          && runtime.status == "connected"
      })
    {
      return false;
    }
    self
      .0
      .live_output
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .apply(event)
  }

  pub(crate) fn clear_live_output(&self) {
    self
      .0
      .live_output
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .clear();
  }

  pub(crate) fn live_output(&self, binding: &RpcSessionBinding) -> Option<crate::live_output::SessionLiveOutput> {
    self
      .0
      .live_output
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .get(&binding.target)
  }

  pub(crate) fn changed(&self) {
    self.0.runtimes.changed();
  }

  fn ensure_open(&self) -> Result<(), String> {
    self.0.runtimes.ensure_open()
  }

  pub(crate) fn inventory(&self) -> RpcRuntimeInventory {
    let inventory = self.0.runtimes.inventory();
    RpcRuntimeInventory {
      version: inventory.version,
      runtimes: inventory.runtimes.into_iter().map(Into::into).collect(),
      session_workers: Vec::new(),
    }
  }

  pub(crate) async fn remove_profile(
    &self,
    request: RpcRemoveProfileRequest,
  ) -> Result<RpcRuntimeProfilesSnapshot, String> {
    let profiles = self.profiles()?;
    self
      .0
      .runtimes
      .with_inactive_profile(request.profile_id.clone(), move || profiles.remove(request))
      .await
  }

  pub(crate) async fn start(&self, request: RpcStartRuntimeRequest) -> Result<RpcRuntimeInfo, String> {
    if CoordinatorToolEndpoint::is_runtime_profile_id(&request.profile_id) {
      return Err("Coordinator runtimes start only through their verified session".into());
    }
    self
      .0
      .runtimes
      .start(core_runtime::StartRuntimeRequest {
        request_id: request.request_id,
        profile_id: request.profile_id,
        expected_revision: request.expected_revision,
      })
      .await
      .map(Into::into)
  }

  pub(crate) async fn close(&self, request: RpcCloseRuntimeRequest) -> Result<RpcCloseRuntimeResponse, String> {
    self
      .0
      .runtimes
      .close(core_runtime::CloseRuntimeRequest {
        request_id: request.request_id,
        runtime_id: request.runtime_id,
        expected_instance_id: request.expected_instance_id,
      })
      .await
      .map(|response| RpcCloseRuntimeResponse {
        runtime_id: response.runtime_id,
        instance_id: response.instance_id,
        closed: response.closed,
      })
  }

  pub(crate) async fn opencode_mcp_status(
    &self,
    request: RpcOpenCodeMcpStatusRequest,
  ) -> Result<RpcOpenCodeMcpStatus, InteractionError> {
    let target = RuntimeTarget {
      runtime_id: request.runtime_id,
      expected_instance_id: request.expected_instance_id,
      provider: Provider::OpenCode,
    };
    let status = self.0.runtimes.runtime_mcp_status(&target).await?;
    Ok(RpcOpenCodeMcpStatus {
      runtime_id: target.runtime_id,
      instance_id: target.expected_instance_id,
      servers: status.servers,
    })
  }

  pub(crate) fn instance_status(&self, instance_id: &str) -> Option<serde_json::Value> {
    let (runtime, bindings, snapshot) = self.0.runtimes.instance_state(instance_id)?;
    let sessions: Vec<_> = bindings
      .into_iter()
      .map(|binding| {
        let id = &binding.target.session_id;
        let state = snapshot
          .as_ref()
          .and_then(|s| s.states.iter().find(|state| &state.session_id == id));
        let pending = snapshot.as_ref().map(|s| {
          s.pending_interactions
            .iter()
            .filter(|request| &request.session_id == id && request.kind != InteractionKind::McpForm)
            .map(|request| {
              serde_json::json!({
                "interaction_id": request.interaction_id, "kind": request.kind, "title": request.title,
              })
            })
            .collect::<Vec<_>>()
        });
        serde_json::json!({"session_id": id, "state": state, "pending_interactions": pending})
      })
      .collect();
    Some(serde_json::json!({"runtime": runtime, "sessions": sessions}))
  }

  pub(crate) fn binding(&self, key: &str) -> Option<RpcSessionBinding> {
    self.0.runtimes.binding(key).map(Into::into)
  }

  pub(crate) fn native_recovery(&self, provider: Provider, id: &str) -> Option<core_runtime::RuntimeRecovery> {
    self.0.runtimes.native_recovery(provider, id)
  }

  pub(crate) fn binding_needs_recovery(&self, key: &str) -> bool {
    self.0.runtimes.binding_needs_recovery(key)
  }

  pub(crate) fn native_bindings(&self, provider: Provider, id: &str) -> Result<Vec<RpcSessionBinding>, String> {
    Ok(
      self
        .0
        .runtimes
        .native_bindings(provider, id)?
        .into_iter()
        .map(Into::into)
        .collect(),
    )
  }

  /// Called only with a historical identity verified by the host.
  pub(crate) async fn bind(
    &self,
    request_id: String,
    key: String,
    profile_id: String,
    instance: String,
    native_id: String,
    provider: Provider,
  ) -> Result<RpcSessionBinding, String> {
    self
      .0
      .runtimes
      .bind(request_id, key, profile_id, instance, native_id, provider)
      .await
      .map(Into::into)
  }

  pub(crate) async fn shutdown(&self) {
    self.0.runtimes.shutdown().await;
  }
}

impl From<core_runtime::RuntimeInfo> for RpcRuntimeInfo {
  fn from(info: core_runtime::RuntimeInfo) -> Self {
    Self {
      runtime_id: info.runtime_id,
      instance_id: info.instance_id,
      profile_id: info.profile_id,
      profile_revision: info.profile_revision,
      name: info.name,
      provider: info.provider,
      ownership: info.ownership,
      status: info.status,
      capabilities: info.capabilities,
      session_count: info.session_count,
      last_error: info.last_error,
    }
  }
}

impl From<core_runtime::SessionBinding> for RpcSessionBinding {
  fn from(binding: core_runtime::SessionBinding) -> Self {
    Self {
      session_key: binding.session_key,
      profile_id: binding.profile_id,
      target: binding.target,
      capabilities: binding.capabilities,
    }
  }
}

impl From<&RpcSessionBinding> for core_runtime::SessionBinding {
  fn from(binding: &RpcSessionBinding) -> Self {
    Self {
      session_key: binding.session_key.clone(),
      profile_id: binding.profile_id.clone(),
      target: binding.target.clone(),
      capabilities: binding.capabilities.clone(),
    }
  }
}
