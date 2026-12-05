//! Correlation for the pinned Grok shell's child-owned permission callbacks.
use super::*;
use grok_acp::{ChildInteractionKind, ChildPermissionNotification, ChildPermissionUpdate, SubagentSummary};

const MAX_CHILD_IDENTITIES: usize = 512;
const MAX_CHILD_TOOLS: usize = 4096;

#[derive(Clone, Eq, PartialEq)]
struct Attempt {
  parent: String,
  child: String,
  subagent: String,
  id: String,
}

#[derive(Clone, Eq, PartialEq)]
pub(super) struct ChildScope {
  attempt: Attempt,
  prompt: String,
}

impl ChildScope {
  pub(super) fn child(&self) -> &str {
    &self.attempt.child
  }

  pub(super) fn interaction_id(&self, tool: &str) -> String {
    let Attempt {
      parent,
      child,
      subagent,
      id,
    } = &self.attempt;
    format!(
      "grok-child-permission-{:x}",
      Sha256::digest(format!("{parent}\0{child}\0{subagent}\0{id}\0{}\0{tool}", self.prompt))
    )
  }

  fn in_roster(&self, roster: &[SubagentSummary]) -> bool {
    roster.iter().any(|entry| {
      entry.parent_session_id == self.attempt.parent
        && entry.child_session_id == self.attempt.child
        && entry.subagent_id == self.attempt.subagent
    })
  }
}

struct Activity {
  attempt: Attempt,
  prompt: Option<String>,
  seen_prompts: BTreeSet<String>,
  // A tool from the current live prompt becomes eligible only once the
  // separate, child-scoped pending permission notification is observed.
  tools: BTreeMap<String, bool>,
}

#[derive(Default)]
pub(super) struct ChildPermissions {
  live: BTreeMap<String, Activity>,
  // Neither a late tool notification nor the callback contains an attempt ID.
  // Retain seen identities without eviction, and decline further proofs on overflow.
  seen_children: BTreeSet<String>,
  seen_tools: BTreeSet<(String, String)>,
}

impl ChildPermissions {
  fn spawn(&mut self, attempt: Attempt) {
    if self
      .live
      .get(&attempt.child)
      .is_some_and(|current| current.attempt == attempt)
    {
      return;
    }
    if self.seen_children.contains(&attempt.child) {
      // A delayed spawn cannot displace a newer, different child identity.
      self.live.remove(&attempt.child);
      return;
    }
    self.live.retain(|child, current| {
      child != &attempt.child
        && (current.attempt.parent != attempt.parent || current.attempt.subagent != attempt.subagent)
    });
    if self.seen_children.len() < MAX_CHILD_IDENTITIES {
      self.seen_children.insert(attempt.child.clone());
      self.live.insert(
        attempt.child.clone(),
        Activity {
          attempt,
          prompt: None,
          seen_prompts: BTreeSet::new(),
          tools: BTreeMap::new(),
        },
      );
    }
  }

  fn finish(&mut self, parent: &str, child: &str, subagent: &str, attempt: &str) {
    if self.live.get(child).is_some_and(|current| {
      current.attempt.parent == parent && current.attempt.subagent == subagent && current.attempt.id == attempt
    }) {
      self.live.remove(child);
    }
  }

  fn observe_tool(&mut self, child: &str, prompt: &str, tool: &str, start: bool) {
    let Some(current) = self.live.get_mut(child) else {
      return;
    };
    if !start {
      if current.prompt.as_deref() == Some(prompt) {
        current.tools.remove(tool);
      }
      return;
    }
    let key = (child.to_owned(), tool.to_owned());
    if self.seen_tools.len() >= MAX_CHILD_TOOLS {
      current.tools.clear();
      return;
    }
    if self.seen_tools.contains(&key) {
      if current.prompt.as_deref() != Some(prompt) && !current.seen_prompts.contains(prompt) {
        // This generation cannot be correlated because the provider reused a tool ID.
        self.live.remove(child);
      }
      return;
    }
    if current.prompt.as_deref() != Some(prompt) {
      if !current.seen_prompts.insert(prompt.to_owned()) {
        return;
      }
      current.prompt = Some(prompt.to_owned());
      current.tools.clear();
    }
    self.seen_tools.insert(key);
    current.tools.insert(tool.to_owned(), false);
  }

