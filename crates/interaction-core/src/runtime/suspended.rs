use super::workflow::public_command_error;
use super::*;
use std::time::Duration;

struct SuspendedSession {
  binding: SessionBinding,
  info: RuntimeInfo,
  handle: Arc<dyn RuntimeHandle>,
  epoch: u64,
  needs_resident_proof: bool,
}

impl SuspendedSession {
  fn matches(&self, current: &Self) -> bool {
    self.binding.target == current.binding.target
      && self.info.profile_id == current.info.profile_id
      && self.info.profile_revision == current.info.profile_revision
      && self.epoch == current.epoch
      && Arc::ptr_eq(&self.handle, &current.handle)
  }
}

impl State {
  fn suspended_session(
    &self,
    key: &str,
    provider: Provider,
    native_id: &str,
    owner_key: &str,
  ) -> Result<Option<SuspendedSession>, InteractionError> {
    let suspended = self.suspended_bindings.get(key);
    let owner = self.binding_owners.get(owner_key);
    let binding = suspended.or_else(|| self.bindings.get(key));
    let Some(binding) = binding else {
      if let Some(owner) = owner
        && !self
          .runtimes
          .get(&owner.runtime_id)
          .is_some_and(|record| record.info.instance_id == owner.instance_id && record.info.status == "connected")
      {
        return Err(stale_recovery());
      }
      return Ok(None);
    };
    let record = self
      .runtimes
      .get(&binding.target.runtime_id)
      .ok_or_else(stale_recovery)?;
    if binding.target.session_id.as_deref() != Some(native_id)
      || binding.target.instance_id != record.info.instance_id
      || binding.profile_id != record.info.profile_id
      || record.info.provider != provider
      || !owner.is_some_and(|owner| {
        owner.runtime_id == binding.target.runtime_id && owner.instance_id == binding.target.instance_id
      })
    {
      return Err(stale_recovery());
    }
    match record.info.status.as_str() {
      "connected" if suspended.is_none() => Ok(None),
      "recovery_required"
        if !matches!(provider, Provider::Codex | Provider::ZCode)
          || !(record.info.ownership == Ownership::Managed
            || provider == Provider::Codex && record.info.capabilities.native_session_history) =>
      {
        Err(InteractionError::unsupported(
          "Suspended live binding recovery requires a local Codex or managed ZCode runtime",
        ))
      }
      "recovery_required" => Ok(Some(SuspendedSession {
        binding: binding.clone(),
        info: record.info.clone(),
        handle: record.handle.clone(),
        epoch: record.suspension_epoch,
        needs_resident_proof: suspended.is_some(),
      })),
      _ => Err(stale_recovery()),
    }
  }
}

impl<H: RuntimeHost> RuntimeCoordinator<H> {
  pub(super) fn recovered_session_handle(
    &self,
    binding: &SessionBinding,
    provider: Provider,
  ) -> Result<Option<Arc<dyn RuntimeHandle>>, InteractionError> {
    self.ensure_open().map_err(InteractionError::unavailable)?;
    let native_id = binding.target.session_id.as_deref().ok_or_else(stale_recovery)?;
    let owner_key = format!("{provider:?}:{native_id}");
    let candidate = self
      .0
      .state
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .suspended_session(&binding.session_key, provider, native_id, &owner_key)?;
    let Some(candidate) = candidate.filter(|candidate| {
      !candidate.needs_resident_proof
        && candidate.binding.target == binding.target
        && candidate.binding.profile_id == binding.profile_id
    }) else {
      return Ok(None);
    };
    let baseline = self.0.interactions.session_baseline(&binding.target)?;
    Ok(baseline.recovered.then_some(candidate.handle))
  }

  /// Revalidate a previously published exact binding after the coordinator missed
  /// adapter events. This operation never opens a runtime or resumes a session.
  pub async fn recover_suspended_session(
    &self,
    key: &str,
    provider: Provider,
    native_id: &str,
  ) -> Result<Option<SessionBinding>, InteractionError> {
    self.ensure_open().map_err(InteractionError::unavailable)?;
    let owner_key = format!("{provider:?}:{native_id}");
    let gate = self.gate(&format!("session:{owner_key}"));
    let _session_guard = gate.lock().await;
    let current = || {
      self
        .0
        .state
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .suspended_session(key, provider, native_id, &owner_key)
    };
    let Some(candidate) = current()? else { return Ok(None) };
    let profile_gate = self.gate(&candidate.info.profile_id);
    let _profile_guard = profile_gate.lock().await;
    let check_candidate = || {
      self.ensure_open().map_err(InteractionError::unavailable)?;
      if !current()?.is_some_and(|entry| candidate.matches(&entry)) {
        return Err(stale_recovery());
      }
      Ok(())
    };
    check_candidate()?;
    let target = &candidate.binding.target;
    let baseline = self.0.interactions.session_baseline(target)?;
    let check_epoch = || {
      let current = self.0.interactions.session_baseline(target)?;
      if current.epoch != baseline.epoch {
        return Err(InteractionError::unavailable(
          "Live session observations changed during recovery",
        ));
      }
      Ok(current)
    };
    tokio::time::timeout(Duration::from_secs(25), async {
      if candidate.needs_resident_proof || !baseline.recovered {
        self
          .0
          .host
          .verify_session_input(&candidate.info, candidate.handle.as_ref(), target, Some(key))
          .await
          .map_err(public_command_error)?;
        check_candidate()?;
        check_epoch()?;
        self
          .recover_session_baseline(target, "recover-suspended", public_command_error)
          .await?;
        check_candidate()?;
        if !check_epoch()?.recovered {
          return Err(InteractionError::unavailable(
            "Could not establish the exact live session baseline",
          ));
        }
        // State can read a stored native thread. Only this final native check
        // proves the same thread is still resident on this connection.
        candidate
          .handle
          .verify_resident_session(target)
          .await
          .map_err(public_command_error)?;
      }
      check_candidate()?;
      check_epoch()?;
      candidate
        .handle
        .reconcile_recovered_session(&candidate.binding)
        .await
        .map_err(public_command_error)
    })
    .await
    .map_err(|_| InteractionError::unavailable("Live session recovery timed out"))??;
    self.ensure_open().map_err(InteractionError::unavailable)?;
    let mut state = self.0.state.lock().unwrap_or_else(|error| error.into_inner());
    let exact = state.suspended_session(key, provider, native_id, &owner_key)?;
    if !exact.is_some_and(|entry| candidate.matches(&entry)) {
      return Err(stale_recovery());
    }
    let all_bindings_restored = !state.suspended_bindings.values().any(|other| {
      other.session_key != key
        && other.target.runtime_id == target.runtime_id
        && other.target.instance_id == target.instance_id
    });
    self
      .0
      .interactions
      .finish_coordinator_recovery(target, baseline.epoch, all_bindings_restored)?;
    if let Some(binding) = state.suspended_bindings.remove(key) {
      state.bindings.insert(key.to_owned(), binding);
    }
    if all_bindings_restored {
      let record = state.runtimes.get_mut(&target.runtime_id).ok_or_else(stale_recovery)?;
      record.info.status = "connected".into();
      record.info.last_error = None;
    }
    drop(state);
    if candidate.needs_resident_proof || !baseline.recovered {
      self.changed();
    }
    Ok(Some(candidate.binding))
  }
}

fn stale_recovery() -> InteractionError {
  InteractionError::new(
    ErrorKind::StaleTarget,
    "The retained native session binding is unavailable or changed",
  )
}
