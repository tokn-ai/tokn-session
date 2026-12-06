//! Recovery can only verify the generation recorded when an exact subscription was established.
use super::*;
use std::num::NonZeroU64;
use tokn_zcode_protocol::rpc::SessionLifecycleState;

const GENERATION_READ_TIMEOUT: Duration = Duration::from_secs(12);

pub(super) enum Subscription {
  Pending(subagents::PendingObservations),
  Bound(Option<NonZeroU64>, Option<subagents::SharedObservations>),
}

pub(super) enum BindGeneration {
  Optional { expected: Option<u64> },
  Required(u64),
}

struct PendingSubscription<'a> {
  inner: &'a Inner,
  id: &'a str,
  committed: bool,
}

impl Drop for PendingSubscription<'_> {
  fn drop(&mut self) {
    if !self.committed {
      self.inner.clear_session_subscription(self.id);
    }
  }
}

impl ZCodeAdapter {
  /// Verify a previously subscribed session without activating it or changing its settings.
  pub async fn verify_resident_session(&self, target: &SessionTarget) -> Result<(), InteractionError> {
    let inner = &self.inner;
    let id = inner.check_target(target)?;
    inner.require_verified_cli("resident session recovery")?;
    let gate = inner.session_mutation_gate(id);
    let _guard = gate
      .mcp_apply
      .try_read()
      .map_err(|_| mcp_apply::mcp_apply_in_progress())?;

    let generation = inner.recovery_generation(target)?;
    inner.read_ready_generation(id, Some(generation.get())).await?;
    if inner.recovery_generation(target)? != generation {
      return Err(stale_subscription());
    }
    Ok(())
  }
}

impl Inner {
  pub(super) fn bound_generation(&self, id: &str) -> Option<Option<NonZeroU64>> {
    match self.sessions.lock().unwrap().get(id) {
      Some(Subscription::Bound(generation, _)) => Some(*generation),
      _ => None,
    }
  }

  pub(super) fn recovery_generation(&self, target: &SessionTarget) -> Result<NonZeroU64, InteractionError> {
    let id = self.check_target(target)?;
    self.require_confirmed_residency(id)?;
    let generation = self.bound_generation(id).flatten().ok_or_else(|| {
      InteractionError::unavailable("ZCode did not record a native generation for this session binding")
    })?;
    if let Some(mcp_replace::Activation::Confirmed {
      generation: mcp_generation,
      ..
    }) = self.mcp_activation(id)
    {
      if mcp_generation != generation.get() {
        return Err(stale_subscription());
      }
    }
    Ok(generation)
  }

  pub(super) async fn read_ready_generation(
    &self,
    id: &str,
    expected: Option<u64>,
  ) -> Result<NonZeroU64, InteractionError> {
    let current = tokio::time::timeout(GENERATION_READ_TIMEOUT, self.lifecycle(id))
      .await
      .map_err(|_| InteractionError::unavailable("ZCode did not verify the session's native generation"))??;
    if current.state != SessionLifecycleState::Ready || expected.is_some_and(|expected| current.generation != expected)
    {
      return Err(stale_subscription());
    }
    NonZeroU64::new(current.generation).ok_or_else(stale_subscription)
  }

  pub(super) fn existing_session(
    &self,
    id: &str,
    generation: Option<NonZeroU64>,
  ) -> Result<CreatedSession, InteractionError> {
    let session = self.created_session(id);
    self.check_target(&session.target)?;
    if self.bound_generation(id) != Some(generation) {
      return Err(stale_subscription());
    }
    Ok(session)
  }

  // All callers hold the binding lock, so only the native notification reader
  // can retire this slot while we await subscription and lifecycle replies.
  pub(super) async fn bind(&self, id: &str, generation: BindGeneration) -> Result<CreatedSession, InteractionError> {
    {
      use std::collections::btree_map::Entry;
      let mut sessions = self.sessions.lock().unwrap();
      let Entry::Vacant(entry) = sessions.entry(id.to_owned()) else {
        return Err(stale_subscription());
      };
      entry.insert(Subscription::Pending(subagents::PendingObservations::default()));
    }
    let mut pending = PendingSubscription {
      inner: self,
      id,
      committed: false,
    };
    let result = self
      .transport
      .call(
        "session/subscribe",
        json!({"sessionId": id, "deliveryKind": "desktop-continuous", "includeSnapshot": false}),
        false,
      )
      .await?;
    if result["sessionId"].as_str() != Some(id) {
      return Err(InteractionError::unavailable(
        "ZCode returned a different event subscription identity",
      ));
    }

    let generation = match generation {
      BindGeneration::Required(expected) => Some(self.read_ready_generation(id, Some(expected)).await?),
      BindGeneration::Optional { expected } if self.verified_cli_is_live() => {
        self.read_ready_generation(id, expected).await.ok()
      }
      BindGeneration::Optional { .. } => None,
    };
    let mut sessions = self.sessions.lock().unwrap();
    if !self.transport.is_live() {
      return Err(InteractionError::unavailable("ZCode app-server is disconnected"));
    }
    let subscription = sessions.get_mut(id).ok_or_else(stale_subscription)?;
    let Subscription::Pending(observations) = subscription else {
      return Err(stale_subscription());
    };
    let observations = if generation.is_some()
      && let Some(sequence) = result["eventSeq"].as_u64()
    {
      Some(std::mem::take(observations).confirm(sequence))
    } else {
      None
    };
    *subscription = Subscription::Bound(generation, observations);
    pending.committed = true;
    Ok(self.created_session(id))
  }

  fn created_session(&self, id: &str) -> CreatedSession {
    CreatedSession {
      target: self.target(id),
      working_directory: self.directory.clone(),
    }
  }
}

fn stale_subscription() -> InteractionError {
  InteractionError::new(
    ErrorKind::StaleTarget,
    "The ZCode session's native generation or subscription changed",
  )
}
