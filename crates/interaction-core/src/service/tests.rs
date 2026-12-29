use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::{Notify, oneshot};

struct FakeAdapter {
  descriptor: RuntimeDescriptor,
  events: broadcast::Sender<RuntimeEvent>,
  calls: AtomicUsize,
  closed: AtomicUsize,
  waiting: Mutex<Option<oneshot::Receiver<()>>>,
  started: Notify,
  mcp_error: Mutex<Option<InteractionError>>,
  query_waiting: Mutex<Option<oneshot::Receiver<()>>>,
  child_interactions: Mutex<Vec<PendingInteraction>>,
  close_waiting: Mutex<Option<oneshot::Receiver<()>>>,
  close_started: Notify,
  close_finished: AtomicUsize,
}
impl FakeAdapter {
  fn new() -> Arc<Self> {
    Arc::new(Self {
      descriptor: RuntimeDescriptor {
        runtime_id: "test".into(),
        instance_id: "instance".into(),
        provider: Provider::Pi,
        ownership: Ownership::Attached,
        capabilities: Capabilities::default()
          .with(Operation::Metadata)
          .with(Operation::State)
          .with(Operation::Message)
          .with(Operation::Respond)
          .with(Operation::CancelTurn)
          .with(Operation::PendingInteractions),
      },
      events: broadcast::channel(8).0,
      calls: AtomicUsize::new(0),
      closed: AtomicUsize::new(0),
      waiting: Mutex::new(None),
      started: Notify::new(),
      mcp_error: Mutex::new(None),
      query_waiting: Mutex::new(None),
      child_interactions: Mutex::new(Vec::new()),
      close_waiting: Mutex::new(None),
      close_started: Notify::new(),
      close_finished: AtomicUsize::new(0),
    })
  }
}
impl InteractionAdapter for FakeAdapter {
  fn descriptor(&self) -> RuntimeDescriptor {
    self.descriptor.clone()
  }
  fn subscribe(&self) -> broadcast::Receiver<RuntimeEvent> {
    self.events.subscribe()
  }
  fn close(&self) -> AdapterFuture<'_, Result<(), InteractionError>> {
    Box::pin(async {
      self.closed.fetch_add(1, Ordering::SeqCst);
      let wait = self.close_waiting.lock().unwrap().take();
      self.close_started.notify_one();
      if let Some(wait) = wait {
        let _ = wait.await;
      }
      self.close_finished.fetch_add(1, Ordering::SeqCst);
      Ok(())
    })
  }
  fn execute(&self, request: InteractionRequest) -> AdapterFuture<'_, Outcome> {
    Box::pin(async move {
      self.calls.fetch_add(1, Ordering::SeqCst);
      match request.command {
        Command::Metadata => Ok(Reply::Metadata(Metadata {
          name: Some("fake".into()),
          ..Default::default()
        })),
        Command::Message { delivery, .. } => {
          let wait = self.waiting.lock().unwrap().take();
          self.started.notify_one();
          if let Some(wait) = wait {
            let _ = wait.await;
          }
          Ok(Reply::Admission(InputReceipt {
            disposition: if delivery == DeliveryMode::Queue {
              InputDisposition::Queued
            } else {
              InputDisposition::Steered
            },
            model: None,
            model_ignored: false,
            native_id: None,
          }))
        }
        Command::State => Ok(Reply::State(SessionState {
          session_id: request.target.session_id,
          status: ExecutionState::Idle,
          model: None,
          pending_inputs: Some(0),
          revision: None,
        })),
        Command::PendingInteractions | Command::PendingChildInteractions => {
          let snapshot = if matches!(request.command, Command::PendingChildInteractions) {
            Reply::ChildInteractions(self.child_interactions.lock().unwrap().clone())
          } else {
            Reply::Interactions(vec![question("first"), question("second")])
          };
          let wait = self.query_waiting.lock().unwrap().take();
          if let Some(wait) = wait {
            self.started.notify_one();
            let _ = wait.await;
          }
          Ok(snapshot)
        }
        Command::ReplaceMcpServers { .. } => {
          let wait = self.waiting.lock().unwrap().take();
          self.started.notify_one();
          if let Some(wait) = wait {
            let _ = wait.await;
          }
          self
            .mcp_error
            .lock()
            .unwrap()
            .clone()
            .map_or(Ok(Reply::Acknowledged), Err)
        }
        _ => Ok(Reply::Acknowledged),
      }
    })
  }
}
fn request(id: &str, command: Command) -> InteractionRequest {
  InteractionRequest {
    request_id: id.into(),
    target: SessionTarget {
      runtime_id: "test".into(),
      instance_id: "instance".into(),
      session_id: Some("session".into()),
    },
    command,
  }
}
fn message(id: &str, text: &str) -> InteractionRequest {
  message_with_delivery(id, text, DeliveryMode::StartOrSteer)
}
fn message_with_delivery(id: &str, text: &str, delivery: DeliveryMode) -> InteractionRequest {
  request(
    id,
    Command::Message {
      input: MessageInput {
        text: text.into(),
        ..Default::default()
      },
      delivery,
    },
  )
}
fn question(id: &str) -> PendingInteraction {
  PendingInteraction {
    interaction_id: id.into(),
    session_id: Some("session".into()),
    kind: InteractionKind::Question,
    title: "Pick".into(),
    questions: vec![QuestionItem {
      question_id: "q".into(),
      prompt: "Choose?".into(),
      options: vec![],
      allows_free_text: true,
      allows_option_notes: false,
      is_secret: false,
      multiple: false,
    }],
    mcp_form: None,
    native: serde_json::Value::Null,
  }
}

fn mcp_adapter() -> Arc<FakeAdapter> {
  let mut adapter = FakeAdapter::new();
  let descriptor = &mut Arc::get_mut(&mut adapter).unwrap().descriptor;
  descriptor.provider = Provider::Grok;
  descriptor.capabilities = descriptor.capabilities.clone().with(Operation::ReplaceMcpServers);
  adapter
}

