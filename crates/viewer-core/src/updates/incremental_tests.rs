use super::*;
use std::time::Instant;
use tokn_session_core::{AgentEvent, NormalizedRecord};
use tokn_session_engine::{Events, RecordEdit};
use tokn_session_service::testing::Subscription;

fn message(role: &str, text: &str, delivery: &str) -> AgentEvent {
  serde_json::from_value(json!({
    "type":"message","provider":"codex","session_id":"fixture","message_id":text,
    "role":role,"delivery":delivery,"phase":"finished","text":text,"text_update":"snapshot"
  }))
  .unwrap()
}

fn tool(kind: &str) -> AgentEvent {
  serde_json::from_value(json!({
    "type":"tool_call","provider":"codex","session_id":"fixture","tool_call_id":"id",
    "tool_name":"shell","tool_kind":"shell","phase":"finished","record_kind":kind
  }))
  .unwrap()
}

fn turns(n: usize) -> Events {
  (0..n)
    .flat_map(|i| {
      [
        message("user", &format!("prompt {i}"), "unspecified"),
        message("assistant", "working", "commentary"),
        message("assistant", "complete", "final"),
      ]
    })
    .collect()
}

fn append(events: &Events, event: AgentEvent) -> Events {
  events
    .transaction()
    .apply(
      RecordEdit::Append,
      NormalizedRecord {
        record_id: events.len().to_string(),
        events: vec![event],
        native: None,
      },
      64,
    )
    .unwrap()
    .commit()
}

fn subscriber(level: UpdateLevel, history: HistoryScope) -> Subscription {
  Subscription::new(
    &OpenSessionRequest {
      subscription_id: "test".into(),
      session_key: "session".into(),
      level,
      resume: None,
      scope: Some(UpdateScope {
        history,
        ..Default::default()
      }),
      history_cursor: None,
    },
    None,
  )
}

fn project(service: &ViewerService, events: &Events, sub: &Subscription, incremental: bool) -> Projection {
  let cursor = incremental.then(|| sub.projection_cursor()).flatten();
  let (page, semantic, payloads) = service
    .project_test_window(
      events.clone(),
      sub.revision as usize + 1,
      sub.request.level == UpdateLevel::All,
      cursor.as_ref(),
    )
    .unwrap();
  encode(page, semantic, payloads).unwrap()
}

fn verify(service: &ViewerService, sub: &mut Subscription, events: &Events) -> Option<usize> {
  let mut full = sub.clone();
  let page = project(service, events, sub, true);
  let suffix = page.suffix;
  let full_page = project(service, events, &full, false);
  let cursor = sub.revision.to_string();
  let mut update = sub.apply_projection(page, false, Some(&cursor));
  let expected = full.apply_projection(full_page, false, Some(&cursor));
  update.resource_delta = None;
  assert_eq!(
    serde_json::to_value(&update).unwrap(),
    serde_json::to_value(&expected).unwrap()
  );
  assert_eq!(full.items, sub.items);
  assert_eq!(full.order.snapshot(), sub.order.snapshot());
  assert_eq!(full.event_order.snapshot(), sub.event_order.snapshot());
  assert_eq!(full.semantic_order.snapshot(), sub.semantic_order.snapshot());
  assert_eq!(full.bytes, sub.bytes);
  suffix
}

#[test]
fn expanding_and_evicting_work_groups_revisits_only_the_affected_turns() {
  let temp = tempfile::tempdir().unwrap();
  let service = ViewerService::native(temp.path().join("test.sqlite")).unwrap();
  let events: Events = (0..5)
    .flat_map(|i| {
      let mut event = tool("invocation");
      let AgentEvent::ToolCall(call) = &mut event else {
        unreachable!()
      };
      call.tool_call_id = Some(format!("step-{i}"));
      [
        message("user", &format!("start {i}"), "unspecified"),
        event,
        message("assistant", "done", "final"),
      ]
    })
    .collect();
  let mut sub = subscriber(UpdateLevel::Steps, HistoryScope::Retained);
  verify(&service, &mut sub, &events);
  let groups: Vec<_> = sub
    .semantic_order
    .snapshot()
    .into_iter()
    .filter(|id| id.starts_with("activity:"))
    .collect();
  assert_eq!(groups.len(), 5);
  let render = |events: &Events, cursor: Option<&ProjectionCursor>| {
    let (page, semantic, payloads) = service.project_test_window(events.clone(), 1, false, cursor).unwrap();
    encode(page, semantic, payloads).unwrap()
  };
  for (keys, turn) in [(vec![groups[3].clone()], 3), (vec![groups[4].clone()], 3), (vec![], 4)] {
    let mut request = sub.request.clone();
    request.scope.as_mut().unwrap().group_keys = keys;
    let cursor = sub.group_cursor(&request).unwrap();
    let page = render(&events, Some(&cursor));
    assert_eq!(page.suffix, Some(0x3000 + turn * 3));
    let updated = append(&events, message("user", "arrived during open", "unspecified"));
    assert_eq!(render(&updated, Some(&cursor)).suffix, None);
    sub.request = request;
    let mut reference = sub.clone();
    let revision = sub.revision.to_string();
    let delta = sub.apply_projection(page, false, Some(&revision));
    let expected = reference.apply_projection(render(&events, None), false, Some(&revision));
    assert_eq!(json!(delta), json!(expected));
    assert_eq!(sub.items, reference.items);
    assert_eq!(sub.semantic_order.snapshot(), reference.semantic_order.snapshot());
    assert_eq!(sub.bytes, reference.bytes);
  }
}

