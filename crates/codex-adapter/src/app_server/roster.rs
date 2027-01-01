//! Active native children belonging to an exact bound Codex parent thread.
use super::*;
use futures_util::{StreamExt, TryStreamExt, stream};

const PAGE_SIZE: u32 = 16;
const MAX_PAGES: usize = 8;
pub(super) const READ_CONCURRENCY: usize = 8;
pub(super) const METADATA_QUERY_TIMEOUT: Duration = Duration::from_secs(12);

pub(super) async fn loaded_thread_ids(
  transport: &Transport,
  max_threads: usize,
) -> Result<BTreeSet<String>, InteractionError> {
  let mut loaded = BTreeSet::new();
  let mut cursor = None;
  for _ in 0..max_threads.div_ceil(PAGE_SIZE as usize) {
    let params = json!(wire::LoadedThreadListParams {
      cursor: cursor.as_deref(),
      limit: PAGE_SIZE,
    });
    let value = transport
      .rpc_private(wire::THREAD_LOADED_LIST, params)
      .await
      .map_err(|error| {
        if error.kind == ErrorKind::Rejected && error.message.starts_with("Codex RPC -32601: ") {
          return unsupported_roster();
        }
        InteractionError::unavailable("Could not inspect Codex's loaded thread inventory")
      })?;
    let page: wire::LoadedThreadListPage = serde_json::from_value(value).map_err(|_| invalid_roster())?;
    if page.data.len() > PAGE_SIZE as usize
      || cursor.is_some() && page.data.is_empty()
      || page
        .next_cursor
        .as_ref()
        .is_some_and(|next| Some(next) != page.data.last())
    {
      return Err(invalid_roster());
    }
    for id in page.data {
      if !native_thread_id(&id) || !loaded.insert(id) {
        return Err(invalid_roster());
      }
    }
    if page.next_cursor.is_none() {
      return Ok(loaded);
    }
    cursor = page.next_cursor;
  }
  Err(InteractionError::unavailable(
    "Codex's loaded thread inventory exceeds the live roster limit",
  ))
}

impl CodexAdapter {
  /// Verify a previously bound root is still resident on this local app-server.
  /// This reads native metadata only and never starts or resumes a thread.
  pub async fn verify_resident_session(&self, target: &SessionTarget) -> Result<(), InteractionError> {
    if !self.inner.descriptor.capabilities.native_session_history {
      return Err(InteractionError::unsupported(
        "Codex residency recovery requires a local thread binding",
      ));
    }
    let id = target
      .session_id
      .as_deref()
      .ok_or_else(|| InteractionError::invalid("Codex residency recovery requires an exact thread ID"))?;
    self.check_roster_parent(target, id)?;
    let read = tokio::time::timeout(METADATA_QUERY_TIMEOUT, self.read_roster_metadata(id)).await;
    self.check_roster_parent(target, id)?;
    let metadata = read
      .map_err(|_| InteractionError::unavailable("Codex thread residency verification timed out"))?
      .map_err(|_| InteractionError::unavailable("Could not verify residency of the selected Codex thread"))?;
    if metadata.parent_thread_id.is_some() {
      return Err(stale_parent());
    }
    match metadata.status {
      wire::ThreadRosterStatus::Idle | wire::ThreadRosterStatus::Active { .. } => Ok(()),
      wire::ThreadRosterStatus::NotLoaded => Err(stale_parent()),
      wire::ThreadRosterStatus::SystemError => Err(InteractionError::unavailable(
        "The selected Codex thread cannot recover its live state",
      )),
    }
  }

  pub(super) fn native_roster_supported(&self) -> bool {
    self
      .inner
      .server_version()
      .is_some_and(|version| version >= Version::parse("0.163.0-alpha.11").expect("valid Codex version"))
  }

  pub(super) async fn list_subagents(&self, target: &SessionTarget) -> Result<Vec<Subagent>, InteractionError> {
    if !self.native_roster_supported() {
      return Err(unsupported_roster());
    }
    let parent = target
      .session_id
      .as_deref()
      .filter(|id| native_thread_id(id))
      .ok_or_else(|| InteractionError::invalid("Codex subagent discovery requires a native parent thread ID"))?;
    self.check_roster_parent(target, parent)?;
    let roster = tokio::time::timeout(METADATA_QUERY_TIMEOUT, self.read_subagent_roster(parent)).await;
    self.check_roster_parent(target, parent)?;
    roster.map_err(|_| InteractionError::unavailable("Codex did not return a complete live subagent roster in time"))?
  }

