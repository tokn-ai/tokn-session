use super::*;

const ROOT: &str = "thread-one";
const TURN: &str = "turn-one";
const CALL: &str = "call-application-one";
const REQUEST: &str = "00000000-0000-4000-8000-000000000001";
const OTHER_REQUEST: &str = "00000000-0000-4000-8000-000000000002";

fn definitions() -> [wire::CodexDynamicTool; 1] {
  [wire::CodexDynamicTool {
    namespace: "fixture".into(),
    name: "lookup".into(),
    description: "Use a synthetic fixture lookup".into(),
    input_schema: json!({"type":"object","properties":{"query":{"type":"string"}}}),
  }]
}

fn tool_configuration(tools: &[wire::CodexDynamicTool]) -> ManagedThreadConfig<'_> {
  ManagedThreadConfig {
    dynamic_tools: Some(tools),
    ..Default::default()
  }
}

async fn dynamic_fixture() -> (CodexAdapter, Peer, SessionTarget) {
  let (adapter, mut peer) = peer_with_user_agent(Ownership::Managed, NAMED_MCP_USER_AGENT).await;
  let copy = adapter.clone();
  let start = tokio::spawn(async move {
    copy
      .create_thread_with_managed_config(
        ThreadOptions {
          cwd: Some("/fixture/project".into()),
          ephemeral: Some(false),
          ..Default::default()
        },
        tool_configuration(&definitions()),
      )
      .await
  });
  let request = peer.next().await;
  assert_eq!(request["method"], "thread/start");
  assert!(request["id"].as_str().unwrap().starts_with("tokn:private:"));
  assert_eq!(
    request["params"]["dynamicTools"],
    wire::encode_codex_dynamic_tools(&definitions()).unwrap()
  );
  let mut native = thread(ROOT, "idle");
  native["cwd"] = json!("/fixture/project");
  native["ephemeral"] = json!(false);
  native["path"] = json!("/fixture/rollout.jsonl");
  peer
    .send(json!({"method":"thread/started","params":{"thread":native}}))
    .await;
  peer
    .answer(
      &request,
      json!({"thread": native, "model":"native-model", "modelProvider":"local"}),
    )
    .await;
  let target = start.await.unwrap().unwrap().target;
  (adapter, peer, target)
}

#[tokio::test]
async fn managed_dynamic_creation_refuses_an_existing_bound_or_cached_thread() {
  for bound in [false, true] {
    let (adapter, mut peer) = peer_with_user_agent(Ownership::Managed, NAMED_MCP_USER_AGENT).await;
    let mut events = adapter.subscribe();
    if bound {
      bind_test_thread(&adapter, &mut peer).await;
    } else {
      peer
        .send(json!({"method":"thread/started","params":{"thread":thread(ROOT,"idle")}}))
        .await;
      drain_to_barrier(&mut peer, &mut events).await;
    }

    let copy = adapter.clone();
    let start = tokio::spawn(async move {
      copy
        .create_thread_with_managed_config(
          ThreadOptions {
            cwd: Some("/fixture/project".into()),
            ephemeral: Some(false),
            ..Default::default()
          },
          tool_configuration(&definitions()),
        )
        .await
    });
    let request = peer.next().await;
    assert_eq!(request["method"], "thread/start");
    assert!(request["params"]["dynamicTools"].is_array());
    // An update after dispatch must not turn an already-observed ID into a new one.
    peer.send(json!({"method":"thread/settings/updated","params":{"threadId":ROOT,"threadSettings":{"model":"sibling-model"}}})).await;
    let mut native = thread(ROOT, "idle");
    native["cwd"] = json!("/fixture/project");
    native["ephemeral"] = json!(false);
    native["path"] = json!("/fixture/rollout.jsonl");
    peer
      .answer(&request, json!({"thread":native,"model":"unexpected-model"}))
      .await;
    assert_eq!(start.await.unwrap().unwrap_err().kind, ErrorKind::Uncertain);
    {
      let snapshot = adapter.inner.snapshot.lock().unwrap();
      assert_eq!(snapshot.bound.contains(ROOT), bound);
      assert_eq!(
        snapshot.sessions[ROOT].state.model.as_ref().unwrap().model_id,
        "sibling-model"
      );
    }
    open_tool_turn(&mut peer).await;
    peer.send(item("item/started", ROOT, TURN, CALL, "sibling")).await;
    peer.send(callback(json!(22), ROOT, TURN, CALL, "sibling")).await;
    assert_eq!(
      peer.next().await,
      json!({"id":22,"result":wire::dynamic_tool_text_result(false,"The application tool is unavailable")})
    );
    adapter.close().await.unwrap();
  }
}

