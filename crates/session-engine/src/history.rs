//! Compact semantic index for walking a history without loading its bodies.
//! The caller owns storage, the physical record boundaries and the page budget.
//! Queries are bounded by the reader's committed observation count.
use crate::{PromptPosition, PromptTracker};
use std::collections::HashMap;
use tokn_session_core::{AgentEvent, ModelIdentity, ModelObservation, ModelOrigin, Phase, Provider, ToolRecordKind};

type ToolKey = (Provider, String, Option<String>, String);
type CompactionKey = (Provider, Option<String>, String);

struct ToolAnchor {
  first: usize,
  ambiguous: bool,
}

#[derive(Default)]
pub struct HistoryIndex {
  prompts: PromptTracker,
  turns: Vec<PromptPosition>,
  models: Vec<(usize, ModelObservation)>,
  tools: HashMap<ToolKey, ToolAnchor>,
  compactions: HashMap<CompactionKey, usize>,
  dependencies: Vec<(usize, usize)>,
}

fn codex_model(event: &AgentEvent) -> Option<ModelObservation> {
  let (provider, id, origin) = match event {
    AgentEvent::ProviderChanged(row) if row.provider == Provider::Codex => (
      &row.model_provider,
      row.model_id.as_deref()?,
      row.model_origin.unwrap_or(ModelOrigin::Selection),
    ),
    AgentEvent::SessionSettingsApplied(row) if row.provider == Provider::Codex => {
      (&row.model_provider, row.model_id.as_deref()?, ModelOrigin::Selection)
    }
    _ => return None,
  };
  if event.is_hidden() || !matches!(origin, ModelOrigin::Selection | ModelOrigin::Request) {
    return None;
  }
  Some(ModelObservation {
    model: ModelIdentity::recorded(provider.as_deref(), Some(id))?,
    origin,
  })
}

impl HistoryIndex {
  pub fn turns_before(&self, end: usize) -> &[PromptPosition] {
    &self.turns[..self.turns.partition_point(|turn| turn.user_event < end)]
  }

  pub fn model_before(&self, end: usize) -> Option<&ModelObservation> {
    let count = self.models.partition_point(|(position, _)| *position < end);
    self.models[..count].last().map(|(_, model)| model)
  }

  /// Pairs of later observation and earlier dependency in source order.
  pub fn dependencies_before(&self, end: usize) -> &[(usize, usize)] {
    &self.dependencies[..self.dependencies.partition_point(|&(observation, _)| observation < end)]
  }

  /// A late tool result or compaction can pull in further dependencies.
  /// Round each expansion to a physical record before considering earlier edges.
  pub fn context_start(&self, mut start: usize, end: usize, record_start: impl Fn(usize) -> usize) -> usize {
    start = record_start(start);
    for &(observation, source) in self.dependencies_before(end).iter().rev() {
      if observation < start {
        break;
      }
      if source < start {
        start = record_start(source);
      }
    }
    start
  }

  pub fn observe(&mut self, event: &AgentEvent, position: usize) {
    if let Some(prompt) = self.prompts.observe(event, position) {
      self.turns.push(prompt);
    }
    if let Some(model) = codex_model(event)
      && self.models.last().is_none_or(|(_, last)| *last != model)
    {
      self.models.push((position, model));
    }
    self.observe_dependency(event, position);
  }

  fn observe_dependency(&mut self, event: &AgentEvent, position: usize) {
    match event {
      AgentEvent::ToolCall(tool) => {
        let Some((session, call)) = tool.session_id.as_deref().zip(tool.tool_call_id.as_deref()) else {
          return;
        };
        if session.trim().is_empty() || call.trim().is_empty() {
          return;
        }
        let key = (
          tool.provider,
          session.trim().to_owned(),
          tool.turn_id.clone(),
          call.trim().to_owned(),
        );
        let terminal = matches!(tool.record_kind, ToolRecordKind::Result)
          || tool.is_error == Some(true)
          || (matches!(tool.record_kind, ToolRecordKind::Snapshot) && tool.phase == Phase::Finished);
        if let Some(anchor) = self.tools.get_mut(&key) {
          self.dependencies.push((position, anchor.first));
          if matches!(tool.record_kind, ToolRecordKind::Invocation) {
            if !terminal {
              anchor.ambiguous = true;
            }
          } else if terminal && !anchor.ambiguous {
            self.tools.remove(&key);
          }
        } else if !terminal {
          self.tools.insert(
            key,
            ToolAnchor {
              first: position,
              ambiguous: false,
            },
          );
        }
      }
      AgentEvent::Compaction(compaction) => {
        let Some(id) = compaction.compaction_id.as_ref().filter(|id| !id.is_empty()) else {
          return;
        };
        let key = (compaction.provider, compaction.session_id.clone(), id.clone());
        if let Some(first) = self.compactions.get(&key) {
          self.dependencies.push((position, *first));
        } else {
          self.compactions.insert(key, position);
        }
      }
      _ => {}
    }
  }
}