#[test]
fn turn_settings_and_context_do_not_force_replay_of_closed_turns() {
  let temp = tempfile::tempdir().unwrap();
  let service = ViewerService::native(temp.path().join("test.sqlite")).unwrap();
  let settings = serde_json::from_value(json!({
    "type":"session_settings_applied","provider":"codex","model_id":"changed",
  }))
  .unwrap();
  let start = serde_json::from_value(json!({
    "type":"lifecycle","provider":"codex","scope":"turn","phase":"started","turn_id":"next","native":{}
  }))
  .unwrap();
  let context = serde_json::from_value(json!({
    "type":"metadata","provider":"codex","kind":"context","native_type":"turn_context","summary":"context","native":{}
  }))
  .unwrap();
  let closed = append(&turns(1), settings);
  let started = append(&closed, start);
  let current = append(&append(&started, context), message("user", "next", "unspecified"));
  for level in [UpdateLevel::Steps, UpdateLevel::All] {
    let mut sub = subscriber(level, HistoryScope::Retained);
    verify(&service, &mut sub, &current);
    let working = append(&current, message("assistant", "working", "commentary"));
    assert_eq!(verify(&service, &mut sub, &working), Some(0x3000 + closed.len()));
    let done = append(&working, message("assistant", "done", "final"));
    assert_eq!(verify(&service, &mut sub, &done), Some(0x3000 + closed.len()));
  }
}

#[test]
fn a_write_from_another_connection_rechecks_agent_links_before_incremental_replay() {
  let temp = tempfile::tempdir().unwrap();
  let path = temp.path().join("test.sqlite");
  let service = ViewerService::native(&path).unwrap();
  let writer = tokn_session_index::SessionIndex::open(&path).unwrap();
  let mut sub = subscriber(UpdateLevel::Steps, HistoryScope::Retained);
  let activity = serde_json::from_value(json!({
    "type":"agent_activity", "provider":"codex", "session_id":"fixture",
    "kind":"spawn", "target_session_id":"child"
  }))
  .unwrap();
  let events = append(&turns(2), activity);
  let events = append(&events, message("assistant", "done", "final"));
  let events = append(&events, message("user", "next", "unspecified"));
  assert_eq!(verify(&service, &mut sub, &events), None);
  let targets = sub.image.as_ref().unwrap().targets.unwrap();
  let events = append(&events, message("assistant", "working", "commentary"));
  assert!(verify(&service, &mut sub, &events).is_some());
  assert_eq!(sub.image.as_ref().unwrap().targets, Some(targets));
  writer.project_order(&["other".into()], 1).unwrap();
  let events = append(&events, message("assistant", "complete", "final"));
  assert!(verify(&service, &mut sub, &events).is_some());
  assert_ne!(sub.image.as_ref().unwrap().targets, Some(targets));
}

#[test]
fn a_displayed_reply_uses_the_semantic_body_for_delivery_and_resume() {
  let temp = tempfile::tempdir().unwrap();
  let service = ViewerService::native(temp.path().join("test.sqlite")).unwrap();
  let mut sub = subscriber(UpdateLevel::Steps, HistoryScope::Retained);
  let events = turns(1);
  let projection = project(&service, &events, &sub, false);
  assert!(matches!(
    projection.rows.as_slice(),
    [DisplayRow::Semantic(_), DisplayRow::Summary(_), DisplayRow::Semantic(_)]
  ));
  assert_eq!(projection.semantic.len(), 3);
  let update = sub.apply_projection(projection, true, None);
  for item in update.items.iter().chain(&update.groups) {
    let id = item["item_id"].as_str().unwrap();
    assert!(Arc::ptr_eq(item, &sub.items[id]));
  }
}

