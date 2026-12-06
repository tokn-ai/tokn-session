use super::{
  ViewerService,
  session_control_support::{exact_session_locator, live_availability},
};
use crate::{model::ViewerProvider, session_supervisor::SessionControlRequest};
use serde::{Deserialize, Serialize};
use tokn_interaction_core::{InteractionError, Operation, Ownership, Provider, RuntimeSnapshot};

pub use super::session_control_support::{
  SessionControlAvailability as SessionMcpAvailability, SessionControlRuntime as SessionMcpRuntime,
};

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

use SessionMcpAvailability::{Available, Unsupported};

impl ViewerService {
  /// Discover MCP controls from exact local history and cached runtime state.
  /// This query never contacts an agent, activates a session, or reads saved settings.
  pub async fn session_mcp_capabilities(
    &self,
    request: SessionControlRequest,
  ) -> Result<SessionMcpCapabilities, InteractionError> {
    self.check_managed_workspace().map_err(InteractionError::unsupported)?;
    let locator = exact_session_locator(&request.session_key)?;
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
        Err(_) if service.indexed_owned_child(&locator) => {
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
      let saved = service.saved_session_extension_availability(&target);
      let live = service.cached_session_runtime(&target, provider);
      Ok(project_capabilities(target.session_key, saved, Some(provider), live))
    })
    .await
    .map_err(|_| InteractionError::unavailable("Could not inspect session MCP capabilities"))?
  }
}

fn project_capabilities(
  session_key: String,
  saved_configuration: SessionMcpAvailability,
  provider: Option<Provider>,
  live: Result<RuntimeSnapshot, SessionMcpAvailability>,
) -> SessionMcpCapabilities {
  let runtime = live.as_ref().ok().map(SessionMcpRuntime::from);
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

#[cfg(test)]
mod tests;
