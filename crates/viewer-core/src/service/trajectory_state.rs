use super::*;
use tokn_session_core::{LifecycleEvent, LifecycleScope};

pub(super) fn source_record<'a>(entry: &TimelineEntry, events: &'a Events) -> Option<&'a AgentEvent> {
  match entry {
    TimelineEntry::Event { source_event_index } => events.get_display(*source_event_index),
    _ => None,
  }
}

pub(super) fn codex_start(event: &AgentEvent) -> Option<&LifecycleEvent> {
  match event {
    AgentEvent::Lifecycle(l)
      if l.provider == Provider::Codex
        && matches!(l.scope, LifecycleScope::Turn)
        && l.phase == Phase::Started
        && !l.turn_id.is_empty() =>
    {
      Some(l)
    }
    _ => None,
  }
}

pub(super) fn belongs_to_turn(event: &AgentEvent, turn: &LifecycleEvent) -> bool {
  let (provider, session, id) = match event {
    AgentEvent::Lifecycle(l) => (l.provider, l.session_id.as_deref(), Some(l.turn_id.as_str())),
    AgentEvent::Message(m) => (m.provider, m.session_id.as_deref(), None),
    AgentEvent::Compaction(c) => (c.provider, c.session_id.as_deref(), c.turn_id.as_deref()),
    AgentEvent::GoalUpdated(g) => (g.provider, g.session_id.as_deref(), g.turn_id.as_deref()),
    AgentEvent::Usage(u) => (u.provider, u.session_id.as_deref(), u.turn_id.as_deref()),
    _ => return false,
  };
  provider == Provider::Codex
    && id.is_none_or(|id| id == turn.turn_id)
    && session.zip(turn.session_id.as_deref()).is_none_or(|(a, b)| a == b)
}

pub(super) fn is_goal_prelude(entry: &TimelineEntry, events: &Events, turn: &LifecycleEvent) -> bool {
  let TimelineEntry::Event { source_event_index } = entry else {
    return false;
  };
  let event = &events[*source_event_index];
  let AgentEvent::GoalUpdated(g) = event else {
    return false;
  };
  let Some(goal) = g.goal.as_ref() else { return false };
  if !belongs_to_turn(event, turn) || goal.get("status").and_then(Value::as_str) != Some("active") {
    return false;
  }
  match g.turn_id.as_deref() {
    Some(_) => true,
    None => matches!(source_event_index.checked_sub(1).map(|i| &events[i]), Some(AgentEvent::Message(m))
      if m.is_user_goal() && goal.get("objective").and_then(Value::as_str) == Some(&m.text)),
  }
}

pub(super) fn work_timestamp(event: &AgentEvent) -> Option<&str> {
  match event {
    AgentEvent::Message(m) if is_non_final_assistant_message(m.role, m.delivery) => m.timestamp.as_deref(),
    AgentEvent::ToolCall(_)
    | AgentEvent::Reasoning(_)
    | AgentEvent::AgentActivity(_)
    | AgentEvent::Compaction(_)
    | AgentEvent::Error(_) => timestamp_for_event(event),
    _ => None,
  }
}

pub(super) fn is_turn_start(entry: &TimelineEntry, events: &Events) -> bool {
  matches!(entry, TimelineEntry::Event { source_event_index }
    if matches!(&events[*source_event_index], AgentEvent::Lifecycle(l)
      if matches!(l.scope, LifecycleScope::Turn) && l.phase == Phase::Started))
}

pub(super) struct WorkEnd<'a> {
  pub status: &'static str,
  pub timestamp: Option<&'a str>,
}

/// Resolve status and clock together. Only work in the same turn can make an
/// earlier separator the end of a segment. A later prompt or reply is a hard
/// boundary even when more substantive work follows in a different turn.
pub(super) fn work_end<'a>(trajectory: &Trajectory, events: &'a Events) -> WorkEnd<'a> {
  let complete = |timestamp| WorkEnd {
    status: "complete",
    timestamp,
  };
  if trajectory.goal.is_some_and(|goal| goal.reply_index.is_some()) {
    return complete(None);
  }
  let end = trajectory
    .sources
    .last()
    .copied()
    .unwrap_or(trajectory.start_source_event_index);
  let lifecycle = events.turn_lifecycle_at(end);
  let turn_id = lifecycle.and_then(|turn| turn.started_id.as_deref());
  let mut separator = None;
  for index in end + 1..events.len() {
    let event = events.display_event(index);
    if event.is_hidden() {
      continue;
    }
    match event {
      AgentEvent::Message(m) if m.role == Role::User => return complete(None),
      AgentEvent::Message(m) if is_final_assistant_message(m.role, m.delivery) => {
        return complete(m.timestamp.as_deref());
      }
      AgentEvent::Lifecycle(l) if l.scope == LifecycleScope::Turn => {
        if l.phase == Phase::Started {
          return complete(None);
        }
        if l.phase == Phase::Finished && turn_id.is_none_or(|id| id == l.turn_id) {
          return complete(l.timestamp.as_deref());
        }
      }
      _ => {}
    }
    let entry = TimelineEntry::Event {
      source_event_index: index,
    };
    if is_trajectory_boundary(&entry, events)
      || matches!(
        event,
        AgentEvent::ProviderChanged(_) | AgentEvent::SessionSettingsApplied(_)
      )
    {
      separator.get_or_insert(index);
    } else if let Some(separator) = separator
      && (matches!(event, AgentEvent::ToolCall(_)) || is_substantive_work_entry(&entry, events))
    {
      return complete(timestamp_for_event(&events[separator]));
    }
  }
  let status = match lifecycle.map(|l| l.phase) {
    Some(Phase::Started) => "working",
    Some(Phase::Finished) => "complete",
    _ => "unknown",
  };
  WorkEnd {
    status,
    timestamp: None,
  }
}

