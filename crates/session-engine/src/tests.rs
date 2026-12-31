use super::*;
use serde_json::json;
use tokn_session_core::{
  MessageDelivery, MessageEvent, Phase, Provider, Role, TextUpdate, ToolCallEvent, ToolKind, ToolRecordKind,
};

fn message(text: &str, phase: Phase, text_update: TextUpdate) -> AgentEvent {
  AgentEvent::Message(MessageEvent {
    provider: Provider::OpenCode,
    session_id: Some("s".into()),
    message_id: Some("a".into()),
    parent_id: None,
    role: Role::Assistant,
    delivery: MessageDelivery::Final,
    provenance: None,
    response_metadata: None,
    text: text.into(),
    images: vec![],
    text_update,
    phase,
    timestamp: None,
  })
}

fn tool(kind: ToolRecordKind) -> AgentEvent {
  AgentEvent::ToolCall(ToolCallEvent {
    provider: Provider::OpenCode,
    session_id: Some("s".into()),
    message_id: None,
    parent_id: None,
    turn_id: Some("turn".into()),
    tool_call_id: Some("tool".into()),
    provider_tool_name: None,
    tool_name: Some("read".into()),
    tool_kind: ToolKind::FileRead,
    transport: None,
    summary: None,
    record_kind: kind,
    phase: Phase::Finished,
    input: None,
    output: (kind == ToolRecordKind::Result).then(|| json!("done")),
    native: None,
    images: vec![],
    is_error: None,
    timestamp: None,
  })
}

fn record(id: usize, event: AgentEvent) -> NormalizedRecord {
  NormalizedRecord {
    record_id: id.to_string(),
    native: Some(json!({"id":id})),
    events: vec![event],
  }
}

fn text(event: &AgentEvent) -> &str {
  let AgentEvent::Message(m) = event else {
    panic!("expected message")
  };
  &m.text
}

fn append(events: &Events, event: AgentEvent) -> Events {
  events
    .transaction()
    .apply(RecordEdit::Append, record(events.records().len(), event), 12)
    .unwrap()
    .commit()
}

#[test]
fn retained_suffix_rebases_empty_records_native_owners_and_cross_page_tools() {
  let suffix = Events::default()
    .transaction()
    .apply(
      RecordEdit::Append,
      NormalizedRecord {
        record_id: "invisible".into(),
        native: Some(json!("empty")),
        events: vec![],
      },
      5,
    )
    .unwrap()
    .apply(RecordEdit::Append, record(2, tool(ToolRecordKind::Result)), 10)
    .unwrap()
    .commit();
  let joined = Events::default()
    .transaction()
    .apply(RecordEdit::Append, record(0, tool(ToolRecordKind::Invocation)), 7)
    .unwrap()
    .append_batch(&suffix.record_batch())
    .unwrap()
    .commit();
  assert_eq!(joined.retained_bytes(), 22);
  assert_eq!(
    joined.records().map(|r| r.range).collect::<Vec<_>>(),
    vec![0..1, 1..1, 1..2]
  );
  assert_eq!(joined.records().nth(1).unwrap().native, Some(&json!("empty")));
  assert_eq!(joined.native(1), Some(&json!({"id":2})));
  assert_eq!(joined.tool_anchor(1), Some(0));
  assert!(std::ptr::eq(&joined[1], &suffix[0]));
  assert_eq!(suffix.len(), 1);
  assert!(joined.transaction().append_batch(&suffix.record_batch()).is_err());
}

