use super::{
  ViewerService,
  session_control_support::{
    SessionControlAvailability, SessionControlRuntime, exact_session_locator, live_availability,
  },
};
use crate::{
  model::{SessionLocator, ViewerProvider},
  session_supervisor::{SessionControlRequest, SessionTransport},
};
use serde::{Deserialize, Serialize};
use tokn_interaction_core::{InteractionError, Operation, Ownership, Provider, RuntimeSnapshot};

use SessionControlAvailability::{NeedsAttachment, NeedsRecovery, Unsupported};

/// Saved configuration and live subagent controls for one verified session.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SessionSubagentCapabilities {
  pub session_key: String,
  pub runtime: Option<SessionControlRuntime>,
  pub saved_configuration: SessionControlAvailability,
  pub list_children: SessionControlAvailability,
  pub cancel_child: SessionControlAvailability,
  pub child_interactions: SessionControlAvailability,
}

impl ViewerService {
  /// Inspect verified history and cached runtime state without native requests.
  pub async fn session_subagent_capabilities(
    &self,
    request: SessionControlRequest,
  ) -> Result<SessionSubagentCapabilities, InteractionError> {
    self.check_managed_workspace().map_err(InteractionError::unsupported)?;
    let key = request.session_key;
    let locator = exact_session_locator(&key)?;
    let provider = match locator.provider {
      ViewerProvider::Codex => Some(Provider::Codex),
      ViewerProvider::Grok => Some(Provider::Grok),
      ViewerProvider::OpenCode => Some(Provider::OpenCode),
      ViewerProvider::ZCode => Some(Provider::ZCode),
      _ => None,
    };
    let service = self.clone();
    let lookup_key = key.clone();
    let history = tokio::task::spawn_blocking(move || {
      if provider.is_none() {
        service
          .validate_session_key(&lookup_key)
          .map_err(|_| history_unavailable())?;
        return Ok(None);
      }
      match service.verified_control_target(&lookup_key) {
        Ok(target) => {
          let saved = service.saved_session_extension_availability(&target);
          Ok(Some((target, saved)))
        }
        Err(_) if service.indexed_owned_child(&locator) || service.is_read_only_opencode(&lookup_key, &locator) => {
          Ok(None)
        }
        Err(_) => Err(history_unavailable()),
      }
    })
    .await
    .map_err(|_| InteractionError::unavailable("Could not inspect session subagent controls"))??;
    let (Some(provider), Some((target, saved))) = (provider, history) else {
      return Ok(project_capabilities(key, Unsupported, provider, Err(Unsupported)));
    };

    let live = if self
      .sessions
      .transport(&target)
      .await
      .map_err(|_| InteractionError::unavailable("Could not verify the session transport"))?
      == SessionTransport::Rpc
    {
      match self.cached_session_runtime(&target, provider) {
        Err(NeedsAttachment) if !target.cwd.is_absolute() => Err(NeedsRecovery),
        observed => observed,
      }
    } else {
      Err(Unsupported)
    };
    Ok(project_capabilities(target.session_key, saved, Some(provider), live))
  }

  fn is_read_only_opencode(&self, key: &str, locator: &SessionLocator) -> bool {
    use tokn_session_opencode::{OpenCodeHistoryFormat, OpenCodeSessionSource};

    locator.provider == ViewerProvider::OpenCode
      && self.validate_session_key(key).is_ok()
      && matches!(
        OpenCodeSessionSource::new(Some(locator.source_path.clone())).history_format_exact(&locator.session_id),
        Ok(OpenCodeHistoryFormat::V1 | OpenCodeHistoryFormat::Mixed | OpenCodeHistoryFormat::Empty)
      )
  }
}

fn history_unavailable() -> InteractionError {
  InteractionError::unavailable("Could not verify the selected session history")
}

fn project_capabilities(
  session_key: String,
  saved_configuration: SessionControlAvailability,
  provider: Option<Provider>,
  live: Result<RuntimeSnapshot, SessionControlAvailability>,
) -> SessionSubagentCapabilities {
  let live = live.as_ref().map_err(|availability| *availability);
  let runtime = live.ok().map(SessionControlRuntime::from);
  let availability = |potential: bool, operation| {
    if !potential {
      return Unsupported;
    }
    live_availability(live, |snapshot| {
      (provider != Some(Provider::ZCode) || snapshot.descriptor.ownership == Ownership::Managed)
        && snapshot.descriptor.capabilities.supports(operation)
    })
  };
  SessionSubagentCapabilities {
    session_key,
    runtime,
    saved_configuration,
    list_children: availability(provider.is_some(), Operation::ListSubagents),
    cancel_child: availability(
      matches!(provider, Some(Provider::Grok | Provider::OpenCode | Provider::ZCode)),
      Operation::CancelSubagent,
    ),
    child_interactions: availability(
      matches!(provider, Some(Provider::Codex | Provider::Grok | Provider::OpenCode)),
      Operation::ChildInteractions,
    ),
  }
}

#[cfg(test)]
mod tests;
