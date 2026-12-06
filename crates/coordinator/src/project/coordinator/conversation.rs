use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use tokn_viewer_core::model::SessionSummary;
use uuid::Uuid;

use crate::managed::Managed;

use super::{Binding, TaskIntakeError, coordinator_binding, digest, remember_receipt};

pub(in crate::project) struct Conversation {
  pub(in crate::project) path: PathBuf,
  pub(in crate::project) coordinator_id: Uuid,
  pub(in crate::project) state_root: PathBuf,
  pub(in crate::project) profile_path: PathBuf,
  pub(in crate::project) profile_pin: blake3::Hash,
}

impl Conversation {
  pub(in crate::project) fn request_id(&self) -> Result<Uuid> {
    Ok(self.binding()?.request_id)
  }

  pub(in crate::project) async fn resolve(&self, managed: Option<&Managed>) -> Result<Option<SessionSummary>> {
    let binding = self.binding()?;
    let discovered;
    let managed = match managed {
      Some(managed) => managed,
      None => {
        discovered = Managed::existing()
          .await?
          .context(TaskIntakeError::CoordinatorUnavailable)?;
        &discovered
      }
    };
    let Some((receipt, session)) = managed.conversation(binding.request_id).await? else {
      return Ok(None);
    };
    binding
      .verify_receipt(&receipt)
      .map_err(anyhow::Error::msg)
      .context(TaskIntakeError::CoordinatorChanged)?;
    if session.is_some() {
      let current = self.binding()?;
      current
        .verify_receipt(&receipt)
        .map_err(anyhow::Error::msg)
        .context(TaskIntakeError::CoordinatorChanged)?;
      if current
        .observed
        .and_then(|identity| identity.session_key_digest)
        .is_none()
      {
        remember_receipt(&self.path, &receipt)?;
      }
    }
    Ok(session)
  }

  pub(in crate::project) fn validate_session_key(&self, key: &str) -> Result<Uuid> {
    let binding = self.binding()?;
    ensure!(
      !key.is_empty() && binding.observed.and_then(|identity| identity.session_key_digest) == Some(digest(key)),
      TaskIntakeError::CoordinatorChanged
    );
    Ok(binding.request_id)
  }

  fn binding(&self) -> Result<Binding> {
    let binding = coordinator_binding(&self.path, self.coordinator_id)?;
    if let Some(plan) = &binding.workspace_start {
      ensure!(
        plan.matches_scope(&self.state_root, &self.profile_path, self.profile_pin),
        TaskIntakeError::ProfileChanged
      );
    }
    Ok(binding)
  }
}
