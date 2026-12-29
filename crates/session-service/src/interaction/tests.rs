use super::*;
use std::sync::{
  Arc, Mutex,
  atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
};
use tokn_interaction_core::{
  Capabilities, Command, DeliveryMode, InteractionError, Operation, PendingInteraction, Reply, SessionTarget,
};
use tokn_session_source::identity::encode_session_key;

fn locator() -> SessionLocator {
  SessionLocator {
    version: 1,
    provider: Provider::Codex,
    session_id: "existing".into(),
    source_path: "/sessions/thread.jsonl".into(),
  }
}

fn key() -> String {
  encode_session_key(&locator()).unwrap()
}

fn input() -> SubmitSessionInputRequest {
  SubmitSessionInputRequest {
    delivery: Some(DeliveryMode::Queue),
    request_id: uuid::Uuid::new_v4().to_string(),
    session_key: key(),
    text: "follow up".into(),
    image_ids: Vec::new(),
    model_selection: None,
    hidden_tools: Default::default(),
  }
}

#[derive(Default)]
struct Host {
  broker: InputBroker,
  inspections: AtomicUsize,
  dispatched: Arc<AtomicUsize>,
  binding: Mutex<Option<SessionBinding>>,
  disconnect_during_read: AtomicBool,
}

impl SessionHost for Host {
  fn authorize(&self) -> Result<(), String> {
    Ok(())
  }

  fn broker(&self) -> &InputBroker {
    &self.broker
  }

  async fn inspect(&self, key: String) -> Result<ControlInspection, String> {
    self.inspections.fetch_add(1, SeqCst);
    Ok(ControlInspection::Ready(VerifiedSession {
      session_key: key,
      input: locator().into(),
      cwd: "/project".into(),
    }))
  }
}

impl InputHost for Host {
  async fn input_capabilities(&self, _: VerifiedSession) -> Result<SessionInputStatus, String> {
    panic!("delivery and unauthorized queries must not probe a runtime")
  }

  async fn prepare_input(
    &self,
    target: VerifiedSession,
    request: &SubmitSessionInputRequest,
  ) -> Result<InputPlan, String> {
    assert_eq!(target.session_key, key());
    assert_eq!(request.delivery, Some(DeliveryMode::Queue));
    let result = match request.text.as_str() {
      "refused" => Err(DeliveryError::not_sent("rejected by queue")),
      "no reply" => Err(DeliveryError::uncertain("connection lost")),
      _ => Ok(Admission::Queued),
    };
    let dispatched = self.dispatched.clone();
    Ok(InputPlan::NativeQueue(Box::pin(async move {
      dispatched.fetch_add(1, SeqCst);
      result
    })))
  }
}

#[tokio::test]
async fn a_queue_can_accept_once_without_a_reader_or_a_bound_runtime() {
  let service = SessionService::new(None).with_interactions(Host::default());
  let request = input();
  let lookup = service.prepare_input_receipt(request.clone()).await.unwrap();
  let (first, retry) = tokio::join!(
    service.send(request.clone(), InputReply::Delivery),
    service.send(request.clone(), InputReply::Delivery)
  );
  // A duplicate can observe the first request's reservation before its
  // acknowledgement arrives. Only a later receipt proves acceptance.
  let results = [first.unwrap().status, retry.unwrap().status];
  assert!(results.contains(&InputDeliveryStatus::Accepted));
  assert!(
    results
      .iter()
      .all(|status| matches!(status, InputDeliveryStatus::Accepted | InputDeliveryStatus::Pending))
  );
  let verified = service.host.inspections.load(SeqCst);
  assert_eq!(
    service.input_receipt(lookup).await.unwrap().status,
    InputDeliveryStatus::Accepted
  );
  assert_eq!(
    service.send(request, InputReply::Delivery).await.unwrap().status,
    InputDeliveryStatus::Accepted
  );
  assert_eq!(service.host.inspections.load(SeqCst), verified);
  assert_eq!(service.host.dispatched.load(SeqCst), 1);
}

