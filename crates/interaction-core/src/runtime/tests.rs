use super::*;
use crate::app_tools::{AppToolCall, AppToolReceiptStatus, AppToolResult};
use std::sync::atomic::AtomicUsize;
use std::time::Duration;
use tokio::sync::oneshot;

fn test_model() -> ModelIdentity {
  ModelIdentity {
    model_provider: Some("provider".into()),
    model_id: "model".into(),
    display_name: Some("Model label".into()),
  }
}

#[tokio::test]
async fn zcode_mcp_apply_receipts_are_passive_exact_and_survive_a_lost_response() {
  let (runtime, shared) = fixture();
  let prepared = PreparedSessionMcpApply {
    session_key: "session-a".into(),
    runtime_id: "rpc:test".into(),
    instance_id: "instance-a".into(),
    request_id: uuid::Uuid::new_v4(),
    expected_generation: 2,
    expected_revision: 7,
  };
  assert_eq!(
    runtime.zcode_mcp_apply_receipt(&prepared).unwrap(),
    SessionMcpApplyStatus::Unknown
  );
  let (started, start) = oneshot::channel();
  let (finish, release) = oneshot::channel();
  let caller = {
    let runtime = runtime.clone();
    let prepared = prepared.clone();
    tokio::spawn(async move {
      runtime
        .run_zcode_mcp_apply(&prepared, async move {
          started.send(()).unwrap();
          release.await.unwrap();
          SessionMcpApplyStatus::Applied { generation: 3 }
        })
        .await
    })
  };
  start.await.unwrap();
  assert_eq!(
    runtime.zcode_mcp_apply_receipt(&prepared).unwrap(),
    SessionMcpApplyStatus::Pending
  );
  assert_eq!(
    runtime
      .run_zcode_mcp_apply(&prepared, async { panic!("exact retry must not resume again") })
      .await
      .unwrap(),
    SessionMcpApplyStatus::Pending
  );
  for changed in [
    PreparedSessionMcpApply {
      expected_revision: 8,
      ..prepared.clone()
    },
    PreparedSessionMcpApply {
      expected_generation: 3,
      ..prepared.clone()
    },
    PreparedSessionMcpApply {
      instance_id: "instance-b".into(),
      ..prepared.clone()
    },
    PreparedSessionMcpApply {
      session_key: "session-b".into(),
      ..prepared.clone()
    },
  ] {
    assert_eq!(
      runtime.zcode_mcp_apply_receipt(&changed).unwrap_err().kind,
      ErrorKind::Conflict
    );
    assert_eq!(
      runtime
        .run_zcode_mcp_apply(&changed, async { panic!("conflicting apply must not dispatch") })
        .await
        .unwrap_err()
        .kind,
      ErrorKind::Conflict
    );
  }
  caller.abort();
  assert!(caller.await.unwrap_err().is_cancelled());
  finish.send(()).unwrap();
  runtime.shutdown().await;
  assert_eq!(
    runtime.zcode_mcp_apply_receipt(&prepared).unwrap(),
    SessionMcpApplyStatus::Applied { generation: 3 }
  );
  assert_eq!(shared.opens.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn draft_catalog_closes_temporary_runtime_without_creating_resuming_or_sending() {
  let (runtime, shared) = fixture();
  let models = runtime
    .creation_models(Provider::Codex, std::env::temp_dir(), None)
    .await
    .unwrap();
  assert_eq!(models[0].model, test_model());
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  assert_eq!(adapter.model_queries.load(Ordering::SeqCst), 1);
  assert_eq!(adapter.closes.load(Ordering::SeqCst), 1);
  assert_eq!(adapter.creates.load(Ordering::SeqCst), 0);
  assert_eq!(adapter.resumes.load(Ordering::SeqCst), 0);
  assert_eq!(adapter.sends.load(Ordering::SeqCst), 0);
  assert!(runtime.inventory().runtimes.is_empty());
  assert!(runtime.0.state.lock().unwrap().bindings.is_empty());
}

#[tokio::test]
async fn draft_catalog_reuses_live_runtime_and_never_closes_it_on_query_failure() {
  let (runtime, shared) = fixture();
  runtime
    .start(StartRuntimeRequest {
      request_id: uuid::Uuid::new_v4().to_string(),
      profile_id: runtime.0.host.profile.profile_id.clone(),
      expected_revision: 1,
    })
    .await
    .unwrap();
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  runtime
    .creation_models(Provider::Codex, std::env::temp_dir(), None)
    .await
    .unwrap();
  adapter.fail_models.store(true, Ordering::SeqCst);
  assert!(
    runtime
      .creation_models(Provider::Codex, std::env::temp_dir(), None)
      .await
      .is_err()
  );
  assert_eq!(shared.opens.load(Ordering::SeqCst), 1);
  assert_eq!(adapter.closes.load(Ordering::SeqCst), 0);
  assert_eq!(runtime.inventory().runtimes.len(), 1);
  runtime.shutdown().await;
}

#[tokio::test]
async fn runtime_mcp_status_requires_the_exact_live_runtime_without_activating_a_session() {
  let (mut runtime, shared) = fixture();
  Arc::get_mut(&mut runtime.0).unwrap().host.profile.provider = Provider::OpenCode;
  let request = start_request(&runtime.0.host.profile);
  let unknown = RuntimeTarget {
    runtime_id: format!("rpc:{}", request.profile_id),
    expected_instance_id: uuid::Uuid::new_v4().to_string(),
    provider: Provider::OpenCode,
  };
  assert_eq!(
    runtime.runtime_mcp_status(&unknown).await.unwrap_err().kind,
    ErrorKind::StaleTarget
  );
  assert_eq!(shared.opens.load(Ordering::SeqCst), 0);

  let info = runtime.start(request).await.unwrap();
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  let mut target = RuntimeTarget {
    runtime_id: info.runtime_id,
    expected_instance_id: info.instance_id,
    provider: Provider::Grok,
  };
  assert_eq!(
    runtime.runtime_mcp_status(&target).await.unwrap_err().kind,
    ErrorKind::StaleTarget
  );
  assert_eq!(
    runtime.runtime_mcp_status(&unknown).await.unwrap_err().kind,
    ErrorKind::StaleTarget
  );
  assert_eq!(adapter.mcp_queries.load(Ordering::SeqCst), 0);

  target.provider = Provider::OpenCode;
  let status = runtime.runtime_mcp_status(&target).await.unwrap();
  assert_eq!(status.servers[0].name, "reference");
  assert_eq!(status.servers[0].state, McpServerState::Ready);
  assert_eq!(adapter.mcp_queries.load(Ordering::SeqCst), 1);
  assert_eq!(adapter.creates.load(Ordering::SeqCst), 0);
  assert_eq!(adapter.resumes.load(Ordering::SeqCst), 0);
  assert_eq!(adapter.sends.load(Ordering::SeqCst), 0);
  assert_eq!(shared.opens.load(Ordering::SeqCst), 1);
  assert!(runtime.0.state.lock().unwrap().bindings.is_empty());

  adapter
    .events
    .send(RuntimeEvent {
      runtime_id: target.runtime_id.clone(),
      instance_id: target.expected_instance_id.clone(),
      session_id: None,
      sequence: 1,
      kind: RuntimeEventKind::Disconnected {
        reason: "Scripted disconnect".into(),
      },
    })
    .unwrap();
  wait_until(|| runtime.inventory().runtimes[0].status == "disconnected").await;
  assert_eq!(
    runtime.runtime_mcp_status(&target).await.unwrap_err().kind,
    ErrorKind::StaleTarget
  );
  assert_eq!(adapter.mcp_queries.load(Ordering::SeqCst), 1);
  runtime.shutdown().await;
}

#[tokio::test]
async fn mcp_replacement_receipt_survives_binding_recovery_only_on_the_exact_instance() {
  let (mut runtime, shared) = fixture();
  Arc::get_mut(&mut runtime.0).unwrap().host.profile.provider = Provider::Grok;
  let request_id = || uuid::Uuid::new_v4().to_string();
  let binding = runtime
    .ensure_session(
      &request_id(),
      "opaque-key",
      Provider::Grok,
      "native-id",
      &std::env::temp_dir(),
    )
    .await
    .unwrap();
  let id = request_id();
  let lookup = || runtime.mcp_replacement_receipt(Provider::Grok, "native-id", &binding.target.instance_id, &id, &[]);
  assert_eq!(lookup().unwrap(), McpReplacementReceiptStatus::Unknown);
  assert!(matches!(
    runtime
      .execute_binding(&binding, id.clone(), Command::ReplaceMcpServers { servers: Vec::new() })
      .await,
    Ok(Reply::Acknowledged),
  ));

  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  adapter
    .events
    .send(RuntimeEvent {
      runtime_id: binding.target.runtime_id.clone(),
      instance_id: binding.target.instance_id.clone(),
      session_id: None,
      sequence: 1,
      kind: RuntimeEventKind::Disconnected {
        reason: "Scripted disconnect".into(),
      },
    })
    .unwrap();
  wait_until(|| runtime.binding(&binding.session_key).is_none()).await;
  assert_eq!(lookup().unwrap(), McpReplacementReceiptStatus::Acknowledged);
  assert_eq!(
    runtime
      .mcp_replacement_receipt(Provider::Grok, "native-id", "different-instance", &id, &[])
      .unwrap_err()
      .kind,
    ErrorKind::StaleTarget,
  );
  runtime
    .close(CloseRuntimeRequest {
      request_id: request_id(),
      runtime_id: binding.target.runtime_id.clone(),
      expected_instance_id: binding.target.instance_id.clone(),
    })
    .await
    .unwrap();
  assert_eq!(lookup().unwrap_err().kind, ErrorKind::StaleTarget);
}

#[tokio::test]
async fn runtime_mcp_status_discards_an_in_flight_reply_from_a_replaced_runtime() {
  let (mut runtime, shared) = fixture();
  Arc::get_mut(&mut runtime.0).unwrap().host.profile.provider = Provider::OpenCode;
  let info = runtime.start(start_request(&runtime.0.host.profile)).await.unwrap();
  let old_adapter = shared.adapter.lock().unwrap().clone().unwrap();
  let (release, wait) = oneshot::channel();
  *old_adapter.mcp_wait.lock().unwrap() = Some(wait);
  let target = RuntimeTarget {
    runtime_id: info.runtime_id.clone(),
    expected_instance_id: info.instance_id.clone(),
    provider: info.provider,
  };
  let query = tokio::spawn({
    let runtime = runtime.clone();
    async move { runtime.runtime_mcp_status(&target).await }
  });
  wait_until(|| old_adapter.mcp_queries.load(Ordering::SeqCst) == 1).await;

  runtime
    .close(CloseRuntimeRequest {
      request_id: uuid::Uuid::new_v4().to_string(),
      runtime_id: info.runtime_id.clone(),
      expected_instance_id: info.instance_id.clone(),
    })
    .await
    .unwrap();
  let replacement = runtime.start(start_request(&runtime.0.host.profile)).await.unwrap();
  assert_eq!(replacement.runtime_id, info.runtime_id);
  assert_ne!(replacement.instance_id, info.instance_id);
  release.send(()).unwrap();
  assert_eq!(query.await.unwrap().unwrap_err().kind, ErrorKind::StaleTarget);
  let replacement_adapter = shared.adapter.lock().unwrap().clone().unwrap();
  assert_eq!(replacement_adapter.mcp_queries.load(Ordering::SeqCst), 0);
  runtime.shutdown().await;
}

#[tokio::test]
async fn codex_mcp_status_requires_the_exact_bound_thread_and_redacts_provider_errors() {
  let (runtime, shared) = fixture();
  let binding = runtime
    .ensure_session(
      &uuid::Uuid::new_v4().to_string(),
      "opaque-key",
      Provider::Codex,
      "native-id",
      &std::env::temp_dir(),
    )
    .await
    .unwrap();
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  let mut foreign = binding.clone();
  foreign.target.session_id = Some("another-thread".into());
  assert_eq!(
    runtime
      .codex_mcp_server_status(&foreign, "reference")
      .await
      .unwrap_err()
      .kind,
    ErrorKind::StaleTarget,
  );
  foreign.target = binding.target.clone();
  foreign.target.instance_id = "stale-instance".into();
  assert_eq!(
    runtime
      .codex_mcp_server_status(&foreign, "reference")
      .await
      .unwrap_err()
      .kind,
    ErrorKind::StaleTarget,
  );
  assert_eq!(
    runtime
      .codex_mcp_server_status(&binding, " reference")
      .await
      .unwrap_err()
      .kind,
    ErrorKind::InvalidRequest,
  );
  assert_eq!(adapter.mcp_queries.load(Ordering::SeqCst), 0);
  assert_eq!(
    runtime.codex_mcp_server_status(&binding, "reference").await.unwrap(),
    CodexMcpServerState::Connected,
  );
  *adapter.codex_mcp_error.lock().unwrap() = Some(InteractionError::unsupported("Private provider response"));
  assert_eq!(
    runtime
      .codex_mcp_server_status(&binding, "reference")
      .await
      .unwrap_err(),
    InteractionError::unsupported("This runtime cannot inspect MCP server status"),
  );
  *adapter.codex_mcp_error.lock().unwrap() = Some(InteractionError::unavailable("Private connection details"));
  assert_eq!(
    runtime
      .codex_mcp_server_status(&binding, "reference")
      .await
      .unwrap_err(),
    InteractionError::unavailable("Could not read MCP server status from the runtime"),
  );
  assert_eq!(shared.opens.load(Ordering::SeqCst), 1);
  assert_eq!(adapter.resumes.load(Ordering::SeqCst), 1);
  assert_eq!(adapter.creates.load(Ordering::SeqCst), 0);
  assert_eq!(adapter.sends.load(Ordering::SeqCst), 0);
  runtime.shutdown().await;
}

#[tokio::test]
async fn codex_mcp_status_discards_a_reply_after_the_bound_runtime_is_replaced() {
  let (runtime, shared) = fixture();
  let bind = || async {
    runtime
      .ensure_session(
        &uuid::Uuid::new_v4().to_string(),
        "opaque-key",
        Provider::Codex,
        "native-id",
        &std::env::temp_dir(),
      )
      .await
      .unwrap()
  };
  let binding = bind().await;
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  let (release, wait) = oneshot::channel();
  *adapter.mcp_wait.lock().unwrap() = Some(wait);
  let query = tokio::spawn({
    let runtime = runtime.clone();
    let binding = binding.clone();
    async move { runtime.codex_mcp_server_status(&binding, "reference").await }
  });
  wait_until(|| adapter.mcp_queries.load(Ordering::SeqCst) == 1).await;

  runtime
    .close(CloseRuntimeRequest {
      request_id: uuid::Uuid::new_v4().to_string(),
      runtime_id: binding.target.runtime_id.clone(),
      expected_instance_id: binding.target.instance_id.clone(),
    })
    .await
    .unwrap();
  let replacement = bind().await;
  assert_eq!(replacement.target.runtime_id, binding.target.runtime_id);
  assert_ne!(replacement.target.instance_id, binding.target.instance_id);
  release.send(()).unwrap();
  assert_eq!(query.await.unwrap().unwrap_err().kind, ErrorKind::StaleTarget);
  let replacement_adapter = shared.adapter.lock().unwrap().clone().unwrap();
  assert_eq!(replacement_adapter.mcp_queries.load(Ordering::SeqCst), 0);
  runtime.shutdown().await;
}

#[tokio::test]
async fn draft_catalog_failed_cleanup_reserves_profile_without_starting_a_second_probe() {
  let (runtime, shared) = fixture();
  shared.fail_close.store(true, Ordering::SeqCst);
  let error = runtime
    .creation_models(Provider::Codex, std::env::temp_dir(), None)
    .await
    .unwrap_err();
  assert!(error.message.contains("cleanup was not confirmed"));
  assert_eq!(runtime.inventory().runtimes[0].status, "cleanup_failed");
  assert!(
    runtime
      .creation_models(Provider::Codex, std::env::temp_dir(), None)
      .await
      .is_err()
  );
  assert_eq!(shared.opens.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn canceled_catalog_caller_still_cleans_up_and_shutdown_waits() {
  let (runtime, shared) = fixture();
  let (release, wait) = oneshot::channel();
  *shared.open_wait.lock().unwrap() = Some(wait);
  let probe = tokio::spawn({
    let runtime = runtime.clone();
    async move {
      runtime
        .creation_models(Provider::Codex, std::env::temp_dir(), None)
        .await
    }
  });
  shared.open_started.notified().await;
  probe.abort();
  let shutdown = tokio::spawn({
    let runtime = runtime.clone();
    async move { runtime.shutdown().await }
  });
  tokio::task::yield_now().await;
  assert!(!shutdown.is_finished());
  release.send(()).unwrap();
  shutdown.await.unwrap();
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  assert_eq!(adapter.closes.load(Ordering::SeqCst), 1);
  assert_eq!(adapter.creates.load(Ordering::SeqCst), 0);
  assert!(runtime.inventory().runtimes.is_empty());
}

#[tokio::test]
async fn creation_revalidates_catalog_and_passes_only_selected_model_identity() {
  let (runtime, shared) = fixture();
  let cwd = std::env::temp_dir();
  let existing_id = "existing-created-session";
  let created = runtime
    .create_native(
      Provider::Codex,
      cwd.clone(),
      None,
      Some(existing_id.into()),
      Some(test_model()),
    )
    .await
    .unwrap();
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  assert_eq!(adapter.model_queries.load(Ordering::SeqCst), 1);
  assert_eq!(
    adapter.created_models.lock().unwrap()[0],
    Some(creation_model_identity(&test_model()))
  );
  assert!(!created.capabilities.atomic_model_on_send);
  let existing = runtime
    .adopt_created(&created, "existing-history".into())
    .await
    .unwrap();
  let ownership = runtime.0.session_ownership.as_ref().unwrap();
  let mut removed = test_model();
  removed.model_id = "no-longer-listed".into();
  let unavailable_model_id = "missing-model-session";
  for native_id in [unavailable_model_id, existing_id] {
    assert_eq!(
      runtime
        .create_native(
          Provider::Codex,
          cwd.clone(),
          None,
          Some(native_id.into()),
          Some(removed.clone())
        )
        .await
        .unwrap_err()
        .kind,
      ErrorKind::InvalidRequest
    );
  }
  assert!(
    ownership.acquire(Provider::Codex, unavailable_model_id).is_ok(),
    "a fresh planned ID must be available after model validation rejects creation"
  );
  assert!(
    runtime
      .native_bindings(Provider::Codex, unavailable_model_id)
      .unwrap()
      .is_empty()
  );
  assert!(
    ownership.acquire(Provider::Codex, existing_id).is_err(),
    "a failed create must preserve the existing owner's lease on the same runtime instance"
  );
  assert_eq!(runtime.binding("existing-history").unwrap().target, existing.target);

  adapter.fail_models.store(true, Ordering::SeqCst);
  let unavailable_query_id = "failed-model-query-session";
  assert!(
    runtime
      .create_native(
        Provider::Codex,
        cwd,
        None,
        Some(unavailable_query_id.into()),
        Some(test_model())
      )
      .await
      .is_err()
  );
  assert!(
    ownership.acquire(Provider::Codex, unavailable_query_id).is_ok(),
    "a failed model read must leave a fresh planned ID available"
  );
  assert_eq!(adapter.creates.load(Ordering::SeqCst), 1);
  assert_eq!(adapter.sends.load(Ordering::SeqCst), 0);
  runtime.shutdown().await;
}

#[tokio::test]
async fn planned_creation_disconnect_before_dispatch_leaves_native_identity_available() {
  let (runtime, shared) = fixture();
  let info = runtime.start(start_request(&runtime.0.host.profile)).await.unwrap();
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  let planned_id = "disconnected-before-create";
  let (release, wait) = oneshot::channel();
  *adapter.model_wait.lock().unwrap() = Some(wait);
  let creating = tokio::spawn({
    let runtime = runtime.clone();
    async move {
      runtime
        .create_native(
          Provider::Codex,
          std::env::temp_dir(),
          None,
          Some(planned_id.into()),
          Some(test_model()),
        )
        .await
    }
  });
  wait_until(|| adapter.model_queries.load(Ordering::SeqCst) == 1).await;
  adapter
    .events
    .send(RuntimeEvent {
      runtime_id: info.runtime_id,
      instance_id: info.instance_id,
      session_id: None,
      sequence: 1,
      kind: RuntimeEventKind::Disconnected {
        reason: "scripted loss during model validation".into(),
      },
    })
    .unwrap();
  wait_until(|| runtime.inventory().runtimes[0].status == "disconnected").await;
  release.send(()).unwrap();
  assert_eq!(
    tokio::time::timeout(Duration::from_secs(3), creating)
      .await
      .unwrap()
      .unwrap()
      .unwrap_err()
      .kind,
    ErrorKind::Unavailable
  );
  assert_eq!(adapter.creates.load(Ordering::SeqCst), 0);
  assert!(
    runtime
      .0
      .session_ownership
      .as_ref()
      .unwrap()
      .acquire(Provider::Codex, planned_id)
      .is_ok(),
    "the planned ID must be available before the disconnected runtime is cleaned up"
  );
  assert!(runtime.native_bindings(Provider::Codex, planned_id).unwrap().is_empty());
  runtime.shutdown().await;
}

#[tokio::test]
async fn unsupported_creation_model_is_rejected_before_runtime_start() {
  let (mut runtime, shared) = fixture();
  Arc::get_mut(&mut runtime.0).unwrap().host.profile.provider = Provider::Dsh;
  assert_eq!(
    runtime
      .create_native(Provider::Dsh, std::env::temp_dir(), None, None, Some(test_model()))
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Unsupported
  );
  assert_eq!(shared.opens.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn undispatched_creation_releases_only_the_new_lease() {
  let (runtime, shared) = fixture();
  let cwd = std::env::temp_dir();
  let owned_id = "existing-native-session";
  let new_id = "refused-native-session";
  let created = runtime
    .create_native(Provider::Codex, cwd.clone(), None, Some(owned_id.into()), None)
    .await
    .unwrap();
  let binding = runtime
    .adopt_created(&created, "existing-history".into())
    .await
    .unwrap();
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  adapter.refuse_create.store(true, Ordering::SeqCst);

  for native_id in [new_id, owned_id] {
    assert_eq!(
      runtime
        .create_native(Provider::Codex, cwd.clone(), None, Some(native_id.into()), None)
        .await
        .unwrap_err(),
      InteractionError::unsupported("The selected configuration cannot be used for native creation"),
    );
  }

  let ownership = runtime.0.session_ownership.as_ref().unwrap();
  assert!(ownership.acquire(Provider::Codex, new_id).is_ok());
  assert!(runtime.native_bindings(Provider::Codex, new_id).unwrap().is_empty());
  assert!(ownership.acquire(Provider::Codex, owned_id).is_err());
  assert_eq!(runtime.binding("existing-history").unwrap().target, binding.target);
  assert_eq!(shared.opens.load(Ordering::SeqCst), 1);
  assert_eq!(adapter.creates.load(Ordering::SeqCst), 1);
  assert_eq!(adapter.resumes.load(Ordering::SeqCst), 0);
  assert_eq!(adapter.sends.load(Ordering::SeqCst), 0);
  runtime.shutdown().await;
}

#[tokio::test]
async fn undispatched_creation_preserves_a_concurrently_adopted_owner() {
  let (runtime, shared) = fixture();
  runtime.start(start_request(&runtime.0.host.profile)).await.unwrap();
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  let (complete_refusal, wait) = oneshot::channel();
  *adapter.create_refusal_wait.lock().unwrap() = Some(wait);
  adapter.refuse_create.store(true, Ordering::SeqCst);

  let cwd = std::env::temp_dir();
  let id = "concurrent-verified-creation";
  let creating = tokio::spawn({
    let runtime = runtime.clone();
    let cwd = cwd.clone();
    async move {
      runtime
        .create_native(Provider::Codex, cwd, None, Some(id.into()), None)
        .await
    }
  });
  wait_until(|| adapter.create_refusal_wait.lock().unwrap().is_none()).await;
  let history_key = "adopted-history";
  let adopted = runtime
    .adopt_verified_creation(Provider::Codex, id, cwd, history_key.into())
    .await
    .unwrap()
    .unwrap();

  complete_refusal.send(()).unwrap();
  assert_eq!(creating.await.unwrap().unwrap_err().kind, ErrorKind::Unsupported);
  let bindings = runtime.native_bindings(Provider::Codex, id).unwrap();
  assert_eq!(bindings.len(), 1);
  assert_eq!(bindings[0].target, adopted.target);
  assert!(
    runtime
      .0
      .session_ownership
      .as_ref()
      .unwrap()
      .acquire(Provider::Codex, id)
      .is_err()
  );
  assert_eq!(adapter.creates.load(Ordering::SeqCst), 0);
  runtime.shutdown().await;
}

#[tokio::test]
async fn verified_planned_creation_recovers_its_owner_without_repeating_native_writes() {
  let (runtime, shared) = fixture();
  let info = runtime
    .start(StartRuntimeRequest {
      request_id: uuid::Uuid::new_v4().to_string(),
      profile_id: runtime.0.host.profile.profile_id.clone(),
      expected_revision: 1,
    })
    .await
    .unwrap();
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  adapter.uncertain_create.store(true, Ordering::SeqCst);
  let cwd = std::env::temp_dir();
  assert_eq!(
    runtime
      .create_native(Provider::Codex, cwd.clone(), None, Some("planned-created".into()), None)
      .await
      .unwrap_err(),
    InteractionError::uncertain("Native create acknowledgement was lost"),
  );
  assert!(runtime.binding("verified-created").is_none());
  assert!(
    runtime
      .0
      .session_ownership
      .as_ref()
      .unwrap()
      .acquire(Provider::Codex, "planned-created")
      .is_err(),
    "a create whose acknowledgement was lost must retain its filesystem lease"
  );
  let recovered = runtime
    .adopt_verified_creation(
      Provider::Codex,
      "planned-created",
      cwd.clone(),
      "verified-created".into(),
    )
    .await
    .unwrap()
    .unwrap();
  assert_eq!(runtime.binding("verified-created").unwrap().target, recovered.target);
  assert_eq!(recovered.target.runtime_id, info.runtime_id);
  assert_eq!(recovered.target.instance_id, info.instance_id);
  assert_eq!(recovered.native.working_directory, cwd);
  assert!(
    runtime
      .adopt_verified_creation(
        Provider::Codex,
        "unknown-created",
        cwd.clone(),
        "unknown-history".into()
      )
      .await
      .unwrap()
      .is_none()
  );
  assert_eq!(shared.opens.load(Ordering::SeqCst), 1);
  assert_eq!(adapter.creates.load(Ordering::SeqCst), 1);
  assert_eq!(adapter.resumes.load(Ordering::SeqCst), 0);
  assert_eq!(adapter.sends.load(Ordering::SeqCst), 0);
  assert_eq!(adapter.closes.load(Ordering::SeqCst), 0);
  adapter.unavailable_state.store(true, Ordering::SeqCst);
  assert!(
    runtime
      .adopt_verified_creation(
        Provider::Codex,
        "planned-created",
        cwd.clone(),
        "unrecovered-history".into()
      )
      .await
      .is_err()
  );
  assert!(runtime.binding("unrecovered-history").is_none());
  adapter.unavailable_state.store(false, Ordering::SeqCst);
  runtime
    .close(CloseRuntimeRequest {
      request_id: uuid::Uuid::new_v4().to_string(),
      runtime_id: info.runtime_id,
      expected_instance_id: info.instance_id,
    })
    .await
    .unwrap();
  assert!(
    runtime
      .adopt_verified_creation(Provider::Codex, "planned-created", cwd, "restart-history".into())
      .await
      .unwrap()
      .is_none()
  );
}

#[tokio::test]
async fn created_sessions_share_a_runtime_and_adoption_never_resumes_or_stops_it() {
  let (runtime, shared) = fixture();
  let first = runtime
    .create_native(
      Provider::Codex,
      std::env::temp_dir(),
      None,
      Some("created-one".into()),
      None,
    )
    .await
    .unwrap();
  let second = runtime
    .create_native(
      Provider::Codex,
      std::env::temp_dir(),
      None,
      Some("created-two".into()),
      None,
    )
    .await
    .unwrap();
  assert_eq!(first.target.runtime_id, second.target.runtime_id);
  assert_eq!(shared.opens.load(Ordering::SeqCst), 1);
  runtime
    .execute_created(
      &first,
      uuid::Uuid::new_v4().to_string(),
      Command::Message {
        input: MessageInput {
          text: "first prompt".into(),
          ..Default::default()
        },
        delivery: DeliveryMode::StartOrSteer,
      },
    )
    .await
    .unwrap();
  let binding = runtime.adopt_created(&first, "verified-one".into()).await.unwrap();
  runtime.adopt_created(&second, "verified-two".into()).await.unwrap();
  assert_eq!(binding.target, first.target);
  let runtime_id = &first.target.runtime_id;
  let instance_id = &first.target.instance_id;
  assert_eq!(
    runtime.bound_session_keys(runtime_id, instance_id, Some("created-one")),
    ["verified-one"]
  );
  assert!(
    runtime
      .bound_session_keys(runtime_id, "retired-instance", Some("created-one"))
      .is_empty()
  );
  assert_eq!(
    runtime.bound_session_keys(runtime_id, instance_id, None),
    ["verified-one", "verified-two"]
  );
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  assert_eq!(adapter.resumes.load(Ordering::SeqCst), 0);
  assert_eq!(adapter.sends.load(Ordering::SeqCst), 1);
  runtime.release_binding("verified-one").await.unwrap();
  assert!(
    runtime
      .bound_session_keys(runtime_id, instance_id, Some("created-one"))
      .is_empty()
  );
  assert!(runtime.binding("verified-two").is_some());
  assert_eq!(adapter.closes.load(Ordering::SeqCst), 0);
  runtime.shutdown().await;
  assert_eq!(adapter.closes.load(Ordering::SeqCst), 1);
  assert_eq!(
    runtime
      .execute_created(&second, uuid::Uuid::new_v4().to_string(), Command::State)
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Unavailable
  );
}

#[tokio::test]
async fn app_tool_hints_only_resolve_to_the_exact_current_managed_codex_binding() {
  let (mut runtime, _) = fixture();
  Arc::get_mut(&mut runtime.0).unwrap().host.profile.ownership = Ownership::Managed;
  let mut target = None;
  for (native_id, key) in [("first-thread", "first-key"), ("sibling-thread", "sibling-key")] {
    let created = runtime
      .create_native(
        Provider::Codex,
        std::env::temp_dir(),
        None,
        Some(native_id.into()),
        None,
      )
      .await
      .unwrap();
    runtime.adopt_created(&created, key.into()).await.unwrap();
    if target.is_none() {
      target = Some(created.target);
    }
  }
  let target = target.unwrap();
  let event = RuntimeEvent {
    runtime_id: target.runtime_id.clone(),
    instance_id: target.instance_id,
    session_id: target.session_id,
    sequence: 1,
    kind: RuntimeEventKind::AppToolCallsChanged,
  };
  assert_eq!(runtime.app_tool_notification_keys(&event), ["first-key"]);
  for stale in [
    RuntimeEvent {
      session_id: None,
      ..event.clone()
    },
    RuntimeEvent {
      session_id: Some("unbound-thread".into()),
      ..event.clone()
    },
    RuntimeEvent {
      instance_id: "retired-instance".into(),
      ..event.clone()
    },
  ] {
    assert!(runtime.app_tool_notification_keys(&stale).is_empty());
  }
  runtime.release_binding("first-key").await.unwrap();
  assert!(runtime.app_tool_notification_keys(&event).is_empty());
  assert!(runtime.binding("sibling-key").is_some());
  runtime.shutdown().await;
}

#[tokio::test]
async fn exact_binding_recovery_preserves_a_native_app_call_and_leaves_sibling_proof_outstanding() {
  let (mut runtime, shared) = fixture();
  Arc::get_mut(&mut runtime.0).unwrap().host.profile.ownership = Ownership::Managed;
  let mut bindings = Vec::new();
  for (native_id, key) in [("first-thread", "first-key"), ("sibling-thread", "sibling-key")] {
    let created = runtime
      .create_native(
        Provider::Codex,
        std::env::temp_dir(),
        None,
        Some(native_id.into()),
        None,
      )
      .await
      .unwrap();
    bindings.push(runtime.adopt_created(&created, key.into()).await.unwrap());
  }
  let [first, sibling] = bindings.as_slice() else {
    unreachable!()
  };
  assert_eq!(first.target.instance_id, sibling.target.instance_id);
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  let call = AppToolCall {
    id: "call-fixture".into(),
    turn_id: "turn-fixture".into(),
    namespace: "fixture".into(),
    name: "lookup".into(),
    arguments: serde_json::json!({ "key": "synthetic" }),
  };
  adapter
    .app_tool_calls
    .lock()
    .unwrap()
    .insert("first-thread".into(), call.clone());
  adapter.baseline_reads.lock().unwrap().clear();
  runtime.recover_binding_baseline(first).await.unwrap();
  assert!(adapter.baseline_reads.lock().unwrap().is_empty());

  let (release, wait) = oneshot::channel();
  *adapter.app_tool_roster_wait.lock().unwrap() = Some(wait);
  let older_read = {
    let runtime = runtime.clone();
    let first = first.clone();
    tokio::spawn(async move { runtime.pending_app_tool_calls(&first).await })
  };
  wait_until(|| adapter.app_tool_roster_wait.lock().unwrap().is_none()).await;
  let mut invalidations = runtime.subscribe_app_tool_invalidations();
  for sequence in [1, 3] {
    adapter
      .events
      .send(RuntimeEvent {
        runtime_id: first.target.runtime_id.clone(),
        instance_id: first.target.instance_id.clone(),
        session_id: first.target.session_id.clone(),
        sequence,
        kind: RuntimeEventKind::Native(serde_json::Value::Null),
      })
      .unwrap();
  }
  tokio::time::timeout(std::time::Duration::from_secs(2), invalidations.changed())
    .await
    .unwrap()
    .unwrap();
  assert!(runtime.binding_snapshot(&first.session_key).unwrap().recovery_required);
  assert_eq!(
    runtime.pending_app_tool_calls(first).await.unwrap_err().kind,
    ErrorKind::Unavailable
  );

  runtime.recover_binding_baseline(first).await.unwrap();
  let reads = adapter.baseline_reads.lock().unwrap().clone();
  assert_eq!(reads.len(), 2);
  assert!(reads.iter().all(|read| read.target == first.target));
  assert!(matches!(reads[0].command, Command::State));
  assert!(matches!(reads[1].command, Command::PendingInteractions));
  assert!(runtime.binding_snapshot(&first.session_key).unwrap().recovery_required);
  assert_eq!(runtime.pending_app_tool_calls(first).await.unwrap(), [call.clone()]);
  assert_eq!(
    runtime.pending_app_tool_calls(sibling).await.unwrap_err().kind,
    ErrorKind::Unavailable
  );
  release.send(()).unwrap();
  assert_eq!(older_read.await.unwrap().unwrap_err().kind, ErrorKind::Unavailable);
  assert_eq!(
    runtime
      .respond_to_app_tool_call(
        first,
        &call.id,
        &uuid::Uuid::new_v4().to_string(),
        &AppToolResult {
          success: true,
          text: "Synthetic result".into(),
        },
      )
      .await
      .unwrap(),
    AppToolReceiptStatus::Sent
  );
  assert!(runtime.pending_app_tool_calls(first).await.unwrap().is_empty());
  runtime.recover_binding_baseline(sibling).await.unwrap();
  assert!(!runtime.binding_snapshot(&first.session_key).unwrap().recovery_required);
  assert_eq!(shared.opens.load(Ordering::SeqCst), 1);
  assert_eq!(adapter.resumes.load(Ordering::SeqCst), 0);
  assert_eq!(adapter.sends.load(Ordering::SeqCst), 0);
  assert_eq!(adapter.closes.load(Ordering::SeqCst), 0);
  runtime.shutdown().await;
}

#[tokio::test]
async fn coordinator_overflow_fences_normal_operations_and_recovers_only_exact_resident_bindings() {
  let (mut runtime, shared) = fixture();
  // A managed child always requires an explicit close, even if the host opts in.
  shared.detach_on_disconnect.store(true, Ordering::SeqCst);
  Arc::get_mut(&mut runtime.0).unwrap().host.profile.ownership = Ownership::Managed;
  let (coordinator_events, receiver) = broadcast::channel(4);
  *shared.coordinator_events.lock().unwrap() = Some(receiver);
  let cwd = std::env::temp_dir();
  let mut bindings = Vec::new();
  for (native_id, key) in [("first-thread", "first-key"), ("sibling-thread", "sibling-key")] {
    let created = runtime
      .create_native(Provider::Codex, cwd.clone(), None, Some(native_id.into()), None)
      .await
      .unwrap();
    bindings.push(runtime.adopt_created(&created, key.into()).await.unwrap());
  }
  let [first, sibling] = bindings.as_slice() else {
    unreachable!()
  };
  let target = &first.target;
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  let mut invalidations = runtime.subscribe_app_tool_invalidations();
  let overflow = |start| {
    // Keep the interaction service's receiver independent and current. Only
    // this four-slot coordinator receiver can lose these events.
    for sequence in start..start + 12 {
      coordinator_events
        .send(RuntimeEvent {
          runtime_id: target.runtime_id.clone(),
          instance_id: target.instance_id.clone(),
          session_id: target.session_id.clone(),
          sequence,
          kind: RuntimeEventKind::Native(serde_json::Value::Null),
        })
        .unwrap();
    }
  };
  overflow(1);
  tokio::time::timeout(Duration::from_secs(2), invalidations.changed())
    .await
    .unwrap()
    .unwrap();
  assert_eq!(runtime.inventory().runtimes[0].status, "recovery_required");
  assert!(runtime.binding("first-key").is_none());
  assert_eq!(
    runtime.app_tool_binding("first-key").unwrap_err().kind,
    ErrorKind::Unavailable
  );
  let snapshot = runtime.0.interactions.snapshot(&target.runtime_id).unwrap();
  assert_eq!(snapshot.last_sequence, None);
  assert!(snapshot.connected && snapshot.recovery_required);
  assert!(runtime.native_bindings(Provider::Codex, "first-thread").is_err());
  assert!(
    runtime
      .recover_suspended_session("wrong-key", Provider::Codex, "first-thread")
      .await
      .is_err()
  );
  assert!(
    runtime
      .recover_suspended_session("first-key", Provider::Codex, "sibling-thread")
      .await
      .is_err()
  );
  assert!(
    runtime
      .ensure_session(
        &uuid::Uuid::new_v4().to_string(),
        "first-key",
        Provider::Codex,
        "first-thread",
        &cwd
      )
      .await
      .is_err()
  );
  assert!(
    runtime
      .create_native(Provider::Codex, cwd, None, Some("new-thread".into()), None)
      .await
      .is_err()
  );
  assert_eq!(
    runtime
      .0
      .interactions
      .execute(InteractionRequest {
        request_id: uuid::Uuid::new_v4().to_string(),
        target: target.clone(),
        command: Command::Message {
          input: MessageInput {
            text: "fixture".into(),
            ..Default::default()
          },
          delivery: DeliveryMode::StartOrSteer,
        },
      })
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Unavailable
  );
  assert_eq!(adapter.residency_checks.load(Ordering::SeqCst), 0);
  adapter.baseline_reads.lock().unwrap().clear();

  for _ in 0..2 {
    let restored = runtime
      .recover_suspended_session("first-key", Provider::Codex, "first-thread")
      .await
      .unwrap()
      .unwrap();
    assert_eq!(restored.target, *target);
    assert!(runtime.pending_app_tool_calls(first).await.unwrap().is_empty());
    assert!(runtime.binding("sibling-key").is_none());
  }
  assert_eq!(adapter.residency_checks.load(Ordering::SeqCst), 1);
  assert_eq!(adapter.baseline_reads.lock().unwrap().len(), 2);
  assert_eq!(runtime.inventory().runtimes[0].status, "recovery_required");

  let (release, wait) = oneshot::channel();
  *adapter.residency_wait.lock().unwrap() = Some(wait);
  let recovering = tokio::spawn({
    let runtime = runtime.clone();
    async move {
      runtime
        .recover_suspended_session("sibling-key", Provider::Codex, "sibling-thread")
        .await
    }
  });
  wait_until(|| adapter.residency_wait.lock().unwrap().is_none()).await;
  assert_eq!(adapter.baseline_reads.lock().unwrap().len(), 4);
  overflow(13);
  tokio::time::timeout(Duration::from_secs(2), invalidations.changed())
    .await
    .unwrap()
    .unwrap();
  release.send(()).unwrap();
  assert_eq!(recovering.await.unwrap().unwrap_err().kind, ErrorKind::StaleTarget);
  assert!(runtime.binding("first-key").is_none());
  assert!(runtime.binding("sibling-key").is_none());
  assert_eq!(adapter.baseline_reads.lock().unwrap().len(), 4);

  let (release, wait) = oneshot::channel();
  *adapter.residency_wait.lock().unwrap() = Some(wait);
  let recovering = tokio::spawn({
    let runtime = runtime.clone();
    async move {
      runtime
        .recover_suspended_session("first-key", Provider::Codex, "first-thread")
        .await
    }
  });
  wait_until(|| adapter.residency_wait.lock().unwrap().is_none()).await;
  assert_eq!(adapter.baseline_reads.lock().unwrap().len(), 6);
  drop(coordinator_events);
  wait_until(|| runtime.inventory().runtimes[0].status == "disconnected").await;
  release.send(()).unwrap();
  assert_eq!(recovering.await.unwrap().unwrap_err().kind, ErrorKind::StaleTarget);
  assert!(
    runtime
      .recover_suspended_session("sibling-key", Provider::Codex, "sibling-thread")
      .await
      .is_err()
  );
  assert!(!runtime.0.interactions.snapshot(&target.runtime_id).unwrap().connected);
  assert!(runtime.binding(&sibling.session_key).is_none());
  assert_eq!(shared.opens.load(Ordering::SeqCst), 1);
  assert_eq!(adapter.creates.load(Ordering::SeqCst), 2);
  assert_eq!(adapter.resumes.load(Ordering::SeqCst), 0);
  assert_eq!(adapter.sends.load(Ordering::SeqCst), 0);
  assert_eq!(adapter.closes.load(Ordering::SeqCst), 0);
  runtime.shutdown().await;
}

#[tokio::test]
async fn zcode_suspended_recovery_requires_confirmed_activation_and_restores_only_the_selected_binding() {
  let (mut runtime, shared) = fixture();
  let profile = &mut Arc::get_mut(&mut runtime.0).unwrap().host.profile;
  profile.provider = Provider::ZCode;
  profile.ownership = Ownership::Managed;
  let (coordinator_events, receiver) = broadcast::channel(4);
  *shared.coordinator_events.lock().unwrap() = Some(receiver);
  let mut bindings = Vec::new();
  for (native_id, key) in [("sess_selected", "selected"), ("sess_sibling", "sibling")] {
    let created = runtime
      .create_native(
        Provider::ZCode,
        std::env::temp_dir(),
        None,
        Some(native_id.into()),
        None,
      )
      .await
      .unwrap();
    bindings.push(runtime.adopt_created(&created, key.into()).await.unwrap());
  }
  let [selected, sibling] = bindings.as_slice() else {
    unreachable!()
  };
  let target = &selected.target;
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  for sequence in 1..=12 {
    coordinator_events
      .send(RuntimeEvent {
        runtime_id: target.runtime_id.clone(),
        instance_id: target.instance_id.clone(),
        session_id: target.session_id.clone(),
        sequence,
        kind: RuntimeEventKind::Native(serde_json::Value::Null),
      })
      .unwrap();
  }
  wait_until(|| runtime.inventory().runtimes[0].status == "recovery_required").await;
  assert!(runtime.binding_needs_recovery("selected"));
  assert!(runtime.binding_needs_recovery("sibling"));
  assert!(!runtime.binding_needs_recovery("unbound"));
  *adapter.residency_error.lock().unwrap() = Some(InteractionError::uncertain("fixture activation is unconfirmed"));
  assert_eq!(
    runtime
      .recover_suspended_session("selected", Provider::ZCode, "sess_selected")
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Uncertain
  );
  assert!(runtime.binding("selected").is_none());
  assert!(runtime.binding("sibling").is_none());
  assert!(runtime.native_bindings(Provider::ZCode, "sess_selected").is_err());
  assert!(shared.reconciliations.lock().unwrap().is_empty());
  assert!(
    runtime
      .with_managed_session::<()>(selected, Provider::ZCode, |_| panic!(
        "Suspended scope reached cached settings"
      ))
      .await
      .is_err()
  );
  *adapter.residency_error.lock().unwrap() = None;
  *shared.reconciliation_error.lock().unwrap() = Some(InteractionError::unavailable("fixture settings unavailable"));
  assert_eq!(
    runtime
      .recover_suspended_session("selected", Provider::ZCode, "sess_selected")
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Unavailable
  );
  assert_eq!(
    *shared.reconciliations.lock().unwrap(),
    [(selected.session_key.clone(), target.clone())]
  );
  assert!(runtime.binding("selected").is_none());
  assert!(runtime.binding("sibling").is_none());
  *shared.reconciliation_error.lock().unwrap() = None;
  for _ in 0..2 {
    let restored = runtime
      .recover_suspended_session("selected", Provider::ZCode, "sess_selected")
      .await
      .unwrap()
      .unwrap();
    assert_eq!(restored.target, *target);
    assert!(runtime.binding("sibling").is_none());
    assert!(runtime.binding_needs_recovery("selected"));
    assert_eq!(runtime.inventory().runtimes[0].status, "recovery_required");
  }
  assert_eq!(adapter.residency_checks.load(Ordering::SeqCst), 3);
  assert!(
    runtime
      .with_managed_session::<()>(sibling, Provider::ZCode, |_| panic!(
        "Unrecovered sibling reached cached settings"
      ))
      .await
      .is_err()
  );
  runtime
    .with_managed_session(selected, Provider::ZCode, |_| Ok(()))
    .await
    .unwrap();
  assert!(runtime.pending_app_tool_calls(selected).await.is_err());
  assert!(
    runtime
      .execute_binding(
        selected,
        uuid::Uuid::new_v4().to_string(),
        Command::CancelTurn { execution_id: None }
      )
      .await
      .is_err()
  );
  assert_eq!(
    runtime
      .recover_suspended_session("sibling", Provider::ZCode, "sess_sibling")
      .await
      .unwrap()
      .unwrap()
      .target,
    sibling.target
  );
  let reconciliations = shared.reconciliations.lock().unwrap().clone();
  assert_eq!(
    reconciliations.last(),
    Some(&(sibling.session_key.clone(), sibling.target.clone()))
  );
  assert!(
    reconciliations[..reconciliations.len() - 1]
      .iter()
      .all(|(key, reconciled)| key == &selected.session_key && reconciled == target)
  );
  assert_eq!(runtime.inventory().runtimes[0].status, "connected");
  assert!(!runtime.binding_needs_recovery("selected"));
  assert_eq!(adapter.resumes.load(Ordering::SeqCst), 0);
  assert_eq!(adapter.sends.load(Ordering::SeqCst), 0);
  runtime.shutdown().await;
}

#[tokio::test]
async fn native_input_guard_blocks_first_input_followups_and_cold_binding() {
  let (mut runtime, shared) = fixture();
  Arc::get_mut(&mut runtime.0).unwrap().host.profile.provider = Provider::OpenCode;
  let cwd = std::env::temp_dir();
  let native_id = "guarded-native-session";
  let session_key = "verified-guarded-session";
  let created = runtime
    .create_native(Provider::OpenCode, cwd.clone(), None, Some(native_id.into()), None)
    .await
    .unwrap();
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  let send = Command::Message {
    input: MessageInput {
      text: "Inspect local documentation".into(),
      ..Default::default()
    },
    delivery: DeliveryMode::Prompt,
  };
  let request_id = || uuid::Uuid::new_v4().to_string();
  shared.reject_session_input.store(true, Ordering::SeqCst);
  assert_eq!(
    runtime
      .execute_created(&created, request_id(), send.clone())
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Rejected
  );
  assert!(runtime.adopt_created(&created, session_key.into()).await.is_err());
  assert_eq!(adapter.sends.load(Ordering::SeqCst), 0);

  shared.reject_session_input.store(false, Ordering::SeqCst);
  let binding = runtime.adopt_created(&created, session_key.into()).await.unwrap();
  runtime
    .execute_binding(&binding, request_id(), send.clone())
    .await
    .unwrap();
  shared.reject_session_input.store(true, Ordering::SeqCst);
  assert_eq!(
    runtime
      .execute_binding(&binding, request_id(), send)
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Rejected
  );
  assert!(matches!(
    runtime
      .execute_binding(&binding, request_id(), Command::CancelTurn { execution_id: None })
      .await
      .unwrap(),
    Reply::Acknowledged
  ));
  assert!(
    runtime
      .ensure_session(&request_id(), session_key, Provider::OpenCode, native_id, &cwd)
      .await
      .unwrap_err()
      .contains("input guard")
  );
  runtime.release_binding(session_key).await.unwrap();
  assert!(
    runtime
      .ensure_session(&request_id(), session_key, Provider::OpenCode, native_id, &cwd)
      .await
      .unwrap_err()
      .contains("input guard")
  );
  assert_eq!(adapter.sends.load(Ordering::SeqCst), 1);
  assert_eq!(adapter.resumes.load(Ordering::SeqCst), 0);
  runtime.shutdown().await;
}

#[tokio::test]
async fn creation_reserves_native_identity_across_hosts_until_exact_runtime_cleanup() {
  let directory = tempfile::tempdir().unwrap();
  let (mut first, _) = fixture();
  let (mut second, _) = fixture();
  first
    .with_session_ownership(SessionOwnership::new(Some(directory.path().to_path_buf())).unwrap())
    .unwrap();
  second
    .with_session_ownership(SessionOwnership::new(Some(directory.path().to_path_buf())).unwrap())
    .unwrap();
  let created = first
    .create_native(
      Provider::Codex,
      std::env::temp_dir(),
      None,
      Some("exclusive-created".into()),
      None,
    )
    .await
    .unwrap();
  assert!(
    second
      .create_native(
        Provider::Codex,
        std::env::temp_dir(),
        None,
        Some("exclusive-created".into()),
        None,
      )
      .await
      .is_err()
  );
  assert_eq!(
    first.inventory().runtimes[0].session_count,
    0,
    "ownership precedes a public history binding"
  );
  first
    .close(CloseRuntimeRequest {
      request_id: uuid::Uuid::new_v4().to_string(),
      runtime_id: created.target.runtime_id,
      expected_instance_id: created.target.instance_id,
    })
    .await
    .unwrap();
  second
    .create_native(
      Provider::Codex,
      std::env::temp_dir(),
      None,
      Some("exclusive-created".into()),
      None,
    )
    .await
    .unwrap();
  second.shutdown().await;
}

struct FakeHost {
  profile: ProfileDescriptor,
  shared: Arc<FakeHostState>,
}

struct FakeHostState {
  coordinator_events: Mutex<Option<broadcast::Receiver<RuntimeEvent>>>,
  detach_on_disconnect: AtomicBool,
  opens: AtomicUsize,
  selections: AtomicUsize,
  profile_override: Mutex<Option<ProfileDescriptor>>,
  fail_close: AtomicBool,
  adapter: Mutex<Option<Arc<FakeAdapter>>>,
  open_wait: Mutex<Option<oneshot::Receiver<()>>>,
  open_started: Notify,
  session_partitions: Mutex<BTreeMap<String, String>>,
  fail_partition_start: AtomicBool,
  wrong_partition_descriptor: AtomicBool,
  reject_session_input: AtomicBool,
  reconciliations: Mutex<Vec<(String, SessionTarget)>>,
  reconciliation_error: Mutex<Option<InteractionError>>,
}

impl RuntimeHost for FakeHost {
  type Profile = ProfileDescriptor;

  fn detach_on_disconnect(&self, _: &Self::Profile) -> bool {
    self.shared.detach_on_disconnect.load(Ordering::SeqCst)
  }

  fn verify_session_input<'a>(
    &'a self,
    _runtime: &'a RuntimeInfo,
    _handle: &'a dyn RuntimeHandle,
    _target: &'a SessionTarget,
    _session_key: Option<&'a str>,
  ) -> AdapterFuture<'a, Result<(), InteractionError>> {
    Box::pin(async {
      if self.shared.reject_session_input.load(Ordering::SeqCst) {
        return Err(InteractionError::new(
          ErrorKind::Rejected,
          "Saved native input guard changed",
        ));
      }
      Ok(())
    })
  }

  fn resolve_profile(&self, id: &str, revision: u64) -> Result<Self::Profile, String> {
    let profile = self
      .shared
      .profile_override
      .lock()
      .unwrap()
      .clone()
      .unwrap_or_else(|| self.profile.clone());
    if id != profile.profile_id || revision != profile.revision {
      return Err("Profile changed".into());
    }
    Ok(profile)
  }

  fn describe(&self, profile: &Self::Profile) -> ProfileDescriptor {
    profile.clone()
  }

  fn validate_launch_ready(&self, _profile: &Self::Profile) -> Result<(), String> {
    Ok(())
  }

  fn validate_creation_model(&self, profile: &Self::Profile, _model: &ModelIdentity) -> Result<(), InteractionError> {
    if profile.provider == Provider::Dsh {
      Err(InteractionError::unsupported("No creation model override"))
    } else {
      Ok(())
    }
  }

  fn select_profile<'a>(
    &'a self,
    _provider: Provider,
    _cwd: &'a Path,
  ) -> AdapterFuture<'a, Result<(String, u64), String>> {
    Box::pin(async {
      self.shared.selections.fetch_add(1, Ordering::SeqCst);
      let profile = self
        .shared
        .profile_override
        .lock()
        .unwrap()
        .clone()
        .unwrap_or_else(|| self.profile.clone());
      Ok((profile.profile_id, profile.revision))
    })
  }

  fn creation_launch_partition(
    &self,
    provider: Provider,
    request: &CreateNativeSessionRequest,
  ) -> Result<Option<ProviderCreationOptions>, InteractionError> {
    if request.provider_options.is_some() && provider != Provider::Grok {
      return Err(InteractionError::unsupported("Unrecognized test creation options"));
    }
    Ok(request.provider_options.clone())
  }

  fn history_launch_partition<'a>(
    &'a self,
    key: &'a str,
    _provider: Provider,
    _native_id: &'a str,
    _cwd: &'a Path,
  ) -> AdapterFuture<'a, Result<Option<ProviderCreationOptions>, String>> {
    Box::pin(async move {
      self
        .shared
        .session_partitions
        .lock()
        .unwrap()
        .get(key)
        .map(ProviderCreationOptions::encode)
        .transpose()
        .map_err(|error| error.message)
    })
  }

  fn open<'a>(
    &'a self,
    id: &'a str,
    profile: &'a Self::Profile,
  ) -> AdapterFuture<'a, Result<Arc<dyn RuntimeHandle>, String>> {
    Box::pin(async move { Ok(self.open_fake(id, profile, None).await) })
  }

  fn open_partitioned_with_cleanup<'a>(
    &'a self,
    id: &'a str,
    profile: &'a Self::Profile,
    partition: &'a ProviderCreationOptions,
  ) -> AdapterFuture<'a, Result<Arc<dyn RuntimeHandle>, RuntimeOpenError>> {
    Box::pin(async move {
      let scoped = partition
        .decode::<String>()
        .map_err(|error| RuntimeOpenError::not_started(error.message))?;
      if self.shared.fail_partition_start.load(Ordering::SeqCst) {
        return Err(RuntimeOpenError::unconfirmed("Partition cleanup was not confirmed"));
      }
      Ok(self.open_fake(id, profile, Some(scoped)).await)
    })
  }

  fn redact_error(&self, _error: &str, _profile: &Self::Profile) -> String {
    "The host rejected this connection".into()
  }
}