  fn pending(&mut self, child: &str, tool: &str) {
    if let Some(parked) = self.live.get_mut(child).and_then(|current| current.tools.get_mut(tool)) {
      *parked = true;
    }
  }

  fn resolved(&mut self, child: &str, tool: &str) {
    if let Some(current) = self.live.get_mut(child) {
      current.tools.remove(tool);
    }
  }

  pub(super) fn scope(&self, parent: &str, child: &str, tool: &str) -> Option<ChildScope> {
    let current = self.live.get(child)?;
    if current.attempt.parent != parent || current.tools.get(tool) != Some(&true) {
      return None;
    }
    Some(ChildScope {
      attempt: current.attempt.clone(),
      prompt: current.prompt.clone()?,
    })
  }

  pub(super) fn could_own_tool(&self, parent: &str, tool: &str) -> bool {
    self.seen_children.len() >= MAX_CHILD_IDENTITIES
      || self.seen_tools.len() >= MAX_CHILD_TOOLS
      || self
        .live
        .values()
        .any(|current| current.attempt.parent == parent && current.tools.contains_key(tool))
  }

  pub(super) fn is_live(&self, scope: &ChildScope, tool: &str) -> bool {
    self.live.get(scope.child()).is_some_and(|current| {
      current.attempt == scope.attempt
        && current.prompt.as_deref() == Some(&scope.prompt)
        && current.tools.get(tool) == Some(&true)
    })
  }
}

impl Inner {
  pub(crate) fn observe_permission_notification(&self, params: Value) {
    if grok_acp::is_replay(&params) {
      return;
    }
    let Ok(ChildPermissionNotification { session_id, update }) = serde_json::from_value(params) else {
      return;
    };
    if validate_id(&session_id).is_err() {
      return;
    }
    use ChildPermissionUpdate::*;
    match update {
      SubagentSpawned {
        parent_session_id,
        subagent_id,
        child_session_id,
        attempt_id,
      } if parent_session_id == session_id
        && self.supports_child_permissions()
        && child_session_id != session_id
        && [&child_session_id, &subagent_id, &attempt_id]
          .into_iter()
          .all(|id| validate_id(id).is_ok()) =>
      {
        let bound_parent = {
          let sessions = self.sessions.lock().unwrap();
          sessions.contains_key(&session_id) && !sessions.contains_key(&child_session_id)
        };
        if bound_parent {
          self.update_child_permissions(|children| {
            children.spawn(Attempt {
              parent: session_id,
              child: child_session_id,
              subagent: subagent_id,
              id: attempt_id,
            })
          });
        }
      }
      SubagentFinished {
        subagent_id,
        child_session_id,
        attempt_id,
      } if self.supports_child_permissions() => {
        self.update_child_permissions(|children| {
          children.finish(&session_id, &child_session_id, &subagent_id, &attempt_id)
        });
      }
      PendingInteraction {
        tool_call_id,
        kind: ChildInteractionKind::Permission,
      } if self.supports_child_permissions() => {
        self
          .permissions
          .lock()
          .unwrap()
          .children
          .pending(&session_id, &tool_call_id);
      }
      PendingInteraction {
        tool_call_id,
        kind: ChildInteractionKind::Question,
      } if self.supports_root_questions() => {
        self.observe_root_question_pending(&session_id, &tool_call_id);
      }
      InteractionResolved { tool_call_id } => {
        self.observe_root_permission_resolution(&session_id, &tool_call_id);
        self.update_child_permissions(|children| children.resolved(&session_id, &tool_call_id));
      }
      _ => {}
    }
  }

