//! A work group needs identity, counts and status for every member, but only
//! expanded members need text, commands, image metadata and navigation links.
use super::*;

pub(super) struct WorkWindow {
  pub loaded: Arc<SessionWindow>,
  pub targets: Arc<ActivityTargets>,
  pub identity: WindowIdentity,
}

#[derive(Clone)]
pub(crate) struct FoldedWork {
  pub key: String,
  window: Arc<WorkWindow>,
  position: usize,
  operation: Option<Arc<ToolOperation>>,
}

impl WorkWindow {
  pub fn defer(self: &Arc<Self>, entry: &TimelineEntry) -> Option<FoldedWork> {
    let position = entry.anchor();
    let operation = match entry {
      TimelineEntry::ToolOperation { operation, .. } => Some(operation.clone()),
      // Other items, including user prompts, model changes and goal replies,
      // require their full presentation to determine visibility or grouping.
      TimelineEntry::Event { .. }
        if matches!(
          self.loaded.events.display_event(position),
          AgentEvent::Usage(_)
            | AgentEvent::Reasoning(_)
            | AgentEvent::Metadata(_)
            | AgentEvent::AgentActivity(_)
            | AgentEvent::Lifecycle(_)
        ) =>
      {
        None
      }
      _ => return None,
    };
    Some(FoldedWork {
      key: self.identity.event_key(position),
      window: self.clone(),
      position,
      operation,
    })
  }
}

impl FoldedWork {
  fn event(&self) -> &AgentEvent {
    self.window.loaded.events.display_event(self.position)
  }

  pub fn kind(&self) -> &'static str {
    if self.operation.is_some() {
      "tool_call"
    } else {
      normalized_event_type(self.event())
    }
  }

  pub fn origin(&self) -> (ViewerProvider, Option<&str>) {
    if let Some(operation) = &self.operation {
      (viewer_provider(operation.provider), tool_operation_timestamp(operation))
    } else {
      let event = self.event();
      (provider_for_event(event), timestamp_for_event(event))
    }
  }

  pub fn member(&self) -> WorkMember<'_> {
    if let Some(operation) = &self.operation {
      return WorkMember {
        kind: "tool_call",
        tool: Some(tool_kind_label(operation.tool_kind)),
        status: Some(tool_operation_status_label(operation)),
        exit_code: match &operation.summary {
          Some(ToolSummary::Shell { exit_code, .. }) => *exit_code,
          _ => None,
        },
        routine: false,
        error: tool_operation_error(operation) == Some(true),
        hidden: false,
      };
    }
    let event = self.event();
    let hidden = event.is_hidden();
    WorkMember {
      kind: normalized_event_type(event),
      tool: None,
      status: None,
      exit_code: None,
      routine: !hidden && event_filter::is_bookkeeping(event),
      error: error_for_event(event) == Some(true),
      hidden,
    }
  }

  pub fn summary(&self) -> TimelineItem {
    let card = if let Some(operation) = &self.operation {
      tool_operation_event_summary(self.position, operation)
    } else {
      event_summary_with_delegation_targets(
        &self.window.loaded.events,
        self.position,
        self.event(),
        &self.window.targets,
      )
    };
    self.window.identity.summary(card)
  }
}

impl tokn_session_service::delivery::DeferredMember for FoldedWork {
  fn key(&self) -> &str {
    &self.key
  }
  fn kind(&self) -> &str {
    self.kind()
  }
  fn origin(&self) -> (ViewerProvider, Option<&str>) {
    self.origin()
  }
  fn member(&self) -> WorkMember<'_> {
    self.member()
  }
  fn summary(&self) -> Value {
    json!(self.summary())
  }
}
