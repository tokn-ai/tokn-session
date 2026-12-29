use super::*;

#[tokio::test]
async fn cli_daemon_uses_native_thread_defaults_and_reads_only_bound_history() {
  let (adapter, mut peer) = peer_with_connection(Connection::CliDaemon, NAMED_MCP_USER_AGENT, None).await;
  assert_eq!(adapter.descriptor().ownership, Ownership::Attached);
  assert!(adapter.is_local_app_server());
  assert!(adapter.descriptor().capabilities.native_session_history);
  for options in [
    ThreadOptions {
      config: BTreeMap::from([("mcp_servers".into(), json!({}))]),
      ..Default::default()
    },
    ThreadOptions {
      sandbox: Some("read-only".into()),
      ..Default::default()
    },
    ThreadOptions {
      approval_policy: Some("never".into()),
      ..Default::default()
    },
  ] {
    let error = adapter.create_thread(options).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported);
  }
  let copy = adapter.clone();
  let create = tokio::spawn(async move {
    copy
      .create_thread(ThreadOptions {
        model: Some("native-model".into()),
        ephemeral: Some(false),
        ..Default::default()
      })
      .await
  });
  let request = peer.next().await;
  assert_eq!(request["method"], "thread/start");
  assert_eq!(request["params"], json!({"model":"native-model", "ephemeral":false}));
  peer
    .answer(&request, json!({"thread":thread("new-thread","idle")}))
    .await;
  let created = create.await.unwrap().unwrap();
  assert!(adapter.managed_history(&created).is_some());
  let mut resumed = bind_test_thread(&adapter, &mut peer).await;
  assert!(adapter.managed_history(&resumed).is_some());
  resumed.session_id = Some("other-client".into());
  assert!(adapter.managed_history(&resumed).is_none());
}

#[tokio::test]
async fn attached_threads_and_unverified_targets_have_no_history_reader() {
  let (adapter, mut peer) = attach().await;
  assert!(!adapter.is_local_app_server());
  let target = bind_test_thread(&adapter, &mut peer).await;
  assert!(adapter.managed_history(&target).is_none());
  let (adapter, mut peer) = peer_with_ownership(Ownership::Managed).await;
  assert!(adapter.is_local_app_server());
  assert!(adapter.managed_history(&target).is_none());
  let mut bound = bind_test_thread(&adapter, &mut peer).await;
  assert!(adapter.managed_history(&bound).is_some());
  bound.session_id = Some("sibling".into());
  assert!(adapter.managed_history(&bound).is_none());
  bound.session_id = Some("thread-one".into());
  bound.instance_id = "old".into();
  assert!(adapter.managed_history(&bound).is_none());
}