  pub(crate) fn observe_child_permission_tool(&self, session: &str, prompt: &str, update: &Value) {
    let start = match (update["sessionUpdate"].as_str(), update["status"].as_str()) {
      (Some("tool_call" | "tool_call_update"), Some("completed" | "failed" | "cancelled")) => false,
      (Some("tool_call"), _) => true,
      _ => return,
    };
    let Some(tool) = update["toolCallId"].as_str() else {
      return;
    };
    if [session, prompt, tool].into_iter().all(|id| validate_id(id).is_ok()) {
      self.update_child_permissions(|children| children.observe_tool(session, prompt, tool, start));
    }
  }

  fn update_child_permissions(&self, update: impl FnOnce(&mut ChildPermissions)) {
    let retired = {
      let mut permissions = self.permissions.lock().unwrap();
      update(&mut permissions.children);
      let retired: Vec<_> = permissions
        .records
        .iter()
        .filter_map(|(id, record)| match &record.owner {
          PermissionScope::Child(scope) if !permissions.children.is_live(scope, &record.tool) => {
            Some((id.clone(), scope.child().to_owned()))
          }
          _ => None,
        })
        .collect();
      for (id, _) in &retired {
        permissions.retire(id.clone());
      }
      retired
    };
    for (interaction_id, child) in retired {
      self.publish(Some(child), RuntimeEventKind::InteractionResolved { interaction_id });
    }
  }

  pub(crate) async fn pending_child_interactions(&self, target: &SessionTarget) -> Result<Reply, InteractionError> {
    self.check_extension_operation(Operation::ChildInteractions)?;
    let parent = required_session(target.session_id.as_deref())?;
    let candidate_ids: Vec<_> = {
      let permissions = self.permissions.lock().unwrap();
      permissions
        .records
        .iter()
        .filter_map(|(id, record)| match &record.owner {
          PermissionScope::Child(scope)
            if scope.attempt.parent == parent && permissions.children.is_live(scope, &record.tool) =>
          {
            Some(id.clone())
          }
          _ => None,
        })
        .collect()
    };
    if candidate_ids.is_empty() {
      return Ok(Reply::ChildInteractions(Vec::new()));
    }
    let roster = self
      .native_subagent_roster(parent, Operation::ChildInteractions)
      .await?;
    self.check_target(target)?;
    let permissions = self.permissions.lock().unwrap();
    Ok(Reply::ChildInteractions(
      candidate_ids
        .iter()
        .filter_map(|id| {
          let record = permissions.records.get(id)?;
          match &record.owner {
            PermissionScope::Child(scope)
              if scope.in_roster(&roster) && permissions.children.is_live(scope, &record.tool) =>
            {
              Some(record.pending())
            }
            _ => None,
          }
        })
        .collect(),
    ))
  }

  pub(crate) async fn respond_child_permission(
    &self,
    target: &SessionTarget,
    child: &str,
    interaction_id: &str,
    response: InteractionResponse,
  ) -> Result<Reply, InteractionError> {
    self.check_extension_operation(Operation::ChildInteractions)?;
    let parent = required_session(target.session_id.as_deref())?;
    let scope = {
      let permissions = self.permissions.lock().unwrap();
      let record = permissions.records.get(interaction_id).ok_or_else(stale_permission)?;
      match &record.owner {
        PermissionScope::Child(scope)
          if scope.attempt.parent == parent
            && scope.child() == child
            && permissions.children.is_live(scope, &record.tool) =>
        {
          scope.clone()
        }
        _ => return Err(stale_permission()),
      }
    };
    let roster = self
      .native_subagent_roster(parent, Operation::ChildInteractions)
      .await?;
    self.check_target(target)?;
    if !scope.in_roster(&roster) {
      return Err(stale_permission());
    }
    self
      .dispatch_permission(interaction_id, &PermissionScope::Child(scope), response)
      .await
  }
}
