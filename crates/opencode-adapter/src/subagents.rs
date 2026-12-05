//! Live child discovery and interruption within an already selected native session.
use super::*;

const MAX_ACTIVE_CANDIDATES: usize = 128;

impl OpenCodeAdapter {
  pub(super) async fn list_active_subagents(&self, parent: &str) -> Result<Vec<Subagent>, InteractionError> {
    tokio::time::timeout(Duration::from_secs(20), self.collect_active_subagents(parent))
      .await
      .map_err(|_| InteractionError::unavailable("OpenCode active child discovery timed out"))?
  }

  async fn collect_active_subagents(&self, parent: &str) -> Result<Vec<Subagent>, InteractionError> {
    Self::check_preallocated_id(parent)?;
    self.check_child().await?;
    let (_, active) = tokio::try_join!(self.scoped_session_info(parent), self.active_sessions())?;
    if active.len() > MAX_ACTIVE_CANDIDATES {
      return Err(InteractionError::unavailable(
        "OpenCode active child discovery exceeded its session bound",
      ));
    }

    let mut children = Vec::new();
    // The active map is process-wide. Only native metadata can prove that a
    // candidate is a direct child at this connection's selected location.
    for id in active.keys().filter(|id| id.as_str() != parent) {
      Self::check_preallocated_id(id)
        .map_err(|_| InteractionError::unavailable("OpenCode returned an invalid active session ID"))?;
      let candidate: Envelope<wire::SessionInfo> = match self.inner.transport.json(&["api", "session", id]).await {
        Ok(candidate) => candidate,
        // An active candidate can be deleted between the native reads.
        Err(error) if error.kind == ErrorKind::StaleTarget => continue,
        Err(error) => return Err(error),
      };
      Self::check_session_identity(&candidate.data, id)?;
      let info = candidate.data;
      if info.parent_id.as_deref() != Some(parent) {
        continue;
      }
      self.check_location(&info.location)?;
      if let Some(location) = &candidate.location {
        self.check_location(location)?;
      }
      children.push(Subagent {
        id: info.id.clone(),
        session_id: info.id,
        kind: info.agent.as_deref().unwrap_or("subagent").chars().take(128).collect(),
        description: info.title.as_deref().unwrap_or_default().chars().take(512).collect(),
        codex: None,
        execution_id: None,
      });
    }
    self.ensure_open()?;
    self.check_child().await?;
    Ok(children)
  }

  pub(super) async fn interrupt_subagent(
    &self,
    parent: &str,
    id: &str,
    child: &str,
  ) -> Result<Reply, InteractionError> {
    Self::check_preallocated_id(parent)?;
    Self::check_preallocated_id(child)?;
    if id != child || child == parent {
      return Err(InteractionError::invalid(
        "OpenCode child identity does not match the selected subagent",
      ));
    }
    self.check_child().await?;
    let (_, info) = tokio::try_join!(self.scoped_session_info(parent), self.scoped_session_info(child))?;
    if info.parent_id.as_deref() != Some(parent) || !self.active_sessions().await?.contains_key(child) {
      return Err(stale_child());
    }
    self.ensure_open()?;
    self.check_child().await?;

    // The pinned native endpoint interrupts the execution current at dispatch.
    // It accepts no turn witness and does not wait for cleanup.
    let native = self
      .inner
      .transport
      .post(&["api", "session", child, "interrupt"], json!({}))
      .await?;
    let response: wire::current::SessionInterruptResponse = serde_json::from_value(native)
      .map_err(|_| InteractionError::uncertain("OpenCode did not confirm admission of the child interrupt"))?;
    if response.interrupted {
      Ok(Reply::Acknowledged)
    } else {
      Err(stale_child())
    }
  }

  async fn active_sessions(&self) -> Result<BTreeMap<String, wire::current::ActiveSession>, InteractionError> {
    let active: Envelope<BTreeMap<String, wire::current::ActiveSession>> =
      self.inner.transport.json(&["api", "session", "active"]).await?;
    if let Some(location) = &active.location {
      self.check_location(location)?;
    }
    Ok(active.data)
  }
}

fn stale_child() -> InteractionError {
  InteractionError::new(
    ErrorKind::StaleTarget,
    "OpenCode did not interrupt an active execution of this direct child",
  )
}
