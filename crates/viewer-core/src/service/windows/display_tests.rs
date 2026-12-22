use super::*;
use crate::service::tests::{key_for, loaded_session, message_event_with_role, service_with_session, tool_call};
use tokn_session_engine::RecordEdit;
use tokn_session_source::journal::History;
use tokn_session_source::window::WindowSource;

fn record(id: usize, events: Vec<AgentEvent>) -> tokn_session_source::SourceRecord {
  serde_json::from_value(json!({
    "path":"fixture.jsonl", "topic":"codex.fixture", "operation":"upsert", "record_id":format!("row:{id}"),
    "session":{"provider":"codex","session_id":"fixture"}, "native":{"row":id}, "events":events
  }))
  .unwrap()
}

fn event(value: Value) -> AgentEvent {
  serde_json::from_value(value).unwrap()
}

fn project(service: &ViewerService, loaded: SessionWindow) -> Value {
  let loaded = Arc::new(loaded);
  let render = |all| {
    service
      .project_window(
        RetainedWindow {
          locator: decode_session_key(&key_for("fixture")).unwrap(),
          loaded: loaded.clone(),
          identity: WindowIdentity::new(200, Some("test")),
          source_revision: Some("test:1".into()),
          start: 0,
          has_earlier: true,
          attention_revision: None,
        },
        all,
        None,
      )
      .unwrap()
  };
  let (page, semantic, payloads) = render(true);
  let (collapsed, work, _) = render(false);
  let steps = semantic.iter().map(|item| item.value(&page)).collect::<Vec<_>>();
  assert_eq!(json!(page), json!(collapsed));
  assert_eq!(steps.len(), work.len());
  let mut deferred = 0;
  for (card, item) in steps.iter().zip(&work) {
    assert_eq!(card, &item.value(&collapsed));
    if let SemanticRow::Folded(step) = item {
      deferred += 1;
      let member = step.member();
      let (provider, time) = step.origin();
      assert_eq!(card["event_key"], step.key);
      assert_eq!(card["provider"], json!(provider));
      assert_eq!(card["timestamp"], json!(time));
      assert_eq!(card["type"], member.kind);
      assert_eq!(card["tool"]["kind"], json!(member.tool));
      assert_eq!(card["tool"]["status"], json!(member.status));
      assert_eq!(card["tool"]["exit_code"], json!(member.exit_code));
      assert_eq!(card["is_bookkeeping"], member.routine);
      assert_eq!(card["is_hidden"], member.hidden);
      assert_eq!(card["is_error"] == true, member.error);
    }
  }
  assert!(deferred > 0);
  json!({"page":page,"steps":steps,"details":payloads.details,"events":payloads.events,"running":payloads.is_running})
}