fn item(method: &str, thread_id: &str, turn_id: &str, call_id: &str, query: &str) -> Value {
  let status = if method == "item/started" {
    "inProgress"
  } else {
    "completed"
  };
  json!({"method":method,"params":{"threadId":thread_id,"turnId":turn_id,"item":{
    "type":"dynamicToolCall","id":call_id,"namespace":"fixture","tool":"lookup",
    "arguments":{"query":query},"status":status,"success":true,"contentItems":[{"type":"inputText","text":"private fixture result"}]
  }}})
}

fn callback(rpc_id: Value, thread_id: &str, turn_id: &str, call_id: &str, query: &str) -> Value {
  json!({"id":rpc_id,"method":wire::DYNAMIC_TOOL_CALL,"params":{
    "threadId":thread_id,"turnId":turn_id,"callId":call_id,"namespace":"fixture","tool":"lookup","arguments":{"query":query}
  }})
}

async fn open_tool_turn(peer: &mut Peer) {
  peer
    .send(json!({"method":"turn/started","params":{"threadId": ROOT,"turn":{"id": TURN}}}))
    .await;
}

async fn drain_runtime_events(peer: &mut Peer, events: &mut broadcast::Receiver<RuntimeEvent>) -> Vec<RuntimeEvent> {
  peer
    .send(json!({"method":"fixture/barrier","params":{"threadId":ROOT}}))
    .await;
  tokio::time::timeout(Duration::from_secs(3), async {
    let mut received = Vec::new();
    loop {
      let event = events.recv().await.unwrap();
      if matches!(&event.kind, RuntimeEventKind::Native(native) if native["method"] == "fixture/barrier") {
        return received;
      }
      received.push(event);
    }
  })
  .await
  .unwrap()
}

async fn drain_to_barrier(peer: &mut Peer, events: &mut broadcast::Receiver<RuntimeEvent>) -> Vec<Value> {
  drain_runtime_events(peer, events)
    .await
    .into_iter()
    .filter_map(|event| match event.kind {
      RuntimeEventKind::Native(native) => Some(native),
      _ => None,
    })
    .collect()
}

fn app_tool_change_sequences(events: &[RuntimeEvent], target: &SessionTarget) -> Vec<u64> {
  events
    .iter()
    .filter_map(|event| {
      if !matches!(event.kind, RuntimeEventKind::AppToolCallsChanged) {
        return None;
      }
      assert_eq!(event.runtime_id, target.runtime_id);
      assert_eq!(event.instance_id, target.instance_id);
      assert_eq!(event.session_id, target.session_id);
      assert_eq!(
        serde_json::to_value(&event.kind).unwrap(),
        json!({"type":"app_tool_calls_changed"})
      );
      Some(event.sequence)
    })
    .collect()
}

