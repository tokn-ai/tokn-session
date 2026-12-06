//! Reapply one exact resident session's saved configuration without changing siblings.
use super::*;
use mcp_replace::{Activation, Configuration, unconfirmed_activation};
use tokn_zcode_protocol::rpc::{
  SessionActivityPreview, SessionLifecycle, SessionLifecycleCompletion, SessionLifecycleState,
};

impl ZCodeAdapter {
  /// Read the native generation of an exact, already-bound ready session.
  pub async fn inspect_session_mcp_activation(&self, target: &SessionTarget) -> Result<u64, InteractionError> {
    let inner = &self.inner;
    let id = inner.check_target(target)?;
    self.require_session_mcp_replacement()?;
    inner.require_confirmed_residency(id)?;
    let lifecycle = inner.lifecycle(id).await?;
    inner.check_target(target)?;
    inner.require_confirmed_residency(id)?;
    if lifecycle.state != SessionLifecycleState::Ready {
      return Err(not_ready());
    }
    Ok(lifecycle.generation)
  }

  /// Replace the file-backed MCP layer on one idle session. An empty list
  /// restores inheritance. The new native generation must be verified and
  /// subscribed before the caller can use the session again.
  pub async fn apply_session_mcp_configuration(
    &self,
    target: &SessionTarget,
    expected_generation: u64,
    servers: &[McpServer],
  ) -> Result<u64, InteractionError> {
    let inner = &self.inner;
    let id = inner.check_target(target)?;
    let configuration = Configuration::for_activation(self, servers)?;
    let gate = inner.session_mutation_gate(id);
    let _exclusive = gate.mcp_apply.try_write().map_err(|_| mcp_apply_in_progress())?;
    let _binding = inner.binding.lock().await;
    inner.check_target(target)?;
    inner.require_confirmed_residency(id)?;

    // The provider's stop may discard an unpersisted draft. Confirm the exact
    // history exists and can be reopened before checking any runtime state.
    inner.lookup_session(id).await?;
    let before = inner.lifecycle(id).await?;
    if before.state != SessionLifecycleState::Ready || before.generation != expected_generation {
      return Err(not_ready());
    }
    let next_generation = before.generation.checked_add(1).ok_or_else(not_ready)?;
    let subagents = inner.active_subagent_configuration(id, before.generation)?;
    inner.verify_mcp_apply_idle(id, &before).await?;
    inner.check_target(target)?;

    // Retain this marker under cancellation and every uncertain native outcome.
    // An ordinary attach or input must never proceed with unconfirmed settings.
    inner
      .mcp_activations
      .lock()
      .unwrap()
      .insert(id.to_owned(), Activation::Pending);
    inner.stop_for_mcp_apply(id, &before).await?;
    inner.clear_session_subscription(id);
    inner.retire_subagent_configuration(id);
    let profile_activation = inner.begin_subagent_configuration(id, next_generation, subagents)?;
    if let Some(activation) = &profile_activation {
      activation.dispatched();
    }
    let snapshot = inner.resume_mcp_snapshot(id, &configuration).await?;
    inner
      .verify_mcp_generation(id, next_generation)
      .await
      .map_err(|_| unconfirmed_activation())?;
    inner
      .bind(id, BindGeneration::Required(next_generation))
      .await
      .map_err(|_| unconfirmed_activation())?;
    inner.check_target(target).map_err(|_| unconfirmed_activation())?;
    if let Some(activation) = profile_activation {
      activation.confirm()?;
    }
    inner.finish_mcp_activation(id, &configuration, next_generation);
    inner.publish(
      Some(id.to_owned()),
      RuntimeEventKind::State(inner.session_state(&snapshot)),
    );
    Ok(next_generation)
  }
}

