//! Address ordinary live callbacks without binding Codex child threads.
use super::roster::{METADATA_QUERY_TIMEOUT, READ_CONCURRENCY, native_thread_id, stale_parent};
use super::*;
use futures_util::{StreamExt, TryStreamExt, stream};

impl CodexAdapter {
  pub(super) async fn pending_child_interactions(&self, target: &SessionTarget) -> Result<Reply, InteractionError> {
    let parent = self.child_interaction_parent(target)?;
    let candidates: BTreeSet<_> = self
      .inner
      .snapshot
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .interactions
      .values()
      .filter_map(|pending| {
        pending
          .interaction
          .session_id
          .as_deref()
          .filter(|id| !pending.responding && *id != parent && native_thread_id(id))
          .map(str::to_owned)
      })
      .collect();
    if candidates.is_empty() {
      return Ok(Reply::ChildInteractions(Vec::new()));
    }
    let verified: Vec<_> = tokio::time::timeout(METADATA_QUERY_TIMEOUT, async {
      self.verify_loaded_interaction_parent(parent).await?;
      stream::iter(candidates)
        .map(|id| async move {
          let active = self.is_active_child(parent, &id).await?;
          Ok::<_, InteractionError>(active.then_some(id))
        })
        .buffer_unordered(READ_CONCURRENCY)
        .try_collect()
        .await
    })
    .await
    .map_err(|_| InteractionError::unavailable("Could not verify the active Codex child requests in time"))??;
    self.check_roster_parent(target, parent)?;
    let verified: BTreeSet<_> = verified.into_iter().flatten().collect();
    let snapshot = self.inner.snapshot.lock().unwrap_or_else(|error| error.into_inner());
    let mut pending: Vec<_> = snapshot
      .interactions
      .values()
      .filter(|record| {
        !record.responding
          && record
            .interaction
            .session_id
            .as_deref()
            .is_some_and(|id| verified.contains(id))
      })
      .map(|record| record.interaction.clone())
      .collect();
    pending.sort_unstable_by(|left, right| left.interaction_id.cmp(&right.interaction_id));
    Ok(Reply::ChildInteractions(pending))
  }

  pub(super) async fn respond_child_interaction(
    &self,
    target: &SessionTarget,
    child: &str,
    interaction_id: &str,
    response: &InteractionResponse,
  ) -> Result<Reply, InteractionError> {
    let parent = self.child_interaction_parent(target)?;
    if !native_thread_id(child) || parent == child {
      return Err(InteractionError::invalid(
        "Codex child interaction requires a distinct native child thread ID",
      ));
    }
    {
      let snapshot = self.inner.snapshot.lock().unwrap_or_else(|error| error.into_inner());
      if !snapshot
        .interactions
        .get(interaction_id)
        .is_some_and(|record| !record.responding && record.interaction.session_id.as_deref() == Some(child))
      {
        return Err(stale_callback());
      }
    }
    let active = tokio::time::timeout(METADATA_QUERY_TIMEOUT, async {
      self.verify_loaded_interaction_parent(parent).await?;
      self.is_active_child(parent, child).await
    })
    .await
    .map_err(|_| InteractionError::unavailable("Could not verify the active Codex child request in time"))??;
    self.check_roster_parent(target, parent)?;
    if !active {
      return Err(InteractionError::new(
        ErrorKind::StaleTarget,
        "Codex interaction session is no longer an active direct child of this parent",
      ));
    }
    self.respond_to_pending(child, interaction_id, response).await
  }

  fn child_interaction_parent<'a>(&self, target: &'a SessionTarget) -> Result<&'a str, InteractionError> {
    if !self.native_roster_supported() {
      return Err(InteractionError::unsupported(
        "This Codex app-server does not support verified child interactions",
      ));
    }
    let parent = target
      .session_id
      .as_deref()
      .filter(|id| native_thread_id(id))
      .ok_or_else(|| InteractionError::invalid("Codex child interactions require a native parent thread ID"))?;
    self.check_roster_parent(target, parent)?;
    Ok(parent)
  }

  async fn verify_loaded_interaction_parent(&self, parent: &str) -> Result<(), InteractionError> {
    let metadata = self.read_roster_metadata(parent).await?;
    if matches!(metadata.status, wire::ThreadRosterStatus::NotLoaded) {
      return Err(stale_parent());
    }
    Ok(())
  }

  async fn is_active_child(&self, parent: &str, child: &str) -> Result<bool, InteractionError> {
    let metadata = self.read_roster_metadata(child).await?;
    Ok(
      metadata.parent_thread_id.as_deref() == Some(parent)
        && matches!(metadata.status, wire::ThreadRosterStatus::Active { .. }),
    )
  }

  pub(super) async fn respond_to_pending(
    &self,
    session: &str,
    interaction_id: &str,
    response: &InteractionResponse,
  ) -> Result<Reply, InteractionError> {
    let (rpc_id, value) = {
      let mut snapshot = self.inner.snapshot.lock().unwrap_or_else(|error| error.into_inner());
      let pending = snapshot
        .interactions
        .get_mut(interaction_id)
        .filter(|pending| !pending.responding && pending.interaction.session_id.as_deref() == Some(session))
        .ok_or_else(stale_callback)?;
      let value = mapping::response(&pending.interaction, &pending.method, &pending.params, response)?;
      let rpc_id = pending.id.clone();
      pending.responding = true;
      (rpc_id, value)
    };
    // Completion confirms the response frame, not any later agent activity.
    let result = self.inner.transport.respond(&rpc_id, value).await;
    let retire = result.is_ok()
      || self.inner.transport.is_closed()
      || result
        .as_ref()
        .err()
        .is_some_and(|error| error.kind == ErrorKind::Uncertain);
    let removed = {
      let mut snapshot = self.inner.snapshot.lock().unwrap_or_else(|error| error.into_inner());
      if retire {
        snapshot.interactions.remove(interaction_id).is_some()
      } else {
        if let Some(pending) = snapshot.interactions.get_mut(interaction_id) {
          pending.responding = false;
        }
        false
      }
    };
    if removed {
      self.inner.publish(
        Some(session.to_owned()),
        RuntimeEventKind::InteractionResolved {
          interaction_id: interaction_id.to_owned(),
        },
      );
    }
    result?;
    Ok(Reply::Acknowledged)
  }
}

fn stale_callback() -> InteractionError {
  InteractionError::new(
    ErrorKind::StaleTarget,
    "This Codex request is no longer pending on this thread",
  )
}
