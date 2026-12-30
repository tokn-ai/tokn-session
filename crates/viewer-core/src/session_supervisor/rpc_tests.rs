use super::*;
use crate::{
  model::InputDeliveryStatus,
  rpc_profiles::{RpcRuntimeMode, RpcRuntimeProfileInput, RpcSaveProfileRequest},
  rpc_runtime::tests::CodexPeer,
};

fn target(directory: &std::path::Path) -> VerifiedSession {
  VerifiedSession {
    session_key: "verified-codex-session".into(),
    input: InputTarget {
      provider: ViewerProvider::Codex,
      session_id: "supervisor-native-thread".into(),
      session_file: directory.join("history.jsonl"),
    },
    cwd: directory.to_path_buf(),
  }
}

fn configure(supervisor: &SessionSupervisor, endpoint: String) {
  supervisor
    .runtimes
    .profiles()
    .unwrap()
    .save(RpcSaveProfileRequest {
      expected_revision: 0,
      profile: RpcRuntimeProfileInput {
        profile_id: None,
        name: "Supervisor test Codex".into(),
        provider: Provider::Codex,
        mode: RpcRuntimeMode::Attached,
        executable: None,
        arguments: Vec::new(),
        working_directory: None,
        endpoint: Some(endpoint),
        environment: None,
        credentials: None,
        is_default: true,
      },
    })
    .unwrap();
}

fn request() -> SubmitSessionInputRequest {
  SubmitSessionInputRequest {
    delivery: None,
    session_key: "verified-codex-session".into(),
    request_id: uuid::Uuid::new_v4().to_string(),
    text: "one supervisor prompt".into(),
    image_ids: Vec::new(),
    model_selection: None,
    hidden_tools: Default::default(),
  }
}

async fn send(
  broker: &input::InputBroker,
  supervisor: &SessionSupervisor,
  directory: &std::path::Path,
  request: SubmitSessionInputRequest,
) -> crate::model::SubmitSessionInputResponse {
  let target = target(directory);
  let identity = target.input.identity();
  let supervisor = supervisor.clone();
  let delivery = request.clone();
  broker
    .submit_custom(&identity, request, async move {
      supervisor
        .submit(target, delivery, Vec::new(), SessionTransport::Rpc)
        .await
    })
    .await
}

#[tokio::test]
async fn codex_default_rpc_inspection_does_not_connect_and_first_send_delivers_once() {
  let peer = CodexPeer::start(false).await;
  let directory = tempfile::tempdir().unwrap();
  let supervisor = SessionSupervisor::new(Some(directory.path().to_path_buf()), InteractionService::default()).unwrap();
  configure(&supervisor, peer.endpoint.clone());
  assert_eq!(
    supervisor.transport(&target(directory.path())).await.unwrap(),
    SessionTransport::Rpc
  );
  assert!(supervisor.input_status(&target(directory.path())).await.is_ok());
  assert!(peer.methods().is_empty(), "inspection activated a native runtime");
  let broker = input::InputBroker::default();
  let request = request();
  assert_eq!(
    send(&broker, &supervisor, directory.path(), request.clone())
      .await
      .status,
    InputDeliveryStatus::Accepted
  );
  assert_eq!(
    send(&broker, &supervisor, directory.path(), request).await.status,
    InputDeliveryStatus::Accepted
  );
  let methods = peer.methods();
  assert_eq!(
    methods
      .iter()
      .filter(|method| method.as_str() == "thread/resume")
      .count(),
    1
  );
  assert_eq!(
    methods.iter().filter(|method| method.as_str() == "turn/start").count(),
    1
  );
  assert_eq!(
    supervisor.transport(&target(directory.path())).await.unwrap(),
    SessionTransport::Rpc
  );
  assert!(supervisor.coordinator.route_owner_count() == 0);
  supervisor.shutdown().await;
}

