use super::*;

#[test]
fn provider_defaults_preserve_native_delivery_guarantees() {
  assert_eq!(rpc_message_delivery(Provider::Qoder), DeliveryMode::Prompt);
  assert_eq!(rpc_message_delivery(Provider::ZCode), DeliveryMode::Guide);
  assert_eq!(rpc_message_delivery(Provider::Codex), DeliveryMode::StartOrSteer);
}

#[tokio::test]
async fn qoder_rejects_strict_delivery_modes_before_runtime_activation() {
  let directory = tempfile::tempdir().unwrap();
  let supervisor = SessionSupervisor::new(Some(directory.path().into()), InteractionService::default()).unwrap();
  let target = VerifiedSession {
    session_key: "qoder-session".into(),
    input: InputTarget {
      provider: ViewerProvider::Qoder,
      session_id: "native-id".into(),
      session_file: directory.path().join("native-id.jsonl"),
    },
    cwd: directory.path().into(),
  };
  for delivery in [
    DeliveryMode::Start,
    DeliveryMode::StartOrSteer,
    DeliveryMode::Steer,
    DeliveryMode::Guide,
    DeliveryMode::Queue,
  ] {
    let request = SubmitSessionInputRequest {
      session_key: target.session_key.clone(),
      request_id: uuid::Uuid::new_v4().to_string(),
      text: "Fixture prompt".into(),
      image_ids: Vec::new(),
      model_selection: None,
      delivery: Some(delivery),
      hidden_tools: Default::default(),
    };
    let error = supervisor
      .submit(
        VerifiedSession {
          session_key: target.session_key.clone(),
          input: target.input.clone(),
          cwd: target.cwd.clone(),
        },
        request,
        Vec::new(),
      )
      .await
      .unwrap_err();
    assert!(error.message.contains("does not support the requested delivery mode"));
  }
  assert!(supervisor.runtimes.inventory().runtimes.is_empty());
  supervisor.shutdown().await;
}

#[tokio::test]
async fn configuration_change_excludes_both_message_and_control_admission() {
  let target = InputTarget {
    provider: ViewerProvider::ZCode,
    session_id: "configured-session".into(),
    session_file: "/history.jsonl".into(),
  };
  let broker = input::InputBroker::default();
  let change = broker.begin_configuration_change(&target.identity()).unwrap();
  let request = SubmitSessionInputRequest {
    delivery: None,
    request_id: uuid::Uuid::new_v4().to_string(),
    session_key: "key".into(),
    text: "input".into(),
    image_ids: Vec::new(),
    model_selection: None,
    hidden_tools: Default::default(),
  };
  assert_eq!(
    broker
      .submit_custom(&target.identity(), request.clone(), async {
        panic!("message raced an exclusive configuration change")
      })
      .await
      .status,
    crate::model::InputDeliveryStatus::NotSent
  );
  let control = SubmitSessionInputRequest {
    delivery: None,
    request_id: uuid::Uuid::new_v4().to_string(),
    ..request
  };
  assert_eq!(
    broker
      .submit_control(&target.identity(), control.clone(), async {
        panic!("control entered after the idle check")
      })
      .await
      .status,
    crate::model::InputDeliveryStatus::NotSent
  );
  drop(change);
  assert_eq!(
    broker
      .submit_control(&target.identity(), control, async { Ok(Admission::Accepted) })
      .await
      .status,
    crate::model::InputDeliveryStatus::Accepted
  );
}