#[tokio::test]
async fn admission_distinguishes_refusal_from_lost_acknowledgement() {
  let service = SessionService::new(None).with_interactions(Host::default());
  for (text, status) in [
    ("refused", InputDeliveryStatus::NotSent),
    ("no reply", InputDeliveryStatus::Unknown),
  ] {
    let mut request = input();
    request.text = text.into();
    let receipt = service.send(request, InputReply::Delivery).await.unwrap();
    assert_eq!(receipt.status, status);
  }
  assert_eq!(service.host.dispatched.load(SeqCst), 2);
}

#[tokio::test]
async fn neither_a_shared_key_nor_a_different_file_with_the_same_id_grants_control() {
  let shared = SessionService::new(Some(Arc::new([key()].into()))).with_interactions(Host::default());
  let unavailable = shared.input_status(key()).await.unwrap();
  assert!(!unavailable.available);
  assert!(!unavailable.images_stageable);
  assert!(unavailable.delivery_modes.is_none());
  assert!(shared.send(input(), InputReply::Delivery).await.is_err());
  assert_eq!(shared.host.inspections.load(SeqCst), 0);
  let service = SessionService::new(None).with_interactions(Host::default());
  let mut altered = locator();
  altered.source_path = "/other/thread.jsonl".into();
  let mut request = input();
  request.session_key = encode_session_key(&altered).unwrap();
  assert!(
    !service
      .input_status(request.session_key.clone())
      .await
      .unwrap()
      .available
  );
  let receipt = service.send(request, InputReply::Delivery).await.unwrap();
  assert_eq!(receipt.status, InputDeliveryStatus::NotSent);
  assert_eq!(service.host.dispatched.load(SeqCst), 0);
}

fn binding(instance: &str) -> SessionBinding {
  SessionBinding {
    session_key: key(),
    profile_id: "profile".into(),
    target: SessionTarget {
      runtime_id: "agent".into(),
      instance_id: instance.into(),
      session_id: Some(locator().session_id),
    },
    capabilities: Capabilities::default()
      .with(Operation::Respond)
      .with(Operation::PendingInteractions),
  }
}

impl LiveHost for Host {
  fn binding(&self, _: &str) -> Option<SessionBinding> {
    self.binding.lock().unwrap().clone()
  }

  async fn transport(&self, _: &VerifiedSession) -> Result<SessionTransport, String> {
    Ok(SessionTransport::Rpc)
  }
}

impl CallbackHost for Host {
  async fn pending(&self, _: &VerifiedSession, _: &SessionBinding) -> Result<Vec<PendingInteraction>, String> {
    if self.disconnect_during_read.load(SeqCst) {
      self.binding.lock().unwrap().take();
    }
    Ok(
      ["other", "existing"]
        .map(|session| PendingInteraction {
          interaction_id: format!("ask-{session}"),
          session_id: Some(session.into()),
          kind: InteractionKind::Question,
          title: "Confirm".into(),
          questions: vec![QuestionItem {
            question_id: "name".into(),
            prompt: "Name the project".into(),
            options: Vec::new(),
            allows_free_text: true,
            allows_option_notes: false,
            is_secret: false,
            multiple: false,
          }],
          mcp_form: None,
          native: serde_json::json!({ "params": { "itemId": "recorded-item" } }),
        })
        .into(),
    )
  }

  async fn pending_children(&self, _: &SessionBinding) -> Result<Reply, InteractionError> {
    panic!("reading this session never queries children")
  }

  fn answer(&self, _: VerifiedSession, binding: SessionBinding, _: String, command: Command) -> Dispatch {
    assert_eq!(binding.target.instance_id, "first");
    assert!(matches!(command, Command::Respond { interaction_id, .. } if interaction_id == "ask-existing"));
    let dispatched = self.dispatched.clone();
    Box::pin(async move {
      dispatched.fetch_add(1, SeqCst);
      Ok(Admission::Accepted)
    })
  }
}