  async fn read_subagent_roster(&self, parent: &str) -> Result<Vec<Subagent>, InteractionError> {
    let mut loaded = loaded_thread_ids(&self.inner.transport, MAX_PAGES * PAGE_SIZE as usize).await?;
    if !loaded.remove(parent) {
      return Err(stale_parent());
    }

    let children: Vec<Option<Subagent>> = stream::iter(loaded)
      .map(|id| async move {
        let metadata = self.read_roster_metadata(&id).await?;
        active_child(metadata, parent)
      })
      .buffer_unordered(READ_CONCURRENCY)
      .try_collect()
      .await?;

    // The parent's durable history can outlive its loaded native state.
    let parent_metadata = self.read_roster_metadata(parent).await?;
    if matches!(parent_metadata.status, wire::ThreadRosterStatus::NotLoaded) {
      return Err(stale_parent());
    }
    let mut children: Vec<_> = children.into_iter().flatten().collect();
    children.sort_unstable_by(|left, right| left.id.cmp(&right.id));
    Ok(children)
  }

  pub(super) async fn read_roster_metadata(&self, id: &str) -> Result<wire::ThreadRosterMetadata, InteractionError> {
    let value = self
      .inner
      .transport
      .rpc_private("thread/read", json!({"threadId":id,"includeTurns":false}))
      .await
      .map_err(|_| InteractionError::unavailable("Could not verify a loaded Codex thread in the subagent roster"))?;
    let reply: wire::ThreadRosterMetadataResponse = serde_json::from_value(value).map_err(|_| invalid_roster())?;
    let metadata = reply.thread;
    if metadata.id != id
      || metadata
        .parent_thread_id
        .as_deref()
        .is_some_and(|parent| parent == id || !native_thread_id(parent))
    {
      return Err(invalid_roster());
    }
    Ok(metadata)
  }

  pub(super) fn check_roster_parent(&self, target: &SessionTarget, id: &str) -> Result<(), InteractionError> {
    self.inner.check_identity(target)?;
    if self.inner.transport.is_closed()
      || self.inner.disconnected.load(Ordering::Acquire)
      || !self
        .inner
        .snapshot
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .bound
        .contains(id)
    {
      return Err(stale_parent());
    }
    Ok(())
  }
}

fn active_child(metadata: wire::ThreadRosterMetadata, parent: &str) -> Result<Option<Subagent>, InteractionError> {
  if matches!(metadata.status, wire::ThreadRosterStatus::NotLoaded) {
    return Err(InteractionError::unavailable(
      "A loaded Codex thread changed while reading the subagent roster",
    ));
  }
  let wire::ThreadRosterStatus::Active { active_flags } = metadata.status else {
    return Ok(None);
  };
  if metadata.parent_thread_id.as_deref() != Some(parent) {
    return Ok(None);
  }
  if [&metadata.agent_role, &metadata.agent_nickname]
    .into_iter()
    .flatten()
    .any(|label| label.len() > 128 || label.chars().any(char::is_control))
  {
    return Err(invalid_roster());
  }
  Ok(Some(Subagent {
    id: metadata.id.clone(),
    session_id: metadata.id,
    kind: metadata.agent_role.unwrap_or_default(),
    description: String::new(),
    execution_id: None,
    codex: Some(CodexChildStatus {
      nickname: metadata.agent_nickname,
      ephemeral: metadata.ephemeral,
      waiting_on_approval: active_flags.contains(&wire::ThreadActiveFlag::WaitingOnApproval),
      waiting_on_user_input: active_flags.contains(&wire::ThreadActiveFlag::WaitingOnUserInput),
    }),
  }))
}

pub(super) fn native_thread_id(id: &str) -> bool {
  uuid::Uuid::try_parse(id).is_ok_and(|uuid| !uuid.is_nil() && uuid.hyphenated().to_string() == id)
}

fn invalid_roster() -> InteractionError {
  InteractionError::unavailable("Codex returned incompatible metadata for the live thread roster")
}

pub(super) fn stale_parent() -> InteractionError {
  InteractionError::new(
    ErrorKind::StaleTarget,
    "The exact Codex parent thread is no longer loaded and bound",
  )
}

fn unsupported_roster() -> InteractionError {
  InteractionError::unsupported("This Codex app-server does not support the live subagent roster")
}
