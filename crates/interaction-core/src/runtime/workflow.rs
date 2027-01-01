//! Explicit-input activation, recovered bindings and safe ownership release.
use super::*;
use crate::runtime_plan::{RuntimePlan, VerifiedSessionDescriptor};

pub(super) fn public_command_error(error: InteractionError) -> InteractionError {
  InteractionError::new(
    error.kind,
    match error.kind {
      ErrorKind::Uncertain => "RPC delivery was not confirmed; inspect the session before retrying",
      ErrorKind::StaleTarget => "The native session or runtime changed; refresh before retrying",
      ErrorKind::Unsupported => "The selected runtime does not support this operation or delivery mode",
      ErrorKind::Conflict => "The native runtime is busy or this request conflicts with an earlier admission",
      ErrorKind::InvalidRequest => "The runtime request is invalid",
      ErrorKind::Rejected => "The native agent rejected this request; check its configuration on the host",
      ErrorKind::QueueHeld => {
        "The native agent paused queued messages after Stop. Open its native app to keep or clear the held queue before sending again."
      }
      ErrorKind::Unavailable => "The native runtime is unavailable; inspect its status on the host",
    },
  )
}

impl<H: RuntimeHost> RuntimeCoordinator<H> {
  /// Called only after the host has verified a historical session and an
  /// explicit Send. This prepares a target without delivering or replaying input.
  pub async fn ensure_session(
    &self,
    request_id: &str,
    session_key: &str,
    provider: Provider,
    native_id: &str,
    cwd: &Path,
  ) -> Result<SessionBinding, String> {
    validate_uuid(request_id)?;
    if session_key.is_empty()
      || session_key.len() > 8192
      || native_id.is_empty()
      || native_id.len() > 512
      || native_id.trim() != native_id
      || native_id.chars().any(char::is_control)
      || !cwd.is_absolute()
    {
      return Err("Invalid verified session target".into());
    }
    let fingerprint = Sha256::digest(
      serde_json::to_vec(&(session_key, provider, native_id, cwd)).map_err(|_| "Invalid verified session target")?,
    )
    .into();
    let manager = self.clone();
    let key = session_key.to_owned();
    let native_id = native_id.to_owned();
    let cwd = cwd.to_path_buf();
    match self
      .action(request_id, "ensure_session", fingerprint, async move {
        manager
          .ensure_session_inner(key, provider, native_id, cwd, None, None)
          .await
          .and_then(SessionInputActivation::into_binding)
          .map(ActionReply::Bound)
      })
      .await?
    {
      ActionReply::Bound(binding) => {
        self
          .check_binding(&binding, Some(provider))
          .map_err(|error| error.to_string())?;
        Ok(binding)
      }
      _ => Err("Request ID belongs to another runtime action".into()),
    }
  }

  /// Activate only the host-resolved configuration and host-verified history.
  /// A changed default cannot redirect this explicit input to another runtime.
  pub async fn ensure_session_with_plan(
    &self,
    request_id: &str,
    session_key: &str,
    plan: RuntimePlan,
    descriptor: VerifiedSessionDescriptor,
  ) -> Result<SessionBinding, String> {
    self
      .activate_with_plan(request_id, session_key, plan, descriptor, None)
      .await
      .map_err(|error| error.message)?
      .into_binding()
  }