impl FakeHost {
  async fn open_fake(
    &self,
    id: &str,
    profile: &ProfileDescriptor,
    partition: Option<String>,
  ) -> Arc<dyn RuntimeHandle> {
    self.shared.opens.fetch_add(1, Ordering::SeqCst);
    let wait = self.shared.open_wait.lock().unwrap().take();
    self.shared.open_started.notify_one();
    if let Some(wait) = wait {
      let _ = wait.await;
    }
    let runtime_id = if partition.is_some() && self.shared.wrong_partition_descriptor.load(Ordering::SeqCst) {
      format!("rpc:{}", profile.profile_id)
    } else {
      id.to_owned()
    };
    let adapter = Arc::new(FakeAdapter {
      descriptor: RuntimeDescriptor {
        runtime_id,
        instance_id: uuid::Uuid::new_v4().to_string(),
        provider: profile.provider,
        ownership: profile.ownership,
        capabilities: Capabilities::default()
          .with(Operation::Metadata)
          .with(Operation::Models)
          .with(Operation::State)
          .with(Operation::PendingInteractions)
          .with(Operation::CancelTurn)
          .with(Operation::ReplaceMcpServers)
          .with(Operation::Message),
      },
      events: broadcast::channel(8).0,
      coordinator_events: Mutex::new(self.shared.coordinator_events.lock().unwrap().take()),
      residency_checks: AtomicUsize::new(0),
      residency_wait: Mutex::new(None),
      residency_error: Mutex::new(None),
      creates: AtomicUsize::new(0),
      created_models: Mutex::new(Vec::new()),
      model_queries: AtomicUsize::new(0),
      model_wait: Mutex::new(None),
      mcp_queries: AtomicUsize::new(0),
      mcp_wait: Mutex::new(None),
      codex_mcp_error: Mutex::new(None),
      fail_models: AtomicBool::new(false),
      fail_close: AtomicBool::new(self.shared.fail_close.load(Ordering::SeqCst)),
      close_wait: Mutex::new(None),
      refuse_create: AtomicBool::new(false),
      create_refusal_wait: Mutex::new(None),
      uncertain_create: AtomicBool::new(false),
      unavailable_state: AtomicBool::new(false),
      baseline_reads: Mutex::new(Vec::new()),
      baseline_wait: Mutex::new(None),
      app_tool_calls: Mutex::new(BTreeMap::new()),
      app_tool_roster_wait: Mutex::new(None),
      resumes: AtomicUsize::new(0),
      sends: AtomicUsize::new(0),
      closes: AtomicUsize::new(0),
    });
    *self.shared.adapter.lock().unwrap() = Some(adapter.clone());
    Arc::new(FakeHandle {
      adapter,
      shared: self.shared.clone(),
      partition,
    })
  }
}