#[tokio::test]
async fn managed_dynamic_tool_matches_native_envelope_and_replays_only_the_receipt() {
  let (adapter, mut peer, target) = dynamic_fixture().await;
  let mut events = adapter.subscribe();
  open_tool_turn(&mut peer).await;
  let query = "private fixture argument";
  peer.send(item("item/started", ROOT, TURN, CALL, query)).await;
  let request = callback(json!(31), ROOT, TURN, CALL, query);
  peer.send(request.clone()).await;
  peer.send(request).await;
  peer.send(json!({"method":"fixture/unrelated","params":{"item":{"type":"dynamicToolCall","arguments":"unrelated synthetic data"}}})).await;
  let received = drain_runtime_events(&mut peer, &mut events).await;
  let opened = app_tool_change_sequences(&received, &target);
  assert_eq!(opened.len(), 1);
  let events_seen = received
    .into_iter()
    .filter_map(|event| match event.kind {
      RuntimeEventKind::Native(native) => Some(native),
      _ => None,
    })
    .collect::<Vec<_>>();
  assert!(
    events_seen
      .iter()
      .all(|event| event["method"] != wire::DYNAMIC_TOOL_CALL)
  );
  let observed = events_seen
    .iter()
    .find(|event| event["method"] == "item/started")
    .unwrap();
  let item = &observed["params"]["item"];
  assert_eq!(item["id"], CALL);
  assert_eq!(item["tool"], "lookup");
  assert!(item["arguments"].is_null() && item["contentItems"].is_null());
  assert!(events_seen.iter().any(|event| event["method"] == "fixture/unrelated"
    && event["params"]["item"]["arguments"] == "unrelated synthetic data"));
  let pending = adapter.pending_app_tool_calls(&target).await.unwrap();
  assert_eq!(pending.len(), 1);
  assert_eq!(pending[0].id, CALL);
  assert_eq!(pending[0].turn_id, TURN);
  assert_eq!(pending[0].arguments, json!({"query":query}));

  let result = AppToolResult {
    success: true,
    text: "Synthetic outcome".into(),
  };
  let unrelated = SessionTarget {
    session_id: Some("thread-other".into()),
    ..target.clone()
  };
  assert_eq!(
    adapter
      .respond_to_app_tool_call(&unrelated, CALL, OTHER_REQUEST, &result)
      .await
      .unwrap_err()
      .kind,
    ErrorKind::StaleTarget
  );
  assert_eq!(
    adapter.app_tool_receipt(&target, CALL, REQUEST, &result).await.unwrap(),
    AppToolReceiptStatus::Unknown
  );
  assert_eq!(
    adapter
      .respond_to_app_tool_call(&target, CALL, REQUEST, &result)
      .await
      .unwrap(),
    AppToolReceiptStatus::Sent
  );
  assert_eq!(
    peer.next().await,
    json!({"id":31,"result":{"success":true,"contentItems":[{"type":"inputText","text":"Synthetic outcome"}]}})
  );
  assert!(adapter.pending_app_tool_calls(&target).await.unwrap().is_empty());
  assert_eq!(
    adapter
      .respond_to_app_tool_call(&target, CALL, REQUEST, &result)
      .await
      .unwrap(),
    AppToolReceiptStatus::Sent
  );
  let different = AppToolResult {
    success: false,
    ..result.clone()
  };
  assert_eq!(
    adapter
      .app_tool_receipt(&target, CALL, REQUEST, &different)
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Conflict
  );
  assert_eq!(
    adapter
      .respond_to_app_tool_call(&target, CALL, OTHER_REQUEST, &result)
      .await
      .unwrap_err()
      .kind,
    ErrorKind::StaleTarget
  );
  let replacement = SessionTarget {
    instance_id: "a-later-instance".into(),
    ..target.clone()
  };
  assert_eq!(
    adapter
      .app_tool_receipt(&replacement, CALL, REQUEST, &result)
      .await
      .unwrap_err()
      .kind,
    ErrorKind::StaleTarget
  );
  let closed = app_tool_change_sequences(&drain_runtime_events(&mut peer, &mut events).await, &target);
  assert_eq!(closed.len(), 1);
  assert!(closed[0] > opened[0]);
  assert!(
    tokio::time::timeout(Duration::from_millis(30), peer.reader.read_frame())
      .await
      .is_err()
  );
  adapter.close().await.unwrap();
  assert_eq!(
    adapter.app_tool_receipt(&target, CALL, REQUEST, &result).await.unwrap(),
    AppToolReceiptStatus::Sent
  );
}