#[tokio::test]
async fn attached_codex_resume_rejections_keep_native_details_and_history_path_private() {
  const PRIVATE_PATH: &str = "/fixture/private/native-rollout.jsonl";
  for kind in ["archived", "missing", "unrecognized"] {
    let peer = CodexPeer::start(false).await;
    let directory = tempfile::tempdir().unwrap();
    let session = target(directory.path());
    let id = &session.input.session_id;
    let header = serde_json::json!({
      "timestamp":"2026-01-01T00:00:00Z",
      "type":"session_meta",
      "payload":{"id":id,"cwd":directory.path()}
    });
    std::fs::write(&session.input.session_file, format!("{header}\n")).unwrap();
    let native_message = match kind {
      "archived" => format!("session {id} is archived. Run `codex unarchive {id}` to unarchive it first."),
      "missing" => format!("no rollout found for thread id {id}"),
      _ => format!("session {id} is archived. Private native detail: {PRIVATE_PATH}"),
    };
    peer.reject_resumes(serde_json::json!({
      "code": -32600,
      "message": native_message,
      "data": {"path":PRIVATE_PATH}
    }));

    let supervisor =
      SessionSupervisor::new(Some(directory.path().to_path_buf()), InteractionService::default()).unwrap();
    configure(&supervisor, peer.endpoint.clone());
    let broker = input::InputBroker::default();
    let request = request();
    let rejected = send(&broker, &supervisor, directory.path(), request.clone()).await;
    assert_eq!(
      rejected.status,
      InputDeliveryStatus::NotSent,
      "{kind}: {}",
      rejected.message
    );
    for &expected in match kind {
      "archived" => &["archived", "Unarchive"][..],
      "missing" => &["could not find", "runtime"][..],
      _ => &["rejected", "runtime"][..],
    } {
      assert!(rejected.message.contains(expected), "{kind}: {}", rejected.message);
    }
    assert!(!rejected.message.contains(PRIVATE_PATH));
    assert!(!rejected.message.contains(&native_message));
    assert!(!rejected.message.contains(id));
    let repeat = send(&broker, &supervisor, directory.path(), request).await;
    assert_eq!(repeat.status, InputDeliveryStatus::NotSent);
    assert_eq!(repeat.message, rejected.message);

    let resumes = peer.resume_parameters();
    assert_eq!(resumes.len(), 1, "{kind}: repeated or attempted alternate resume");
    assert_eq!(resumes[0]["threadId"], id.as_str());
    assert!(resumes[0].get("path").is_none(), "local rollout sent to attached Codex");
    assert!(
      !peer
        .methods()
        .iter()
        .any(|method| method.starts_with("turn/") || method == "thread/start"),
      "{kind}: rejected bind started work"
    );
    assert!(supervisor.runtimes.binding(&session.session_key).is_none());
    supervisor.shutdown().await;
  }
}

#[tokio::test]
async fn explicit_delivery_rejects_other_providers_before_activation() {
  let directory = tempfile::tempdir().unwrap();
  let supervisor = SessionSupervisor::new(Some(directory.path().to_path_buf()), InteractionService::default()).unwrap();
  for provider in [
    ViewerProvider::Codex,
    ViewerProvider::Pi,
    ViewerProvider::OpenCode,
    ViewerProvider::Dsh,
  ] {
    for delivery in [DeliveryMode::Start, DeliveryMode::Guide, DeliveryMode::Queue] {
      let mut target = target(directory.path());
      target.input.provider = provider;
      let mut request = request();
      request.delivery = Some(delivery);
      let error = supervisor
        .submit(target, request, Vec::new(), SessionTransport::Rpc)
        .await
        .unwrap_err();
      assert!(error.message.contains("does not support the requested delivery mode"));
    }
  }
  for delivery in [DeliveryMode::Start, DeliveryMode::Steer, DeliveryMode::StartOrSteer] {
    let mut target = target(directory.path());
    target.input.provider = ViewerProvider::ZCode;
    let mut request = request();
    request.delivery = Some(delivery);
    let error = supervisor
      .submit(target, request, Vec::new(), SessionTransport::Rpc)
      .await
      .unwrap_err();
    assert!(error.message.contains("does not support the requested delivery mode"));
  }
}

#[test]
fn model_selection_fences_runtime_revision_and_catalog_identity() {
  use crate::models::{MessageModelSelection, ModelChoice, ModelIdentity, SessionModelState};
  let current = ModelIdentity {
    model_provider: Some("fixture".into()),
    model_id: "current".into(),
    display_name: None,
  };
  let selected = ModelIdentity {
    model_provider: Some("fixture".into()),
    model_id: "selected".into(),
    display_name: Some("Selected model".into()),
  };
  let state = SessionModelState::live(Some(current), "instance-a");
  let models = vec![ModelChoice {
    model: selected.clone(),
    supports_images: true,
  }];
  let selection = MessageModelSelection {
    model_input_mode: Some(crate::models::ModelInputMode::PerInput),
    model_provider: selected.model_provider.clone(),
    model_id: selected.model_id.clone(),
    expected_revision: state.revision.clone(),
    runtime_generation: Some("instance-a".into()),
  };
  assert_eq!(
    rpc::selected_rpc_model(&selection, "instance-a", &state, &models).unwrap(),
    selected
  );
  for selection in [
    MessageModelSelection {
      model_input_mode: None,
      ..selection.clone()
    },
    MessageModelSelection {
      runtime_generation: Some("old-instance".into()),
      ..selection.clone()
    },
    MessageModelSelection {
      expected_revision: "old-revision".into(),
      ..selection.clone()
    },
    MessageModelSelection {
      model_provider: Some("different-provider".into()),
      ..selection.clone()
    },
    MessageModelSelection {
      model_id: "unavailable".into(),
      ..selection.clone()
    },
  ] {
    assert!(
      !rpc::selected_rpc_model(&selection, "instance-a", &state, &models)
        .unwrap_err()
        .may_have_been_sent
    );
  }
}

