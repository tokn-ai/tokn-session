//! Conversation boundaries, independent of how a client folds work into cards.
use imbl::{HashSet, OrdMap, Vector};
use std::sync::Arc;
use tokn_session_core::{AgentEvent, LifecycleScope, Phase, Provider, Role};

/// A turn marker may precede the first visible block of a user prompt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PromptPosition {
  pub start: usize,
  pub user_event: usize,
}

/// Small enough to use while spooling a source to disk. It retains no bodies.
/// A provider can split a single prompt across multiple identified blocks.
#[derive(Clone, Default)]
pub struct PromptTracker {
  marker: Option<usize>,
  last_user: Option<(Provider, Arc<str>)>,
}

impl PromptTracker {
  pub fn observe(&mut self, event: &AgentEvent, index: usize) -> Option<PromptPosition> {
    if event.is_hidden() {
      return None;
    }
    match event {
      AgentEvent::Lifecycle(l) if l.scope == LifecycleScope::Turn && l.phase == Phase::Started => {
        self.marker = Some(index);
        self.last_user = None;
      }
      AgentEvent::Message(m) if m.role == Role::User => {
        let id = m.message_id.as_deref().filter(|id| !id.is_empty());
        if self
          .last_user
          .as_ref()
          .is_some_and(|(provider, old)| *provider == m.provider && Some(old.as_ref()) == id)
        {
          return None;
        }
        self.last_user = id.map(|id| (m.provider, id.into()));
        return Some(PromptPosition {
          start: self.marker.take().unwrap_or(index),
          user_event: index,
        });
      }
      AgentEvent::Message(_) | AgentEvent::SessionStarted(_) | AgentEvent::Error(_) => self.clear(),
      AgentEvent::Lifecycle(l) if l.scope == LifecycleScope::Turn && l.phase == Phase::Finished => self.clear(),
      _ => {}
    }
    None
  }

  fn clear(&mut self) {
    self.marker = None;
    self.last_user = None;
  }
}

/// Unprompted work stays in the source and item views.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Turn {
  pub start: usize,
  pub prompt: usize,
  pub final_reply: Option<usize>,
}

/// Latest matching native turn observation at a point in the source.
/// A history window can contain a finish without its corresponding start.
#[derive(Debug, Clone)]
pub struct TurnLifecycle {
  pub started_id: Option<Arc<str>>,
  pub phase: Phase,
}

#[derive(Clone, Default)]
pub(super) struct Turns {
  pub entries: Vector<Turn>,
  pub continuations: HashSet<usize>,
  pub models: Vector<usize>,
  pub lifecycle: OrdMap<usize, Option<TurnLifecycle>>,
  // A turn is independently projectable only after a closed reply. A late
  // result crossing the boundary revokes it, even for subsequent revisions.
  pub boundaries: Vector<usize>,
  finished: bool,
  prompts: PromptTracker,
  pub has_related_sessions: bool,
  pub has_goal_context: bool,
}

impl Turns {
  pub fn observe(&mut self, event: &AgentEvent, index: usize, anchor: usize) {
    while self.boundaries.back().is_some_and(|&cut| cut > anchor) {
      self.boundaries.pop_back();
    }
    if event.is_hidden() {
      self.finished = false;
      return;
    }
    // Keep a sparse index of native lifecycle changes. A stale finish for
    // a different turn must leave the currently displayed work running.
    match event {
      AgentEvent::Lifecycle(l) if l.scope == LifecycleScope::Turn => {
        let started_id = if l.phase == Phase::Started {
          Some(Arc::<str>::from(l.turn_id.as_str()))
        } else {
          self
            .lifecycle
            .get_max()
            .and_then(|(_, state)| state.as_ref()?.started_id.clone())
        };
        if started_id.as_deref().is_none_or(|id| id == l.turn_id) {
          self.lifecycle.insert(
            index,
            Some(TurnLifecycle {
              started_id,
              phase: l.phase,
            }),
          );
        }
      }
      _ if (matches!(event, AgentEvent::SessionStarted(_)) || event.is_final_reply())
        && self.lifecycle.get_max().is_some_and(|(_, state)| state.is_some()) =>
      {
        self.lifecycle.insert(index, None);
      }
      _ => {}
    }
    self.has_goal_context |= matches!(event, AgentEvent::GoalUpdated(_))
      || matches!(event, AgentEvent::Lifecycle(l) if l.native.pointer("/turn_attribution/turn_trigger").and_then(|v|v.as_str()) == Some("goal"));
    let prompt = self.prompts.observe(event, index);
    if matches!(
      event,
      AgentEvent::ProviderChanged(_) | AgentEvent::SessionSettingsApplied(_)
    ) {
      self.models.push_back(index);
    }
    if matches!(event, AgentEvent::AgentActivity(_)) {
      self.has_related_sessions = true;
    }
    match event {
      AgentEvent::Message(m) if m.role == Role::User => {
        if let Some(prompt) = prompt {
          if self.finished {
            self.boundaries.push_back(prompt.start);
          }
          self.entries.push_back(Turn {
            start: prompt.start,
            prompt: index,
            final_reply: None,
          });
        } else {
          self.continuations.insert(index);
        }
        self.finished = false;
      }
      _ if event.is_final_reply() => {
        if let Some(turn) = self.entries.back_mut() {
          turn.final_reply = Some(anchor);
        }
        self.finished = true;
      }
      // Codex can record settings before the next turn start and context
      // after it. Neither reopens work. A cut includes the start marker,
      // and model state is indexed independently of the replay window.
      AgentEvent::Metadata(_) | AgentEvent::SessionSettingsApplied(_) | AgentEvent::ProviderChanged(_) => {}
      AgentEvent::Usage(_) if self.prompts.marker.is_none() => {}
      AgentEvent::Lifecycle(l)
        if l.scope == LifecycleScope::Turn && matches!(l.phase, Phase::Started | Phase::Finished) => {}
      _ => self.finished = false,
    }
  }
}