#[test]
fn split_prompts_and_reused_ids_have_consistent_visible_turns() {
  let prompt = |id: Option<&str>, visible: bool| {
    serde_json::from_value(json!({
      "type":"message","provider":"pi","session_id":"s","message_id":id,"role":"user",
      "text":"question","text_update":"snapshot","delivery":"unspecified","phase":"finished",
      "provenance":{"source":"prompt","display":visible}
    }))
    .unwrap()
  };
  let start = serde_json::from_value(json!({
    "type":"lifecycle","provider":"pi","turn_id":"t","scope":"turn","phase":"started","native":{}
  }))
  .unwrap();
  let events: Events = vec![
    start,
    prompt(Some("p"), true),
    prompt(Some("private"), false),
    prompt(Some("p"), true),
    message("done", Phase::Finished, TextUpdate::Snapshot),
    prompt(Some("p"), true),
    prompt(None, true),
    prompt(None, true),
  ]
  .into();
  assert_eq!(events.prompt_positions().collect::<Vec<_>>(), [1, 5, 6, 7]);
  assert_eq!(
    events.turns().next().unwrap(),
    &Turn {
      start: 0,
      prompt: 1,
      final_reply: Some(4)
    }
  );
  assert!(events.is_prompt_continuation(3));
  assert!(!events.is_prompt_continuation(5));
  assert_eq!(events.items().count(), events.len());
}

#[test]
fn logical_stream_preserves_observations_and_the_previous_snapshot() {
  let first = append(&Events::default(), message("hel", Phase::Delta, TextUpdate::Append));
  let next = append(&first, message("lo", Phase::Delta, TextUpdate::Append));
  assert_eq!(text(&first[0]), "hel");
  assert_eq!(text(first.display_event(0)), "hel");
  assert_eq!(text(next.display_event(0)), "hello");
  assert_eq!(text(&next[1]), "lo");
  assert!(next.text_sources(0).unwrap().eq(0..2));
  assert_eq!(next.items().count(), 1);
  assert!(!next.has_item(1));
  assert_eq!(next.changes_since(&first).unwrap().items_from, 0);
  let done = append(&next, message("Hello!", Phase::Finished, TextUpdate::Snapshot));
  assert_eq!(text(done.display_event(0)), "Hello!");
  assert_eq!(done.items().count(), 1);
  assert!(done.changes_since(&first).is_none());
  assert!(std::ptr::eq(&first[0], &done[0]));
  assert_eq!(done.activity().final_count, 1);
  let separate = append(&done, message("more", Phase::Finished, TextUpdate::Snapshot));
  assert_eq!(separate.items().count(), 2);
}

#[test]
fn activity_and_items_use_the_same_stream_boundaries() {
  let chunk = |part| message(part, Phase::Delta, TextUpdate::Append);
  let hidden: AgentEvent = serde_json::from_value(json!({
    "type":"message","provider":"opencode","session_id":"s","message_id":"a","role":"assistant",
    "text":"private","text_update":"append","delivery":"final","phase":"delta",
    "provenance":{"source":"prompt","display":false}
  }))
  .unwrap();
  let preview = |events: &Events| {
    let latest = events.activity().presentation.latest_message.as_deref().unwrap();
    serde_json::from_str::<Value>(latest).unwrap()["preview"].clone()
  };
  for boundary in [
    tool(ToolRecordKind::Progress),
    hidden,
    message("done", Phase::Finished, TextUpdate::Append),
  ] {
    let events: Events = vec![chunk("a"), boundary, chunk("b")].into();
    assert_eq!(text(events.items().next_back().unwrap().event()), "b");
    assert_eq!(preview(&events), "b");
  }
  for (session_id, parent_id) in [(Some("another"), None), (Some("s"), Some("other"))] {
    let mut other = chunk("b");
    let AgentEvent::Message(msg) = &mut other else {
      unreachable!()
    };
    msg.session_id = session_id.map(str::to_owned);
    msg.parent_id = parent_id.map(str::to_owned);
    let events: Events = vec![chunk("a"), other].into();
    assert_eq!(events.items().count(), 2);
    assert_eq!(preview(&events), "b");
  }
}

#[test]
fn goal_metadata_does_not_split_an_identified_stream_or_become_its_source() {
  let goal = |session: &str| {
    AgentEvent::GoalUpdated(tokn_session_core::GoalUpdated {
      provider: Provider::OpenCode,
      session_id: Some(session.into()),
      goal: None,
      turn_id: None,
      timestamp: None,
    })
  };
  let start = message("working ", Phase::Started, TextUpdate::Snapshot);
  let delta = message("live", Phase::Delta, TextUpdate::Append);
  let events: Events = vec![start.clone(), goal("s"), delta.clone()].into();
  assert_eq!(text(events.display_event(0)), "working live");
  assert_eq!(events.activity().streaming_first_line(), Some("working live"));
  assert!(events.text_sources(0).unwrap().eq([0, 2]));
  assert!(events.items().map(|item| item.anchor).eq([0, 1]));
  let done = append(&events, message("whole", Phase::Finished, TextUpdate::Snapshot));
  assert_eq!(text(done.display_event(0)), "whole");
  assert!(done.text_sources(0).unwrap().eq([0, 2, 3]));
  let unrelated: Events = vec![start, goal("other"), delta].into();
  assert_eq!(unrelated.items().count(), 3);
  assert_eq!(unrelated.activity().streaming_first_line(), Some("live"));
}