#[tokio::test]
async fn lost_rpc_acknowledgement_stays_unknown_without_replay_or_desktop_fallback() {
  let peer = CodexPeer::start(false).await;
  peer.drop_prompt_acknowledgements();
  let directory = tempfile::tempdir().unwrap();
  let supervisor = SessionSupervisor::new(Some(directory.path().to_path_buf()), InteractionService::default()).unwrap();
  configure(&supervisor, peer.endpoint.clone());
  let broker = input::InputBroker::default();
  let request = request();
  assert_eq!(
    send(&broker, &supervisor, directory.path(), request.clone())
      .await
      .status,
    InputDeliveryStatus::Unknown
  );
  assert_eq!(
    send(&broker, &supervisor, directory.path(), request).await.status,
    InputDeliveryStatus::Unknown
  );
  assert!(broker.has_unresolved(&target(directory.path()).input.identity()));
  assert_eq!(
    peer
      .methods()
      .iter()
      .filter(|method| method.as_str() == "turn/start")
      .count(),
    1
  );
  assert_eq!(
    supervisor.transport(&target(directory.path())).await.unwrap(),
    SessionTransport::Rpc
  );
  assert!(supervisor.coordinator.route_owner_count() == 0);
  supervisor.shutdown().await;
}

#[tokio::test]
async fn control_receipt_cannot_alias_an_identical_message_request() {
  for control_first in [false, true] {
    let broker = input::InputBroker::default();
    let target = target(std::path::Path::new("/tmp")).input;
    let mut message = request();
    message.text = "session-control:cancel-turn".into();
    let first = if control_first {
      broker
        .submit_control(&target.identity(), message.clone(), async { Ok(Admission::Accepted) })
        .await
    } else {
      broker
        .submit_custom(&target.identity(), message.clone(), async { Ok(Admission::Accepted) })
        .await
    };
    assert_eq!(first.status, InputDeliveryStatus::Accepted);
    let other = if control_first {
      broker
        .submit_custom(&target.identity(), message, async {
          panic!("a control receipt must not authorize a message")
        })
        .await
    } else {
      broker
        .submit_control(&target.identity(), message, async {
          panic!("a message receipt must not authorize cancellation")
        })
        .await
    };
    assert_eq!(other.status, InputDeliveryStatus::NotSent);
  }
}

#[tokio::test]
async fn a_control_can_unblock_native_message_admission_without_waiting_for_its_receipt() {
  let broker = input::InputBroker::default();
  let (started, wait_started) = tokio::sync::oneshot::channel();
  let (answered, wait_answered) = tokio::sync::oneshot::channel();
  let worker = {
    let broker = broker.clone();
    tokio::spawn(async move {
      broker
        .submit_custom(
          &target(std::path::Path::new("/tmp")).input.identity(),
          request(),
          async move {
            started.send(()).unwrap();
            wait_answered.await.unwrap();
            Ok(Admission::Accepted)
          },
        )
        .await
    })
  };
  wait_started.await.unwrap();
  let mut answer = request();
  answer.text = "recorded-control-answer".into();
  let result = tokio::time::timeout(
    std::time::Duration::from_secs(1),
    broker.submit_control(
      &target(std::path::Path::new("/tmp")).input.identity(),
      answer,
      async move {
        answered.send(()).unwrap();
        Ok(Admission::Accepted)
      },
    ),
  )
  .await
  .expect("answer waited behind the message it must unblock");
  assert_eq!(result.status, InputDeliveryStatus::Accepted);
  assert_eq!(worker.await.unwrap().status, InputDeliveryStatus::Accepted);
  assert!(!broker.has_unresolved(&target(std::path::Path::new("/tmp")).input.identity()));
}

#[tokio::test]
async fn pending_control_blocks_new_message_and_route_change_without_duplicate_control_delivery() {
  let broker = input::InputBroker::default();
  let (started, wait_started) = tokio::sync::oneshot::channel();
  let (complete, wait_complete) = tokio::sync::oneshot::channel();
  let mut control = request();
  control.text = "held-control".into();
  let worker = {
    let broker = broker.clone();
    let control = control.clone();
    tokio::spawn(async move {
      broker
        .submit_control(
          &target(std::path::Path::new("/tmp")).input.identity(),
          control,
          async move {
            started.send(()).unwrap();
            wait_complete.await.unwrap();
            Ok(Admission::Accepted)
          },
        )
        .await
    })
  };
  wait_started.await.unwrap();
  let target = target(std::path::Path::new("/tmp")).input;
  assert!(broker.has_unresolved(&target.identity()));
  assert_eq!(
    broker
      .submit_custom(&target.identity(), request(), async {
        panic!("new message raced pending cancellation")
      })
      .await
      .status,
    InputDeliveryStatus::NotSent
  );
  assert_eq!(
    broker
      .submit_control(&target.identity(), control, async {
        panic!("duplicate control was delivered")
      })
      .await
      .status,
    InputDeliveryStatus::Pending
  );
  complete.send(()).unwrap();
  assert_eq!(worker.await.unwrap().status, InputDeliveryStatus::Accepted);
  assert!(!broker.has_unresolved(&target.identity()));
}