  /// Prepare a bound Send, or enqueue its plain text after a confirmed external writer conflict.
  /// Call only from a broker that already reserved this message ID and can retain uncertain delivery.
  pub async fn activate_with_plan(
    &self,
    request_id: &str,
    session_key: &str,
    plan: RuntimePlan,
    descriptor: VerifiedSessionDescriptor,
    queue_text: Option<String>,
  ) -> Result<SessionInputActivation, InteractionError> {
    validate_uuid(request_id).map_err(InteractionError::invalid)?;
    if session_key.is_empty() || session_key.len() > 8192 {
      return Err(InteractionError::invalid("Invalid verified session target"));
    }
    plan.validate_resume(&descriptor).map_err(InteractionError::invalid)?;
    let selection = plan.shared_runtime_selection().map_err(InteractionError::invalid)?;
    let fingerprint = Sha256::digest(
      serde_json::to_vec(&("runtime-plan-v1", session_key, &plan, &descriptor, &queue_text))
        .map_err(|_| InteractionError::invalid("Invalid verified session target"))?,
    )
    .into();
    let queue = queue_text.map(|text| WriterQueueInput {
      request_id: request_id.to_owned(),
      text,
    });
    let manager = self.clone();
    let key = session_key.to_owned();
    let selected_plan = plan.clone();
    match self
      .action_with_pending(
        request_id,
        "ensure_session",
        fingerprint,
        Ok(ActionReply::InputActivation(SessionInputActivation::Queued(Err(
          InteractionError::uncertain("Runtime input activation is still pending"),
        )))),
        async move {
          manager.validate_resolved_plan(&selected_plan).await?;
          manager
            .ensure_session_inner(
              key,
              selected_plan.provider,
              descriptor.native().native_id.clone(),
              descriptor.native().working_directory.clone(),
              Some(selection),
              queue,
            )
            .await
            .map(ActionReply::InputActivation)
        },
      )
      .await
      .map_err(|error| match error {
        ActionAdmissionError::Interrupted => InteractionError::uncertain(error.into_message()),
        _ => InteractionError::unavailable(error.into_message()),
      })?
      .map_err(InteractionError::unavailable)?
    {
      ActionReply::InputActivation(activation) => {
        if let SessionInputActivation::Bound(binding) = &activation {
          self.check_binding(binding, Some(plan.provider))?;
          self
            .check_binding_plan(binding, &plan)
            .map_err(InteractionError::unavailable)?;
        }
        Ok(activation)
      }
      _ => Err(InteractionError::invalid(
        "Request ID belongs to another runtime action",
      )),
    }
  }

  async fn validate_resolved_plan(&self, plan: &RuntimePlan) -> Result<(), String> {
    let manager = self.clone();
    let plan = plan.clone();
    tokio::task::spawn_blocking(move || {
      let resolved = manager
        .0
        .host
        .resolve_profile(&plan.configuration.id, plan.configuration.revision)?;
      let descriptor = manager.0.host.describe(&resolved);
      if descriptor.profile_id != plan.configuration.id
        || descriptor.revision != plan.configuration.revision
        || descriptor.provider != plan.provider
        || descriptor.ownership != plan.ownership
      {
        return Err("Resolved runtime configuration no longer matches the selected plan".into());
      }
      Ok(())
    })
    .await
    .map_err(|_| "Could not verify the selected runtime plan")?
  }

  fn check_binding_plan(&self, binding: &SessionBinding, plan: &RuntimePlan) -> Result<(), String> {
    let state = self.0.state.lock().unwrap_or_else(|error| error.into_inner());
    if binding.profile_id != plan.configuration.id
      || !state.runtimes.get(&binding.target.runtime_id).is_some_and(|runtime| {
        runtime.info.instance_id == binding.target.instance_id
          && runtime.info.profile_revision == plan.configuration.revision
          && runtime.info.ownership == plan.ownership
      })
    {
      return Err("The session is bound to a different runtime configuration; refresh before sending".into());
    }
    Ok(())
  }