#[cfg(test)]
mod tests {
  use super::super::tests::{key_for, loaded_session, message_event_with_role, service_with_session};
  use super::*;
  use tokn_session_core::LifecycleEvent;

  fn boundary(phase: Phase) -> AgentEvent {
    AgentEvent::Lifecycle(LifecycleEvent {
      provider: Provider::Codex,
      session_id: Some("fixture".into()),
      turn_id: "t1".into(),
      step_id: None,
      scope: LifecycleScope::Turn,
      phase,
      outcome: None,
      native: json!({}),
      timestamp: Some("2026-09-03T00:00:00Z".into()),
    })
  }

  #[test]
  fn step_completion_and_a_late_other_turn_finish_do_not_close_active_work() {
    let mut other = boundary(Phase::Finished);
    if let AgentEvent::Lifecycle(l) = &mut other {
      l.turn_id = "older-turn".into();
    }
    let mut step = boundary(Phase::Finished);
    if let AgentEvent::Lifecycle(l) = &mut step {
      l.scope = LifecycleScope::Step;
    }
    let events = vec![boundary(Phase::Started), step, other];
    let TimelineEntry::Trajectory { trajectory } = &timeline_entries(&events)[0] else {
      panic!()
    };
    assert_eq!(work_end(trajectory, &project(&events)).status, "working");
  }

  #[test]
  fn active_turn_has_one_stable_trajectory_and_closes_on_finish() {
    let mut events = vec![
      boundary(Phase::Started),
      message_event_with_role("prompt", Role::User, MessageDelivery::Unspecified),
      message_event_with_role("working", Role::Assistant, MessageDelivery::Commentary),
    ];
    let get = |events: Vec<AgentEvent>| {
      service_with_session(loaded_session(events))
        .load_event_page(EventPageRequest {
          window_mode: None,
          session_key: key_for("fixture"),
          cursor: None,
          offset: None,
          direction: PageDirection::Forward,
          limit: None,
        })
        .unwrap()
    };
    let working = get(events.clone());
    assert_eq!(working.events.len(), 2);
    assert_eq!(working.events[1].trajectory.as_ref().unwrap().status, "working");
    events.push(boundary(Phase::Finished));
    let finished = get(events.clone());
    assert_eq!(finished.events[1].event_key, working.events[1].event_key);
    assert_eq!(finished.events[1].trajectory.as_ref().unwrap().status, "complete");
    events.push(boundary(Phase::Started));
    let next = get(events);
    assert_eq!(
      next.events.last().unwrap().trajectory.as_ref().unwrap().status,
      "working"
    );
  }

  fn compaction_at(time: &str) -> AgentEvent {
    use tokn_session_core::{CompactionEvent, CompactionState};
    let mut event = CompactionEvent::new(Provider::Codex, Some("fixture".into()), CompactionState::Completed);
    event.timestamp = Some(time.into());
    AgentEvent::Compaction(event)
  }

  #[test]
  fn a_later_turn_does_not_change_the_previous_work_end_time() {
    let mut reply = message_event_with_role("done", Role::Assistant, MessageDelivery::Final);
    let AgentEvent::Message(message) = &mut reply else {
      unreachable!()
    };
    let end = "2026-09-03T00:00:05Z";
    message.timestamp = Some(end.into());
    let mut events = vec![
      boundary(Phase::Started),
      message_event_with_role("working", Role::Assistant, MessageDelivery::Commentary),
      compaction_at("2026-09-03T00:00:02Z"),
      reply,
    ];
    let ended_at = |observations: &[AgentEvent]| {
      let TimelineEntry::Trajectory { trajectory } = &timeline_entries(observations)[0] else {
        panic!()
      };
      trajectory_card_summary(trajectory, &project(observations)).ended_at
    };
    assert_eq!(ended_at(&events).as_deref(), Some(end));
    events.push(message_event_with_role(
      "next",
      Role::User,
      MessageDelivery::Unspecified,
    ));
    events.push(message_event_with_role(
      "unrelated",
      Role::Assistant,
      MessageDelivery::Commentary,
    ));
    assert_eq!(ended_at(&events).as_deref(), Some(end));
  }