struct FakeHandle {
  adapter: Arc<FakeAdapter>,
  shared: Arc<FakeHostState>,
  partition: Option<String>,
}

impl RuntimeHandle for FakeHandle {
  fn adapter(&self) -> Arc<dyn InteractionAdapter> {
    self.adapter.clone()
  }

  fn verify_resident_session<'a>(
    &'a self,
    target: &'a SessionTarget,
  ) -> AdapterFuture<'a, Result<(), InteractionError>> {
    Box::pin(async move {
      assert_eq!(target.runtime_id, self.adapter.descriptor.runtime_id);
      assert_eq!(target.instance_id, self.adapter.descriptor.instance_id);
      assert!(target.session_id.is_some());
      self.adapter.residency_checks.fetch_add(1, Ordering::SeqCst);
      let wait = self.adapter.residency_wait.lock().unwrap().take();
      if let Some(wait) = wait {
        wait.await.unwrap();
      }
      self.adapter.residency_error.lock().unwrap().clone().map_or(Ok(()), Err)
    })
  }

  fn reconcile_recovered_session<'a>(
    &'a self,
    binding: &'a SessionBinding,
  ) -> AdapterFuture<'a, Result<(), InteractionError>> {
    Box::pin(async move {
      self
        .shared
        .reconciliations
        .lock()
        .unwrap()
        .push((binding.session_key.clone(), binding.target.clone()));
      self
        .shared
        .reconciliation_error
        .lock()
        .unwrap()
        .clone()
        .map_or(Ok(()), Err)
    })
  }

  fn bind_native<'a>(&'a self, _id: &'a str) -> AdapterFuture<'a, Result<(), String>> {
    Box::pin(async {
      self.adapter.resumes.fetch_add(1, Ordering::SeqCst);
      Ok(())
    })
  }

  fn bind_history<'a>(&'a self, key: &'a str, id: &'a str) -> AdapterFuture<'a, Result<(), HistoryActivationError>> {
    Box::pin(async move {
      if self.shared.session_partitions.lock().unwrap().get(key) != self.partition.as_ref() {
        return Err(HistoryActivationError::NotActivated(
          "Saved launch partition does not match".into(),
        ));
      }
      self.bind_native(id).await.map_err(HistoryActivationError::from)
    })
  }

  fn create_native<'a>(
    &'a self,
    request: &'a CreateNativeSessionRequest,
  ) -> AdapterFuture<'a, Result<NativeSessionDescriptor, NativeCreationError>> {
    Box::pin(async move {
      let requested = request
        .provider_options
        .as_ref()
        .map(ProviderCreationOptions::decode::<String>)
        .transpose()?;
      assert_eq!(requested, self.partition);
      if self.adapter.refuse_create.load(Ordering::SeqCst) {
        let wait = self.adapter.create_refusal_wait.lock().unwrap().take();
        if let Some(wait) = wait {
          wait.await.unwrap();
        }
        return Err(NativeCreationError::NotDispatched(InteractionError::unsupported(
          "The selected configuration cannot be used for native creation",
        )));
      }
      self.adapter.creates.fetch_add(1, Ordering::SeqCst);
      self.adapter.created_models.lock().unwrap().push(request.model.clone());
      if self.adapter.uncertain_create.load(Ordering::SeqCst) {
        return Err(InteractionError::uncertain("Native create acknowledgement was lost").into());
      }
      Ok(NativeSessionDescriptor {
        native_id: request
          .native_id
          .clone()
          .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
        working_directory: request.working_directory.clone(),
        history_path: None,
      })
    })
  }
}

