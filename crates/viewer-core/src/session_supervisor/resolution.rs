//! One configuration-only entry point while existing execution strategies migrate.
use super::*;
use crate::rpc_runtime::CoordinatorTarget;
use std::path::Path;
use tokn_interaction_core::{
  InteractionError,
  creation::{retained_coordinator_for_native, retained_session_profile, supports_coordinator_tools},
  runtime::RuntimeSelection,
  runtime_plan::{RuntimePlan, RuntimeStrategy, VerifiedSessionDescriptor},
};

impl SessionSupervisor {
  pub(crate) fn resolve_runtime_plan(
    &self,
    provider: Provider,
    cwd: &Path,
    selected: Option<&RuntimeSelection>,
  ) -> Result<RuntimePlan, String> {
    if provider == Provider::Pi {
      if selected.is_some() {
        return Err("Pi uses its managed-session configuration; choose Automatic".into());
      }
      return self.managed.runtime_plan(cwd);
    }
    self.runtimes.resolve_plan(provider, cwd, selected)
  }

  pub(crate) fn resolve_creation_plan(
    &self,
    provider: Provider,
    cwd: &Path,
    selected: Option<&RuntimeSelection>,
  ) -> Result<RuntimePlan, String> {
    let plan = self.resolve_runtime_plan(provider, cwd, selected)?;
    if plan.strategy == RuntimeStrategy::SharedRuntime {
      self
        .runtimes
        .creation_selection(provider, cwd, Some(&plan.shared_runtime_selection()?))?;
    }
    Ok(plan)
  }

  /// Resolve the next RPC attachment without activating a runtime. The
  /// creation coordinator need not have been opened since daemon startup.
  pub(super) async fn resolve_session_resume(
    &self,
    target: &VerifiedSession,
  ) -> Result<(RuntimePlan, VerifiedSessionDescriptor), InteractionError> {
    let history = target.runtime_descriptor().map_err(InteractionError::invalid)?;
    let supervisor = self.clone();
    let key = target.session_key.clone();
    tokio::task::spawn_blocking(move || -> Result<_, String> {
      if supports_coordinator_tools(history.provider()) {
        let native = history.native();
        let scoped = if let Some(path) = supervisor.creation_path.as_deref() {
          retained_coordinator_for_native(path, history.provider(), &native.native_id)?
        } else if let Some(manager) = supervisor.creations.get() {
          manager
            .as_ref()
            .map_err(Clone::clone)?
            .coordinator_for_native(history.provider(), &native.native_id)?
        } else {
          None
        };
        if let Some(receipt) = scoped {
          if receipt.session_key.as_deref() != Some(&key) || receipt.working_directory != native.working_directory {
            return Err("The selected history does not match the coordinator's creation receipt".into());
          }
          let base = receipt
            .runtime_plan
            .ok_or("The coordinator's original runtime plan is unavailable")?;
          let endpoint = receipt
            .coordinator_tools
            .ok_or("The coordinator tool binding is unavailable")?;
          let plan = supervisor.runtimes.coordinator_plan(
            &base,
            &receipt.request_id,
            &endpoint,
            CoordinatorTarget::Restore {
              native_id: &native.native_id,
            },
          )?;
          return Ok((plan, history));
        }
      }
      let profile_id = if let Some(path) = supervisor.creation_path.as_deref() {
        retained_session_profile(path, &key, &history)
      } else if let Some(manager) = supervisor.creations.get() {
        manager
          .as_ref()
          .map_err(Clone::clone)?
          .retained_session_profile(&key, &history)
      } else {
        Ok(None)
      }?;
      let plan = supervisor.runtimes.resolve_resume_plan(
        history.provider(),
        &history.native().working_directory,
        profile_id.as_deref(),
      )?;
      Ok((plan, history))
    })
    .await
    .map_err(|_| InteractionError::unavailable("Could not resolve the session runtime"))?
    .map_err(InteractionError::unavailable)
  }
}