#[test]
fn long_text_is_materialized_once_per_read_revision_and_closed_by_reference() {
  let count = 3 * CHECKPOINT_INTERVAL;
  let events: Events = (0..count)
    .map(|_| message("hello ", Phase::Delta, TextUpdate::Append))
    .collect();
  assert!(events.text_sources(0).unwrap().eq(0..count));
  let first = events.display_event(0);
  assert_eq!(text(first), "hello ".repeat(count));
  assert!(std::ptr::eq(first, events.display_event(0)));
  let next = append(&events, message("world", Phase::Delta, TextUpdate::Append));
  assert_eq!(text(next.display_event(0)), format!("{}world", "hello ".repeat(count)));
  assert_eq!(text(first), "hello ".repeat(count));
  let done = append(&next, message("final", Phase::Finished, TextUpdate::Snapshot));
  assert!(std::ptr::eq(done.display_event(0), &done[count + 1]));
  assert_eq!(text(done.display_event(0)), "final");
}

#[test]
fn late_result_moves_the_item_but_keeps_the_invocation_identity() {
  let before: Events = vec![
    tool(ToolRecordKind::Invocation),
    message("working", Phase::Delta, TextUpdate::Append),
  ]
  .into();
  let next = append(&before, tool(ToolRecordKind::Result));
  assert_eq!(before.items().map(|i| i.anchor).collect::<Vec<_>>(), [0, 1]);
  assert_eq!(
    next.items().map(|i| (i.position, i.anchor)).collect::<Vec<_>>(),
    [(1, 1), (2, 0)]
  );
  assert_eq!(next.tool_anchor(2), Some(0));
  assert_eq!(next.tool(0).unwrap().source_event_indices, [0, 2]);
  assert_eq!(before.tool(0).unwrap().source_event_indices, [0]);
  assert_eq!(next.changes_since(&before).unwrap().items_from, 0);
  let more = append(&next, message("again", Phase::Delta, TextUpdate::Append));
  assert_eq!(more.items().count(), 3);
}

#[test]
fn item_ranges_seek_across_joined_text_and_a_tool_that_moved_in_a_later_revision() {
  let end = 3 * CHECKPOINT_INTERVAL;
  let mut input = vec![tool(ToolRecordKind::Invocation)];
  input.extend((1..end).map(|_| message("delta", Phase::Delta, TextUpdate::Append)));
  let before: Events = input.into();
  let next = append(&before, tool(ToolRecordKind::Result));
  let next = append(&next, message("last", Phase::Finished, TextUpdate::Snapshot));
  let positions = |events: &Events, start| {
    events
      .items_from(start)
      .map(|item| (item.position, item.anchor))
      .collect::<Vec<_>>()
  };
  assert_eq!(positions(&before, 0), [(0, 0), (1, 1)]);
  assert_eq!(positions(&next, 0), [(1, 1), (end, 0), (end + 1, end + 1)]);
  assert_eq!(positions(&next, end / 2), [(end, 0), (end + 1, end + 1)]);
  let mut tail = next.items_from(2);
  assert_eq!(tail.next_back().unwrap().anchor, end + 1);
  assert_eq!(tail.next().unwrap().anchor, 0);
  assert!(tail.next_back().is_none());
  assert!(next.items_from(usize::MAX).next().is_none());
  assert!(next.has_item(0));
  assert!(!next.has_item(end));
  assert_eq!(next.anchor(end), Some(0));
  assert_eq!(next.anchor(end - 1), Some(1));
  assert_eq!(next.anchor(end + 2), None);
}