#[tokio::test]
async fn child_cancellation_receipt_survives_detach_and_preserves_exact_scope() {
  use MutationReceiptStatus::{Acknowledged, Unknown};

  let service = InteractionService::default();
  let mut adapter = FakeAdapter::new();
  let descriptor = &mut Arc::get_mut(&mut adapter).unwrap().descriptor;
  descriptor.capabilities = descriptor.capabilities.clone().with(Operation::CancelSubagent);
  service.register(adapter.clone()).unwrap();
  let original = request(
    "cancel-child",
    Command::CancelSubagent {
      subagent_id: "subagent".into(),
      child_session_id: "native-child".into(),
      execution_id: None,
    },
  );
  let read =
    |target, child| service.subagent_cancellation_receipt(target, &original.request_id, "subagent", child, None);

  assert_eq!(read(&original.target, "native-child").unwrap(), Unknown);
  for _ in 0..2 {
    assert!(matches!(
      service.execute(original.clone()).await.unwrap(),
      Reply::Acknowledged
    ));
  }
  service
    .detach(&original.target.runtime_id, &original.target.instance_id)
    .await
    .unwrap();
  assert!(service.snapshots().is_empty());
  assert_eq!(read(&original.target, "native-child").unwrap(), Acknowledged);
  assert_eq!(
    read(&original.target, "other-child").unwrap_err().kind,
    ErrorKind::Conflict
  );
  let other_parent = SessionTarget {
    session_id: Some("other-parent".into()),
    ..original.target.clone()
  };
  assert_eq!(
    read(&other_parent, "native-child").unwrap_err().kind,
    ErrorKind::Conflict
  );
  assert_eq!(adapter.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn zcode_child_cancellation_requires_and_retains_the_observed_execution() {
  use MutationReceiptStatus::Acknowledged;

  let service = InteractionService::default();
  let mut adapter = FakeAdapter::new();
  let descriptor = &mut Arc::get_mut(&mut adapter).unwrap().descriptor;
  descriptor.provider = Provider::ZCode;
  descriptor.ownership = Ownership::Managed;
  descriptor.capabilities = descriptor.capabilities.clone().with(Operation::CancelSubagent);
  service.register(adapter.clone()).unwrap();
  let cancel = |execution_id: Option<&str>| {
    request(
      "stop-child",
      Command::CancelSubagent {
        subagent_id: "native-task".into(),
        child_session_id: "native-child".into(),
        execution_id: execution_id.map(str::to_owned),
      },
    )
  };
  let original = cancel(Some("first-execution"));
  let read = |execution_id| {
    service.subagent_cancellation_receipt(
      &original.target,
      &original.request_id,
      "native-task",
      "native-child",
      execution_id,
    )
  };
  assert_eq!(
    service.execute(cancel(None)).await.unwrap_err().kind,
    ErrorKind::InvalidRequest
  );
  assert_eq!(
    service
      .execute(cancel(Some("invalid execution\n")))
      .await
      .unwrap_err()
      .kind,
    ErrorKind::InvalidRequest
  );
  for _ in 0..2 {
    assert!(matches!(
      service.execute(original.clone()).await.unwrap(),
      Reply::Acknowledged
    ));
  }
  assert_eq!(
    service.execute(cancel(Some("next-execution"))).await.unwrap_err().kind,
    ErrorKind::Conflict
  );
  service
    .detach(&original.target.runtime_id, &original.target.instance_id)
    .await
    .unwrap();
  assert_eq!(read(Some("first-execution")).unwrap(), Acknowledged);
  assert_eq!(read(Some("next-execution")).unwrap_err().kind, ErrorKind::Conflict);
  assert_eq!(read(None).unwrap_err().kind, ErrorKind::Conflict);
  assert_eq!(adapter.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn mcp_replacement_receipt_covers_pending_and_acknowledged_without_dispatch() {
  use McpReplacementReceiptStatus::{Acknowledged, Pending, Unknown};

  let service = InteractionService::default();
  let adapter = mcp_adapter();
  service.register(adapter.clone()).unwrap();
  let server = McpServer {
    name: "reference".into(),
    transport: McpTransport::Http {
      url: "http://localhost/fixture".into(),
      headers: [("authorization".into(), "Bearer fixture-first".into())].into(),
    },
  };
  let original = request(
    "replace",
    Command::ReplaceMcpServers {
      servers: vec![server.clone()],
    },
  );
  let read = || service.mcp_replacement_receipt(&original.target, &original.request_id, std::slice::from_ref(&server));
  assert_eq!(read().unwrap(), Unknown);
  assert_eq!(adapter.calls.load(Ordering::SeqCst), 0);

  let (release, wait) = oneshot::channel();
  *adapter.waiting.lock().unwrap() = Some(wait);
  let replace = tokio::spawn({
    let service = service.clone();
    let original = original.clone();
    async move { service.execute(original).await }
  });
  adapter.started.notified().await;
  assert_eq!(read().unwrap(), Pending);
  let mut alternate = server.clone();
  let McpTransport::Http { headers, .. } = &mut alternate.transport else {
    panic!("expected an HTTP server");
  };
  headers.insert("authorization".into(), "Bearer fixture-alternate".into());
  assert_eq!(
    service
      .mcp_replacement_receipt(&original.target, &original.request_id, &[alternate])
      .unwrap_err()
      .kind,
    ErrorKind::Conflict,
  );
  let mut different_target = original.target.clone();
  different_target.instance_id = "other-instance".into();
  assert_eq!(
    service
      .mcp_replacement_receipt(&different_target, &original.request_id, std::slice::from_ref(&server))
      .unwrap_err()
      .kind,
    ErrorKind::Conflict,
  );
  release.send(()).unwrap();
  assert!(matches!(replace.await.unwrap(), Ok(Reply::Acknowledged)));
  assert_eq!(read().unwrap(), Acknowledged);
  assert_eq!(adapter.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn mcp_replacement_receipt_distinguishes_uncertain_failed_and_evicted_outcomes() {
  use McpReplacementReceiptStatus::{Acknowledged, Failed, Uncertain, Unknown};

  let service = InteractionService::default();
  service.0.admission.lock().unwrap().receipts = ReceiptLedger::new(2);
  let adapter = mcp_adapter();
  service.register(adapter.clone()).unwrap();
  let target = request("fixture", Command::State).target;
  let read = |id| service.mcp_replacement_receipt(&target, id, &[]);

  *adapter.mcp_error.lock().unwrap() = Some(InteractionError::uncertain("Private native error"));
  assert_eq!(
    service
      .execute(request("uncertain", Command::ReplaceMcpServers { servers: Vec::new() }))
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Uncertain,
  );
  assert_eq!(read("uncertain").unwrap(), Uncertain);

  *adapter.mcp_error.lock().unwrap() = Some(InteractionError::invalid("Private native diagnostic"));
  assert_eq!(
    service
      .execute(request("failed", Command::ReplaceMcpServers { servers: Vec::new() }))
      .await
      .unwrap_err()
      .kind,
    ErrorKind::InvalidRequest,
  );
  assert_eq!(read("failed").unwrap(), Failed);

  *adapter.mcp_error.lock().unwrap() = None;
  assert!(matches!(
    service
      .execute(request(
        "acknowledged",
        Command::ReplaceMcpServers { servers: Vec::new() }
      ))
      .await,
    Ok(Reply::Acknowledged),
  ));
  assert_eq!(read("acknowledged").unwrap(), Acknowledged);
  assert_eq!(read("failed").unwrap(), Unknown);
  assert_eq!(read("uncertain").unwrap(), Uncertain);
  assert_eq!(adapter.calls.load(Ordering::SeqCst), 3);

  assert!(matches!(
    service
      .execute(request("stop", Command::CancelTurn { execution_id: None }))
      .await,
    Ok(Reply::Acknowledged)
  ));
  assert_eq!(read("stop").unwrap_err().kind, ErrorKind::Conflict);
  assert_eq!(adapter.calls.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn per_input_model_intent_has_a_distinct_capability_from_idle_only_selection() {
  for supported in [false, true] {
    let service = InteractionService::default();
    let mut adapter = FakeAdapter::new();
    let descriptor = &mut Arc::get_mut(&mut adapter).unwrap().descriptor;
    descriptor.capabilities = descriptor.capabilities.clone().with(Operation::Guide);
    descriptor.capabilities.per_input_model = supported;
    assert!(!descriptor.capabilities.atomic_model_on_send);
    service.register(adapter.clone()).unwrap();
    let result = service
      .execute(request(
        "model-intent",
        Command::Message {
          input: MessageInput {
            text: "Use this model for this input".into(),
            model: Some(ModelIdentity {
              model_provider: Some("fixture-provider".into()),
              model_id: "fixture-model".into(),
              display_name: None,
            }),
            ..Default::default()
          },
          delivery: DeliveryMode::Guide,
        },
      ))
      .await;
    if supported {
      assert!(matches!(result, Ok(Reply::Admission(_))));
      assert_eq!(adapter.calls.load(Ordering::SeqCst), 1);
    } else {
      assert_eq!(result.unwrap_err().kind, ErrorKind::Unsupported);
      assert_eq!(adapter.calls.load(Ordering::SeqCst), 0);
    }
    service.shutdown().await;
  }
}

#[tokio::test]
async fn hidden_tools_require_queue_delivery_and_verified_zcode_capability() {
  for (provider, advertised, delivery, expected_error) in [
    (Provider::Grok, true, DeliveryMode::Queue, Some(ErrorKind::Unsupported)),
    (
      Provider::ZCode,
      false,
      DeliveryMode::Queue,
      Some(ErrorKind::Unsupported),
    ),
    (
      Provider::ZCode,
      true,
      DeliveryMode::Guide,
      Some(ErrorKind::InvalidRequest),
    ),
    (Provider::ZCode, true, DeliveryMode::Queue, None),
  ] {
    let service = InteractionService::default();
    let mut adapter = FakeAdapter::new();
    let descriptor = &mut Arc::get_mut(&mut adapter).unwrap().descriptor;
    descriptor.provider = provider;
    descriptor.capabilities = descriptor
      .capabilities
      .clone()
      .with(Operation::Queue)
      .with(Operation::Guide);
    descriptor.capabilities.per_input_tool_visibility = advertised;
    service.register(adapter.clone()).unwrap();
    let mut input = message_with_delivery("hidden-tools", "prompt", delivery);
    if let Command::Message { input, .. } = &mut input.command {
      input.hidden_tools = crate::HiddenTools::new(["WebSearch"]).unwrap();
    }
    let result = service.execute(input).await;
    if let Some(kind) = expected_error {
      assert_eq!(result.unwrap_err().kind, kind);
      assert_eq!(adapter.calls.load(Ordering::SeqCst), 0);
    } else {
      assert!(matches!(result.unwrap(), Reply::Admission(_)));
      assert_eq!(adapter.calls.load(Ordering::SeqCst), 1);
    }
    service.shutdown().await;
  }
}

#[tokio::test]
async fn last_message_edit_shares_the_message_admission_gate_and_exact_receipts() {
  let service = InteractionService::default();
  let mut adapter = FakeAdapter::new();
  let capabilities = &mut Arc::get_mut(&mut adapter).unwrap().descriptor.capabilities;
  *capabilities = capabilities.clone().with(Operation::EditLastMessage);
  let (release, wait) = oneshot::channel();
  *adapter.waiting.lock().unwrap() = Some(wait);
  service.register(adapter.clone()).unwrap();
  let send = {
    let service = service.clone();
    tokio::spawn(async move { service.execute(message("write", "running admission")).await })
  };
  adapter.started.notified().await;
  let edit = |expected_message_id: &str| {
    request(
      "edit",
      Command::EditLastMessage {
        text: "replacement".into(),
        expected_message_id: expected_message_id.into(),
      },
    )
  };
  assert_eq!(
    service.execute(edit("native-message")).await.unwrap_err().kind,
    ErrorKind::Conflict
  );
  assert_eq!(adapter.calls.load(Ordering::SeqCst), 1);
  release.send(()).unwrap();
  assert!(matches!(send.await.unwrap().unwrap(), Reply::Admission(_)));
  for _ in 0..2 {
    assert!(matches!(
      service.execute(edit("native-message")).await.unwrap(),
      Reply::Acknowledged
    ));
  }
  assert_eq!(adapter.calls.load(Ordering::SeqCst), 2);
  assert_eq!(
    service.execute(edit("different-message")).await.unwrap_err().kind,
    ErrorKind::Conflict
  );
  service.shutdown().await;
}

#[test]
fn old_runtime_descriptors_do_not_gain_unnegotiated_capabilities() {
  let capabilities: Capabilities = serde_json::from_value(serde_json::json!({
    "operations":{}, "atomic_model_on_send":false,
  }))
  .unwrap();
  assert!(!capabilities.per_input_model);
  assert!(!capabilities.per_input_tool_visibility);
  assert!(!capabilities.session_mcp_apply);
  assert!(!capabilities.named_mcp_server_status);
  assert!(!capabilities.image_input);
  let wire = serde_json::to_value(capabilities).unwrap();
  assert!(wire.get("per_input_model").is_none());
  assert!(wire.get("per_input_tool_visibility").is_none());
  assert!(wire.get("session_mcp_apply").is_none());
  assert!(wire.get("named_mcp_server_status").is_none());
  assert!(wire.get("image_input").is_none());
}

#[test]
fn selected_option_notes_require_the_explicit_native_capability() {
  let mut pending = question("notes");
  pending.questions[0].options.push(QuestionOption {
    label: "Chosen".into(),
    description: None,
  });
  let response = InteractionResponse::Answers {
    answers: vec![QuestionAnswer {
      question_id: "q".into(),
      answers: vec!["Chosen".into()],
      custom: Some("Additional detail".into()),
    }],
  };
  assert_eq!(
    validate_response(&pending, &response).unwrap_err().kind,
    ErrorKind::InvalidRequest
  );
  pending.questions[0].allows_option_notes = true;
  assert!(validate_response(&pending, &response).is_ok());
  pending.questions[0].allows_free_text = false;
  assert!(validate_response(&pending, &response).is_err());
  let legacy: QuestionItem = serde_json::from_value(serde_json::json!({
    "question_id":"q","prompt":"Choose?","options":[],"allows_free_text":true,"multiple":false
  }))
  .unwrap();
  assert!(!legacy.allows_option_notes);
  assert!(!legacy.is_secret);
}
fn answer(id: &str, interaction_id: &str) -> InteractionRequest {
  request(
    id,
    Command::Respond {
      interaction_id: interaction_id.into(),
      response: InteractionResponse::Answers {
        answers: vec![QuestionAnswer {
          question_id: "q".into(),
          answers: vec![],
          custom: Some("reply".into()),
        }],
      },
    },
  )
}

#[tokio::test]
async fn inspection_and_stale_targets_never_start_or_mutate_a_runtime() {
  let service = InteractionService::default();
  let adapter = FakeAdapter::new();
  service.register(adapter.clone()).unwrap();
  assert_eq!(adapter.calls.load(Ordering::SeqCst), 0);
  assert!(service.snapshot("test").unwrap().states.is_empty());
  let mut stale = request("query", Command::State);
  stale.target.instance_id = "old".into();
  assert_eq!(service.execute(stale).await.unwrap_err().kind, ErrorKind::StaleTarget);
  assert_eq!(adapter.calls.load(Ordering::SeqCst), 0);
  assert!(matches!(
    service.execute(request("metadata", Command::Metadata)).await.unwrap(),
    Reply::Metadata(_)
  ));
  let mut unsupported = message("model", "hello");
  if let Command::Message { input, .. } = &mut unsupported.command {
    input.model = Some(ModelIdentity {
      model_provider: None,
      model_id: "other".into(),
      display_name: None,
    });
  }
  assert_eq!(
    service.execute(unsupported).await.unwrap_err().kind,
    ErrorKind::Unsupported
  );
  assert_eq!(adapter.calls.load(Ordering::SeqCst), 1);
  service.detach("test", "instance").await.unwrap();
  assert_eq!(adapter.closed.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn caller_cancellation_keeps_admission_and_identity_bound_receipts_alive() {
  let service = InteractionService::default();
  let adapter = FakeAdapter::new();
  service.register(adapter.clone()).unwrap();
  let (complete, wait) = oneshot::channel();
  *adapter.waiting.lock().unwrap() = Some(wait);
  let sending_service = service.clone();
  let sending = tokio::spawn(async move { sending_service.execute(message("send", "hello")).await });
  adapter.started.notified().await;
  sending.abort();
  assert!(matches!(
    service.execute(message("send", "hello")).await.unwrap(),
    Reply::Pending
  ));
  assert_eq!(
    service.execute(message("send", "different")).await.unwrap_err().kind,
    ErrorKind::Conflict
  );
  assert_eq!(
    service.execute(message("other", "hello")).await.unwrap_err().kind,
    ErrorKind::Conflict
  );
  assert!(matches!(
    service
      .execute(request("stop", Command::CancelTurn { execution_id: None }))
      .await
      .unwrap(),
    Reply::Acknowledged
  ));
  assert_eq!(
    service
      .execute(message("after-cancel", "second message"))
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Conflict,
    "cancellation does not release the message admission gate"
  );
  complete.send(()).unwrap();
  tokio::time::timeout(std::time::Duration::from_secs(1), async {
    loop {
      if matches!(
        service.execute(message("send", "hello")).await.unwrap(),
        Reply::Admission(_)
      ) {
        break;
      }
      tokio::task::yield_now().await;
    }
  })
  .await
  .unwrap();
  assert_eq!(
    adapter.calls.load(Ordering::SeqCst),
    2,
    "one input and one cancellation"
  );
}

#[tokio::test]
async fn grok_queue_admission_can_overlap_one_prompt_and_retains_exact_receipts() {
  let service = InteractionService::default();
  let mut adapter = FakeAdapter::new();
  let descriptor = &mut Arc::get_mut(&mut adapter).unwrap().descriptor;
  descriptor.provider = Provider::Grok;
  descriptor.capabilities = descriptor.capabilities.clone().with(Operation::Queue);
  service.register(adapter.clone()).unwrap();

  let (finish_prompt, wait) = oneshot::channel();
  *adapter.waiting.lock().unwrap() = Some(wait);
  let prompt = message("prompt", "ordinary input");
  let prompting = tokio::spawn({
    let service = service.clone();
    let prompt = prompt.clone();
    async move { service.execute(prompt).await }
  });
  tokio::time::timeout(std::time::Duration::from_secs(5), adapter.started.notified())
    .await
    .unwrap();

  let queue = message_with_delivery("first-queue", "follow-up", DeliveryMode::Queue);
  let (finish_queue, wait) = oneshot::channel();
  *adapter.waiting.lock().unwrap() = Some(wait);
  let queuing = tokio::spawn({
    let service = service.clone();
    let queue = queue.clone();
    async move { service.execute(queue).await }
  });
  tokio::time::timeout(std::time::Duration::from_secs(5), adapter.started.notified())
    .await
    .unwrap();

  assert!(matches!(service.execute(queue.clone()).await.unwrap(), Reply::Pending));
  assert_eq!(
    service
      .execute(message("first-queue", "follow-up"))
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Conflict
  );
  let second_queue = message_with_delivery("second-queue", "next follow-up", DeliveryMode::Queue);
  assert_eq!(
    service.execute(second_queue.clone()).await.unwrap_err().kind,
    ErrorKind::Conflict
  );
  assert!(matches!(
    service
      .execute(request("stop", Command::CancelTurn { execution_id: None }))
      .await
      .unwrap(),
    Reply::Acknowledged
  ));
  assert_eq!(adapter.calls.load(Ordering::SeqCst), 3);

  finish_queue.send(()).unwrap();
  for outcome in [queuing.await.unwrap(), service.execute(queue).await] {
    assert!(matches!(
      outcome.unwrap(),
      Reply::Admission(InputReceipt {
        disposition: InputDisposition::Queued,
        ..
      })
    ));
  }
  assert!(matches!(service.execute(prompt).await.unwrap(), Reply::Pending));

  let (finish_second, wait) = oneshot::channel();
  *adapter.waiting.lock().unwrap() = Some(wait);
  let second = tokio::spawn({
    let service = service.clone();
    async move { service.execute(second_queue).await }
  });
  tokio::time::timeout(std::time::Duration::from_secs(5), adapter.started.notified())
    .await
    .unwrap();
  finish_prompt.send(()).unwrap();
  assert!(matches!(prompting.await.unwrap().unwrap(), Reply::Admission(_)));
  let next_prompt = message("next-prompt", "next ordinary input");
  assert_eq!(
    service.execute(next_prompt.clone()).await.unwrap_err().kind,
    ErrorKind::Conflict
  );
  finish_second.send(()).unwrap();
  assert!(matches!(second.await.unwrap().unwrap(), Reply::Admission(_)));
  assert!(matches!(
    service.execute(next_prompt).await.unwrap(),
    Reply::Admission(_)
  ));
  assert_eq!(adapter.calls.load(Ordering::SeqCst), 5);
}

#[tokio::test]
async fn concurrent_native_queue_requires_the_grok_provider_and_queue_capability() {
  for (provider, advertises_queue, rejection) in [
    (Provider::Grok, false, ErrorKind::Unsupported),
    (Provider::OpenCode, true, ErrorKind::Conflict),
  ] {
    let service = InteractionService::default();
    let mut adapter = FakeAdapter::new();
    let descriptor = &mut Arc::get_mut(&mut adapter).unwrap().descriptor;
    descriptor.provider = provider;
    if advertises_queue {
      descriptor.capabilities = descriptor.capabilities.clone().with(Operation::Queue);
    }
    service.register(adapter.clone()).unwrap();
    let (finish_prompt, wait) = oneshot::channel();
    *adapter.waiting.lock().unwrap() = Some(wait);
    let prompting = tokio::spawn({
      let service = service.clone();
      async move { service.execute(message("prompt", "ordinary input")).await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), adapter.started.notified())
      .await
      .unwrap();

    let queue = message_with_delivery("queue", "follow-up", DeliveryMode::Queue);
    assert_eq!(service.execute(queue).await.unwrap_err().kind, rejection);
    assert_eq!(adapter.calls.load(Ordering::SeqCst), 1);

    finish_prompt.send(()).unwrap();
    assert!(matches!(prompting.await.unwrap().unwrap(), Reply::Admission(_)));
  }
}

#[tokio::test]
async fn pending_interactions_are_runtime_authoritative_and_independent_of_message_gate() {
  let service = InteractionService::default();
  let adapter = FakeAdapter::new();
  service.register(adapter.clone()).unwrap();
  assert_eq!(
    service.execute(answer("unknown", "first")).await.unwrap_err().kind,
    ErrorKind::StaleTarget
  );
  service
    .execute(request("pending", Command::PendingInteractions))
    .await
    .unwrap();
  assert_eq!(service.snapshot("test").unwrap().pending_interactions.len(), 2);
  let (complete, wait) = oneshot::channel();
  *adapter.waiting.lock().unwrap() = Some(wait);
  let sending_service = service.clone();
  let sending = tokio::spawn(async move { sending_service.execute(message("send", "hello")).await });
  adapter.started.notified().await;
  assert!(matches!(
    service.execute(answer("reply", "first")).await.unwrap(),
    Reply::Acknowledged
  ));
  assert_eq!(service.snapshot("test").unwrap().pending_interactions.len(), 1);
  assert_eq!(
    service
      .execute(message("after-answer", "second message"))
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Conflict,
    "an answer does not release the message admission gate"
  );
  assert!(matches!(
    service.execute(answer("reply", "first")).await.unwrap(),
    Reply::Acknowledged
  ));
  assert_eq!(
    service.execute(answer("new-id", "first")).await.unwrap_err().kind,
    ErrorKind::StaleTarget
  );
  complete.send(()).unwrap();
  sending.await.unwrap().unwrap();
}

#[test]
fn event_gaps_invalidate_pending_proof_and_wrong_instances_never_update_cache() {
  let adapter = FakeAdapter::new();
  let entry = RuntimeEntry {
    descriptor: adapter.descriptor(),
    closing: AtomicBool::new(false),
    adapter,
    cache: Mutex::new(Cache::default()),
    pump: Mutex::new(None),
  };
  let event = RuntimeEvent {
    runtime_id: "test".into(),
    instance_id: "instance".into(),
    session_id: Some("session".into()),
    sequence: 1,
    kind: RuntimeEventKind::InteractionRequested(question("q")),
  };
  assert!(apply_event(&entry, &event).forward);
  assert_eq!(entry.cache.lock().unwrap().pending.len(), 1);
  let mut wrong = event.clone();
  wrong.instance_id = "other".into();
  wrong.sequence = 2;
  assert!(!apply_event(&entry, &wrong).forward);
  assert_eq!(entry.cache.lock().unwrap().pending.len(), 1);
  let mut gap = event;
  gap.sequence = 3;
  gap.kind = RuntimeEventKind::Native(serde_json::json!({"unknown":true}));
  let effect = apply_event(&entry, &gap);
  assert!(effect.forward && effect.interrupted);
  let cache = entry.cache.lock().unwrap();
  assert!(cache.pending.is_empty());
  assert!(cache.recovery_required);
}

#[test]
fn app_tool_hints_require_a_managed_codex_instance_and_leave_human_query_proofs_unchanged() {
  let mut descriptor = FakeAdapter::new().descriptor();
  for (provider, ownership) in [
    (Provider::Codex, Ownership::Managed),
    (Provider::Codex, Ownership::Attached),
    (Provider::Pi, Ownership::Managed),
  ] {
    descriptor.provider = provider;
    descriptor.ownership = ownership;
    let entry = RuntimeEntry {
      descriptor: descriptor.clone(),
      closing: AtomicBool::new(false),
      adapter: FakeAdapter::new(),
      cache: Mutex::new(Cache::default()),
      pump: Mutex::new(None),
    };
    let mut event = RuntimeEvent {
      runtime_id: descriptor.runtime_id.clone(),
      instance_id: "retired-instance".into(),
      session_id: Some("root".into()),
      sequence: 1,
      kind: RuntimeEventKind::AppToolCallsChanged,
    };
    assert!(!apply_event(&entry, &event).forward);
    event.instance_id.clone_from(&descriptor.instance_id);
    event.session_id = None;
    assert!(!apply_event(&entry, &event).forward);
    event.session_id = Some(" invalid ".into());
    assert!(!apply_event(&entry, &event).forward);
    event.session_id = Some("root".into());
    let effect = apply_event(&entry, &event);
    let supported = provider == Provider::Codex && ownership == Ownership::Managed;
    assert_eq!(effect.forward, supported);
    assert!(!effect.interrupted);
    assert!(!apply_event(&entry, &event).forward);
    let cache = entry.cache.lock().unwrap();
    assert_eq!(cache.last_sequence, supported.then_some(1));
    assert_eq!(cache.generation, 0);
    assert_eq!(cache.interaction_generation, 0);
    assert!(cache.pending.is_empty());
  }
}

#[tokio::test]
async fn lag_on_the_managed_codex_adapter_stream_invalidates_app_tool_hints() {
  let service = InteractionService::default();
  let mut adapter = FakeAdapter::new();
  let descriptor = &mut Arc::get_mut(&mut adapter).unwrap().descriptor;
  descriptor.provider = Provider::Codex;
  descriptor.ownership = Ownership::Managed;
  service.register(adapter.clone()).unwrap();
  let mut invalidations = service.subscribe_app_tool_invalidations();
  let mut events = service.subscribe();
  // All sends precede the first yield on this current-thread runtime. The
  // adapter's eight-slot channel will drop the first, app-tool event.
  for sequence in 1..=16 {
    let kind = if sequence == 1 {
      RuntimeEventKind::AppToolCallsChanged
    } else {
      RuntimeEventKind::Native(serde_json::Value::Null)
    };
    adapter
      .events
      .send(RuntimeEvent {
        runtime_id: "test".into(),
        instance_id: "instance".into(),
        session_id: Some("root".into()),
        sequence,
        kind,
      })
      .unwrap();
  }
  tokio::time::timeout(std::time::Duration::from_secs(1), invalidations.changed())
    .await
    .unwrap()
    .unwrap();
  let first_remaining = tokio::time::timeout(std::time::Duration::from_secs(1), events.recv())
    .await
    .unwrap()
    .unwrap();
  assert_eq!(first_remaining.sequence, 9);
  assert!(matches!(first_remaining.kind, RuntimeEventKind::Native(_)));
}

#[tokio::test]
async fn runtime_wide_pending_baseline_includes_sessions_and_requires_state_for_recovery() {
  let service = InteractionService::default();
  let adapter = FakeAdapter::new();
  service.register(adapter).unwrap();
  let mut query = request("all-pending", Command::PendingInteractions);
  query.target.session_id = None;
  service.execute(query).await.unwrap();
  let snapshot = service.snapshot("test").unwrap();
  assert_eq!(snapshot.pending_interactions.len(), 2);
  assert!(snapshot.recovery_required);
  service.execute(request("state", Command::State)).await.unwrap();
  assert!(!service.snapshot("test").unwrap().recovery_required);
  let mut unbound = message("unbound", "hello");
  unbound.target.session_id = None;
  assert_eq!(
    service.execute(unbound).await.unwrap_err().kind,
    ErrorKind::InvalidRequest
  );
  assert!(service.shutdown().await.is_empty());
  assert!(service.snapshots().is_empty());
  assert!(service.register(FakeAdapter::new()).is_err());
}

#[tokio::test]
async fn baseline_queries_cannot_resurrect_an_interaction_after_newer_events() {
  let service = InteractionService::default();
  let adapter = FakeAdapter::new();
  service.register(adapter.clone()).unwrap();
  let (complete, wait) = oneshot::channel();
  *adapter.query_waiting.lock().unwrap() = Some(wait);
  let querying = service.clone();
  let query = tokio::spawn(async move { querying.execute(request("pending", Command::PendingInteractions)).await });
  adapter.started.notified().await;
  adapter
    .events
    .send(RuntimeEvent {
      runtime_id: "test".into(),
      instance_id: "instance".into(),
      session_id: Some("session".into()),
      sequence: 1,
      kind: RuntimeEventKind::InteractionRequested(question("newer")),
    })
    .unwrap();
  tokio::time::timeout(std::time::Duration::from_secs(1), async {
    loop {
      if service.snapshot("test").unwrap().last_sequence == Some(1) {
        break;
      }
      tokio::task::yield_now().await;
    }
  })
  .await
  .unwrap();
  complete.send(()).unwrap();
  assert_eq!(query.await.unwrap().unwrap_err().kind, ErrorKind::Unavailable);
  let snapshot = service.snapshot("test").unwrap();
  assert_eq!(snapshot.pending_interactions.len(), 1);
  assert_eq!(snapshot.pending_interactions[0].interaction_id, "newer");
}

#[tokio::test]
async fn child_queries_ignore_state_updates_and_refresh_a_resolved_callback() {
  for resolved in [false, true] {
    let service = InteractionService::default();
    let mut adapter = FakeAdapter::new();
    let descriptor = &mut Arc::get_mut(&mut adapter).unwrap().descriptor;
    descriptor.capabilities = descriptor.capabilities.clone().with(Operation::ChildInteractions);
    *adapter.child_interactions.lock().unwrap() = vec![PendingInteraction {
      session_id: Some("child".into()),
      ..question("child-question")
    }];
    service.register(adapter.clone()).unwrap();
    let mut events = service.subscribe();
    let (release, wait) = oneshot::channel();
    *adapter.query_waiting.lock().unwrap() = Some(wait);
    let querying = service.clone();
    let query = tokio::spawn(async move {
      querying
        .execute(request("children", Command::PendingChildInteractions))
        .await
    });
    adapter.started.notified().await;
    let (session_id, kind) = if resolved {
      adapter.child_interactions.lock().unwrap().clear();
      (
        "child",
        RuntimeEventKind::InteractionResolved {
          interaction_id: "child-question".into(),
        },
      )
    } else {
      (
        "unrelated",
        RuntimeEventKind::State(SessionState {
          session_id: Some("unrelated".into()),
          status: ExecutionState::Running,
          model: None,
          pending_inputs: None,
          revision: None,
        }),
      )
    };
    adapter
      .events
      .send(RuntimeEvent {
        runtime_id: "test".into(),
        instance_id: "instance".into(),
        session_id: Some(session_id.into()),
        sequence: 1,
        kind,
      })
      .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(1), events.recv())
      .await
      .unwrap()
      .unwrap();
    release.send(()).unwrap();
    let Reply::ChildInteractions(items) = query.await.unwrap().unwrap() else {
      panic!("Expected child interactions");
    };
    let expected = usize::from(!resolved);
    assert_eq!(items.len(), expected);
    assert_eq!(service.snapshot("test").unwrap().pending_interactions.len(), expected);
    assert_eq!(adapter.calls.load(Ordering::SeqCst), 1 + usize::from(resolved));
  }
}

#[test]
fn reply_and_event_session_binding_are_checked_before_authorizing_responses() {
  let mut wrong = question("wrong");
  wrong.session_id = Some("other-session".into());
  assert!(
    validate_reply(
      &request("pending", Command::PendingInteractions),
      &Reply::Interactions(vec![wrong.clone()])
    )
    .is_err()
  );
  let adapter = FakeAdapter::new();
  let entry = RuntimeEntry {
    descriptor: adapter.descriptor(),
    closing: AtomicBool::new(false),
    adapter,
    cache: Mutex::new(Cache::default()),
    pump: Mutex::new(None),
  };
  let event = RuntimeEvent {
    runtime_id: "test".into(),
    instance_id: "instance".into(),
    session_id: Some("session".into()),
    sequence: 1,
    kind: RuntimeEventKind::InteractionRequested(wrong),
  };
  assert!(!apply_event(&entry, &event).forward);
  assert!(entry.cache.lock().unwrap().pending.is_empty());
}

#[test]
fn subagent_status_preserves_the_legacy_wire_shape() {
  let legacy = serde_json::json!({
    "id": "agent",
    "session_id": "child",
    "kind": "explorer",
    "description": "Review the fixture",
  });
  let mut child: Subagent = serde_json::from_value(legacy.clone()).unwrap();
  assert_eq!(child.codex, None);
  assert_eq!(serde_json::to_value(&child).unwrap(), legacy);
  child.codex = Some(CodexChildStatus {
    nickname: Some("Scout".into()),
    ephemeral: false,
    waiting_on_approval: true,
    waiting_on_user_input: false,
  });
  let current = serde_json::to_value(&child).unwrap();
  assert_eq!(
    current["codex"],
    serde_json::json!({
      "nickname": "Scout",
      "ephemeral": false,
      "waiting_on_approval": true,
      "waiting_on_user_input": false,
    })
  );
  assert_eq!(serde_json::from_value::<Subagent>(current).unwrap(), child);
}

#[test]
fn subagent_roster_rejects_unbounded_or_ambiguous_replies() {
  let request = request("children", Command::ListSubagents);
  let child = |id: &str, session_id: &str| Subagent {
    id: id.into(),
    session_id: session_id.into(),
    kind: "explorer".into(),
    description: String::new(),
    codex: None,
    execution_id: None,
  };
  let mut roster = (0..MAX_SUBAGENTS)
    .map(|index| child(&format!("agent-{index}"), &format!("child-{index}")))
    .collect::<Vec<_>>();
  assert!(validate_reply(&request, &Reply::Subagents(roster.clone())).is_ok());
  roster.push(child("one-more", "one-more-child"));
  for invalid in [
    roster,
    vec![child("agent", "first-child"), child("agent", "second-child")],
    vec![child(" agent", "child")],
    vec![child("agent", "child\n")],
    vec![child("agent", "session")],
    vec![Subagent {
      execution_id: Some(" execution".into()),
      ..child("agent", "child")
    }],
  ] {
    let error = validate_reply(&request, &Reply::Subagents(invalid)).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unavailable);
  }
}

#[test]
fn child_requests_update_only_the_exact_child_callback() {
  let read = request("child-read", Command::PendingChildInteractions);
  let root_request = question("same-id");
  let child_request = PendingInteraction {
    session_id: Some("child".into()),
    ..root_request.clone()
  };
  let sibling_request = PendingInteraction {
    session_id: Some("sibling".into()),
    ..root_request.clone()
  };
  for unexpected in [
    vec![root_request.clone()],
    vec![child_request.clone(), child_request.clone()],
  ] {
    assert!(validate_reply(&read, &Reply::ChildInteractions(unexpected)).is_err());
  }
  let mut cache = Cache::default();
  let root_key = pending_key(&root_request);
  let child_key = pending_key(&child_request);
  let sibling_key = pending_key(&sibling_request);
  cache.pending.insert(root_key.clone(), root_request);
  cache.pending.insert(sibling_key.clone(), sibling_request.clone());
  let scoped = Reply::ChildInteractions(vec![child_request, sibling_request]);
  validate_reply(&read, &scoped).unwrap();
  apply_reply(&mut cache, &read, &scoped);
  for key in [&root_key, &child_key, &sibling_key] {
    assert!(cache.pending.contains_key(key));
    cache.claims.insert(key.clone(), "response-claim".into());
  }
  let response = request(
    "child-response",
    Command::RespondChild {
      child_session_id: "child".into(),
      interaction_id: "same-id".into(),
      response: InteractionResponse::Reject,
    },
  );
  validate_reply(&response, &Reply::Acknowledged).unwrap();
  apply_reply(&mut cache, &response, &Reply::Acknowledged);
  assert!(!cache.pending.contains_key(&child_key));
  assert!(!cache.claims.contains_key(&child_key));
  for key in [&root_key, &sibling_key] {
    assert!(cache.pending.contains_key(key));
    assert!(cache.claims.contains_key(key));
  }
}

#[tokio::test]
async fn shutdown_survives_caller_cancellation_and_reuses_one_completion() {
  let service = InteractionService::default();
  let adapter = FakeAdapter::new();
  service.register(adapter.clone()).unwrap();
  let (complete, wait) = oneshot::channel();
  *adapter.close_waiting.lock().unwrap() = Some(wait);
  let first_service = service.clone();
  let first = tokio::spawn(async move { first_service.shutdown().await });
  adapter.close_started.notified().await;
  first.abort();
  assert!(first.await.unwrap_err().is_cancelled());

  let next_service = service.clone();
  let next = tokio::spawn(async move { next_service.shutdown().await });
  let concurrent_service = service.clone();
  let concurrent = tokio::spawn(async move { concurrent_service.shutdown().await });
  tokio::task::yield_now().await;
  assert!(!next.is_finished(), "later shutdown must await existing cleanup");
  assert!(!concurrent.is_finished());
  assert_eq!(adapter.closed.load(Ordering::SeqCst), 1);
  assert_eq!(adapter.close_finished.load(Ordering::SeqCst), 0);
  complete.send(()).expect("caller cancellation must not cancel close");
  assert!(
    tokio::time::timeout(std::time::Duration::from_secs(1), next)
      .await
      .unwrap()
      .unwrap()
      .is_empty()
  );
  assert!(concurrent.await.unwrap().is_empty());
  assert_eq!(adapter.close_finished.load(Ordering::SeqCst), 1);
  assert!(service.shutdown().await.is_empty());
  assert_eq!(adapter.closed.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn recovery_scope_overflow_is_bounded_and_requires_fresh_attachment() {
  let service = InteractionService::default();
  let adapter = FakeAdapter::new();
  service.register(adapter.clone()).unwrap();
  let entry = service.0.runtimes.lock().unwrap().get("test").unwrap().clone();
  {
    let mut cache = entry.cache.lock().unwrap();
    for index in 0..MAX_SESSIONS {
      let mut item = question("pending");
      item.session_id = Some(format!("session-{index}"));
      cache
        .pending
        .insert((item.session_id.clone(), item.interaction_id.clone()), item);
      cache.invalidate();
    }
    assert_eq!(cache.required_scopes.len(), MAX_SESSIONS);
    assert!(!cache.reattach_required);
    let item = question("overflow");
    cache
      .pending
      .insert((item.session_id.clone(), item.interaction_id.clone()), item);
    cache.invalidate();
    assert_eq!(cache.required_scopes.len(), MAX_SESSIONS);
    assert!(cache.reattach_required);
    assert!(cache.pending.is_empty());
  }
  assert!(service.snapshot("test").unwrap().reattach_required);
  assert_eq!(
    service.execute(message("blocked", "hello")).await.unwrap_err().kind,
    ErrorKind::Unavailable
  );
  assert_eq!(adapter.calls.load(Ordering::SeqCst), 0);
  service
    .execute(request("pending", Command::PendingInteractions))
    .await
    .unwrap();
  let snapshot = service.snapshot("test").unwrap();
  assert!(snapshot.recovery_required);
  assert!(snapshot.reattach_required);
  assert!(
    snapshot.pending_interactions.is_empty(),
    "reads cannot restore truncated pending proof"
  );
}