#[test]
fn updates_match_fresh_projection_for_all_scopes_levels_and_skipped_revisions() {
  let temp = tempfile::tempdir().unwrap();
  let service = ViewerService::native(temp.path().join("test.sqlite")).unwrap();
  for level in [
    UpdateLevel::Steps,
    UpdateLevel::Final,
    UpdateLevel::Messages,
    UpdateLevel::All,
  ] {
    for history in [
      HistoryScope::LatestTurn,
      HistoryScope::RecentTurns,
      HistoryScope::Retained,
    ] {
      let mut events = turns(6);
      let mut sub = subscriber(level, history);
      assert_eq!(verify(&service, &mut sub, &events), None);
      let mut reused = false;
      for event in [
        message("user", "one", "unspecified"),
        tool("invocation"),
        message("assistant", "running", "commentary"),
        message("assistant", "done", "final"),
        message("user", "two", "unspecified"),
        message("assistant", "second turn", "commentary"),
        tool("result"),
        message("assistant", "last", "final"),
      ] {
        events = append(&events, event);
        reused |= verify(&service, &mut sub, &events).is_some();
      }
      assert!(reused);
      let skipped = append(&events, message("user", "three", "unspecified"));
      events = append(&skipped, message("assistant", "also done", "final"));
      assert_eq!(verify(&service, &mut sub, &events), None);
    }
  }
}

#[test]
fn a_split_prompt_pins_its_first_block_across_updates() {
  let temp = tempfile::tempdir().unwrap();
  let service = ViewerService::native(temp.path().join("test.sqlite")).unwrap();
  let mut events = turns(6);
  let first = message("user", "question", "unspecified");
  let mut second = first.clone();
  let AgentEvent::Message(block) = &mut second else {
    unreachable!()
  };
  block.text = "additional context".into();
  events = append(&append(&events, first), second);
  let mut sub = subscriber(UpdateLevel::Steps, HistoryScope::LatestTurn);
  verify(&service, &mut sub, &events);
  let order = sub.semantic_order.snapshot();
  assert_eq!(order.len(), 2);
  assert_eq!(sub.items[&order[0]]["summary"]["summary"], "question");
  assert_eq!(sub.items[&order[1]]["summary"]["prompt_continuation"], true);
  let expanded = append(&events, message("assistant", "complete", "final"));
  verify(&service, &mut sub, &expanded);
  assert_eq!(&sub.semantic_order.snapshot()[..2], &order);
}

fn turn_with_reply(n: usize) -> Events {
  let mut history = vec![message("user", "long task", "unspecified")];
  for i in 0..n {
    let mut step = tool("invocation");
    let AgentEvent::ToolCall(call) = &mut step else {
      unreachable!()
    };
    call.tool_call_id = Some(format!("tool-{i}"));
    history.push(step);
  }
  let mut reply = message("assistant", "partial reply", "final");
  let AgentEvent::Message(m) = &mut reply else {
    unreachable!()
  };
  m.phase = tokn_session_core::Phase::Delta;
  history.push(reply);
  history.into()
}

fn edit_reply(events: &Events, change_clock: bool) -> Events {
  let position = events.len() - 1;
  let mut reply = events[position].clone();
  let AgentEvent::Message(m) = &mut reply else {
    unreachable!()
  };
  m.text = "updated reply".into();
  if change_clock {
    m.timestamp = Some("2026-01-01T00:00:03Z".into());
  }
  events
    .transaction()
    .apply(
      RecordEdit::Replace { position },
      NormalizedRecord {
        record_id: position.to_string(),
        native: None,
        events: vec![reply],
      },
      128,
    )
    .unwrap()
    .commit()
}