#[test]
fn native_only_edits_are_versioned_without_replaying_content() {
  let event = message("retained", Phase::Updated, TextUpdate::Snapshot);
  let before = append(&Events::default(), event.clone());
  let mut replacement = record(0, event);
  replacement.native = Some(json!({"changed": true}));
  let after = before
    .transaction()
    .apply(RecordEdit::Replace { position: 0 }, replacement, 8)
    .unwrap()
    .commit();
  assert_eq!(after.retained_bytes(), 8);
  assert_eq!(before.retained_bytes(), 12);
  assert_eq!(before.native(0), Some(&json!({"id":0})));
  assert_eq!(after.native(0), Some(&json!({"changed":true})));
  assert!(std::ptr::eq(&before[0], &after[0]));
  let changes = after.changes_since(&before).unwrap();
  assert_eq!(changes.replaced.len(), 1);
  assert_eq!(changes.replaced[0], 0..1);
  assert_eq!(changes.affected, [0]);
  assert_eq!(changes.items_from, 1);
  assert_eq!(changes.observed, 0);
}

#[test]
fn rewritten_tail_matches_cold_replay_and_bounds_the_work() {
  let n = 4097;
  let mut events: Events = (0..n)
    .map(|_| message("original", Phase::Updated, TextUpdate::Snapshot))
    .collect();
  for round in 0..6 {
    let next = events
      .transaction()
      .apply(
        RecordEdit::Replace { position: n - 1 },
        record(n - 1, message(&round.to_string(), Phase::Updated, TextUpdate::Snapshot)),
        8,
      )
      .unwrap()
      .commit();
    assert!(next.changes_since(&events).unwrap().observed <= CHECKPOINT_INTERVAL);
    events = next;
  }
  let cold: Events = events.iter().cloned().collect();
  assert!(
    events
      .items()
      .map(|i| (i.position, i.event()))
      .eq(cold.items().map(|i| (i.position, i.event())))
  );
  assert_eq!(events.activity().presentation, cold.activity().presentation);
  let appended = append(&events, message("done", Phase::Finished, TextUpdate::Snapshot));
  assert_eq!(appended.changes_since(&events).unwrap().observed, 1);
  assert_eq!(appended.changes_since(&events).unwrap().items_from, n);
}

#[test]
fn layout_changes_and_out_of_order_edits_are_rejected() {
  let event = message("original", Phase::Updated, TextUpdate::Snapshot);
  let before = append(&Events::default(), event.clone());
  let mut wrong = record(0, event.clone());
  wrong.events.push(event.clone());
  for input in [
    wrong,
    record(1, event.clone()),
    record(0, tool(ToolRecordKind::Invocation)),
  ] {
    assert!(
      before
        .transaction()
        .apply(RecordEdit::Replace { position: 0 }, input, 24)
        .is_err()
    );
  }
  let tx = before
    .transaction()
    .apply(RecordEdit::Append, record(1, event.clone()), 12)
    .unwrap();
  assert!(
    tx.apply(RecordEdit::Replace { position: 0 }, record(0, event), 8)
      .is_err()
  );
  assert_eq!(before.len(), 1);
  assert_eq!(before.retained_bytes(), 12);
}

#[test]
fn a_redacted_sibling_suppresses_the_shared_native_record() {
  let mut input = record(0, message("ok", Phase::Finished, TextUpdate::Snapshot));
  input
    .events
    .push(AgentEvent::Reasoning(tokn_session_core::ReasoningEvent {
      text_update: TextUpdate::Snapshot,
      provenance: None,
      provider: Provider::OpenCode,
      session_id: None,
      message_id: None,
      parent_id: None,
      phase: Phase::Finished,
      text: None,
      summary: None,
      redacted: Some(true),
      encrypted_content: None,
      signature: None,
      timestamp: None,
    }));
  let events = Events::default()
    .transaction()
    .apply(RecordEdit::Append, input, 9)
    .unwrap()
    .commit();
  assert_eq!(events.records().next().unwrap().range, 0..2);
  assert!(events.native(0).is_none() && events.native(1).is_none());
}
