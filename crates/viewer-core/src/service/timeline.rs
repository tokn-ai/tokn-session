//! Map the engine's ordered items to conversation rows, fold work between
//! prompts and replies, and retain each group's inspection sources.
use super::*;

/// One visible historical timeline row. Tool operations intentionally retain
/// their source event index as the stable detail key while hiding intermediate
/// invocation/progress/result fragments from the presentation timeline.
#[derive(Clone, Debug)]
pub(super) enum TimelineEntry {
  Event {
    source_event_index: usize,
  },
  ToolOperation {
    source_event_index: usize,
    operation: Arc<ToolOperation>,
  },
  /// A synthetic high-level item over a maximal run of visible work entries,
  /// including intermediate assistant messages. Its source children remain
  /// addressable through their own ordinary `event.v1.*` keys.
  Trajectory {
    trajectory: Trajectory,
  },
}

#[derive(Clone, Debug)]
pub(super) struct Trajectory {
  /// Chronological raw observations, computed once for status, clocks and inspection.
  pub(super) sources: Arc<[usize]>,
  /// The first base-timeline source position, used only in the opaque
  /// `trajectory.v1.*` key. Unlike the run's final position, this remains
  /// stable while an active trajectory gains appended events.
  pub(super) start_source_event_index: usize,
  /// Recorded goal work can own an earlier goal marker and later usage. Keep
  /// its clock inside the actual execution and the reply in the conversation.
  pub(super) goal: Option<GoalSegment>,
  pub(super) entries: Vec<TimelineEntry>,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct GoalSegment {
  pub(super) source_floor: usize,
  pub(super) reply_index: Option<usize>,
}

// The engine owns grouping and order, including late tool results.
pub(super) fn base_timeline_entries(events: &Events) -> Vec<TimelineEntry> {
  base_timeline_from(events, 0)
}

pub(super) fn base_timeline_from(events: &Events, start: usize) -> Vec<TimelineEntry> {
  events
    .items_from(start)
    .map(|item| match item.tool {
      Some(operation) => TimelineEntry::ToolOperation {
        source_event_index: item.anchor,
        operation: Arc::clone(operation),
      },
      None => TimelineEntry::Event {
        source_event_index: item.anchor,
      },
    })
    .collect()
}

/// Folds each maximal visible work run into one synthetic high-level item.
///
/// User prompts and explicit final assistant replies remain in the outer
/// conversation. Assistant commentary and legacy/unspecified assistant
/// messages instead belong to the surrounding work trajectory so expanding a
/// turn reveals the ordinary assistant cards that led to its final reply. All
/// other message roles remain visible boundaries because their delivery
/// semantics are not reliable enough to fold safely. The grouping is
/// directional: bookkeeping written after a final reply is never made to look
/// like a second completed turn merely because it has a usage record.
#[cfg(test)]
pub(super) fn timeline_entries(events: &[AgentEvent]) -> Vec<TimelineEntry> {
  let events = &project(events);
  let models = model_projection::ModelProjection::new(events, None);
  timeline_entries_with_models(events, &models, &goal_projection::GoalProjection::new(events))
}

pub(super) fn timeline_entries_with_models(
  events: &Events,
  models: &model_projection::ModelProjection,
  goals: &goal_projection::GoalProjection,
) -> Vec<TimelineEntry> {
  let base = base_timeline_entries(events);
  fold_timeline(events, models, goals, &base)
}

pub(super) fn fold_timeline(
  events: &Events,
  models: &model_projection::ModelProjection,
  goals: &goal_projection::GoalProjection,
  base_entries: &[TimelineEntry],
) -> Vec<TimelineEntry> {
  let mut entries = Vec::with_capacity(base_entries.len());
  let mut pending = Vec::new();
  // Goal executions keep their compaction and accounting inside work. Other
  // turns retain standalone compaction and keep accounting in source order.
  let mut after_final_reply = false;
  let mut goal_turn: Option<&tokn_session_core::LifecycleEvent> = None;
  let mut goal_floor = None;
  let mut base_entries = base_entries.iter().cloned().peekable();
  while let Some(entry) = base_entries.next() {
    let record = trajectory_state::source_record(&entry, events);
    // Providers can write turn-start before the user prompt. Keep that marker
    // with the work below the prompt instead of making a separate empty turn.
    if matches!(record, Some(AgentEvent::Message(m)) if m.role == Role::User)
      && !pending.is_empty()
      && pending.iter().all(|e| trajectory_state::is_turn_start(e, events))
    {
      after_final_reply = false;
      entries.push(entry);
      continue;
    }
    if trajectory_state::is_turn_start(&entry, events) {
      let start = record.and_then(trajectory_state::codex_start);
      if let (Some(start), Some(active)) = (start, goal_turn)
        && start.turn_id == active.turn_id
        && start.session_id == active.session_id
      {
        // A provider can repeat the same start observation after a checkpoint.
        // It is still inspectable, but does not create another execution.
        pending.push(entry);
        continue;
      }
      let prelude = matches!((start, pending.as_slice()), (Some(turn), [row]) if trajectory_state::is_goal_prelude(row, events, turn));
      if !prelude {
        flush_trajectory_candidate(&mut entries, &mut pending, events, goal_floor, None);
      }
      let index = entry.anchor();
      goal_turn = start.filter(|_| prelude || goals.is_goal_work(index));
      goal_floor = goal_turn.map(|_| index);
    }
    let turn_record =
      record.filter(|event| goal_turn.is_some_and(|turn| trajectory_state::belongs_to_turn(event, turn)));
    if matches!(&entry, TimelineEntry::Event { source_event_index } if models.is_change(*source_event_index))
      || (!matches!(turn_record, Some(AgentEvent::Compaction(_))) && is_trajectory_boundary(&entry, events))
    {
      let mut reply = None;
      if let (Some(turn), Some(AgentEvent::Message(message))) = (goal_turn, turn_record)
        && is_final_assistant_message(message.role, message.delivery)
        && pending.iter().any(|row| is_substantive_work_entry(row, events))
      {
        reply = Some(entry.anchor());
        while let Some(usage) = base_entries.next_if(|row| {
          matches!(trajectory_state::source_record(row, events), Some(u @ AgentEvent::Usage(_)) if trajectory_state::belongs_to_turn(u, turn))
        }) {
          pending.push(usage);
        }
      }
      flush_trajectory_candidate(&mut entries, &mut pending, events, goal_floor, reply);
      // A question or a model switch divides visible work without ending
      // the native execution. Late tool results keep their own invocation
      // keys, but cannot move the resumed segment before its separator.
      if matches!(record, Some(AgentEvent::SessionStarted(_)))
        || matches!(record, Some(AgentEvent::Message(m)) if m.role == Role::User || is_final_assistant_message(m.role, m.delivery))
      {
        goal_turn = None;
      }
      goal_floor = goal_turn.map(|_| entry.anchor() + 1);
      update_after_final_reply(&entry, events, &mut after_final_reply);
      entries.push(entry);
    } else if after_final_reply && !starts_trajectory_after_final_reply(&entry, events) {
      // Do not hold bookkeeping in `pending`: if later activity starts a real
      // turn, these rows must remain chronologically outside that trajectory.
      entries.push(entry);
    } else {
      if matches!(turn_record, Some(AgentEvent::Lifecycle(l)) if matches!(l.scope, tokn_session_core::LifecycleScope::Turn) && l.phase == Phase::Finished)
      {
        goal_turn = None;
      }
      after_final_reply = false;
      pending.push(entry);
    }
  }
  flush_trajectory_candidate(&mut entries, &mut pending, events, goal_floor, None);
  entries
}

fn update_after_final_reply(entry: &TimelineEntry, events: &Events, after_final_reply: &mut bool) {
  let TimelineEntry::Event { source_event_index } = entry else {
    return;
  };
  let Some(AgentEvent::Message(message)) = events.get_display(*source_event_index) else {
    return;
  };

  if message.role == Role::User {
    *after_final_reply = false;
  } else if is_final_assistant_message(message.role, message.delivery) {
    *after_final_reply = true;
  }
}

/// Returns whether a non-boundary row proves that the assistant has started a
/// new turn after a final reply. Late tool, reasoning, lifecycle, error, and
/// usage rows can be postamble from the completed turn, so only a non-final
/// assistant message reopens the pending trajectory. Once it does, ordinary
/// substantive-work rules apply to the remaining rows.
fn starts_trajectory_after_final_reply(entry: &TimelineEntry, events: &Events) -> bool {
  if trajectory_state::is_turn_start(entry, events) {
    return true;
  }
  match entry {
    TimelineEntry::Event { source_event_index } => matches!(
      events.get_display(*source_event_index),
      Some(AgentEvent::Message(message)) if is_non_final_assistant_message(message.role, message.delivery)
    ),
    TimelineEntry::ToolOperation { .. } | TimelineEntry::Trajectory { .. } => false,
  }
}

fn flush_trajectory_candidate(
  output: &mut Vec<TimelineEntry>,
  pending: &mut Vec<TimelineEntry>,
  events: &Events,
  goal_floor: Option<usize>,
  reply_index: Option<usize>,
) {
  if pending.is_empty() {
    return;
  }
  let substantive = pending.iter().any(|entry| is_substantive_work_entry(entry, events));
  if !substantive
    && !pending
      .iter()
      .any(|entry| trajectory_state::is_turn_start(entry, events))
  {
    output.append(pending);
    return;
  }

  let goal = goal_floor.map(|source_floor| GoalSegment {
    source_floor,
    reply_index,
  });
  let anchor = pending
    .iter()
    .filter_map(|entry| {
      let index = entry.anchor();
      let Some(floor) = goal_floor.filter(|&floor| index < floor) else {
        return Some(index);
      };
      // An operation invoked in a previous segment occupies its result's later
      // timeline position. Keep its original key on the child only.
      match entry {
        TimelineEntry::ToolOperation { operation, .. } => {
          operation.timeline_source_event_index().filter(|i| *i >= floor)
        }
        _ => None,
      }
    })
    .min();
  let Some(start_source_event_index) = anchor else {
    // Every base timeline row should originate from at least one source
    // record. If that invariant is violated, retaining flat rows is safer
    // than inventing a synthetic key with no detail target.
    output.append(pending);
    return;
  };
  let mut sources = Vec::with_capacity(pending.len());
  for entry in pending.iter() {
    match entry {
      TimelineEntry::Event {
        source_event_index: index,
      } => {
        if let Some(range) = events.text_sources(*index) {
          sources.extend(range);
        } else if let Some(compaction) = events.compaction(*index) {
          sources.extend_from_slice(&compaction.source_event_indices);
        } else {
          sources.push(*index)
        }
      }
      TimelineEntry::ToolOperation { operation, .. } => sources.extend_from_slice(&operation.source_event_indices),
      TimelineEntry::Trajectory { .. } => unreachable!("nested work runs"),
    }
  }
  sources.sort_unstable();
  sources.dedup();
  let mut trajectory = Trajectory {
    sources: sources.into(),
    start_source_event_index,
    goal,
    entries: std::mem::take(pending),
  };
  // A recorded start can show live progress before the first operation.
  // Once closed, a segment containing only bookkeeping has no work to disclose.
  if substantive || trajectory_state::work_end(&trajectory, events).status == "working" {
    output.push(TimelineEntry::Trajectory { trajectory });
  } else {
    output.append(&mut trajectory.entries);
  }
}

pub(super) fn is_trajectory_boundary(entry: &TimelineEntry, events: &Events) -> bool {
  let TimelineEntry::Event { source_event_index } = entry else {
    return false;
  };
  let Some(event) = events.get_display(*source_event_index) else {
    return true;
  };
  if event.is_hidden() {
    return true;
  }

  match event {
    AgentEvent::Message(message) => !is_non_final_assistant_message(message.role, message.delivery),
    AgentEvent::QuestionRequest(_) => true,
    AgentEvent::QuestionReply(_) => true,
    AgentEvent::SessionStarted(_) | AgentEvent::Compaction(_) => true,
    _ => false,
  }
}

pub(super) fn is_substantive_work_entry(entry: &TimelineEntry, events: &Events) -> bool {
  match entry {
    TimelineEntry::ToolOperation { .. } => true,
    TimelineEntry::Event { source_event_index } => match events.get_display(*source_event_index) {
      // A non-final assistant message is itself part of the agent's work
      // trace. Treat it as substantive so standalone commentary/delta runs
      // are consistently represented by the parent `Worked for …` item.
      Some(AgentEvent::Message(message)) => is_non_final_assistant_message(message.role, message.delivery),
      Some(event @ AgentEvent::Lifecycle(_)) => !event_filter::is_bookkeeping(event),
      Some(AgentEvent::Reasoning(_) | AgentEvent::AgentActivity(_) | AgentEvent::Error(_)) => true,
      _ => false,
    },
    TimelineEntry::Trajectory { .. } => false,
  }
}

pub(super) fn is_non_final_assistant_message(role: Role, delivery: MessageDelivery) -> bool {
  role == Role::Assistant && delivery != MessageDelivery::Final
}

pub(super) fn is_final_assistant_message(role: Role, delivery: MessageDelivery) -> bool {
  role == Role::Assistant && delivery == MessageDelivery::Final
}

impl TimelineEntry {
  /// The stable detail key can precede the row's display position.
  pub(super) fn anchor(&self) -> usize {
    match self {
      Self::Event { source_event_index } | Self::ToolOperation { source_event_index, .. } => *source_event_index,
      Self::Trajectory { trajectory } => trajectory.start_source_event_index,
    }
  }
}

pub(super) fn base_timeline_entry_for_source(events: &Events, source_event_index: usize) -> Option<TimelineEntry> {
  if let Some(anchor) = events.tool_anchor(source_event_index) {
    return Some(TimelineEntry::ToolOperation {
      source_event_index: anchor,
      operation: events.tool(anchor)?.clone(),
    });
  }
  events
    .has_item(source_event_index)
    .then_some(TimelineEntry::Event { source_event_index })
}

#[cfg(test)]
pub(super) fn trajectory_for_start(events: &[AgentEvent], start_source_event_index: usize) -> Option<Trajectory> {
  let events = &project(events);
  let models = model_projection::ModelProjection::new(events, None);
  trajectory_for_start_with_models(events, start_source_event_index, &models)
}

pub(super) fn trajectory_for_start_with_models(
  events: &Events,
  start_source_event_index: usize,
  models: &model_projection::ModelProjection,
) -> Option<Trajectory> {
  timeline_entries_with_models(events, models, &goal_projection::GoalProjection::new(events))
    .into_iter()
    .find_map(|entry| match entry {
      TimelineEntry::Trajectory { trajectory } if trajectory.start_source_event_index == start_source_event_index => {
        Some(trajectory)
      }
      TimelineEntry::Event { .. } | TimelineEntry::ToolOperation { .. } | TimelineEntry::Trajectory { .. } => None,
    })
}

pub(super) fn timeline_entry_has_targeted_agent_activity(entry: &TimelineEntry, events: &Events) -> bool {
  match entry {
    TimelineEntry::Event { source_event_index } => matches!(
      events.get_display(*source_event_index),
      Some(AgentEvent::AgentActivity(activity)) if present_string(activity.target_session_id.as_deref()).is_some()
        || activity.communication.is_some() && (present_string(activity.actor_session_id.as_deref()).is_some()
          || present_string(activity.actor_agent_path.as_deref()).is_some())
    ),
    TimelineEntry::ToolOperation { .. } => false,
    TimelineEntry::Trajectory { trajectory } => trajectory
      .entries
      .iter()
      .any(|entry| timeline_entry_has_targeted_agent_activity(entry, events)),
  }
}

pub(super) fn timeline_entry_event_summary(
  entry: &TimelineEntry,
  events: &Events,
  delegation_targets: &ActivityTargets,
) -> EventSummary {
  match entry {
    TimelineEntry::Event { source_event_index } => event_summary_with_delegation_targets(
      events,
      *source_event_index,
      events.display_event(*source_event_index),
      delegation_targets,
    ),
    TimelineEntry::ToolOperation {
      source_event_index,
      operation,
    } => tool_operation_event_summary(*source_event_index, operation),
    TimelineEntry::Trajectory { trajectory } => trajectory_event_summary(trajectory, events),
  }
}

pub(super) fn trajectory_event_summary(trajectory: &Trajectory, events: &Events) -> EventSummary {
  let card = trajectory_card_summary(trajectory, events);
  let provider = trajectory
    .entries
    .last()
    .map(|entry| timeline_entry_provider(entry, events))
    .unwrap_or(ViewerProvider::Codex);
  let summary = trajectory_summary(&card);

  EventSummary {
    goal: None,
    model_change: None,
    response_metadata: None,
    images: None,
    single_tool_key: None,
    prompt_continuation: false,
    child_keys: Some(
      trajectory
        .entries
        .iter()
        .map(|entry| encode_event_key(entry.anchor()))
        .collect(),
    ),
    slot_key: None,
    event_key: encode_trajectory_key(trajectory.start_source_event_index),
    event_type: "trajectory".to_string(),
    provider,
    timestamp: card.ended_at.clone(),
    delivery: None,
    phase: None,
    role: None,
    title: "Trajectory".to_string(),
    summary,
    summary_truncated: false,
    content_revision: None,
    is_hidden: false,
    is_bookkeeping: false,
    is_error: (card.error_count > 0).then_some(true),
    tool: None,
    usage: None,
    reasoning: None,
    trajectory: Some(Box::new(card)),
    agent_activity: None,
    question_selections: None,
    compaction: None,
  }
}

fn trajectory_summary(card: &TrajectoryCardSummary) -> String {
  let mut parts = vec![format!("{} events", card.event_count)];
  if card.tool_count > 0 {
    parts.push(format!("{} tools", card.tool_count));
  }
  if card.reasoning_count > 0 {
    parts.push(format!("{} reasoning", card.reasoning_count));
  }
  if card.agent_activity_count > 0 {
    parts.push(format!("{} agent activities", card.agent_activity_count));
  }
  if card.error_count > 0 {
    parts.push(format!("{} errors", card.error_count));
  }
  if card.unknown_count > 0 {
    parts.push(format!("{} unknown", card.unknown_count));
  }
  truncate(parts.join(", "), MAX_TECHNICAL_SUMMARY_CHARS)
}

fn timeline_entry_provider(entry: &TimelineEntry, events: &Events) -> ViewerProvider {
  match entry {
    TimelineEntry::Event { source_event_index } => events
      .get(*source_event_index)
      .map(provider_for_event)
      .unwrap_or(ViewerProvider::Codex),
    TimelineEntry::ToolOperation { operation, .. } => viewer_provider(operation.provider),
    TimelineEntry::Trajectory { trajectory } => trajectory
      .entries
      .last()
      .map(|entry| timeline_entry_provider(entry, events))
      .unwrap_or(ViewerProvider::Codex),
  }
}

pub(super) fn trajectory_card_summary(trajectory: &Trajectory, events: &Events) -> TrajectoryCardSummary {
  let mut reasoning_count = 0;
  let mut tool_count = 0;
  let mut agent_activity_count = 0;
  let mut lifecycle_count = 0;
  let mut usage_count = 0;
  let mut error_count = 0;
  let mut unknown_count = 0;

  for entry in &trajectory.entries {
    match entry {
      TimelineEntry::ToolOperation { operation, .. } => {
        tool_count += 1;
        if operation.is_error == Some(true) || matches!(operation.status, ToolOperationStatus::Failed) {
          error_count += 1;
        }
      }
      TimelineEntry::Event { source_event_index } => {
        let Some(event) = events.get_display(*source_event_index) else {
          continue;
        };
        match event {
          AgentEvent::Reasoning(_) => reasoning_count += 1,
          AgentEvent::AgentActivity(_) => agent_activity_count += 1,
          AgentEvent::Lifecycle(_) => lifecycle_count += 1,
          AgentEvent::Usage(_) => usage_count += 1,
          AgentEvent::Error(_) => error_count += 1,
          AgentEvent::Unknown(_) => unknown_count += 1,
          AgentEvent::SessionStarted(_)
          | AgentEvent::ProviderChanged(_)
          | AgentEvent::SessionSettingsApplied(_)
          | AgentEvent::Message(_)
          | AgentEvent::QuestionRequest(_)
          | AgentEvent::QuestionReply(_)
          | AgentEvent::GoalUpdated(_)
          | AgentEvent::ToolCall(_)
          | AgentEvent::Metadata(_)
          | AgentEvent::Compaction(_) => {}
        }
        if error_for_event(event) == Some(true) && !matches!(event, AgentEvent::Error(_)) {
          error_count += 1;
        }
      }
      TimelineEntry::Trajectory { .. } => {}
    }
  }

  // Finished tools occupy the result's timeline position. Use their original
  // invocation and result positions to time the group, even when calls overlap.
  let indices = trajectory.sources.as_ref();
  let timestamp_with_ms = |timestamp| Some((timestamp, parse_updated_at_ms(Some(timestamp))?));
  let mut timestamps = indices
    .iter()
    .filter(|&&index| {
      trajectory
        .goal
        .is_none_or(|goal| index >= goal.source_floor && goal.reply_index.is_none_or(|reply| index < reply))
    })
    .filter_map(|&index| timestamp_for_event(&events[index]))
    .filter_map(timestamp_with_ms);
  let first_timestamp = timestamps.next();
  let mut last_timestamp = timestamps.next_back().or(first_timestamp);
  let end = trajectory_state::work_end(trajectory, events);
  let status = end.status;
  if let Some(GoalSegment {
    source_floor,
    reply_index: Some(reply),
  }) = trajectory.goal
  {
    // Goal work ends at the last observed pre-reply activity. Later token
    // reports remain inspectable and do not add time to the execution.
    let goal_work_end = indices
      .iter()
      .rev()
      .copied()
      .filter(|&i| i >= source_floor && i < reply)
      .filter_map(|i| trajectory_state::work_timestamp(&events[i]))
      .find_map(timestamp_with_ms);
    let reply_time = timestamp_for_event(&events[reply]).and_then(timestamp_with_ms);
    last_timestamp = goal_work_end.or(reply_time).or(last_timestamp);
  } else if status == "complete"
    && let Some(timestamp) = end.timestamp
    && let Some(time) = parse_updated_at_ms(Some(timestamp))
    && last_timestamp.as_ref().is_some_and(|(_, last)| time >= *last)
  {
    last_timestamp = Some((timestamp, time));
  }
  let started_at =
    first_timestamp.and_then(|(timestamp, _)| normalize_one_line_text(timestamp, MAX_TRAJECTORY_TIMESTAMP_CHARS));
  let ended_at =
    last_timestamp.and_then(|(timestamp, _)| normalize_one_line_text(timestamp, MAX_TRAJECTORY_TIMESTAMP_CHARS));
  let duration_ms = first_timestamp
    .zip(last_timestamp)
    .and_then(|((_, start), (_, end))| (end >= start).then(|| end.abs_diff(start).to_string()));

  TrajectoryCardSummary {
    status: status.into(),
    event_count: trajectory.entries.len(),
    source_event_count: indices.len(),
    reasoning_count,
    tool_count,
    tool_previews: trajectory_tool_previews(trajectory),
    agent_activity_count,
    lifecycle_count,
    usage_count,
    error_count,
    unknown_count,
    started_at,
    ended_at,
    duration_ms,
  }
}

fn trajectory_tool_previews(trajectory: &Trajectory) -> Vec<TrajectoryToolPreview> {
  let mut previews: Vec<_> = trajectory
    .entries
    .iter()
    .rev()
    .filter_map(|entry| {
      let TimelineEntry::ToolOperation { operation, .. } = entry else {
        return None;
      };
      let label = tool_operation_summary(operation, present_string(operation.tool_name.as_deref()));
      Some(TrajectoryToolPreview {
        kind: tool_kind_label(operation.tool_kind).into(),
        label: normalize_one_line_text(&label, MAX_TRAJECTORY_TOOL_LABEL_CHARS)
          .unwrap_or_else(|| "Tool operation".to_owned()),
        status: tool_operation_status_label(operation).into(),
      })
    })
    .take(MAX_TRAJECTORY_TOOL_PREVIEWS)
    .collect();
  previews.reverse();
  previews
}

pub(super) fn requested_trajectory_offset(
  cursor: Option<&str>,
  offset: Option<usize>,
  start_source_event_index: usize,
) -> Result<Option<usize>, String> {
  match (cursor, offset) {
    (Some(_), Some(_)) => Err("cursor and offset cannot be used together".to_string()),
    (Some(cursor), None) => {
      let (cursor_anchor, offset) = decode_trajectory_event_cursor(cursor)?;
      if cursor_anchor != start_source_event_index {
        return Err("trajectory cursor does not match the requested trajectory".to_string());
      }
      Ok(Some(offset))
    }
    (None, offset) => Ok(offset),
  }
}