struct FakeAdapter {
  descriptor: RuntimeDescriptor,
  events: broadcast::Sender<RuntimeEvent>,
  coordinator_events: Mutex<Option<broadcast::Receiver<RuntimeEvent>>>,
  residency_checks: AtomicUsize,
  residency_wait: Mutex<Option<oneshot::Receiver<()>>>,
  residency_error: Mutex<Option<InteractionError>>,
  creates: AtomicUsize,
  created_models: Mutex<Vec<Option<ModelIdentity>>>,
  model_queries: AtomicUsize,
  model_wait: Mutex<Option<oneshot::Receiver<()>>>,
  mcp_queries: AtomicUsize,
  mcp_wait: Mutex<Option<oneshot::Receiver<()>>>,
  codex_mcp_error: Mutex<Option<InteractionError>>,
  fail_models: AtomicBool,
  fail_close: AtomicBool,
  close_wait: Mutex<Option<oneshot::Receiver<()>>>,
  refuse_create: AtomicBool,
  create_refusal_wait: Mutex<Option<oneshot::Receiver<()>>>,
  uncertain_create: AtomicBool,
  unavailable_state: AtomicBool,
  baseline_reads: Mutex<Vec<InteractionRequest>>,
  baseline_wait: Mutex<Option<(Operation, oneshot::Receiver<()>)>>,
  app_tool_calls: Mutex<BTreeMap<String, AppToolCall>>,
  app_tool_roster_wait: Mutex<Option<oneshot::Receiver<()>>>,
  resumes: AtomicUsize,
  sends: AtomicUsize,
  closes: AtomicUsize,
}