#[test]
fn compact_window_preserves_steps_outputs_and_all_observations() {
  let shell = |phase, output| {
    tool_call(
      Provider::Codex,
      "shell",
      "command",
      ToolKind::Shell,
      None,
      phase,
      output,
    )
  };
  let mut call = shell(Phase::Started, None);
  if let AgentEvent::ToolCall(tool) = &mut call {
    tool.input = Some(json!({"cmd":"run"}));
  }
  let rows = vec![
    record(
      0,
      vec![message_event_with_role(
        "start",
        Role::User,
        MessageDelivery::Unspecified,
      )],
    ),
    record(1, vec![]),
    record(
      2,
      vec![
        event(
          json!({"type":"reasoning","text_update":"snapshot","provider":"codex","phase":"finished",
        "summary":"plan","encrypted_content":"opaque-body"}),
        ),
        event(
          json!({"type":"usage","provider":"codex","kind":"model_call","input_tokens":42,
        "output_tokens":7,"native":{"value":"usage-body"}}),
        ),
        event(
          json!({"type":"metadata","provider":"codex","kind":"configuration","native_type":"turn_context",
        "summary":"context","native":{"value":"context-body"}}),
        ),
        event(json!({"type":"agent_activity","provider":"codex","kind":"started","native":{"value":"activity-body"}})),
      ],
    ),
    record(
      3,
      vec![
        call,
        shell(
          Phase::Finished,
          Some(json!({"details":{"metadata":{"exit":7}},"output":"tool-body"})),
        ),
      ],
    ),
    record(4, vec![shell(Phase::Updated, None)]),
    record(
      5,
      vec![
        event(
          json!({"type":"metadata","provider":"codex","kind":"context","native_type":"event_msg.item_completed.AgentMessage",
        "summary":"agent message","native":{"item":{"text":"keep this message"}}}),
        ),
        event(
          json!({"type":"metadata","provider":"codex","kind":"diagnostic","native_type":"event_msg.turn_aborted",
        "summary":"interrupted","native":{"type":"turn_aborted","reason":"interrupted"}}),
        ),
      ],
    ),
  ];
  let mut history = History::new().unwrap();
  history.append_cancellable(&rows, None).unwrap();
  let source = WindowSource {
    history,
    offset: 0,
    include_native: false,
    reader: Default::default(),
    compact_codex: true,
  };
  let mut complete = Events::default().transaction();
  let mut compact = Events::default().transaction();
  for row in rows {
    let mut record = row.record;
    record.native = None;
    complete = complete.apply(RecordEdit::Append, record.clone(), 1).unwrap();
    let bytes = source.compact(&mut record).unwrap();
    assert_eq!(bytes, serde_json::to_vec(&record).unwrap().len());
    assert!(!serde_json::to_string(&record).unwrap().contains("-body"));
    compact = compact.apply(RecordEdit::Append, record, bytes).unwrap();
  }
  let service = service_with_session(loaded_session(vec![]));
  let mut full = SessionWindow::new(loaded_session(vec![]).into(), None);
  full.state.events = complete.commit();
  let mut state = tokn_session_engine::SessionState::from(loaded_session(vec![]));
  state.events = compact.commit();
  let display = SessionWindow::new(state, Some(Box::new(source)));
  assert!(display.inspect().native(1).unwrap().is_none());
  assert!(display.events.iter().any(AgentEvent::is_response_cancelled));
  let expected = project(&service, full);
  assert!(expected["details"].to_string().contains("tool-body"));
  assert!(expected["events"].to_string().contains("usage-body"));
  assert_eq!(project(&service, display), expected);
}

#[test]
fn explicit_null_output_clears_previous_progress_on_inspection() {
  let mut row = record(0, vec![]);
  let tool = |phase, output| tool_call(Provider::Codex, "shell", "one", ToolKind::Shell, None, phase, output);
  row.record.events = vec![
    tool(Phase::Started, None),
    tool(Phase::Updated, Some(json!("partial"))),
    tool(Phase::Finished, Some(Value::Null)),
  ];
  let mut history = History::new().unwrap();
  history.append_cancellable(std::slice::from_ref(&row), None).unwrap();
  let source = WindowSource {
    history,
    offset: 0,
    include_native: false,
    reader: Default::default(),
    compact_codex: true,
  };
  source.compact(&mut row.record).unwrap();
  let display = SessionWindow::new(loaded_session(row.record.events).into(), Some(Box::new(source)));
  let operation = display.events.tool(0).unwrap();
  assert_eq!(operation.source_event_indices, [0, 1, 2]);
  for mut reader in [display.inspect(), display.inspect_all()] {
    assert_eq!(reader.detail_tool(operation).unwrap().output, Some(Value::Null));
  }
}

#[test]
fn detail_keeps_the_original_page_and_redacts_siblings_before_clipping() {
  let visible = message_event_with_role("visible", Role::Assistant, MessageDelivery::Final);
  let hidden = event(
    json!({"type":"reasoning","text_update":"snapshot","provider":"codex","phase":"finished",
    "redacted":true,"encrypted_content":"withheld"}),
  );
  let rows = vec![
    record(1, vec![hidden, visible.clone()]),
    record(2, vec![]),
    record(3, vec![visible.clone()]),
  ];
  let mut history = History::new().unwrap();
  history.append_cancellable(&rows, None).unwrap();
  let source = WindowSource {
    history: history.clone(),
    offset: 1,
    include_native: true,
    reader: Default::default(),
    compact_codex: true,
  };
  let display = SessionWindow::new(
    loaded_session(vec![visible.clone(), visible.clone()]).into(),
    Some(Box::new(source)),
  );
  let mut other = History::new().unwrap();
  other
    .append_cancellable(&[record(0, vec![visible.clone()])], None)
    .unwrap();
  history.append_cancellable(&[record(4, vec![visible])], None).unwrap();
  drop(history);
  for mut reader in [display.inspect(), display.inspect_all()] {
    assert_eq!(reader.native(0).unwrap(), None);
    assert_eq!(reader.native(1).unwrap(), Some(json!({"row":3})));
    assert_eq!(reader.native(2).unwrap(), None);
    assert_eq!(reader.native(0).unwrap(), None);
  }
}