impl Inner {
  pub(super) fn session_mutation_gate(&self, id: &str) -> Arc<SessionMutationGate> {
    let mut gates = self.session_mutation_gates.lock().unwrap();
    gates.retain(|_, gate| gate.strong_count() > 0);
    if let Some(existing) = gates.get(id).and_then(std::sync::Weak::upgrade) {
      return existing;
    }
    let gate = Arc::new(SessionMutationGate::default());
    gates.insert(id.to_owned(), Arc::downgrade(&gate));
    gate
  }

  pub(super) fn require_confirmed_residency(&self, id: &str) -> Result<(), InteractionError> {
    if matches!(self.mcp_activation(id), Some(Activation::Pending)) {
      return Err(unconfirmed_activation());
    }
    self.require_confirmed_subagent_configuration(id)
  }

  async fn verify_mcp_apply_idle(&self, id: &str, before: &SessionLifecycle) -> Result<(), InteractionError> {
    let snapshot = self.reconcile_interactions(id).await?;
    if !matches!(
      self.session_state(&snapshot).status,
      ExecutionState::Idle | ExecutionState::Stopped
    ) || snapshot.runtime.active_turn_id.is_some()
      || snapshot
        .runtime
        .pending_request_ids
        .is_none_or(|requests| !requests.is_empty())
      || snapshot.projection.target.as_ref().is_some_and(|goal| {
        goal.session_id != id || !matches!(goal.status.as_str(), "paused" | "budget_limited" | "complete")
      })
    {
      return Err(session_has_work());
    }

    // The pinned provider's preview is read-only and combines durable admitted
    // input with the native resident pool's work, queue and interaction facts.
    // Regular session/read omits the queue. Discard preview artifact metadata.
    let activity: SessionActivityPreview = wire::decode(
      self
        .transport
        .call(
          "v4/storage/sessionData/deletionPreview",
          json!({"sessionId": id, "workspace": {"workspacePath": self.directory}}),
          false,
        )
        .await?,
      false,
    )?;
    if activity.session_id != id
      || activity
        .session_ids
        .iter()
        .filter(|candidate| candidate.as_str() == id)
        .count()
        != 1
    {
      return Err(InteractionError::new(
        ErrorKind::StaleTarget,
        "ZCode did not verify the selected session's activity",
      ));
    }
    if activity.blocked_reason.is_some() || activity.incomplete || activity.completed {
      return Err(session_has_work());
    }
    if self.lifecycle(id).await? != *before {
      return Err(not_ready());
    }
    if self.active_prompts.lock().unwrap().contains(id) || self.has_pending_interactions(id) {
      return Err(session_has_work());
    }
    Ok(())
  }

  async fn stop_for_mcp_apply(&self, id: &str, before: &SessionLifecycle) -> Result<(), InteractionError> {
    let response: SessionLifecycleCompletion = self
      .transport
      .call("session/lifecycle/stop", json!({"sessionId": id}), true)
      .await
      .and_then(|result| wire::decode(result, true))
      .map_err(|_| unconfirmed_activation())?;
    if !response.completed {
      return Err(unconfirmed_activation());
    }
    let unloaded = self.lifecycle(id).await.map_err(|_| unconfirmed_activation())?;
    if unloaded.state != SessionLifecycleState::Unloaded
      || unloaded.generation != before.generation
      || unloaded.revision <= before.revision
    {
      return Err(unconfirmed_activation());
    }
    Ok(())
  }
}

fn session_has_work() -> InteractionError {
  InteractionError::new(
    ErrorKind::Conflict,
    "Wait for ZCode's turns, queued inputs, goals and pending interactions to settle before applying MCP settings",
  )
}

fn not_ready() -> InteractionError {
  InteractionError::new(
    ErrorKind::Conflict,
    "The selected ZCode session or its native generation changed. Refresh before applying MCP settings",
  )
}

pub(super) fn mcp_apply_in_progress() -> InteractionError {
  InteractionError::new(
    ErrorKind::Conflict,
    "The selected ZCode session has another native operation in progress",
  )
}
