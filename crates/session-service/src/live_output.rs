//! Bounded session previews during a managed prompt's observation window.
//! Native activity can include background work; it never proves input admission
//! or supplies identities for persisted transcript records.
use std::collections::BTreeMap;
use tokn_interaction_core::{ExecutionState, RuntimeEvent, RuntimeEventKind, SessionTarget};
use tokn_session_engine::output::LiveOutput;
pub use tokn_session_engine::output::{SessionLiveOutput, SessionLiveOutputKind, SessionLiveOutputPart};

const MAX_SESSIONS: usize = 32;
type Scope = (String, String, String);

#[derive(Default)]
pub struct LiveOutputProjection {
  entries: BTreeMap<Scope, LiveOutput>,
}

impl LiveOutputProjection {
  pub fn clear(&mut self) {
    self.entries.clear();
  }

  pub fn get(&self, target: &SessionTarget) -> Option<SessionLiveOutput> {
    let key = (
      target.runtime_id.clone(),
      target.instance_id.clone(),
      target.session_id.clone()?,
    );
    self.entries.get(&key).and_then(LiveOutput::preview).cloned()
  }

  pub fn apply(&mut self, event: &RuntimeEvent) -> bool {
    if matches!(event.kind, RuntimeEventKind::Disconnected { .. }) {
      let before = self.entries.len();
      self
        .entries
        .retain(|(runtime, instance, _), _| runtime != &event.runtime_id || instance != &event.instance_id);
      return before != self.entries.len();
    }
    let Some(session) = &event.session_id else { return false };
    let key = (event.runtime_id.clone(), event.instance_id.clone(), session.clone());
    if let RuntimeEventKind::State(state) = &event.kind {
      if !matches!(state.status, ExecutionState::Running | ExecutionState::Stopping) {
        return self.entries.remove(&key).is_some();
      }
      if !self.entries.contains_key(&key) {
        if self.entries.len() >= MAX_SESSIONS {
          self.entries.pop_first();
        }
        self.entries.insert(key, LiveOutput::default());
      }
      return false;
    }
    let RuntimeEventKind::Native(native) = &event.kind else {
      return false;
    };
    let Some(entry) = self.entries.get_mut(&key) else {
      return false;
    };
    let Some((prompt, delta)) = tokn_session_source::acp::output_delta(native) else {
      return false;
    };
    entry.observe(prompt, delta);
    true
  }
}

/// Coalesce fragments before looking up the bound viewer keys. A reconnect
/// may retire a binding between receipt and delivery, so resolve only against
/// the exact runtime instance at flush time.
#[derive(Default)]
pub struct PendingOutputs {
  scopes: std::collections::BTreeSet<Scope>,
  reset: bool,
}

impl PendingOutputs {
  pub fn is_empty(&self) -> bool {
    !self.reset && self.scopes.is_empty()
  }

  pub fn invalidate_all(&mut self) {
    self.reset = true;
    self.scopes.clear();
  }

  pub fn mark(&mut self, event: &RuntimeEvent) {
    if self.reset {
      return;
    }
    if let Some(id) = &event.session_id
      && !matches!(event.kind, RuntimeEventKind::Disconnected { .. })
    {
      self
        .scopes
        .insert((event.runtime_id.clone(), event.instance_id.clone(), id.clone()));
      if self.scopes.len() <= MAX_SESSIONS {
        return;
      }
    }
    self.invalidate_all();
  }

  pub fn drain(&mut self, mut resolve: impl FnMut(&str, &str, &str) -> Vec<String>) -> Vec<Option<String>> {
    let pending = std::mem::take(self);
    if pending.reset {
      return vec![None];
    }
    let mut keys = std::collections::BTreeSet::new();
    for (runtime, instance, session) in pending.scopes {
      keys.extend(resolve(&runtime, &instance, &session));
      if keys.len() > MAX_SESSIONS {
        return vec![None];
      }
    }
    keys.into_iter().map(Some).collect()
  }
}

#[cfg(test)]
mod tests;