impl InteractionAdapter for FakeAdapter {
  fn descriptor(&self) -> RuntimeDescriptor {
    self.descriptor.clone()
  }

  fn pending_app_tool_calls<'a>(
    &'a self,
    target: &'a SessionTarget,
  ) -> AdapterFuture<'a, Result<Vec<AppToolCall>, InteractionError>> {
    Box::pin(async move {
      assert_eq!(target.instance_id, self.descriptor.instance_id);
      let native_id = target.session_id.as_deref().unwrap();
      let call = self.app_tool_calls.lock().unwrap().get(native_id).cloned();
      let wait = self.app_tool_roster_wait.lock().unwrap().take();
      if let Some(wait) = wait {
        wait.await.unwrap();
      }
      Ok(call.into_iter().collect())
    })
  }

  fn respond_to_app_tool_call<'a>(
    &'a self,
    target: &'a SessionTarget,
    call_id: &'a str,
    _request_id: &'a str,
    _result: &'a AppToolResult,
  ) -> AdapterFuture<'a, Result<AppToolReceiptStatus, InteractionError>> {
    Box::pin(async move {
      assert_eq!(target.instance_id, self.descriptor.instance_id);
      let native_id = target.session_id.as_deref().unwrap();
      let mut calls = self.app_tool_calls.lock().unwrap();
      if !calls.get(native_id).is_some_and(|call| call.id == call_id) {
        return Err(InteractionError::new(
          ErrorKind::StaleTarget,
          "The fixture call is no longer pending",
        ));
      }
      calls.remove(native_id);
      Ok(AppToolReceiptStatus::Sent)
    })
  }

  fn execute(&self, request: InteractionRequest) -> AdapterFuture<'_, Result<Reply, InteractionError>> {
    Box::pin(async move {
      if matches!(request.command, Command::State | Command::PendingInteractions) {
        self.baseline_reads.lock().unwrap().push(request.clone());
        let wait = {
          let mut wait = self.baseline_wait.lock().unwrap();
          if wait
            .as_ref()
            .is_some_and(|(operation, _)| *operation == request.command.operation())
          {
            wait.take()
          } else {
            None
          }
        };
        if let Some((_, wait)) = wait {
          let _ = wait.await;
        }
      }
      if matches!(request.command, Command::State) && self.unavailable_state.load(Ordering::SeqCst) {
        return Err(InteractionError::unavailable("Native state recovery failed"));
      }
      Ok(match request.command {
        Command::Metadata => Reply::Metadata(Metadata::default()),
        Command::Models => {
          assert!(
            request.target.session_id.is_none(),
            "draft catalogs must never bind a native session"
          );
          self.model_queries.fetch_add(1, Ordering::SeqCst);
          let wait = self.model_wait.lock().unwrap().take();
          if let Some(wait) = wait {
            wait.await.unwrap();
          }
          if self.fail_models.load(Ordering::SeqCst) {
            return Err(InteractionError::unavailable("Catalog unavailable"));
          }
          Reply::Models(vec![ModelChoice {
            model: test_model(),
            supports_images: true,
          }])
        }
        Command::State => Reply::State(SessionState {
          session_id: request.target.session_id,
          status: ExecutionState::Idle,
          model: None,
          pending_inputs: Some(0),
          revision: None,
        }),
        Command::PendingInteractions => Reply::Interactions(Vec::new()),
        Command::Message { .. } => {
          self.sends.fetch_add(1, Ordering::SeqCst);
          Reply::Admission(InputReceipt {
            disposition: InputDisposition::Accepted,
            model: None,
            model_ignored: false,
            native_id: None,
          })
        }
        _ => Reply::Acknowledged,
      })
    })
  }

  fn runtime_mcp_status<'a>(
    &'a self,
    target: &'a RuntimeTarget,
  ) -> AdapterFuture<'a, Result<RuntimeMcpStatus, InteractionError>> {
    Box::pin(async move {
      assert!(target.matches(&self.descriptor));
      self.mcp_queries.fetch_add(1, Ordering::SeqCst);
      let wait = self.mcp_wait.lock().unwrap().take();
      if let Some(wait) = wait {
        wait.await.unwrap();
      }
      Ok(RuntimeMcpStatus {
        servers: vec![RuntimeMcpServerStatus {
          name: "reference".into(),
          state: McpServerState::Ready,
        }],
      })
    })
  }

  fn codex_mcp_server_status<'a>(
    &'a self,
    target: &'a SessionTarget,
    server_name: &'a str,
  ) -> AdapterFuture<'a, Result<CodexMcpServerState, InteractionError>> {
    Box::pin(async move {
      assert_eq!(self.descriptor.provider, Provider::Codex);
      assert_eq!(target.runtime_id, self.descriptor.runtime_id);
      assert_eq!(target.instance_id, self.descriptor.instance_id);
      assert_eq!(target.session_id.as_deref(), Some("native-id"));
      assert_eq!(server_name, "reference");
      self.mcp_queries.fetch_add(1, Ordering::SeqCst);
      let wait = self.mcp_wait.lock().unwrap().take();
      if let Some(wait) = wait {
        wait.await.unwrap();
      }
      self
        .codex_mcp_error
        .lock()
        .unwrap()
        .clone()
        .map_or(Ok(CodexMcpServerState::Connected), Err)
    })
  }

  fn subscribe(&self) -> broadcast::Receiver<RuntimeEvent> {
    self
      .coordinator_events
      .lock()
      .unwrap()
      .take()
      .unwrap_or_else(|| self.events.subscribe())
  }

  fn close(&self) -> AdapterFuture<'_, Result<(), InteractionError>> {
    Box::pin(async {
      self.closes.fetch_add(1, Ordering::SeqCst);
      let wait = self.close_wait.lock().unwrap().take();
      if let Some(wait) = wait {
        let _ = wait.await;
      }
      if self.fail_close.load(Ordering::SeqCst) {
        return Err(InteractionError::unavailable("Cleanup not confirmed"));
      }
      Ok(())
    })
  }
}