  async fn ensure_session_inner(
    &self,
    key: String,
    provider: Provider,
    native_id: String,
    cwd: PathBuf,
    selection: Option<RuntimeSelection>,
    queue: Option<WriterQueueInput>,
  ) -> Result<SessionInputActivation, String> {
    self.ensure_open()?;
    let owner_key = format!("{provider:?}:{native_id}");
    let gate = self.gate(&format!("session:{owner_key}"));
    let _guard = gate.lock().await;
    self.ensure_open()?;
    if self
      .0
      .state
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .suspended_bindings
      .contains_key(&key)
    {
      return Err("Attach this suspended session to recover its runtime before sending input".into());
    }
    if let Some(binding) = self.binding(&key) {
      if binding.target.session_id.as_deref() != Some(native_id.as_str()) {
        return Err("This session is bound to another native session".into());
      }
      self
        .check_binding(&binding, Some(provider))
        .map_err(|error| error.to_string())?;
      if let Some(selection) = &selection {
        let state = self.0.state.lock().unwrap_or_else(|error| error.into_inner());
        if binding.profile_id != selection.profile_id
          || !state
            .runtimes
            .get(&binding.target.runtime_id)
            .is_some_and(|runtime| runtime.info.profile_revision == selection.expected_revision)
        {
          return Err("The session is bound to a different runtime configuration; refresh before sending".into());
        }
      }
      self
        .verify_guarded_input(&binding.target, Some(&binding.session_key))
        .await
        .map_err(|error| error.message)?;
      self
        .check_binding(&binding, Some(provider))
        .map_err(|error| error.message)?;
      return Ok(SessionInputActivation::Bound(binding));
    }
    let (profile_id, revision) = match selection {
      Some(selection) => (selection.profile_id, selection.expected_revision),
      None => self.0.host.select_profile(provider, &cwd).await?,
    };
    let partition = self
      .0
      .host
      .history_launch_partition(&key, provider, &native_id, &cwd)
      .await?;
    let runtime_id = profile_runtime_id(&profile_id, revision, partition.as_ref());
    {
      let state = self.0.state.lock().unwrap_or_else(|error| error.into_inner());
      if let Some(owner) = state.binding_owners.get(&owner_key) {
        let Some(runtime) = state.runtimes.get(&runtime_id).filter(|runtime| {
          owner.runtime_id == runtime_id
            && runtime.info.instance_id == owner.instance_id
            && runtime.info.profile_revision == revision
            && runtime.info.provider == provider
        }) else {
          return Err("This session already has another runtime owner; close its instance before reconnecting".into());
        };
        // start_inner serializes retirement and fresh attachment. For an
        // unrecoverable instance, report its actual state to the caller.
        if runtime.info.status != "connected" && !runtime.retiring_disconnected_client {
          return Err(
            runtime
              .info
              .last_error
              .clone()
              .unwrap_or_else(|| "This session's runtime is closing; refresh before reconnecting".into()),
          );
        }
      }
    }
    let info = self
      .start_inner(&profile_id, revision, partition.as_ref(), Some(provider))
      .await?;
    self
      .bind_owned_session(key, profile_id, info.instance_id, native_id, provider, queue)
      .await
  }

  pub(super) fn check_binding(
    &self,
    binding: &SessionBinding,
    provider: Option<Provider>,
  ) -> Result<(), InteractionError> {
    self.ensure_open().map_err(InteractionError::unavailable)?;
    let state = self.0.state.lock().unwrap_or_else(|error| error.into_inner());
    let current = state.bindings.get(&binding.session_key);
    let runtime = state.runtimes.get(&binding.target.runtime_id);
    if !current.is_some_and(|current| current.target == binding.target && current.profile_id == binding.profile_id)
      || !runtime.is_some_and(|runtime| {
        runtime.info.instance_id == binding.target.instance_id
          && runtime.info.status == "connected"
          && provider.is_none_or(|provider| provider == runtime.info.provider)
      })
    {
      return Err(InteractionError::new(
        ErrorKind::StaleTarget,
        "The session runtime changed; refresh its state before sending",
      ));
    }
    Ok(())
  }

  pub async fn execute_binding(
    &self,
    binding: &SessionBinding,
    request_id: String,
    command: Command,
  ) -> Result<Reply, InteractionError> {
    self.check_binding(binding, None)?;
    if requires_native_input_guard(&command) {
      self
        .verify_guarded_input(&binding.target, Some(&binding.session_key))
        .await?;
      self.check_binding(binding, None)?;
    }
    self
      .0
      .interactions
      .execute(InteractionRequest {
        request_id,
        target: binding.target.clone(),
        command,
      })
      .await
      .map_err(public_command_error)
  }

