//! Logical item identity is the first observation. A terminal tool result can
//! move the item to the result's position while keeping that identity.
use crate::Activity;
use imbl::{HashMap, Vector};
use std::sync::{Arc, OnceLock};
use tokn_session_core::{
  AgentEvent, CompactionAssembler, CompactionOperation, MessageDelivery, Phase, Role, TextUpdate, ToolOperation,
  ToolOperationAssembler,
};

pub struct SessionItem<'a> {
  pub anchor: usize,
  pub position: usize,
  pub(super) events: &'a crate::Events,
  pub tool: Option<&'a Arc<ToolOperation>>,
  pub compaction: Option<&'a CompactionOperation>,
}

impl<'a> SessionItem<'a> {
  /// Read the logical text only when needed. Paging and grouping can work
  /// with positions and tool identities without flattening older replies.
  pub fn event(&self) -> &'a AgentEvent {
    self.events.display_event(self.anchor)
  }
}

// A checkpoint needs only the source range. Flattening while folding would
// copy the growing reply whenever a reader retained a previous revision.
#[derive(Default)]
pub(super) struct TextBlock {
  joined: OnceLock<Box<AgentEvent>>,
  pub end: usize,
}

/// Every observation has an anchor. At most one item occupies its position,
/// so an ordered tree duplicates both the source order and the anchor index.
#[derive(Clone, Copy)]
pub(super) struct ItemSlot {
  pub anchor: usize,
  pub in_order: bool,
}

#[derive(Clone, Default)]
pub(super) struct Projection {
  pub activity: Arc<Activity>,
  pub message_count: usize,
  pub turns: crate::turns::Turns,
  pub slots: Vector<ItemSlot>,
  pub tool_indices: HashMap<usize, usize>,
  pub tools: ToolOperationAssembler,
  pub compactions: HashMap<usize, Arc<CompactionOperation>>,
  compact: CompactionAssembler,
  pub text: HashMap<usize, Arc<TextBlock>>,
  // (logical anchor, last text observation). A thread goal can be
  // announced between a resume snapshot and its next fragment.
  last_text: Option<(usize, usize)>,
}

impl Projection {
  pub fn observe(&mut self, index: usize, events: &Vector<Arc<AgentEvent>>) -> usize {
    let slot = self.observe_item(index, events);
    self.slots.push_back(slot);
    self.turns.observe(&events[index], index, slot.anchor);
    slot.anchor
  }

  fn observe_item(&mut self, index: usize, events: &Vector<Arc<AgentEvent>>) -> ItemSlot {
    let event = events[index].as_ref();
    Arc::make_mut(&mut self.activity).observe_at(event, index);
    let previous = self.last_text.take();
    match event {
      AgentEvent::ToolCall(tool) => {
        let update = self.tools.ingest_tool_call(index, tool);
        let operation = &self.tools.operations()[update.operation_index];
        let anchor = operation.source_event_indices[0];
        self.tool_indices.insert(anchor, update.operation_index);
        let position = operation
          .timeline_source_event_index()
          .expect("an observed tool has a position");
        if anchor != index {
          self.slots[anchor].in_order = position == anchor;
        }
        return ItemSlot {
          anchor,
          in_order: position == index,
        };
      }
      AgentEvent::Compaction(value) => {
        let operation = self.compact.ingest(index, value);
        let anchor = operation.source_event_indices[0];
        self.compactions.insert(anchor, operation.clone());
        return ItemSlot {
          anchor,
          in_order: index == anchor,
        };
      }
      AgentEvent::Message(_) | AgentEvent::Reasoning(_) => {
        if matches!(event, AgentEvent::Message(_)) {
          self.message_count += 1;
        }
        if !event.is_hidden() {
          if let Some((anchor, last)) = previous
            && continues(&events[last], event)
          {
            let block = self.text.entry(anchor).or_default();
            if let Some(block) = Arc::get_mut(block) {
              block.end = index + 1;
              block.joined.take();
            } else {
              *block = Arc::new(TextBlock {
                end: index + 1,
                ..Default::default()
              });
            }
            self.last_text = Some((anchor, index));
            return ItemSlot {
              anchor,
              in_order: false,
            };
          }
          self.last_text = Some((index, index));
        }
      }
      AgentEvent::GoalUpdated(goal) => {
        self.last_text = previous.filter(|(_, last)| {
          let (provider, session, id) = match events[*last].as_ref() {
            AgentEvent::Message(m) => (m.provider, &m.session_id, &m.message_id),
            AgentEvent::Reasoning(r) => (r.provider, &r.session_id, &r.message_id),
            _ => return false,
          };
          id.is_some() && provider == goal.provider && session.is_some() && session == &goal.session_id
        });
      }
      _ => {}
    }
    ItemSlot {
      anchor: index,
      in_order: true,
    }
  }
}