fn fixture() -> (RuntimeCoordinator<FakeHost>, Arc<FakeHostState>) {
  let shared = Arc::new(FakeHostState {
    coordinator_events: Mutex::new(None),
    detach_on_disconnect: AtomicBool::new(false),
    opens: AtomicUsize::new(0),
    selections: AtomicUsize::new(0),
    profile_override: Mutex::new(None),
    fail_close: AtomicBool::new(false),
    adapter: Mutex::new(None),
    open_wait: Mutex::new(None),
    open_started: Notify::new(),
    session_partitions: Mutex::new(BTreeMap::new()),
    fail_partition_start: AtomicBool::new(false),
    wrong_partition_descriptor: AtomicBool::new(false),
    reject_session_input: AtomicBool::new(false),
    reconciliations: Mutex::new(Vec::new()),
    reconciliation_error: Mutex::new(None),
  });
  let host = FakeHost {
    profile: ProfileDescriptor {
      profile_id: uuid::Uuid::new_v4().to_string(),
      revision: 1,
      name: "Scripted runtime".into(),
      provider: Provider::Codex,
      ownership: Ownership::Attached,
    },
    shared: shared.clone(),
  };
  let runtime = RuntimeCoordinator::new(host, InteractionService::default(), None, SessionOwnership::new(None));
  (runtime, shared)
}

fn partition_fixture(leases: Option<PathBuf>) -> (RuntimeCoordinator<FakeHost>, Arc<FakeHostState>) {
  let (mut runtime, shared) = fixture();
  let inner = Arc::get_mut(&mut runtime.0).unwrap();
  inner.host.profile.provider = Provider::Grok;
  inner.host.profile.ownership = Ownership::Managed;
  inner.lease_directory = leases;
  (runtime, shared)
}

fn start_request(profile: &ProfileDescriptor) -> StartRuntimeRequest {
  StartRuntimeRequest {
    request_id: uuid::Uuid::new_v4().to_string(),
    profile_id: profile.profile_id.clone(),
    expected_revision: profile.revision,
  }
}

async fn close_exact(runtime: &RuntimeCoordinator<FakeHost>, target: &SessionTarget) {
  assert!(
    runtime
      .close(CloseRuntimeRequest {
        request_id: uuid::Uuid::new_v4().to_string(),
        runtime_id: target.runtime_id.clone(),
        expected_instance_id: target.instance_id.clone(),
      })
      .await
      .unwrap()
      .closed
  );
}

async fn create_scoped(
  runtime: &RuntimeCoordinator<FakeHost>,
  partition: &str,
) -> Result<CreatedNativeSession, InteractionError> {
  runtime
    .create_native_with_options(
      Provider::Grok,
      None,
      CreateNativeSessionRequest {
        working_directory: std::env::temp_dir(),
        native_id: None,
        model: None,
        initial_mcp_servers: vec![],
        provider_options: Some(ProviderCreationOptions::encode(&partition).unwrap()),
        requires_per_input_tool_visibility: false,
      },
    )
    .await
}

#[tokio::test]
async fn native_create_reuses_only_the_exact_partition_and_revision() {
  let (runtime, shared) = partition_fixture(None);
  let first = create_scoped(&runtime, "private plugin prompt A").await.unwrap();
  let same = create_scoped(&runtime, "private plugin prompt A").await.unwrap();
  let other = create_scoped(&runtime, "private plugin prompt B").await.unwrap();
  assert_eq!(first.target.runtime_id, same.target.runtime_id);
  assert_eq!(first.target.instance_id, same.target.instance_id);
  assert_ne!(first.target.session_id, same.target.session_id);
  assert_ne!(first.target.runtime_id, other.target.runtime_id);

  // Profile-level metadata takes an unpartitioned temporary runtime, even
  // while isolated runtimes for that profile are already connected.
  let mut start = start_request(&runtime.0.host.profile);
  let base_id = format!("rpc:{}", start.profile_id);
  runtime
    .creation_models(Provider::Grok, std::env::temp_dir(), None)
    .await
    .unwrap();
  let probe = shared.adapter.lock().unwrap().clone().unwrap();
  assert_eq!(probe.descriptor.runtime_id, base_id);
  assert_eq!(probe.closes.load(Ordering::SeqCst), 1);
  assert_eq!(runtime.inventory().runtimes.len(), 2);

  let plain = runtime.start(start.clone()).await.unwrap();
  assert_eq!(plain.runtime_id, base_id);
  assert_eq!(shared.opens.load(Ordering::SeqCst), 4);
  assert_eq!(first.target.runtime_id.len(), base_id.len() + 65);
  assert!(first.target.runtime_id.starts_with(&format!("{base_id}:")));
  assert!(
    !serde_json::to_string(&runtime.inventory())
      .unwrap()
      .contains("private plugin prompt")
  );

  let mut new_profile = runtime.0.host.profile.clone();
  new_profile.revision += 1;
  *shared.profile_override.lock().unwrap() = Some(new_profile);
  let changed = create_scoped(&runtime, "private plugin prompt A").await.unwrap();
  assert_ne!(first.target.runtime_id, changed.target.runtime_id);
  start.request_id = uuid::Uuid::new_v4().to_string();
  start.expected_revision += 1;
  assert!(runtime.start(start).await.is_err());
  runtime.shutdown().await;
}

#[tokio::test]
async fn saved_partition_is_required_for_exact_native_history_and_cold_resume() {
  let (runtime, shared) = partition_fixture(None);
  let plain = runtime.start(start_request(&runtime.0.host.profile)).await.unwrap();
  let cwd = std::env::temp_dir();
  let key = "verified-history";
  let native = "native-history";
  shared.session_partitions.lock().unwrap().insert(key.into(), "A".into());
  let wrong = runtime
    .bind(
      uuid::Uuid::new_v4().to_string(),
      key.into(),
      plain.profile_id.clone(),
      plain.instance_id,
      native.into(),
      Provider::Grok,
    )
    .await
    .unwrap_err();
  assert_eq!(wrong, "Saved launch partition does not match");
  let attach = || async {
    runtime
      .ensure_session(&uuid::Uuid::new_v4().to_string(), key, Provider::Grok, native, &cwd)
      .await
  };
  let first = attach().await.unwrap();
  assert_ne!(first.target.runtime_id, plain.runtime_id);
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  assert_eq!(adapter.resumes.load(Ordering::SeqCst), 1);
  assert!(
    runtime
      .release_binding(key)
      .await
      .unwrap_err()
      .contains("Close the isolated runtime")
  );

  shared.session_partitions.lock().unwrap().insert(key.into(), "B".into());
  assert_eq!(attach().await.unwrap().target, first.target);
  adapter
    .events
    .send(RuntimeEvent {
      runtime_id: first.target.runtime_id.clone(),
      instance_id: first.target.instance_id.clone(),
      session_id: None,
      sequence: 1,
      kind: RuntimeEventKind::Disconnected {
        reason: "scripted".into(),
      },
    })
    .unwrap();
  wait_until(|| runtime.binding(key).is_none()).await;
  assert!(
    attach()
      .await
      .unwrap_err()
      .contains("already has another runtime owner")
  );
  assert_eq!(shared.opens.load(Ordering::SeqCst), 2);
  close_exact(&runtime, &first.target).await;
  let renewed = attach().await.unwrap();
  assert_eq!(renewed.target.session_id, first.target.session_id);
  assert_ne!(renewed.target.runtime_id, first.target.runtime_id);
  assert_ne!(renewed.target.instance_id, first.target.instance_id);
  assert!(runtime.0.interactions.snapshot(&plain.runtime_id).is_some());
  runtime.shutdown().await;
}

#[tokio::test]
async fn partition_ownership_is_shared_until_the_last_slot_closes() {
  let dir = tempfile::tempdir().unwrap();
  let leases = dir.path().join("runtime-locks");
  let (runtime, shared) = partition_fixture(Some(leases.clone()));
  let profile = runtime.0.host.profile.clone();
  let other_host = RuntimeCoordinator::new(
    FakeHost {
      profile: profile.clone(),
      shared,
    },
    InteractionService::default(),
    Some(leases),
    SessionOwnership::new(None),
  );
  let first = create_scoped(&runtime, "A").await.unwrap();
  let second = create_scoped(&runtime, "B").await.unwrap();
  assert!(other_host.start(start_request(&profile)).await.is_err());
  close_exact(&runtime, &first.target).await;
  assert!(other_host.start(start_request(&profile)).await.is_err());
  assert!(
    runtime
      .with_inactive_profile(profile.profile_id.clone(), || Ok(()))
      .await
      .is_err()
  );
  close_exact(&runtime, &second.target).await;
  runtime
    .with_inactive_profile(profile.profile_id.clone(), || Ok(()))
    .await
    .unwrap();
  other_host.start(start_request(&profile)).await.unwrap();
  other_host.shutdown().await;
}

#[tokio::test]
async fn partition_cleanup_and_descriptor_mismatch_preserve_the_exact_slot() {
  let (runtime, shared) = partition_fixture(None);
  let profile = runtime.0.host.profile.clone();
  let plain = runtime.start(start_request(&profile)).await.unwrap();
  shared.wrong_partition_descriptor.store(true, Ordering::SeqCst);
  assert!(
    create_scoped(&runtime, "A")
      .await
      .unwrap_err()
      .message
      .contains("different identity")
  );
  assert_eq!(runtime.inventory().runtimes.len(), 1);
  let wrong = shared.adapter.lock().unwrap().clone().unwrap();
  assert_eq!(wrong.closes.load(Ordering::SeqCst), 1);
  assert_eq!(wrong.creates.load(Ordering::SeqCst), 0);

  shared.fail_partition_start.store(true, Ordering::SeqCst);
  assert!(
    create_scoped(&runtime, "A")
      .await
      .unwrap_err()
      .message
      .contains("cleanup was not confirmed")
  );
  let ledger = runtime.inventory().runtimes;
  assert_eq!(ledger.len(), 2);
  let failed = ledger
    .iter()
    .find(|runtime| runtime.status == "cleanup_failed")
    .unwrap();
  assert_ne!(failed.runtime_id, plain.runtime_id);
  assert!(failed.runtime_id.starts_with(&format!("{}:", plain.runtime_id)));
  assert_eq!(runtime.0.interactions.snapshots().len(), 1);
  close_exact(
    &runtime,
    &SessionTarget {
      runtime_id: plain.runtime_id,
      instance_id: plain.instance_id,
      session_id: None,
    },
  )
  .await;
  assert!(runtime.start(start_request(&profile)).await.is_err());
  assert!(create_scoped(&runtime, "B").await.is_err());
  assert!(
    runtime
      .with_inactive_profile(profile.profile_id.clone(), || Ok(()))
      .await
      .is_err()
  );
  assert_eq!(runtime.inventory().runtimes.len(), 1);
  runtime.shutdown().await;
}

async fn wait_until(mut condition: impl FnMut() -> bool) {
  tokio::time::timeout(std::time::Duration::from_secs(2), async {
    while !condition() {
      tokio::task::yield_now().await;
    }
  })
  .await
  .unwrap();
}

async fn advance_baseline_cache(runtime: &RuntimeCoordinator<FakeHost>, adapter: &FakeAdapter, native_id: &str) {
  let runtime_id = &adapter.descriptor.runtime_id;
  adapter
    .events
    .send(RuntimeEvent {
      runtime_id: runtime_id.clone(),
      instance_id: adapter.descriptor.instance_id.clone(),
      session_id: Some(native_id.into()),
      sequence: 1,
      kind: RuntimeEventKind::State(SessionState {
        session_id: Some(native_id.into()),
        status: ExecutionState::Idle,
        model: None,
        pending_inputs: Some(0),
        revision: None,
      }),
    })
    .unwrap();
  wait_until(|| {
    runtime
      .0
      .interactions
      .snapshot(runtime_id)
      .is_some_and(|snapshot| snapshot.last_sequence == Some(1))
  })
  .await;
}

#[tokio::test]
async fn bind_retries_racing_baseline_reads_without_repeating_native_activation() {
  for operation in [Operation::State, Operation::PendingInteractions] {
    let (runtime, shared) = fixture();
    let info = runtime
      .start(StartRuntimeRequest {
        request_id: uuid::Uuid::new_v4().to_string(),
        profile_id: runtime.0.host.profile.profile_id.clone(),
        expected_revision: 1,
      })
      .await
      .unwrap();
    let adapter = shared.adapter.lock().unwrap().clone().unwrap();
    let (release, wait) = oneshot::channel();
    *adapter.baseline_wait.lock().unwrap() = Some((operation, wait));
    let bind = tokio::spawn({
      let runtime = runtime.clone();
      let info = info.clone();
      async move {
        runtime
          .bind(
            uuid::Uuid::new_v4().to_string(),
            "read-race".into(),
            info.profile_id,
            info.instance_id,
            "native-id".into(),
            Provider::Codex,
          )
          .await
      }
    });
    wait_until(|| {
      adapter
        .baseline_reads
        .lock()
        .unwrap()
        .iter()
        .any(|request| request.command.operation() == operation)
    })
    .await;
    // Force the native event to win the first read before allowing its reply.
    advance_baseline_cache(&runtime, &adapter, "native-id").await;
    release.send(()).unwrap();
    let binding = bind.await.unwrap().unwrap();
    let snapshot = runtime.binding_snapshot("read-race").unwrap();
    assert_eq!(binding.target.instance_id, info.instance_id);
    assert!(snapshot.connected);
    assert!(!snapshot.recovery_required);
    assert_eq!(adapter.resumes.load(Ordering::SeqCst), 1);
    assert_eq!(adapter.sends.load(Ordering::SeqCst), 0);
    let reads = adapter.baseline_reads.lock().unwrap().clone();
    let repeated = reads
      .iter()
      .filter(|request| request.command.operation() == operation)
      .collect::<Vec<_>>();
    assert_eq!(repeated.len(), 2);
    assert_ne!(repeated[0].request_id, repeated[1].request_id);
    assert_eq!(reads.len(), 3);
    runtime.shutdown().await;
  }
}

