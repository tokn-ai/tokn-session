use super::{
  ViewerService,
  input::{codex_is_directly_controllable, zcode_is_directly_controllable},
  session_extensions::{exact_grok_history, exact_zcode_session_identity},
};
use crate::{
  model::{SessionLocator, ViewerProvider, decode_session_key, encode_session_key},
  rpc_runtime::RpcSessionBinding,
  session_supervisor::VerifiedSession,
};
use serde::{Deserialize, Serialize};
use std::path::Path;
use tokn_interaction_core::{InteractionError, Provider, RuntimeSnapshot};

/// Operation support in the observed session state. Available describes
/// support independently of the current turn, permission, or child state.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionControlAvailability {
  Available,
  NeedsAttachment,
  NeedsRecovery,
  Unsupported,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SessionControlRuntime {
  pub runtime_id: String,
  pub instance_id: String,
}

impl From<&RuntimeSnapshot> for SessionControlRuntime {
  fn from(snapshot: &RuntimeSnapshot) -> Self {
    Self {
      runtime_id: snapshot.descriptor.runtime_id.clone(),
      instance_id: snapshot.descriptor.instance_id.clone(),
    }
  }
}

use SessionControlAvailability::{Available, NeedsAttachment, NeedsRecovery, Unsupported};

pub(super) fn exact_session_locator(key: &str) -> Result<SessionLocator, InteractionError> {
  let locator = decode_session_key(key).map_err(InteractionError::invalid)?;
  if encode_session_key(&locator).map_err(InteractionError::invalid)? != key {
    return Err(InteractionError::invalid(
      "Use the exact session key reported by the daemon",
    ));
  }
  Ok(locator)
}

impl ViewerService {
  pub(super) fn indexed_owned_child(&self, locator: &SessionLocator) -> bool {
    // An indexed child can explain a rejected direct-control check. It cannot
    // establish eligibility for any live operation.
    tokn_session_service::index::snapshot_entry(&self.session_index, locator)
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

  pub(super) fn saved_session_extension_availability(&self, target: &VerifiedSession) -> SessionControlAvailability {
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

  pub(super) fn cached_session_runtime(
    &self,
    target: &VerifiedSession,
    provider: Provider,
  ) -> Result<RuntimeSnapshot, SessionControlAvailability> {
    let manager = &self.sessions.runtimes;
    let native_id = &target.input.session_id;
    if manager.binding_needs_recovery(&target.session_key) {
      return Err(NeedsRecovery);
    }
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

pub(super) fn snapshot_matches_session(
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

pub(super) fn live_availability(
  live: Result<&RuntimeSnapshot, SessionControlAvailability>,
  supported: impl FnOnce(&RuntimeSnapshot) -> bool,
) -> SessionControlAvailability {
  match live {
    Ok(snapshot) if supported(snapshot) => Available,
    Ok(_) => Unsupported,
    Err(availability) => availability,
  }
}