#[tokio::test]
async fn managed_dynamic_tool_requires_root_turn_witness_and_retires_on_native_resolution() {
  let (adapter, mut peer, target) = dynamic_fixture().await;
  let mut events = adapter.subscribe();
  open_tool_turn(&mut peer).await;
  peer.send(item("item/started", ROOT, TURN, CALL, "expected")).await;
  for (id, thread, turn, call, query) in [
    (41, "a-child", TURN, CALL, "expected"),
    (42, ROOT, "old-turn", CALL, "expected"),
    (43, ROOT, TURN, "unwitnessed", "expected"),
  ] {
    peer.send(callback(json!(id), thread, turn, call, query)).await;
    assert_eq!(
      peer.next().await,
      json!({"id":id,"result":wire::dynamic_tool_text_result(false,"The application tool is unavailable")})
    );
  }
  assert!(app_tool_change_sequences(&drain_runtime_events(&mut peer, &mut events).await, &target).is_empty());
  peer.send(callback(json!(44), ROOT, TURN, CALL, "expected")).await;
  peer
    .send(json!({"method":"serverRequest/resolved","params":{"threadId":"a-child","requestId":44}}))
    .await;
  peer
    .send(json!({"method":"turn/completed","params":{"threadId":ROOT,"turn":{"id":"old-turn"}}}))
    .await;
  let opened = app_tool_change_sequences(&drain_runtime_events(&mut peer, &mut events).await, &target);
  assert_eq!(opened.len(), 1);
  assert_eq!(adapter.pending_app_tool_calls(&target).await.unwrap().len(), 1);
  peer
    .send(json!({"method":"serverRequest/resolved","params":{"threadId":ROOT,"requestId":44}}))
    .await;
  let closed = app_tool_change_sequences(&drain_runtime_events(&mut peer, &mut events).await, &target);
  assert_eq!(closed.len(), 1);
  assert!(closed[0] > opened[0]);
  assert!(adapter.pending_app_tool_calls(&target).await.unwrap().is_empty());
  let result = AppToolResult {
    success: true,
    text: "No longer deliverable".into(),
  };
  assert_eq!(
    adapter
      .respond_to_app_tool_call(&target, CALL, REQUEST, &result)
      .await
      .unwrap_err()
      .kind,
    ErrorKind::StaleTarget
  );
  assert!(
    tokio::time::timeout(Duration::from_millis(30), peer.reader.read_frame())
      .await
      .is_err()
  );
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn managed_dynamic_tool_roster_retires_on_exact_native_terminal_events() {
  for terminal in [
    item("item/completed", ROOT, TURN, CALL, "fixture"),
    json!({"method":"turn/completed","params":{"threadId":ROOT,"turn":{"id":TURN,"status":"interrupted"}}}),
    json!({"method":"thread/status/changed","params":{"threadId":ROOT,"status":{"type":"idle"}}}),
    json!({"method":"thread/closed","params":{"threadId":ROOT}}),
  ] {
    let (adapter, mut peer, target) = dynamic_fixture().await;
    let mut events = adapter.subscribe();
    open_tool_turn(&mut peer).await;
    peer.send(item("item/started", ROOT, TURN, CALL, "fixture")).await;
    peer.send(callback(json!(51), ROOT, TURN, CALL, "fixture")).await;
    let opened = app_tool_change_sequences(&drain_runtime_events(&mut peer, &mut events).await, &target);
    assert_eq!(opened.len(), 1);
    peer.send(terminal.clone()).await;
    peer.send(terminal).await;
    let closed = app_tool_change_sequences(&drain_runtime_events(&mut peer, &mut events).await, &target);
    assert_eq!(closed.len(), 1);
    assert!(closed[0] > opened[0]);
    let result = AppToolResult {
      success: false,
      text: "No longer pending".into(),
    };
    assert_eq!(
      adapter
        .respond_to_app_tool_call(&target, CALL, REQUEST, &result)
        .await
        .unwrap_err()
        .kind,
      ErrorKind::StaleTarget
    );
    adapter.close().await.unwrap();
  }
}

#[tokio::test]
async fn managed_dynamic_tool_reservation_signals_roster_before_waiting_for_writer() {
  let (adapter, mut peer, target) = dynamic_fixture().await;
  let mut events = adapter.subscribe();
  open_tool_turn(&mut peer).await;
  peer.send(item("item/started", ROOT, TURN, CALL, "fixture")).await;
  peer.send(callback(json!(58), ROOT, TURN, CALL, "fixture")).await;
  let opened = app_tool_change_sequences(&drain_runtime_events(&mut peer, &mut events).await, &target);
  assert_eq!(opened.len(), 1);

  let release_writer = adapter.inner.transport.hold_writer().await;
  let result = AppToolResult {
    success: true,
    text: "Synthetic result".into(),
  };
  let response = {
    let (adapter, target, result) = (adapter.clone(), target.clone(), result.clone());
    tokio::spawn(async move { adapter.respond_to_app_tool_call(&target, CALL, REQUEST, &result).await })
  };
  let reserved = tokio::time::timeout(Duration::from_secs(2), async {
    loop {
      let event = events.recv().await.unwrap();
      if matches!(event.kind, RuntimeEventKind::AppToolCallsChanged) {
        break event;
      }
    }
  })
  .await
  .unwrap();
  let reserved = app_tool_change_sequences(&[reserved], &target);
  assert!(reserved[0] > opened[0]);
  assert!(adapter.pending_app_tool_calls(&target).await.unwrap().is_empty());
  assert_eq!(
    adapter.app_tool_receipt(&target, CALL, REQUEST, &result).await.unwrap(),
    AppToolReceiptStatus::Pending
  );
  assert_eq!(
    adapter
      .respond_to_app_tool_call(&target, CALL, REQUEST, &result)
      .await
      .unwrap(),
    AppToolReceiptStatus::Pending
  );

  // Resolution of the now hidden call fences the waiting write without
  // announcing another change to the visible roster.
  peer
    .send(json!({"method":"serverRequest/resolved","params":{"threadId":ROOT,"requestId":58}}))
    .await;
  assert!(app_tool_change_sequences(&drain_runtime_events(&mut peer, &mut events).await, &target).is_empty());
  release_writer();
  assert_eq!(response.await.unwrap().unwrap(), AppToolReceiptStatus::Unknown);
  assert!(app_tool_change_sequences(&drain_runtime_events(&mut peer, &mut events).await, &target).is_empty());
  assert!(
    tokio::time::timeout(Duration::from_millis(30), peer.reader.read_frame())
      .await
      .is_err()
  );
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn managed_dynamic_tool_cold_resume_reuses_native_declaration_and_rejects_incompatible_scope() {
  let (adapter, mut peer) = peer_with_user_agent(Ownership::Managed, NAMED_MCP_USER_AGENT).await;
  let directory = tempfile::tempdir().unwrap();
  let rollout = directory.path().canonicalize().unwrap().join("fixture.jsonl");
  let compressed = rollout.with_extension("jsonl.zst");
  std::fs::write(&compressed, b"Fixture").unwrap();
  let copy = adapter.clone();
  let invalid = copy
    .resume_thread_with_managed_config(ROOT, None, None, tool_configuration(&definitions()))
    .await;
  assert!(matches!(invalid, Err(ManagedThreadResumeError::NotActivated(_))));
  let wrong_rollout = rollout.clone();
  let wrong_copy = adapter.clone();
  let failed = tokio::spawn(async move {
    wrong_copy
      .resume_thread_with_managed_config(
        ROOT,
        Some(Path::new("/fixture/project")),
        None,
        ManagedThreadConfig {
          dynamic_tools_history: Some(&wrong_rollout),
          ..tool_configuration(&definitions())
        },
      )
      .await
  });
  let request = peer.next().await;
  assert_eq!(
    request["params"],
    json!({"threadId":ROOT,"cwd":"/fixture/project","excludeTurns":true})
  );
  let mut native = thread(ROOT, "idle");
  native["cwd"] = json!("/fixture/project");
  native["path"] = json!(rollout.with_file_name("other.jsonl"));
  peer.answer(&request, json!({"thread":native})).await;
  let error = failed.await.unwrap().unwrap_err();
  assert!(matches!(
    error,
    ManagedThreadResumeError::Native(InteractionError {
      kind: ErrorKind::Uncertain,
      ..
    })
  ));

  let wire_rollout = rollout.clone();
  let resume = tokio::spawn(async move {
    copy
      .resume_thread_with_managed_config(
        ROOT,
        Some(Path::new("/fixture/project")),
        Some(&wire_rollout),
        ManagedThreadConfig {
          dynamic_tools_history: Some(&compressed),
          ..tool_configuration(&definitions())
        },
      )
      .await
  });
  let request = peer.next().await;
  assert_eq!(request["method"], "thread/resume");
  assert_eq!(
    request["params"],
    json!({"threadId":ROOT,"cwd":"/fixture/project","path":rollout,"excludeTurns":true})
  );
  let mut native = thread(ROOT, "idle");
  native["cwd"] = json!("/fixture/project");
  native["path"] = json!(rollout);
  peer.answer(&request, json!({"thread":native})).await;
  let target = resume.await.unwrap().unwrap();
  let mut events = adapter.subscribe();
  open_tool_turn(&mut peer).await;
  peer.send(item("item/started", ROOT, TURN, CALL, "cold lookup")).await;
  peer
    .send(callback(json!("cold-rpc"), ROOT, TURN, CALL, "cold lookup"))
    .await;
  drain_to_barrier(&mut peer, &mut events).await;
  assert_eq!(adapter.pending_app_tool_calls(&target).await.unwrap().len(), 1);
  let mut changed = definitions();
  changed[0].description = "A different declaration".into();
  let error = adapter
    .resume_thread_with_managed_config(
      ROOT,
      Some(Path::new("/fixture/project")),
      None,
      ManagedThreadConfig {
        dynamic_tools_history: Some(&rollout),
        ..tool_configuration(&changed)
      },
    )
    .await
    .unwrap_err();
  assert!(matches!(
    error,
    ManagedThreadResumeError::NotActivated(InteractionError {
      kind: ErrorKind::Conflict,
      ..
    })
  ));
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn managed_dynamic_tool_colliding_reverse_id_disconnects_without_answering() {
  let (adapter, mut peer, target) = dynamic_fixture().await;
  let mut events = adapter.subscribe();
  open_tool_turn(&mut peer).await;
  peer.send(item("item/started", ROOT, TURN, CALL, "expected")).await;
  peer.send(callback(json!(90), ROOT, TURN, CALL, "expected")).await;
  drain_to_barrier(&mut peer, &mut events).await;
  assert_eq!(adapter.pending_app_tool_calls(&target).await.unwrap().len(), 1);
  peer
    .send(callback(json!(90), ROOT, TURN, CALL, "conflicting content"))
    .await;
  tokio::time::timeout(Duration::from_secs(3), async {
    loop {
      if matches!(events.recv().await.unwrap().kind, RuntimeEventKind::Disconnected { .. }) {
        break;
      }
    }
  })
  .await
  .unwrap();
  assert!(!adapter.pending_app_tool_calls(&target).await.is_ok());
  assert!(
    tokio::time::timeout(Duration::from_secs(3), peer.reader.read_frame())
      .await
      .unwrap()
      .unwrap()
      .is_none()
  );
}