#[tokio::test]
async fn bind_unavailable_baseline_retries_are_bounded_and_require_a_connected_instance() {
  for connected in [false, true] {
    let (runtime, shared) = fixture();
    let info = runtime
      .start(StartRuntimeRequest {
        request_id: uuid::Uuid::new_v4().to_string(),
        profile_id: runtime.0.host.profile.profile_id.clone(),
        expected_revision: 1,
      })
      .await
      .unwrap();
    let adapter = shared.adapter.lock().unwrap().clone().unwrap();
    if connected {
      advance_baseline_cache(&runtime, &adapter, "native-id").await;
    }
    adapter.unavailable_state.store(true, Ordering::SeqCst);
    let error = runtime
      .bind(
        uuid::Uuid::new_v4().to_string(),
        "unavailable-baseline".into(),
        info.profile_id,
        info.instance_id,
        "native-id".into(),
        Provider::Codex,
      )
      .await
      .unwrap_err();
    assert_eq!(error, "Could not recover live session state");
    assert!(runtime.binding("unavailable-baseline").is_none());
    assert_eq!(
      adapter.baseline_reads.lock().unwrap().len(),
      if connected { 3 } else { 1 }
    );
    assert_eq!(adapter.resumes.load(Ordering::SeqCst), 1);
    assert_eq!(adapter.sends.load(Ordering::SeqCst), 0);
    runtime.shutdown().await;
  }
}

#[tokio::test]
async fn creation_retries_a_racing_baseline_without_repeating_creation_or_input() {
  for operation in [Operation::State, Operation::PendingInteractions] {
    let (runtime, shared) = fixture();
    let native_id = "created-read-race";
    let created = runtime
      .create_native(
        Provider::Codex,
        std::env::temp_dir(),
        None,
        Some(native_id.into()),
        None,
      )
      .await
      .unwrap();
    let adapter = shared.adapter.lock().unwrap().clone().unwrap();
    let (release, wait) = oneshot::channel();
    *adapter.baseline_wait.lock().unwrap() = Some((operation, wait));
    let sending = tokio::spawn({
      let runtime = runtime.clone();
      let created = created.clone();
      async move {
        runtime
          .execute_created(&created, uuid::Uuid::new_v4().to_string(), first_prompt())
          .await
      }
    });
    wait_until(|| {
      adapter
        .baseline_reads
        .lock()
        .unwrap()
        .iter()
        .any(|request| request.command.operation() == operation)
    })
    .await;
    advance_baseline_cache(&runtime, &adapter, native_id).await;
    assert_eq!(adapter.sends.load(Ordering::SeqCst), 0);
    release.send(()).unwrap();
    assert!(matches!(sending.await.unwrap().unwrap(), Reply::Admission(_)));
    {
      let reads = adapter.baseline_reads.lock().unwrap();
      assert_eq!(reads.len(), 3);
      assert!(reads.iter().all(|request| request.target == created.target));
      let repeated = reads.iter().filter(|request| request.command.operation() == operation);
      assert_eq!(repeated.count(), 2);
    }
    let binding = runtime
      .adopt_created(&created, "verified-read-race".into())
      .await
      .unwrap();
    assert_eq!(binding.target, created.target);
    assert_eq!(adapter.baseline_reads.lock().unwrap().len(), 5);
    assert_eq!(adapter.creates.load(Ordering::SeqCst), 1);
    assert_eq!(adapter.resumes.load(Ordering::SeqCst), 0);
    assert_eq!(adapter.sends.load(Ordering::SeqCst), 1);
    runtime.shutdown().await;
  }
}

#[tokio::test]
async fn creation_returns_the_terminal_baseline_error_without_sending() {
  let (runtime, shared) = fixture();
  let native_id = "created-unavailable-baseline";
  let created = runtime
    .create_native(
      Provider::Codex,
      std::env::temp_dir(),
      None,
      Some(native_id.into()),
      None,
    )
    .await
    .unwrap();
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  advance_baseline_cache(&runtime, &adapter, native_id).await;
  adapter.unavailable_state.store(true, Ordering::SeqCst);
  let error = runtime
    .execute_created(&created, uuid::Uuid::new_v4().to_string(), first_prompt())
    .await
    .unwrap_err();
  assert_eq!(error.kind, ErrorKind::Unavailable);
  assert_eq!(error.message, "Native state recovery failed");
  assert_eq!(adapter.baseline_reads.lock().unwrap().len(), 3);
  assert_eq!(adapter.creates.load(Ordering::SeqCst), 1);
  assert_eq!(adapter.resumes.load(Ordering::SeqCst), 0);
  assert_eq!(adapter.sends.load(Ordering::SeqCst), 0);
  runtime.shutdown().await;
}

fn first_prompt() -> Command {
  Command::Message {
    input: MessageInput {
      text: "first prompt".into(),
      ..Default::default()
    },
    delivery: DeliveryMode::StartOrSteer,
  }
}

#[tokio::test]
async fn passive_inspection_concurrent_activation_and_idle_release_are_shared() {
  let (runtime, shared) = fixture();
  assert!(runtime.inventory().runtimes.is_empty());
  assert!(runtime.binding_snapshot("opaque-key").is_none());
  assert_eq!(shared.opens.load(Ordering::SeqCst), 0);
  let first_id = uuid::Uuid::new_v4().to_string();
  let second_id = uuid::Uuid::new_v4().to_string();
  let cwd = std::env::temp_dir();
  let (first, second) = tokio::join!(
    runtime.ensure_session(&first_id, "opaque-key", Provider::Codex, "native-id", &cwd),
    runtime.ensure_session(&second_id, "opaque-key", Provider::Codex, "native-id", &cwd),
  );
  let binding = first.unwrap();
  assert_eq!(binding.target, second.unwrap().target);
  assert_eq!(shared.opens.load(Ordering::SeqCst), 1);
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  assert_eq!(adapter.resumes.load(Ordering::SeqCst), 1);
  let request_id = uuid::Uuid::new_v4().to_string();
  let command = Command::Message {
    input: MessageInput {
      text: "one delivery".into(),
      ..Default::default()
    },
    delivery: DeliveryMode::StartOrSteer,
  };
  runtime
    .execute_binding(&binding, request_id.clone(), command.clone())
    .await
    .unwrap();
  runtime.execute_binding(&binding, request_id, command).await.unwrap();
  assert_eq!(adapter.sends.load(Ordering::SeqCst), 1);
  runtime.release_binding("opaque-key").await.unwrap();
  assert!(runtime.binding_snapshot("opaque-key").is_none());
  assert!(
    runtime
      .0
      .session_ownership
      .as_ref()
      .unwrap()
      .acquire(Provider::Codex, "native-id")
      .is_ok()
  );
  assert_eq!(
    runtime
      .execute_binding(&binding, uuid::Uuid::new_v4().to_string(), Command::State)
      .await
      .unwrap_err()
      .kind,
    ErrorKind::StaleTarget
  );
  runtime.shutdown().await;
}

#[tokio::test]
async fn cancelled_start_is_owned_until_shutdown_finishes_its_cleanup() {
  let (runtime, shared) = fixture();
  let (release, wait) = oneshot::channel();
  *shared.open_wait.lock().unwrap() = Some(wait);
  let request = StartRuntimeRequest {
    request_id: uuid::Uuid::new_v4().to_string(),
    profile_id: runtime.0.host.profile.profile_id.clone(),
    expected_revision: 1,
  };
  let starting = {
    let runtime = runtime.clone();
    let request = request.clone();
    tokio::spawn(async move { runtime.start(request).await })
  };
  shared.open_started.notified().await;
  starting.abort();
  let shutdown = {
    let runtime = runtime.clone();
    tokio::spawn(async move { runtime.shutdown().await })
  };
  wait_until(|| runtime.is_stopping()).await;
  assert!(!shutdown.is_finished());
  release.send(()).unwrap();
  shutdown.await.unwrap();
  assert_eq!(shared.opens.load(Ordering::SeqCst), 1);
  assert_eq!(
    shared
      .adapter
      .lock()
      .unwrap()
      .as_ref()
      .unwrap()
      .closes
      .load(Ordering::SeqCst),
    1
  );
  assert!(runtime.inventory().runtimes.is_empty());
  assert!(runtime.start(request).await.is_err());
  assert_eq!(shared.opens.load(Ordering::SeqCst), 1);
}

async fn attach_fixture(runtime: &RuntimeCoordinator<FakeHost>, id: &str) -> Result<SessionBinding, String> {
  runtime
    .ensure_session(
      &uuid::Uuid::new_v4().to_string(),
      &format!("key-{id}"),
      Provider::Codex,
      id,
      &std::env::temp_dir(),
    )
    .await
}

fn disconnect_fixture(adapter: &FakeAdapter) {
  adapter
    .events
    .send(RuntimeEvent {
      runtime_id: adapter.descriptor.runtime_id.clone(),
      instance_id: adapter.descriptor.instance_id.clone(),
      session_id: None,
      sequence: 1,
      kind: RuntimeEventKind::Disconnected {
        reason: "scripted".into(),
      },
    })
    .unwrap();
}

#[tokio::test]
async fn disconnected_shared_client_releases_all_its_bindings_without_starting_a_replacement() {
  let (runtime, shared) = fixture();
  shared.detach_on_disconnect.store(true, Ordering::SeqCst);
  let first = attach_fixture(&runtime, "first").await.unwrap();
  let sibling = attach_fixture(&runtime, "second").await.unwrap();
  assert_eq!(first.target.instance_id, sibling.target.instance_id);
  let old = shared.adapter.lock().unwrap().clone().unwrap();
  disconnect_fixture(&old);
  wait_until(|| runtime.inventory().runtimes.is_empty()).await;
  assert_eq!(old.closes.load(Ordering::SeqCst), 1);
  assert!(runtime.0.interactions.snapshot(&first.target.runtime_id).is_none());
  for id in ["first", "second"] {
    assert!(runtime.native_bindings(Provider::Codex, id).unwrap().is_empty());
    assert!(
      runtime
        .0
        .session_ownership
        .as_ref()
        .unwrap()
        .acquire(Provider::Codex, id)
        .is_ok()
    );
  }
  assert_eq!(shared.opens.load(Ordering::SeqCst), 1);
  let next = attach_fixture(&runtime, "first").await.unwrap();
  assert_eq!(first.target.runtime_id, next.target.runtime_id);
  assert_ne!(first.target.instance_id, next.target.instance_id);
  assert_eq!(
    runtime.check_binding(&first, None).unwrap_err().kind,
    ErrorKind::StaleTarget
  );
  assert!(runtime.binding(&sibling.session_key).is_none());
  assert_eq!(shared.opens.load(Ordering::SeqCst), 2);
  assert_eq!(
    shared
      .adapter
      .lock()
      .unwrap()
      .as_ref()
      .unwrap()
      .resumes
      .load(Ordering::SeqCst),
    1
  );
  runtime.shutdown().await;
}

#[tokio::test]
async fn shared_client_preserves_suspended_ownership_until_the_event_stream_closes() {
  let (runtime, shared) = fixture();
  shared.detach_on_disconnect.store(true, Ordering::SeqCst);
  let (events, receiver) = broadcast::channel(1);
  *shared.coordinator_events.lock().unwrap() = Some(receiver);
  let binding = attach_fixture(&runtime, "one").await.unwrap();
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  for sequence in 1..=2 {
    events
      .send(RuntimeEvent {
        runtime_id: binding.target.runtime_id.clone(),
        instance_id: binding.target.instance_id.clone(),
        session_id: None,
        sequence,
        kind: RuntimeEventKind::Native(serde_json::Value::Null),
      })
      .unwrap();
  }
  wait_until(|| runtime.inventory().runtimes[0].status == "recovery_required").await;
  assert!(runtime.native_bindings(Provider::Codex, "one").is_err());
  assert_eq!(adapter.closes.load(Ordering::SeqCst), 0);
  drop(events);
  wait_until(|| runtime.inventory().runtimes.is_empty()).await;
  assert!(runtime.native_bindings(Provider::Codex, "one").unwrap().is_empty());
  assert_eq!(adapter.closes.load(Ordering::SeqCst), 1);
  runtime.shutdown().await;
}

#[tokio::test]
async fn fresh_actions_wait_for_the_disconnected_client_to_release_ownership() {
  let (runtime, shared) = fixture();
  shared.detach_on_disconnect.store(true, Ordering::SeqCst);
  let first = attach_fixture(&runtime, "one").await.unwrap();
  let old = shared.adapter.lock().unwrap().clone().unwrap();
  let (release, wait) = oneshot::channel();
  *old.close_wait.lock().unwrap() = Some(wait);
  disconnect_fixture(&old);
  wait_until(|| old.closes.load(Ordering::SeqCst) == 1).await;
  assert!(runtime.binding(&first.session_key).is_none());
  assert!(
    runtime
      .0
      .session_ownership
      .as_ref()
      .unwrap()
      .acquire(Provider::Codex, "one")
      .is_err()
  );

  let retry = attach_fixture(&runtime, "one");
  tokio::pin!(retry);
  tokio::select! {
    biased;
    result = &mut retry => panic!("raced with cleanup: {result:?}"),
    _ = tokio::task::yield_now() => {}
  }
  assert_eq!(shared.opens.load(Ordering::SeqCst), 1);
  release.send(()).unwrap();
  let (a, b) = tokio::join!(retry, attach_fixture(&runtime, "one"));
  let next = a.unwrap();
  assert_eq!(next.target, b.unwrap().target);
  assert_ne!(first.target.instance_id, next.target.instance_id);
  assert_eq!(shared.opens.load(Ordering::SeqCst), 2);
  assert_eq!(old.closes.load(Ordering::SeqCst), 1);
  runtime.shutdown().await;
}

