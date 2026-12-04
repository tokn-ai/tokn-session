//! Discover native blockers without binding their child sessions for input.
use super::*;

const MAX_PENDING_CALLBACKS: usize = 256;
const MAX_CANDIDATE_SESSIONS: usize = 64;

impl OpenCodeAdapter {
  pub(super) async fn pending_children(&self, parent: &str) -> Result<Vec<PendingInteraction>, InteractionError> {
    tokio::time::timeout(Duration::from_secs(20), self.collect_pending_children(parent))
      .await
      .map_err(|_| InteractionError::unavailable("OpenCode child interaction discovery timed out"))?
  }

  async fn collect_pending_children(&self, parent: &str) -> Result<Vec<PendingInteraction>, InteractionError> {
    Self::check_preallocated_id(parent)?;
    self.check_child().await?;
    let (_, forms, permissions): (
      _,
      Envelope<Vec<wire::current::FormRequest>>,
      Envelope<Vec<wire::PermissionRequest>>,
    ) = tokio::try_join!(
      self.interaction_session(parent),
      self.inner.transport.json(&["api", "form"]),
      self.inner.transport.json(&["api", "permission", "request"]),
    )?;
    self.check_envelope(&forms)?;
    self.check_envelope(&permissions)?;
    if forms.data.len().saturating_add(permissions.data.len()) > MAX_PENDING_CALLBACKS {
      return Err(InteractionError::unavailable(
        "OpenCode pending interaction discovery exceeded its bound",
      ));
    }

    // Location callbacks identify their own session, but do not establish who
    // owns that session. Verify each unique candidate before returning its data.
    let mut candidates: BTreeMap<String, Vec<PendingInteraction>> = BTreeMap::new();
    let forms = forms
      .data
      .into_iter()
      .filter(|form| form.session_id != "global" && form.session_id != parent)
      .map(forms::project);
    let permissions = permissions
      .data
      .into_iter()
      .filter(|request| request.session_id != parent)
      .map(normalize::permission);
    for interaction in forms.chain(permissions) {
      let session = interaction
        .session_id
        .as_deref()
        .ok_or_else(|| InteractionError::unavailable("OpenCode returned a callback without an owning session"))?;
      Self::check_preallocated_id(session)
        .map_err(|_| InteractionError::unavailable("OpenCode returned a callback with an invalid session ID"))?;
      candidates.entry(session.to_owned()).or_default().push(interaction);
    }
    if candidates.len() > MAX_CANDIDATE_SESSIONS {
      return Err(InteractionError::unavailable(
        "OpenCode pending interaction discovery exceeded its session bound",
      ));
    }

    let mut pending = Vec::new();
    for (session, interactions) in candidates {
      if self.is_direct_child(parent, &session).await? {
        pending.extend(interactions);
      }
    }
    self.ensure_open()?;
    self.check_child().await?;
    Ok(pending)
  }

  pub(super) async fn respond_child(
    &self,
    parent: &str,
    child: &str,
    interaction_id: String,
    response: InteractionResponse,
  ) -> Result<Reply, InteractionError> {
    Self::check_preallocated_id(parent)?;
    Self::check_preallocated_id(child)?;
    if let InteractionResponse::Permission { decision } = &response
      && !matches!(decision, PermissionDecision::AllowOnce | PermissionDecision::Deny)
    {
      return Err(InteractionError::invalid(
        "OpenCode child permissions only support allow-once and deny responses",
      ));
    }
    self.check_child().await?;
    self.interaction_session(parent).await?;
    if parent == child || !self.is_direct_child(parent, child).await? {
      return Err(InteractionError::new(
        ErrorKind::StaleTarget,
        "OpenCode interaction session is not a direct child of this parent",
      ));
    }
    self.respond(child, interaction_id, response).await
  }

  async fn is_direct_child(&self, parent: &str, child: &str) -> Result<bool, InteractionError> {
    Ok(self.interaction_session(child).await?.parent_id.as_deref() == Some(parent))
  }

  async fn interaction_session(&self, id: &str) -> Result<wire::SessionInfo, InteractionError> {
    let envelope = self.fetch_session(id).await?;
    if let Some(location) = &envelope.location {
      self.check_location(location)?;
    }
    Ok(envelope.data)
  }
}