#[tokio::test]
async fn managed_history_is_ordered_scoped_redacted_and_expires_on_close() {
  let (adapter, mut peer) = peer_with_ownership(Ownership::Managed).await;
  let target = bind_test_thread(&adapter, &mut peer).await;
  let thread = adapter.managed_history(&target).unwrap();
  let mut wake = thread.changes();
  let initial = thread.events_after(None).unwrap();
  assert!(initial.requires_page);
  assert_eq!(initial.context.unwrap().model.as_deref(), Some("native-model"));
  assert!(initial.events.is_empty());
  let private = json!({"type":"dynamicToolCall","id":"call","tool":"lookup","arguments":{"arg":"secret"},"contentItems":[{"text":"secret"}]});
  for (method, params) in [
    (
      "turn/started",
      json!({"threadId":"sibling","turn":{"id":"other","status":"inProgress","items":[]}}),
    ),
    (
      "rawResponseItem/completed",
      json!({"threadId":"thread-one","item":{"content":"secret"}}),
    ),
    (
      "turn/started",
      json!({"threadId":"thread-one","turn":{"id":"active","status":"inProgress","items":[]}}),
    ),
    (
      "item/completed",
      json!({"threadId":"thread-one","turnId":"active","item":private}),
    ),
    (
      "thread/settings/updated",
      json!({"threadId":"thread-one","threadSettings":{"model":"changed","private":"secret"}}),
    ),
  ] {
    peer
      .send(json!({"method":method,"params":params, "metadata":"secret"}))
      .await;
  }
  tokio::time::timeout(Duration::from_secs(2), wake.wait_for(|n| *n >= 3))
    .await
    .unwrap()
    .unwrap();
  let batch = thread.events_after(Some(0)).unwrap();
  assert!(!batch.requires_page);
  assert_eq!(batch.revision, 3);
  let rows: Vec<Value> = batch
    .events
    .iter()
    .map(|event| serde_json::from_slice(event).unwrap())
    .collect();
  assert_eq!(
    rows.iter().map(|r| r["method"].as_str().unwrap()).collect::<Vec<_>>(),
    ["turn/started", "item/completed", "thread/settings/updated"]
  );
  assert!(!json!(rows).to_string().contains("secret"));
  assert_eq!(thread.events_after(Some(2)).unwrap().events.len(), 1);
  assert!(thread.events_after(Some(4)).is_err());

  let reader = thread.clone();
  let page = tokio::spawn(async move { reader.turns(Some("opaque"), 3).await });
  let request = peer.next().await;
  assert_eq!(request["method"], "thread/turns/list");
  assert_eq!(
    request["params"],
    json!({"threadId":"thread-one","cursor":"opaque","itemsView":"full","sortDirection":"desc","limit":3})
  );
  peer
    .answer(
      &request,
      json!({"data":[
    {"id":"prior","status":"completed","items":[private],"itemsView":"full"},
    {"id":"old","status":"completed","items":[],"itemsView":"full"}
  ],"nextCursor":"earlier"}),
    )
    .await;
  let page = page.await.unwrap().unwrap();
  assert_eq!(page.next_cursor.as_deref(), Some("earlier"));
  assert!(!json!(page).to_string().contains("secret"));
  assert_eq!(thread.events_after(Some(3)).unwrap().events.len(), 0);
  assert!(adapter.inner.snapshot.lock().unwrap().bound.contains("thread-one"));

  peer
    .send(json!({"method":"thread/closed","params":{"threadId":"thread-one"}}))
    .await;
  assert!(
    tokio::time::timeout(Duration::from_secs(2), wake.changed())
      .await
      .unwrap()
      .is_err()
  );
  assert!(thread.events_after(None).is_err());
  assert!(adapter.managed_history(&target).is_none());
  let target = bind_test_thread(&adapter, &mut peer).await;
  let replacement = adapter.managed_history(&target).unwrap();
  assert_ne!(thread.stream_id(), replacement.stream_id());
  assert_eq!(replacement.events_after(None).unwrap().revision, 0);
  assert!(thread.events_after(None).is_err());
}

#[tokio::test]
async fn native_history_rejects_mismatched_and_unbounded_pages() {
  let (adapter, mut peer) = peer_with_ownership(Ownership::Managed).await;
  let target = bind_test_thread(&adapter, &mut peer).await;
  let thread = adapter.managed_history(&target).unwrap();
  assert!(thread.turns(None, 0).await.is_err());
  assert!(thread.turns(None, 17).await.is_err());
  for response in [
    json!({"data":[],"threadId":"sibling"}),
    json!({"data":[],"nextCursor":"next"}),
    json!({"data":[{"id":"one","status":"completed"}]}),
    json!({"data":[{"id":"one","status":"completed","items":[]}],"nextCursor":"cursor"}),
    json!({"data":[{"id":"one","status":"completed","items":[],"itemsView":"notLoaded"}]}),
    json!({"data":[{"id":"one","status":"completed","items":[],"threadId":"sibling"}]}),
    json!({"data":[{"id":"one","status":"completed","items":[]},{"id":"two","status":"completed","items":[]}]}),
  ] {
    let copy = thread.clone();
    let page = tokio::spawn(async move { copy.turns(Some("cursor"), 1).await });
    let request = peer.next().await;
    peer.answer(&request, response).await;
    assert!(page.await.unwrap().is_err());
  }
}