#[test]
fn an_independent_reply_edit_skips_the_work_but_a_clock_change_does_not() {
  let temp = tempfile::tempdir().unwrap();
  let service = ViewerService::native(temp.path().join("test.sqlite")).unwrap();
  let events = turn_with_reply(32);
  let updated = edit_reply(&events, false);
  let retimed = edit_reply(&updated, true);
  for level in [
    UpdateLevel::Final,
    UpdateLevel::Messages,
    UpdateLevel::Steps,
    UpdateLevel::All,
  ] {
    let mut sub = subscriber(level, HistoryScope::RecentTurns);
    verify(&service, &mut sub, &events);
    let key = sub.order.snapshot().last().unwrap().clone();
    assert_eq!(verify(&service, &mut sub, &updated), Some(0x3000 + events.len() - 1));
    assert_eq!(sub.items[&key]["summary"]["summary"], "updated reply");
    assert_eq!(verify(&service, &mut sub, &retimed), None);
  }
}

#[test]
#[ignore = "manual mutable reply projection benchmark"]
fn benchmark_mutable_reply() {
  let temp = tempfile::tempdir().unwrap();
  let service = ViewerService::native(temp.path().join("test.sqlite")).unwrap();
  for n in [100, 1000] {
    let events = turn_with_reply(n);
    let mut sub = subscriber(UpdateLevel::Steps, HistoryScope::RecentTurns);
    let initial = project(&service, &events, &sub, false);
    sub.apply_projection(initial, true, None);
    let updated = edit_reply(&events, false);
    let mut timings = [vec![], vec![]];
    for round in 0..7 {
      for kind in [round % 2, (round + 1) % 2] {
        let mut reader = sub.clone();
        let start = Instant::now();
        let page = project(&service, &updated, &reader, kind == 1);
        assert_eq!(page.semantic.len(), if kind == 1 { 1 } else { n + 2 });
        let update = reader.apply_projection(page, false, Some("1"));
        timings[kind].push(start.elapsed());
        assert_eq!(update.items.len(), 1);
      }
    }
    for samples in &mut timings {
      samples.sort();
    }
    eprintln!(
      "{n} tool calls, one mutable reply, seven alternating trials, full projection {:?}, incremental {:?}",
      timings[0][3], timings[1][3]
    );
  }
}

#[test]
fn closed_turns_are_shared_and_a_late_result_reopens_its_own_turn() {
  let temp = tempfile::tempdir().unwrap();
  let service = ViewerService::native(temp.path().join("test.sqlite")).unwrap();
  let mut events = turns(24);
  let mut sub = subscriber(UpdateLevel::All, HistoryScope::Retained);
  verify(&service, &mut sub, &events);
  let first = sub.items.get(&sub.order.snapshot()[0]).unwrap().clone();
  for event in [
    message("user", "first", "unspecified"),
    tool("invocation"),
    message("assistant", "finished", "final"),
    message("user", "second", "unspecified"),
    message("assistant", "progress", "commentary"),
  ] {
    events = append(&events, event);
    verify(&service, &mut sub, &events);
  }
  let next = append(&events, tool("result"));
  let page = project(&service, &next, &sub, true);
  assert_eq!(page.suffix, Some(0x3000 + 72));
  assert_eq!(page.semantic.len(), 5);
  assert!(
    page
      .invalidated_keys
      .unwrap()
      .iter()
      .any(|k| k.ends_with("event.v1.3049"))
  );
  verify(&service, &mut sub, &next);
  assert!(Arc::ptr_eq(&first, sub.items.get(&sub.order.snapshot()[0]).unwrap()));
}

#[test]
#[ignore = "manual retained turn publication benchmark"]
fn benchmark_retained_turn_append() {
  let temp = tempfile::tempdir().unwrap();
  let service = ViewerService::native(temp.path().join("test.sqlite")).unwrap();
  for n in [100, 1000] {
    let events = turns(n);
    let mut sub = subscriber(UpdateLevel::Steps, HistoryScope::Retained);
    sub.apply_projection(project(&service, &events, &sub, false), true, None);
    let updated = append(&events, message("user", "follow up", "unspecified"));
    let mut timings = [vec![], vec![]];
    for round in 0..7 {
      for kind in [round % 2, (round + 1) % 2] {
        let mut reader = sub.clone();
        let start = Instant::now();
        let page = project(&service, &updated, &reader, kind == 1);
        assert_eq!(page.semantic.len(), if kind == 1 { 4 } else { n * 3 + 1 });
        let update = reader.apply_projection(page, false, Some("1"));
        timings[kind].push(start.elapsed());
        assert_eq!(update.items.len(), 1);
      }
    }
    for samples in &mut timings {
      samples.sort()
    }
    eprintln!(
      "{n} retained turns, one prompt, 7 alternating trials, full projection {:?}, incremental {:?}",
      timings[0][3], timings[1][3]
    );
  }
}
