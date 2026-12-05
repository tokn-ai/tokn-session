use super::{
  ViewerService,
  input::{codex_is_directly_controllable, zcode_is_directly_controllable},
  session_extensions::{exact_grok_history, exact_zcode_session_identity},
};
use crate::{
  model::{SessionLocator, ViewerProvider, decode_session_key, encode_session_key},
  rpc_runtime::RpcSessionBinding,
  session_supervisor::{SessionControlRequest, VerifiedSession},
};
use serde::{Deserialize, Serialize};
use std::path::Path;
use tokn_interaction_core::{InteractionError, Operation, Ownership, Provider, RuntimeSnapshot};

/// Support for a specific session operation in the currently observed state.
/// Available describes capability, independent of current execution or tool readiness.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionMcpAvailability {
  Available,
  NeedsAttachment,
  NeedsRecovery,
  Unsupported,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SessionMcpRuntime {
  pub runtime_id: String,
  pub instance_id: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SessionMcpCapabilities {
  pub session_key: String,
  pub runtime: Option<SessionMcpRuntime>,
  pub saved_configuration: SessionMcpAvailability,
  pub live_catalog: SessionMcpAvailability,
  pub live_replacement: SessionMcpAvailability,
  pub apply_saved_configuration: SessionMcpAvailability,
  pub named_server_status: SessionMcpAvailability,
}

use SessionMcpAvailability::{Available, NeedsAttachment, NeedsRecovery, Unsupported};

impl ViewerService {
  /// Discover MCP controls from exact local history and cached runtime state.
  /// This query never contacts an agent, activates a session, or reads saved settings.
  pub async fn session_mcp_capabilities(
    &self,
    request: SessionControlRequest,
  ) -> Result<SessionMcpCapabilities, InteractionError> {
    self.check_managed_workspace().map_err(InteractionError::unsupported)?;
    let locator = decode_session_key(&request.session_key).map_err(InteractionError::invalid)?;
    if encode_session_key(&locator).map_err(InteractionError::invalid)? != request.session_key {
      return Err(InteractionError::invalid(
        "Use the exact session key reported by the daemon",
      ));
    }
    let service = self.clone();
    tokio::task::spawn_blocking(move || {
      let provider = match locator.provider {
        ViewerProvider::Grok => Provider::Grok,
        ViewerProvider::ZCode => Provider::ZCode,
        ViewerProvider::Codex => Provider::Codex,
        _ => {
          service
            .validate_session_key(&request.session_key)
            .map_err(|_| InteractionError::unavailable("Could not verify the selected session history"))?;
          return Ok(project_capabilities(
            request.session_key,
            Unsupported,
            None,
            Err(Unsupported),
          ));
        }
      };
      let target = match service.verified_control_target(&request.session_key) {
        Ok(target) => target,
        Err(_) if service.catalog_mcp_child(&locator) => {
          return Ok(project_capabilities(
            request.session_key,
            Unsupported,
            None,
            Err(Unsupported),
          ));
        }
        Err(_) => {
          return Err(InteractionError::unavailable(
            "Could not verify the selected session history",
          ));
        }
      };
      let saved = service.saved_mcp_availability(&target);
      let live = service.cached_mcp_runtime(&target, provider);
      Ok(project_capabilities(target.session_key, saved, Some(provider), live))
    })
    .await
    .map_err(|_| InteractionError::unavailable("Could not inspect session MCP capabilities"))?
  }

  fn catalog_mcp_child(&self, locator: &SessionLocator) -> bool {
    // Catalog verification can only classify an ineligible child as unsupported.
    // Advertising a live operation always requires the fresh control-target check.
    crate::index_queries::snapshot_entry(&self.session_index, locator)
      .ok()
      .flatten()
      .filter(|entry| entry.header.path == locator.source_path && entry.header.id == locator.session_id)
      .is_some_and(|entry| match locator.provider {
        ViewerProvider::Codex => !codex_is_directly_controllable(&entry.header),
        ViewerProvider::Grok => !tokn_session_grok::is_root_session(&entry.header),
        ViewerProvider::ZCode => !zcode_is_directly_controllable(&entry.header),
        _ => false,
      })
  }

  fn saved_mcp_availability(&self, target: &VerifiedSession) -> SessionMcpAvailability {
    if self.sessions.creation_path.as_deref().and_then(Path::parent).is_none() {
      return Unsupported;
    }
    let verified = match target.input.provider {
      ViewerProvider::Grok => exact_grok_history(target).is_ok(),
      ViewerProvider::ZCode => exact_zcode_session_identity(target).is_ok(),
      _ => return Unsupported,
    };
    if verified { Available } else { NeedsRecovery }
  }

  fn cached_mcp_runtime(
    &self,
    target: &VerifiedSession,
    provider: Provider,
  ) -> Result<RuntimeSnapshot, SessionMcpAvailability> {
    let manager = &self.sessions.runtimes;
    let native_id = &target.input.session_id;
    let Some(binding) = manager.binding(&target.session_key) else {
      return if manager
        .native_bindings(provider, native_id)
        .is_ok_and(|bindings| bindings.is_empty())
      {
        Err(NeedsAttachment)
      } else {
        Err(NeedsRecovery)
      };
    };
    let snapshot = manager.binding_snapshot(&target.session_key).ok_or(NeedsRecovery)?;
    if !snapshot_matches_session(&snapshot, &binding, provider, native_id)
      || !manager.native_bindings(provider, native_id).is_ok_and(|bindings| {
        bindings.iter().any(|current| {
          current.session_key == target.session_key
            && current.target == binding.target
            && current.profile_id == binding.profile_id
        })
      })
    {
      return Err(NeedsRecovery);
    }
    Ok(snapshot)
  }
}

fn snapshot_matches_session(
  snapshot: &RuntimeSnapshot,
  binding: &RpcSessionBinding,
  provider: Provider,
  native_id: &str,
) -> bool {
  snapshot.connected
    && !snapshot.recovery_required
    && !snapshot.reattach_required
    && snapshot.descriptor.provider == provider
    && snapshot.descriptor.runtime_id == binding.target.runtime_id
    && snapshot.descriptor.instance_id == binding.target.instance_id
    && binding.target.session_id.as_deref() == Some(native_id)
    && snapshot
      .states
      .iter()
      .any(|state| state.session_id.as_deref() == Some(native_id))
}

fn project_capabilities(
  session_key: String,
  saved_configuration: SessionMcpAvailability,
  provider: Option<Provider>,
  live: Result<RuntimeSnapshot, SessionMcpAvailability>,
) -> SessionMcpCapabilities {
  let runtime = live.as_ref().ok().map(|snapshot| SessionMcpRuntime {
    runtime_id: snapshot.descriptor.runtime_id.clone(),
    instance_id: snapshot.descriptor.instance_id.clone(),
  });
  let mut result = SessionMcpCapabilities {
    session_key,
    runtime,
    saved_configuration,
    live_catalog: Unsupported,
    live_replacement: Unsupported,
    apply_saved_configuration: Unsupported,
    named_server_status: Unsupported,
  };
  let live = live.as_ref().map_err(|availability| *availability);
  match provider {
    Some(Provider::Grok) => {
      result.live_catalog = live_availability(live, |snapshot| {
        snapshot.descriptor.capabilities.supports(Operation::ListMcpServers)
      });
      result.live_replacement = live_availability(live, |snapshot| {
        snapshot.descriptor.capabilities.supports(Operation::ReplaceMcpServers)
      });
    }
    Some(Provider::ZCode) => {
      result.apply_saved_configuration = if saved_configuration == Available {
        live_availability(live, |snapshot| {
          snapshot.descriptor.ownership == Ownership::Managed && snapshot.descriptor.capabilities.session_mcp_apply
        })
      } else {
        saved_configuration
      };
    }
    Some(Provider::Codex) => {
      result.named_server_status = live_availability(live, |snapshot| {
        snapshot.descriptor.capabilities.named_mcp_server_status
      });
    }
    _ => {}
  }
  result
}

fn live_availability(
  live: Result<&RuntimeSnapshot, SessionMcpAvailability>,
  supported: impl FnOnce(&RuntimeSnapshot) -> bool,
) -> SessionMcpAvailability {
  match live {
    Ok(snapshot) if supported(snapshot) => Available,
    Ok(_) => Unsupported,
    Err(availability) => availability,
  }
}

#[cfg(test)]
mod tests;