  pub fn subagent_cancellation_receipt(
    &self,
    target: &SessionTarget,
    request_id: &str,
    subagent_id: &str,
    child_session_id: &str,
    execution_id: Option<&str>,
  ) -> Result<MutationReceiptStatus, InteractionError> {
    self
      .0
      .interactions
      .subagent_cancellation_receipt(target, request_id, subagent_id, child_session_id, execution_id)
  }

  pub(super) async fn verify_guarded_input(
    &self,
    target: &SessionTarget,
    session_key: Option<&str>,
  ) -> Result<(), InteractionError> {
    self.ensure_open().map_err(InteractionError::unavailable)?;
    let (info, handle) = {
      let state = self.0.state.lock().unwrap_or_else(|error| error.into_inner());
      state
        .runtimes
        .get(&target.runtime_id)
        .filter(|record| record.info.instance_id == target.instance_id && record.info.status == "connected")
        .map(|record| (record.info.clone(), record.handle.clone()))
        .ok_or_else(|| InteractionError::new(ErrorKind::StaleTarget, "The native runtime changed before input"))?
    };
    self
      .0
      .host
      .verify_session_input(&info, handle.as_ref(), target, session_key)
      .await
  }

  /// Cached runtime state only. A missing binding never creates or resumes work.
  pub fn binding_snapshot(&self, key: &str) -> Option<RuntimeSnapshot> {
    let binding = self.binding(key)?;
    self.check_binding(&binding, None).ok()?;
    self.0.interactions.snapshot(&binding.target.runtime_id)
  }

  /// Restore only this published session's observations on its still-connected
  /// runtime. Other sessions still need their own baselines after event loss.
  pub async fn recover_binding_baseline(&self, binding: &SessionBinding) -> Result<(), InteractionError> {
    let native_id = binding
      .target
      .session_id
      .as_deref()
      .ok_or_else(|| InteractionError::invalid("Baseline recovery requires an exact native session"))?;
    let provider = self
      .0
      .state
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .runtimes
      .get(&binding.target.runtime_id)
      .filter(|record| record.info.instance_id == binding.target.instance_id)
      .map(|record| record.info.provider)
      .ok_or_else(|| InteractionError::new(ErrorKind::StaleTarget, "The selected runtime instance changed"))?;
    let gate = self.gate(&format!("session:{provider:?}:{native_id}"));
    let _guard = gate.lock().await;
    self.check_binding(binding, Some(provider))?;
    let baseline = self.0.interactions.session_baseline(&binding.target)?;
    if baseline.recovered {
      return self.check_binding(binding, Some(provider));
    }
    tokio::time::timeout(
      std::time::Duration::from_secs(25),
      self.recover_session_baseline(&binding.target, "recover-binding", public_command_error),
    )
    .await
    .map_err(|_| InteractionError::unavailable("Live session baseline recovery timed out"))??;
    self.check_binding(binding, Some(provider))?;
    let current = self.0.interactions.session_baseline(&binding.target)?;
    if current.epoch != baseline.epoch || !current.recovered {
      return Err(InteractionError::unavailable(
        "Live session observations changed during recovery; attach again to refresh its baseline",
      ));
    }
    Ok(())
  }

