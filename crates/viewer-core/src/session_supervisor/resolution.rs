//! One configuration-only entry point while existing execution strategies migrate.
use super::*;
use std::path::Path;
use tokn_interaction_core::{
  InteractionError,
  creation::retained_session_profile,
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