pub(super) fn opens_stream(phase: Phase, update: TextUpdate) -> bool {
  phase == Phase::Started || (phase != Phase::Finished && update == TextUpdate::Append)
}

// Multiple complete blocks can have the same message
// ID, so only a previously open stream can be finished by a snapshot. Never
// infer identity across a tool, turn, hidden record or unrelated content.
fn continues(before: &AgentEvent, after: &AgentEvent) -> bool {
  let related = |phase: Phase, update: TextUpdate, next_phase: Phase, next: TextUpdate, identified: bool| {
    opens_stream(phase, update) && (next == TextUpdate::Append || (identified && next_phase == Phase::Finished))
  };
  match (before, after) {
    (AgentEvent::Message(a), AgentEvent::Message(b)) => {
      a.role == Role::Assistant
        && b.role == Role::Assistant
        && a.provider == b.provider
        && a.session_id == b.session_id
        && a.message_id == b.message_id
        && a.parent_id == b.parent_id
        && a.images.is_empty()
        && b.images.is_empty()
        && related(a.phase, a.text_update, b.phase, b.text_update, a.message_id.is_some())
    }
    (AgentEvent::Reasoning(a), AgentEvent::Reasoning(b)) => {
      a.provider == b.provider
        && a.session_id == b.session_id
        && a.message_id == b.message_id
        && a.parent_id == b.parent_id
        && a.text.is_some()
        && b.text.is_some()
        && [a, b].iter().all(|item| {
          item.redacted != Some(true)
            && item.encrypted_content.is_none()
            && item.signature.is_none()
            && item.summary.is_none()
        })
        && related(a.phase, a.text_update, b.phase, b.text_update, a.message_id.is_some())
    }
    _ => false,
  }
}

impl TextBlock {
  pub(super) fn display<'a>(&'a self, anchor: usize, events: &'a Vector<Arc<AgentEvent>>) -> &'a AgentEvent {
    let last = events[self.end - 1].as_ref();
    let update = match last {
      AgentEvent::Message(m) => m.text_update,
      AgentEvent::Reasoning(r) => r.text_update,
      _ => unreachable!("text blocks contain messages or reasoning"),
    };
    if update == TextUpdate::Snapshot {
      return last;
    }
    self.joined.get_or_init(|| {
      let mut joined = Box::new((*events[anchor]).clone());
      let mut source = events.focus();
      for index in (anchor + 1)..self.end {
        Self::push(&mut joined, source.get(index).expect("text block range"));
      }
      joined
    })
  }

  fn push(joined: &mut AgentEvent, event: &AgentEvent) {
    match (joined, event) {
      (AgentEvent::Message(target), AgentEvent::Message(part)) if part.text_update == TextUpdate::Append => {
        target.text.push_str(&part.text);
        target.phase = part.phase;
        target.text_update = TextUpdate::Snapshot;
        if part.delivery != MessageDelivery::Unspecified {
          target.delivery = part.delivery;
        }
        if part.response_metadata.is_some() {
          target.response_metadata.clone_from(&part.response_metadata);
        }
      }
      (AgentEvent::Reasoning(target), AgentEvent::Reasoning(part)) if part.text_update == TextUpdate::Append => {
        target
          .text
          .get_or_insert_with(String::new)
          .push_str(part.text.as_deref().unwrap_or_default());
        target.phase = part.phase;
        target.text_update = TextUpdate::Snapshot;
      }
      (_, AgentEvent::GoalUpdated(_)) => {}
      _ => unreachable!("only matching fragments can extend a text block"),
    }
  }
}