  /// Explicitly relinquish a verified idle binding without stopping a shared
  /// provider server. Failure or uncertain state preserves the ownership lease.
  /// Isolated sessions keep their owner until their runtime is closed.
  pub async fn release_binding(&self, key: &str) -> Result<(), String> {
    self.ensure_open()?;
    let binding = {
      let state = self.0.state.lock().unwrap_or_else(|error| error.into_inner());
      if state.suspended_bindings.contains_key(key) {
        return Err("Recover or close the suspended runtime before releasing session ownership".into());
      }
      let Some(binding) = state.bindings.get(key) else {
        return Ok(());
      };
      binding.clone()
    };
    let provider = {
      let state = self.0.state.lock().unwrap_or_else(|error| error.into_inner());
      let record = state
        .runtimes
        .get(&binding.target.runtime_id)
        .ok_or("Runtime is unavailable")?;
      if record.partitioned {
        return Err("Close the isolated runtime before releasing its session ownership".into());
      }
      record.info.provider
    };
    let native_id = binding
      .target
      .session_id
      .as_deref()
      .ok_or("Session identity is unavailable")?;
    let owner_key = format!("{provider:?}:{native_id}");
    let gate = self.gate(&format!("session:{owner_key}"));
    let _guard = gate.lock().await;
    self
      .check_binding(&binding, Some(provider))
      .map_err(|error| error.to_string())?;
    let state = self
      .execute_binding(&binding, uuid::Uuid::new_v4().to_string(), Command::State)
      .await
      .map_err(|_| "Could not verify that the session is idle")?;
    if !matches!(
      state,
      Reply::State(SessionState {
        status: ExecutionState::Idle,
        pending_inputs: None | Some(0),
        ..
      })
    ) {
      return Err("Wait for the session to finish before changing its runtime".into());
    }
    let pending = self
      .execute_binding(&binding, uuid::Uuid::new_v4().to_string(), Command::PendingInteractions)
      .await
      .map_err(|_| "Could not verify pending session input")?;
    if !matches!(pending,Reply::Interactions(ref interactions) if interactions.is_empty()) {
      return Err("Answer pending session input before changing its runtime".into());
    }
    let recovered = self.binding_snapshot(key).ok_or("Runtime state became unavailable")?;
    if recovered.recovery_required
      || recovered
        .pending_interactions
        .iter()
        .any(|interaction| interaction.session_id == binding.target.session_id)
      || !recovered.states.iter().any(|state| {
        state.session_id == binding.target.session_id
          && state.status == ExecutionState::Idle
          && state.pending_inputs.is_none_or(|count| count == 0)
      })
    {
      return Err("Session activity changed while releasing its runtime; refresh before retrying".into());
    }
    self
      .check_binding(&binding, Some(provider))
      .map_err(|error| error.to_string())?;
    let mut state = self.0.state.lock().unwrap_or_else(|error| error.into_inner());
    // A disconnect can retire the binding between the previous read and this
    // lock. Never release its reserved lease after that loss of authority.
    if !state
      .bindings
      .get(key)
      .is_some_and(|current| current.target == binding.target)
      || !state.runtimes.get(&binding.target.runtime_id).is_some_and(|runtime| {
        runtime.info.instance_id == binding.target.instance_id && runtime.info.status == "connected"
      })
    {
      return Err("Runtime ownership changed while releasing the session; keep its lease until cleanup".into());
    }
    state.bindings.remove(key);
    if !state.bindings.values().any(|other| other.target == binding.target) {
      state.binding_owners.remove(&owner_key);
    }
    drop(state);
    self.changed();
    Ok(())
  }
}

#[cfg(test)]
mod error_tests {
  use super::*;

  #[test]
  fn held_queue_recovery_is_public_without_exposing_native_error_text() {
    let native = "private provider credentials and diagnostic content";
    let held = public_command_error(InteractionError::new(ErrorKind::QueueHeld, native));
    assert_eq!(held.kind, ErrorKind::QueueHeld);
    assert!(held.message.contains("keep or clear the held queue"));
    assert!(!held.message.contains(native));
    let rejected = public_command_error(InteractionError::new(ErrorKind::Rejected, native));
    assert_eq!(rejected.kind, ErrorKind::Rejected);
    assert!(!rejected.message.contains(native));
    assert!(!rejected.message.contains("keep or clear"));
  }
}