#[tokio::test]
async fn pending_and_answer_are_bound_to_the_observed_connection() {
  let service = SessionService::new(None).with_interactions(Host::default());
  let list = || service.pending_interactions(SessionInteractionsRequest { session_key: key() }, Audience::PrivateSdk);
  assert!(list().await.unwrap().interactions.is_empty());
  service.host.binding.lock().unwrap().replace(binding("first"));
  let pending = list().await.unwrap();
  assert_eq!(pending.interactions.len(), 1);
  let mut request = RespondSessionInteractionRequest {
    request_id: uuid::Uuid::new_v4().to_string(),
    session_key: pending.session_key,
    runtime_id: pending.runtime_id.unwrap(),
    instance_id: pending.instance_id.unwrap(),
    interaction_id: pending.interactions[0].interaction_id.clone(),
    child_session_id: None,
    response: InteractionResponse::Answers {
      answers: vec![tokn_interaction_core::QuestionAnswer {
        question_id: "name".into(),
        answers: Vec::new(),
        custom: Some("Tokn".into()),
      }],
    },
  };
  assert_eq!(service.host.dispatched.load(SeqCst), 0);
  let answer = |request| service.respond(request, Audience::PrivateSdk);
  assert_eq!(
    answer(request.clone()).await.unwrap().status,
    InputDeliveryStatus::Accepted
  );
  service.host.binding.lock().unwrap().replace(binding("replacement"));
  assert_eq!(
    answer(request.clone()).await.unwrap().status,
    InputDeliveryStatus::Accepted
  );
  assert_eq!(
    service.interaction_receipt(request.clone()).unwrap().status,
    InputDeliveryStatus::Accepted
  );
  request.request_id = uuid::Uuid::new_v4().to_string();
  assert_eq!(answer(request).await.unwrap().status, InputDeliveryStatus::NotSent);
  service.host.disconnect_during_read.store(true, SeqCst);
  assert!(list().await.is_err());
  assert_eq!(service.host.dispatched.load(SeqCst), 1);
}

#[tokio::test]
async fn a_recorded_question_cannot_redirect_an_answer_to_a_reused_callback_id() {
  let service = SessionService::new(None).with_interactions(Host::default());
  let question = SessionQuestionStatusRequest {
    session_key: key(),
    question_request_id: "recorded-item".into(),
  };
  let offline = service.question_status(&question).await.unwrap().unwrap();
  assert!(!offline.available);
  assert!(offline.target.is_none());
  service.host.binding.lock().unwrap().replace(binding("first"));
  let observed = service.question_status(&question).await.unwrap().unwrap();
  assert!(observed.available);
  let target = observed.target.unwrap();
  assert_eq!(target.instance_id, "first");
  assert_eq!(target.interaction_id, "ask-existing");
  let mut request = SubmitSessionQuestionAnswersRequest {
    session_key: question.session_key,
    question_request_id: question.question_request_id,
    request_id: uuid::Uuid::new_v4().to_string(),
    target: None,
    answers: vec![SessionQuestionAnswer {
      question_id: "name".into(),
      option_index: None,
      text: Some("Tokn".into()),
    }],
  };
  assert_eq!(
    service.answer_question(&request).await.unwrap().unwrap().status,
    InputDeliveryStatus::NotSent
  );
  request.target = Some(target);
  assert_eq!(
    service.answer_question(&request).await.unwrap().unwrap().status,
    InputDeliveryStatus::Accepted
  );
  service.host.binding.lock().unwrap().replace(binding("replacement"));
  assert_eq!(
    service.answer_question(&request).await.unwrap().unwrap().status,
    InputDeliveryStatus::Accepted
  );
  request.request_id = uuid::Uuid::new_v4().to_string();
  assert_eq!(
    service.answer_question(&request).await.unwrap().unwrap().status,
    InputDeliveryStatus::NotSent
  );
  assert_eq!(service.host.dispatched.load(SeqCst), 1);
}