#[tokio::test]
async fn explicit_start_can_finish_pending_detach_and_the_late_cleanup_cannot_close_its_replacement() {
  let (runtime, shared) = fixture();
  shared.detach_on_disconnect.store(true, Ordering::SeqCst);
  let first = attach_fixture(&runtime, "one").await.unwrap();
  let old = shared.adapter.lock().unwrap().clone().unwrap();
  // Queue an explicit action ahead of the disconnect task on the same gate.
  let profile = &runtime.0.host.profile;
  let gate = runtime.gate(&profile.profile_id);
  let held = gate.lock().await;
  let start = runtime.start_inner(&profile.profile_id, profile.revision, None, None);
  tokio::pin!(start);
  tokio::select! {
    biased;
    result = &mut start => panic!("start bypassed the profile gate: {result:?}"),
    _ = tokio::task::yield_now() => {}
  }
  disconnect_fixture(&old);
  wait_until(|| runtime.binding(&first.session_key).is_none()).await;
  drop(held);
  let next = start.await.unwrap();
  wait_until(|| runtime.0.state.lock().unwrap().active_actions == 0).await;
  assert_ne!(first.target.instance_id, next.instance_id);
  assert_eq!(old.closes.load(Ordering::SeqCst), 1);
  assert_eq!(
    runtime.connected_provider(&next.runtime_id, &next.instance_id),
    Some(Provider::Codex)
  );
  assert_eq!(
    attach_fixture(&runtime, "one").await.unwrap().target.instance_id,
    next.instance_id
  );
  assert_eq!(shared.opens.load(Ordering::SeqCst), 2);
  runtime.shutdown().await;
}

#[tokio::test]
async fn shutdown_waits_for_automatic_detach_instead_of_closing_the_adapter_twice() {
  let (runtime, shared) = fixture();
  shared.detach_on_disconnect.store(true, Ordering::SeqCst);
  attach_fixture(&runtime, "one").await.unwrap();
  let old = shared.adapter.lock().unwrap().clone().unwrap();
  let (release, wait) = oneshot::channel();
  *old.close_wait.lock().unwrap() = Some(wait);
  disconnect_fixture(&old);
  wait_until(|| old.closes.load(Ordering::SeqCst) == 1).await;
  let shutdown = runtime.shutdown();
  tokio::pin!(shutdown);
  tokio::select! {
    biased;
    _ = &mut shutdown => panic!("shutdown skipped automatic detach"),
    _ = tokio::task::yield_now() => {}
  }
  release.send(()).unwrap();
  shutdown.await;
  assert_eq!(old.closes.load(Ordering::SeqCst), 1);
  assert!(runtime.inventory().runtimes.is_empty());
}

#[tokio::test]
async fn failed_auto_detach_retains_the_reservation_until_shutdown() {
  let (runtime, shared) = fixture();
  shared.detach_on_disconnect.store(true, Ordering::SeqCst);
  shared.fail_close.store(true, Ordering::SeqCst);
  attach_fixture(&runtime, "one").await.unwrap();
  let old = shared.adapter.lock().unwrap().clone().unwrap();
  disconnect_fixture(&old);
  wait_until(|| runtime.0.state.lock().unwrap().active_actions == 0 && old.closes.load(Ordering::SeqCst) == 1).await;
  assert!(
    attach_fixture(&runtime, "one")
      .await
      .unwrap_err()
      .contains("Cleanup was not confirmed")
  );
  assert!(runtime.start(start_request(&runtime.0.host.profile)).await.is_err());
  assert!(
    runtime
      .0
      .session_ownership
      .as_ref()
      .unwrap()
      .acquire(Provider::Codex, "one")
      .is_err()
  );
  assert_eq!(shared.opens.load(Ordering::SeqCst), 1);
  assert_eq!(old.closes.load(Ordering::SeqCst), 1);
  runtime.shutdown().await;
}

#[tokio::test]
async fn disconnected_native_owner_requires_its_exact_runtime_close() {
  let (runtime, shared) = fixture();
  assert!(
    runtime
      .native_bindings(Provider::Codex, "native-id")
      .unwrap()
      .is_empty()
  );
  let binding = runtime
    .ensure_session(
      &uuid::Uuid::new_v4().to_string(),
      "opaque-key",
      Provider::Codex,
      "native-id",
      &std::env::temp_dir(),
    )
    .await
    .unwrap();
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  assert_eq!(
    runtime.native_bindings(Provider::Codex, "native-id").unwrap()[0].target,
    binding.target
  );
  disconnect_fixture(&adapter);
  wait_until(|| runtime.inventory().runtimes[0].status == "disconnected").await;
  assert!(runtime.binding("opaque-key").is_none());
  assert!(runtime.native_bindings(Provider::Codex, "native-id").is_err());
  assert!(
    attach_fixture(&runtime, "native-id")
      .await
      .unwrap_err()
      .contains("RPC connection ended")
  );
  assert!(
    runtime
      .0
      .session_ownership
      .as_ref()
      .unwrap()
      .acquire(Provider::Codex, "native-id")
      .is_err()
  );
  assert!(
    runtime
      .close(CloseRuntimeRequest {
        request_id: uuid::Uuid::new_v4().to_string(),
        runtime_id: binding.target.runtime_id.clone(),
        expected_instance_id: "stale-instance".into(),
      })
      .await
      .is_err()
  );
  runtime
    .close(CloseRuntimeRequest {
      request_id: uuid::Uuid::new_v4().to_string(),
      runtime_id: binding.target.runtime_id,
      expected_instance_id: binding.target.instance_id,
    })
    .await
    .unwrap();
  assert!(
    runtime
      .native_bindings(Provider::Codex, "native-id")
      .unwrap()
      .is_empty()
  );
  assert!(
    runtime
      .0
      .session_ownership
      .as_ref()
      .unwrap()
      .acquire(Provider::Codex, "native-id")
      .is_ok()
  );
  runtime.shutdown().await;
}

#[tokio::test]
async fn unregistered_uncertain_cleanup_remains_visible_and_holds_profile_lease_until_shutdown() {
  let directory = tempfile::tempdir().unwrap();
  let lease_directory = directory.path().join("rpc-leases");
  let (mut first, shared) = fixture();
  Arc::get_mut(&mut first.0).unwrap().lease_directory = Some(lease_directory.clone());
  let profile = first.0.host.profile.clone();
  let second = RuntimeCoordinator::new(
    FakeHost {
      profile: profile.clone(),
      shared: shared.clone(),
    },
    InteractionService::default(),
    Some(lease_directory.clone()),
    SessionOwnership::new(None),
  );
  let mut request = StartRuntimeRequest {
    request_id: uuid::Uuid::new_v4().to_string(),
    profile_id: profile.profile_id.clone(),
    expected_revision: profile.revision,
  };
  let lease = RuntimeLease::acquire(&lease_directory.join(format!("{}.lock", profile.profile_id))).unwrap();
  // A concurrent fork inherits this same open-file description until exec.
  // Keep its deterministic equivalent alive across the owning host's shutdown.
  let inherited = lease.0.try_clone().unwrap();
  let handle = first
    .0
    .host
    .open(&format!("rpc:{}", profile.profile_id), &profile)
    .await
    .unwrap();
  first.retain_unconfirmed_start(
    &format!("rpc:{}", profile.profile_id),
    Some(handle),
    Some(Arc::new(lease)),
    &profile,
  );
  let info = first.inventory().runtimes[0].clone();
  assert_eq!(info.status, "cleanup_failed");
  assert!(info.last_error.is_some());
  assert!(first.0.interactions.snapshots().is_empty());
  assert!(first.start(request.clone()).await.is_err());
  assert!(
    first
      .close(CloseRuntimeRequest {
        request_id: uuid::Uuid::new_v4().to_string(),
        runtime_id: info.runtime_id,
        expected_instance_id: info.instance_id,
      })
      .await
      .is_err()
  );
  assert!(
    first
      .with_inactive_profile(profile.profile_id.clone(), || Ok(()))
      .await
      .is_err()
  );
  assert!(
    second
      .with_inactive_profile(profile.profile_id.clone(), || Ok(()))
      .await
      .is_err()
  );
  request.request_id = uuid::Uuid::new_v4().to_string();
  assert!(second.start(request.clone()).await.is_err());
  assert_eq!(shared.opens.load(Ordering::SeqCst), 1);
  assert_eq!(first.inventory().runtimes[0].status, "cleanup_failed");
  first.shutdown().await;
  assert!(first.inventory().runtimes.is_empty());
  request.request_id = uuid::Uuid::new_v4().to_string();
  second
    .start(request)
    .await
    .expect("shutdown must unlock its lease even while an inherited descriptor remains open");
  assert!(inherited.metadata().is_ok());
  assert_eq!(shared.opens.load(Ordering::SeqCst), 2);
  second.shutdown().await;
}

fn resolved_test_plan(runtime: &RuntimeCoordinator<FakeHost>) -> crate::runtime_plan::RuntimePlan {
  use crate::runtime_plan::{RuntimeConfigurationIdentity, RuntimePlan, RuntimeReuseScope, RuntimeStrategy};
  let profile = &runtime.0.host.profile;
  RuntimePlan {
    provider: profile.provider,
    configuration: RuntimeConfigurationIdentity {
      id: profile.profile_id.clone(),
      revision: profile.revision,
    },
    ownership: profile.ownership,
    reuse_scope: RuntimeReuseScope::Runtime,
    strategy: RuntimeStrategy::SharedRuntime,
    working_directory: std::env::temp_dir(),
  }
}

fn verified_test_session(plan: &crate::runtime_plan::RuntimePlan) -> crate::runtime_plan::VerifiedSessionDescriptor {
  crate::runtime_plan::VerifiedSessionDescriptor::from_verified_history(
    plan.provider,
    NativeSessionDescriptor {
      native_id: "planned-native-id".into(),
      working_directory: plan.working_directory.clone(),
      history_path: Some(std::env::temp_dir().join("host-verified-history.jsonl")),
    },
  )
  .unwrap()
}

#[tokio::test]
async fn planned_resume_pins_configuration_and_deduplicates_without_sending_input() {
  let (runtime, shared) = fixture();
  let plan = resolved_test_plan(&runtime);
  let descriptor = verified_test_session(&plan);
  let request_id = uuid::Uuid::new_v4().to_string();
  let second_id = uuid::Uuid::new_v4().to_string();
  let (first, concurrent) = tokio::join!(
    runtime.ensure_session_with_plan(&request_id, "planned-key", plan.clone(), descriptor.clone()),
    runtime.ensure_session_with_plan(&second_id, "planned-key", plan.clone(), descriptor.clone()),
  );
  let binding = first.unwrap();
  assert_eq!(binding.target, concurrent.unwrap().target);
  assert_eq!(
    runtime
      .ensure_session_with_plan(&request_id, "planned-key", plan.clone(), descriptor.clone())
      .await
      .unwrap()
      .target,
    binding.target
  );
  assert_eq!(
    shared.selections.load(Ordering::SeqCst),
    0,
    "a pinned plan must never resolve another default"
  );
  assert_eq!(shared.opens.load(Ordering::SeqCst), 1);
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  assert_eq!(adapter.resumes.load(Ordering::SeqCst), 1);
  assert_eq!(adapter.creates.load(Ordering::SeqCst), 0);
  assert_eq!(adapter.sends.load(Ordering::SeqCst), 0);
  let mut changed = plan.clone();
  changed.reuse_scope = crate::runtime_plan::RuntimeReuseScope::Project;
  assert!(
    runtime
      .ensure_session_with_plan(&request_id, "planned-key", changed, descriptor.clone())
      .await
      .is_err()
  );
  let mut changed = descriptor.native().clone();
  changed.history_path = Some(std::env::temp_dir().join("another-verified-history.jsonl"));
  let changed = crate::runtime_plan::VerifiedSessionDescriptor::from_verified_history(plan.provider, changed).unwrap();
  assert!(
    runtime
      .ensure_session_with_plan(&request_id, "planned-key", plan, changed)
      .await
      .is_err()
  );
  assert_eq!(adapter.resumes.load(Ordering::SeqCst), 1);
  runtime.shutdown().await;
}

#[tokio::test]
async fn planned_resume_rejects_stale_or_mismatched_configuration_before_opening() {
  let (runtime, shared) = fixture();
  let plan = resolved_test_plan(&runtime);
  let mut stale = plan.clone();
  stale.configuration.revision += 1;
  let mut provider = plan.clone();
  provider.provider = Provider::OpenCode;
  let mut ownership = plan.clone();
  ownership.ownership = Ownership::Managed;
  let mut worker = ownership.clone();
  worker.strategy = crate::runtime_plan::RuntimeStrategy::SessionWorker;
  worker.reuse_scope = crate::runtime_plan::RuntimeReuseScope::Session;
  for invalid in [stale, provider, ownership, worker] {
    let descriptor = verified_test_session(&invalid);
    assert!(
      runtime
        .ensure_session_with_plan(&uuid::Uuid::new_v4().to_string(), "key", invalid, descriptor)
        .await
        .is_err()
    );
  }
  let mut other_directory = plan.clone();
  other_directory.working_directory.push("another-project");
  assert!(
    runtime
      .ensure_session_with_plan(
        &uuid::Uuid::new_v4().to_string(),
        "key",
        plan,
        verified_test_session(&other_directory)
      )
      .await
      .is_err()
  );
  assert_eq!(shared.opens.load(Ordering::SeqCst), 0);
  assert_eq!(shared.selections.load(Ordering::SeqCst), 0);
  runtime.shutdown().await;
}

#[tokio::test]
async fn planned_resume_does_not_reuse_a_binding_from_another_configuration_or_revision() {
  let (runtime, shared) = fixture();
  let plan = resolved_test_plan(&runtime);
  let descriptor = verified_test_session(&plan);
  runtime
    .ensure_session_with_plan(
      &uuid::Uuid::new_v4().to_string(),
      "key",
      plan.clone(),
      descriptor.clone(),
    )
    .await
    .unwrap();
  let mut updated = runtime.0.host.profile.clone();
  updated.revision += 1;
  for different_profile in [false, true] {
    if different_profile {
      updated.profile_id = uuid::Uuid::new_v4().to_string();
    }
    *shared.profile_override.lock().unwrap() = Some(updated.clone());
    let mut changed = plan.clone();
    changed.configuration.id = updated.profile_id.clone();
    changed.configuration.revision = updated.revision;
    let error = runtime
      .ensure_session_with_plan(&uuid::Uuid::new_v4().to_string(), "key", changed, descriptor.clone())
      .await
      .unwrap_err();
    assert!(error.contains("different runtime configuration"), "{error}");
  }
  assert_eq!(shared.opens.load(Ordering::SeqCst), 1);
  assert_eq!(shared.selections.load(Ordering::SeqCst), 0);
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  assert_eq!(adapter.resumes.load(Ordering::SeqCst), 1);
  runtime.shutdown().await;
}
