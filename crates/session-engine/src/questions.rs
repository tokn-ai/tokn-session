//! Question attention is independent of unread replies and running state.
//! Keep bounded identities/positions, never transcript bodies, in projections.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct QuestionAttention {
  pub required_count: u64,
  pub available_count: u64,
}
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use tokn_session_core::{AgentEvent, LifecycleScope, Phase};

#[derive(Clone, Default)]
pub struct Questions {
  active_turn: Option<String>,
  requests: BTreeMap<String, Request>,
  order: VecDeque<String>,
}

#[derive(Clone)]
struct Request {
  turn_id: Option<String>,
  required: bool,
  source_index: usize,
  unanswered: BTreeSet<String>,
  anonymous_count: usize,
}

impl Request {
  fn count(&self) -> usize {
    self.unanswered.len() + self.anonymous_count
  }
  fn retire(&mut self) {
    self.unanswered.clear();
    self.anonymous_count = 0;
  }
}

impl Questions {
  pub fn active_turn(&self) -> Option<&str> {
    self.active_turn.as_deref()
  }
  /// Conservative compact-state accounting; question text is never retained.
  pub fn retained_bytes(&self) -> usize {
    self.requests.iter().fold(
      self.active_turn.as_ref().map_or(0, String::capacity),
      |bytes, (id, request)| {
        bytes
          .saturating_add(128)
          .saturating_add(id.capacity().saturating_mul(2))
          .saturating_add(request.turn_id.as_ref().map_or(0, String::capacity))
          .saturating_add(request.unanswered.iter().fold(0usize, |bytes, id| {
            bytes.saturating_add(64).saturating_add(id.capacity())
          }))
      },
    )
  }

  pub fn observe(&mut self, event: &AgentEvent, source_index: usize) {
    if event.is_hidden() {
      return;
    }
    if event.is_response_cancelled() {
      self.retire();
      return;
    }
    match event {
      AgentEvent::QuestionRequest(question) if question.phase == Phase::Finished => {
        let Some(id) = question.request_id.as_ref() else {
          return;
        };
        if self.requests.contains_key(id) {
          return;
        }
        self.order.push_back(id.clone());
        self.requests.insert(
          id.clone(),
          Request {
            turn_id: question.turn_id.clone().or_else(|| self.active_turn.clone()),
            required: question.is_blocking == Some(true),
            source_index,
            unanswered: question.questions.iter().filter_map(|item| item.id.clone()).collect(),
            anonymous_count: question.questions.iter().filter(|item| item.id.is_none()).count(),
          },
        );
        while self.order.len() > 256 {
          if let Some(oldest) = self.order.pop_front() {
            self.requests.remove(&oldest);
          }
        }
      }
      AgentEvent::QuestionReply(reply) => {
        for answer in &reply.replies {
          if answer.answers.is_empty() {
            continue;
          }
          if let Some(id) = reply.request_id.as_ref() {
            if let Some(request) = self.requests.get_mut(id) {
              request.unanswered.remove(&answer.question_id);
            }
          } else {
            // An opaque question identity can still resolve an exact recorded
            // identity; prompts and message proximity never establish a link.
            let matches: Vec<_> = self
              .requests
              .iter()
              .filter(|(_, request)| request.unanswered.contains(&answer.question_id))
              .take(2)
              .map(|(id, _)| id.clone())
              .collect();
            if matches.len() == 1 {
              self
                .requests
                .get_mut(&matches[0])
                .unwrap()
                .unanswered
                .remove(&answer.question_id);
            }
          }
        }
      }
      AgentEvent::Lifecycle(turn) if matches!(turn.scope, LifecycleScope::Turn) => {
        if turn.phase == Phase::Started {
          self.retire_except(&turn.turn_id);
          self.active_turn = Some(turn.turn_id.clone());
        } else if turn.phase == Phase::Finished {
          for request in self.requests.values_mut() {
            if request.turn_id.as_ref().is_none_or(|id| id == &turn.turn_id) {
              request.retire();
            }
          }
          if self.active_turn.as_ref() == Some(&turn.turn_id) {
            self.active_turn = None;
          }
        }
      }
      _ if event.is_final_reply() => self.retire(),
      AgentEvent::Error(_) => self.retire(),
      _ => {}
    }
  }

  fn retire_except(&mut self, turn: &str) {
    for request in self.requests.values_mut() {
      if request.turn_id.as_deref() != Some(turn) {
        request.retire();
      }
    }
  }

  fn retire(&mut self) {
    for request in self.requests.values_mut() {
      request.retire();
    }
    self.active_turn = None;
  }

  pub fn pending_ids(&self, request_id: &str) -> Vec<String> {
    self
      .requests
      .get(request_id)
      .map(|request| request.unanswered.iter().cloned().collect())
      .unwrap_or_default()
  }

  pub fn summary(&self) -> QuestionAttention {
    let mut summary = QuestionAttention::default();
    for request in self.requests.values() {
      let count = request.count() as u64;
      if request.required {
        summary.required_count += count;
      } else {
        summary.available_count += count;
      }
    }
    summary
  }

  pub fn outstanding(&self) -> impl Iterator<Item = (usize, bool, usize)> + '_ {
    self
      .requests
      .values()
      .filter(|request| request.count() > 0)
      .map(|request| (request.source_index, request.required, request.count()))
  }

  pub fn first_index(&self) -> Option<usize> {
    self.outstanding().map(|(index, _, _)| index).min()
  }
}