  #[test]
  #[ignore = "manual active turn projection benchmark"]
  fn benchmark_segmented_turn_clocks() {
    use std::time::Instant;
    for count in [100, 500] {
      let mut events = vec![boundary(Phase::Started)];
      for _ in 0..count {
        events.push(message_event_with_role(
          "working",
          Role::Assistant,
          MessageDelivery::Commentary,
        ));
        events.push(compaction_at("2026-09-03T00:00:02Z"));
      }
      let timeline = timeline_entries(&events);
      let history = project(&events);
      let mut times = vec![];
      for _ in 0..5 {
        let start = Instant::now();
        let mut complete = 0;
        let mut working = 0;
        for entry in &timeline {
          let TimelineEntry::Trajectory { trajectory } = entry else {
            continue;
          };
          match std::hint::black_box(trajectory_card_summary(trajectory, &history))
            .status
            .as_ref()
          {
            "complete" => complete += 1,
            "working" => working += 1,
            _ => {}
          }
        }
        times.push(start.elapsed());
        assert_eq!((complete, working), (count - 1, 1));
      }
      times.sort();
      eprintln!(
        "{count} work segments in one active turn, five trials, median {:?}",
        times[2]
      );
    }
  }

  #[test]
  fn only_the_latest_segment_of_an_active_turn_is_working() {
    use tokn_session_core::{CompactionEvent, CompactionState};
    let mut separator = CompactionEvent::new(Provider::Codex, Some("fixture".into()), CompactionState::Completed);
    separator.timestamp = Some("2026-09-03T00:00:02Z".into());
    let mut normalizer = tokn_session_codex::normalize::CodexNormalizer::new();
    let mut question = include_str!("../../tests/fixtures/codex/questions.jsonl")
      .lines()
      .flat_map(|line| normalizer.normalize(serde_json::from_str(line).unwrap()))
      .find(|event| matches!(event, AgentEvent::QuestionRequest(_)))
      .unwrap();
    if let AgentEvent::QuestionRequest(question) = &mut question {
      question.timestamp = separator.timestamp.clone();
    }
    for separator in [AgentEvent::Compaction(separator), question] {
      let mut events = vec![
        boundary(Phase::Started),
        message_event_with_role("before", Role::Assistant, MessageDelivery::Commentary),
        separator,
        message_event_with_role("after", Role::Assistant, MessageDelivery::Commentary),
      ];
      let runs: Vec<_> = timeline_entries(&events)
        .into_iter()
        .filter_map(|entry| match entry {
          TimelineEntry::Trajectory { trajectory } => Some(trajectory),
          _ => None,
        })
        .collect();
      assert_eq!(runs.len(), 2);
      assert_eq!(work_end(&runs[0], &project(&events)).status, "complete");
      assert_eq!(
        work_end(&runs[0], &project(&events)).timestamp,
        Some("2026-09-03T00:00:02Z")
      );
      assert_eq!(work_end(&runs[1], &project(&events)).status, "working");
      events.push(message_event_with_role("done", Role::Assistant, MessageDelivery::Final));
      assert!(
        runs
          .iter()
          .all(|run| work_end(run, &project(&events)).status == "complete")
      );
    }
  }

  #[test]
  fn a_model_change_completes_only_the_previous_segment() {
    use super::super::tests::settings_event;
    let mut first = settings_event();
    let mut change = settings_event();
    if let AgentEvent::SessionSettingsApplied(settings) = &mut first {
      settings.model_id = Some("old".into());
    }
    if let AgentEvent::SessionSettingsApplied(settings) = &mut change {
      settings.model_id = Some("new".into());
      settings.timestamp = Some("2026-09-03T00:00:02Z".into());
    }
    let events = vec![
      first,
      boundary(Phase::Started),
      message_event_with_role("before", Role::Assistant, MessageDelivery::Commentary),
      change,
      message_event_with_role("after", Role::Assistant, MessageDelivery::Commentary),
    ];
    let runs: Vec<_> = timeline_entries(&events)
      .into_iter()
      .filter_map(|entry| match entry {
        TimelineEntry::Trajectory { trajectory } => Some(trajectory),
        _ => None,
      })
      .collect();
    assert_eq!(runs.len(), 2);
    assert_eq!(work_end(&runs[0], &project(&events)).status, "complete");
    assert_eq!(
      work_end(&runs[0], &project(&events)).timestamp,
      Some("2026-09-03T00:00:02Z")
    );
    assert_eq!(work_end(&runs[1], &project(&events)).status, "working");
  }

  #[test]
  fn final_reply_closes_work_but_unknown_history_is_not_assumed_running() {
    let mut events = vec![message_event_with_role(
      "progress",
      Role::Assistant,
      MessageDelivery::Commentary,
    )];
    let TimelineEntry::Trajectory { trajectory } = &timeline_entries(&events)[0] else {
      panic!()
    };
    assert_eq!(work_end(trajectory, &project(&events)).status, "unknown");
    events.push(message_event_with_role("done", Role::Assistant, MessageDelivery::Final));
    let TimelineEntry::Trajectory { trajectory } = &timeline_entries(&events)[0] else {
      panic!()
    };
    assert_eq!(work_end(trajectory, &project(&events)).status, "complete");
  }
}
