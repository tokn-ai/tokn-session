//! Operations on the running children of one bound Grok session.
use super::*;
use std::collections::BTreeSet;

impl Inner {
  pub(super) async fn list_subagents(&self, parent_session_id: &str) -> Result<Vec<Subagent>, InteractionError> {
    let value = self
      .extension_call(
        Operation::ListSubagents,
        grok_acp::LIST_SUBAGENTS_METHOD,
        json!({ "sessionId": parent_session_id }),
        false,
      )
      .await?;
    let roster: grok_acp::SubagentRoster = decode(value, false)?;
    if roster.subagents.len() > 512 {
      return Err(InteractionError::unavailable(
        "Grok subagent roster exceeds the size limit",
      ));
    }
    let mut ids = BTreeSet::new();
    roster
      .subagents
      .into_iter()
      .map(|child| {
        if child.parent_session_id != parent_session_id
          || child.child_session_id == parent_session_id
          || validate_id(&child.subagent_id).is_err()
          || validate_id(&child.child_session_id).is_err()
          || !ids.insert(child.subagent_id.clone())
        {
          return Err(InteractionError::unavailable(
            "Grok returned a subagent roster with unverified child identities",
          ));
        }
        Ok(Subagent {
          id: child.subagent_id,
          session_id: child.child_session_id,
          kind: child.subagent_type.chars().take(128).collect(),
          description: child.description.chars().take(512).collect(),
          codex: None,
        })
      })
      .collect()
  }

  pub(super) async fn cancel_subagent(
    &self,
    parent_session_id: &str,
    subagent_id: &str,
    child_session_id: &str,
  ) -> Result<(), InteractionError> {
    self.check_extension_operation(Operation::CancelSubagent)?;
    validate_id(subagent_id)?;
    validate_id(child_session_id)?;
    // The native cancel request only takes an ID. Check the parent's live
    // roster before selecting that ID, always within this process instance.
    let roster = self.list_subagents(parent_session_id).await?;
    if !roster
      .iter()
      .any(|child| child.id == subagent_id && child.session_id == child_session_id)
    {
      return Err(stale_child());
    }
    let value = self
      .extension_call(
        Operation::CancelSubagent,
        grok_acp::CANCEL_SUBAGENT_METHOD,
        json!({ "subagentId": subagent_id }),
        true,
      )
      .await?;
    let result: grok_acp::SubagentCancelResult = decode(value, true)?;
    if result.subagent_id != subagent_id {
      return Err(InteractionError::uncertain(
        "Grok returned a cancellation for a different subagent",
      ));
    }
    use grok_acp::SubagentCancelOutcome::*;
    match result.outcome {
      Some(Cancelled) | None | Some(Unknown) if result.cancelled => Ok(()),
      Some(AlreadyFinished | NotFound) | None if !result.cancelled => Err(stale_child()),
      _ => Err(InteractionError::uncertain(
        "Grok did not confirm subagent cancellation",
      )),
    }
  }
}

fn stale_child() -> InteractionError {
  InteractionError::new(
    ErrorKind::StaleTarget,
    "This subagent is no longer running under the selected parent and child session",
  )
}
