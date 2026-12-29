//! Exercise a real OpenCode process through the public SDK and the CLI daemon.
//! The model fixture drives native forms and approvals without provider accounts.
use serde_json::json;
use std::{
  path::{Path, PathBuf},
  time::Duration,
};
use tokn_interaction_tests::{ModelServer, ModelStep, TestResult};
use tokn_session_sdk::{
  Client, CreateSession, DeliveryMode, Event, InputDeliveryStatus, InteractionKind, InteractionResponse,
  ManagedSessionStatus, Message, ModelStateSource, NativeInteraction, PendingInteraction, PendingRequest,
  PermissionDecision, Provider, QuestionAnswer, ResponseReceipt, Session, SessionSnapshot, Uuid,
};

#[path = "sdk_opencode/child_attention.rs"]
mod child_attention;
#[path = "sdk_opencode/extensions.rs"]
mod extensions;
#[path = "sdk_opencode/live_subagents.rs"]
mod live_subagents;
#[path = "sdk_opencode/planned_ownership.rs"]
mod planned_ownership;

const MODEL: &str = "rpc-test-model";
const SELECTED_MODEL: &str = "rpc-test-selected-model";
const INITIAL_PROMPT: &str = "Start the SDK fixture.";
const FOLLOW_UP_PROMPT: &str = "Ask the scripted fixture question.";

#[tokio::test]
#[ignore = "run the isolated native provider with scripts/test-sdk-docker.sh"]
async fn sdk_recovers_questions_permissions_and_turns_in_the_original_session() -> TestResult {
  let root = PathBuf::from(std::env::var_os("TOKN_SDK_TEST_ROOT").ok_or("Run scripts/test-sdk-docker.sh")?);
  let cli = PathBuf::from(std::env::var_os("TOKN_SDK_TEST_CLI").ok_or("Run scripts/test-sdk-docker.sh")?);
  let project_dir = root.join("project");
  std::fs::create_dir(&project_dir)?;
  let model = ModelServer::start(vec![
    ModelStep::text("Local SDK scenario"),
    ModelStep::text("Ready for native interactions"),
    ModelStep::tool_call(
      "question",
      json!({
        "questions": [{
          "question": "Which fixture color should the agent use?",
          "header": "Fixture color",
          "options": [
            {"label": "Amber", "description": "First fixture option"},
            {"label": "Blue", "description": "Second fixture option"}
          ]
        }]
      }),
    ),
    ModelStep::text("Answer received"),
    ModelStep::tool_call("shell", json!({"command": "printf '%s' executed > sdk-allowed.txt"})),
    ModelStep::text("Permission reply received"),
    ModelStep::tool_call("shell", json!({"command": "printf '%s' executed > sdk-denied.txt"})),
    ModelStep::stall(),
  ])
  .await?;
  // OpenCode migrates this V1 bash permission to the native V2 shell tool.
  configure(&root, &model, json!({"*": "deny", "question": "allow", "bash": "ask"}))?;

  assert!(
    Client::connect().await?.is_none(),
    "fixture home must start without a daemon"
  );
  let client = Client::connect_or_start(&cli).await?;
  // Start listening before creation so the daemon delivers the exact session's first event.
  let mut events = client.events().await?;
  assert!(matches!(events.next().await?, Some(Event::Ready)));
  let project = client.register_project(&project_dir).await?;
  let draft = client
    .prepare_session(&project, Provider::OpenCode, INITIAL_PROMPT)
    .await?;
  let catalog = client.creation_models(&draft).await?;
  let choice = catalog
    .models()
    .iter()
    .find(|choice| choice.model.model_provider.as_deref() == Some("local") && choice.model.model_id == SELECTED_MODEL)
    .ok_or_else(|| format!("Configured first-prompt model is unavailable: {:?}", catalog.reason()))?;
  let saved = serde_json::to_value(draft.with_model(&catalog, choice)?)?;
  let draft: CreateSession = serde_json::from_value(saved.clone())?;
  let request_id = draft.request_id;
  client.create_session(&draft).await?;
  let session = client
    .recover_session(&draft, None)
    .await?
    .ok_or("Missing exact model launch receipt")?;
  let mut changed = saved;
  changed["model"]["model_id"] = json!(MODEL);
  let changed: CreateSession = serde_json::from_value(changed)?;
  assert!(client.recover_session(&changed, None).await.is_err());
  wait_for_initial_model_requests(&session, &model).await?;
  assert!(
    model.requests().iter().any(|request| {
      request["model"] == SELECTED_MODEL
        && request["messages"].to_string().contains(INITIAL_PROMPT)
        && request["tools"]
          .as_array()
          .is_some_and(|tools| tools.iter().any(|tool| tool["function"]["name"] == "question"))
    }),
    "OpenCode did not use the selected model for the first conversation turn"
  );
  let initial = wait_ready(&session).await?;
  assert!(initial.session_id.is_some());
  check_creation_event(events, request_id).await?;
  check_history_discovery(&client, &project, &initial).await?;
  check_live_models(&session).await?;
  assert!(!session.input_status().await?.per_input_tool_visibility);
  let unsupported_prompt = "Unsupported tool visibility fixture input.";
  let masked = Message::new(Uuid::new_v4(), unsupported_prompt)
    .with_delivery(DeliveryMode::Queue)
    .with_hidden_tools(["Read"])?;
  let rejected = session.send(&masked).await?;
  assert_eq!(rejected.status, InputDeliveryStatus::NotSent);
  assert!(rejected.message.contains("per-input tool visibility"));

  exercise_interactions(client, session, request_id, initial, &model, &project_dir).await?;
  assert!(
    !model
      .requests()
      .iter()
      .any(|request| request.to_string().contains(unsupported_prompt))
  );
  Ok(())
}

async fn check_live_models(session: &Session) -> TestResult {
  let status = session.model_status().await?;
  assert_eq!(status.state.source, ModelStateSource::Live);
  let current = status
    .state
    .model
    .as_ref()
    .ok_or("OpenCode did not report a current model")?;
  assert_eq!(current.model_provider.as_deref(), Some("local"));
  assert_eq!(current.model_id, SELECTED_MODEL);
  assert!(status.can_list);
  assert!(!status.can_select);
  assert!(!status.supports_model_input);

  let catalog = session.models().await?;
  assert_eq!(catalog.status.state, status.state);
  for model_id in [MODEL, SELECTED_MODEL] {
    assert!(
      catalog
        .models
        .iter()
        .any(|choice| { choice.model.model_provider.as_deref() == Some("local") && choice.model.model_id == model_id }),
      "OpenCode did not list local/{model_id}"
    );
  }
  Ok(())
}

async fn check_history_discovery(
  client: &Client,
  project: &tokn_session_sdk::Project,
  snapshot: &SessionSnapshot,
) -> TestResult {
  let projects = client.projects().await?;
  assert!(projects.available);
  assert!(
    projects
      .projects
      .iter()
      .any(|candidate| { candidate.project_id == project.project_id && candidate.folder_path == project.folder_path })
  );

  let native_id = snapshot.session_id.as_ref().ok_or("Missing native session ID")?;
  let query = tokn_session_sdk::SessionQuery {
    providers: vec![tokn_session_sdk::HistoryProvider::OpenCode],
    search: Some(native_id.clone()),
    ..Default::default()
  };
  let indexed = tokio::time::timeout(Duration::from_secs(30), async {
    loop {
      let page = client.list_sessions(&query, None, 1).await?;
      if let Some(found) = page
        .sessions
        .into_iter()
        .find(|session| session.session_id == *native_id)
      {
        return Ok::<_, tokn_session_sdk::Error>(found);
      }
      tokio::time::sleep(Duration::from_millis(150)).await;
    }
  })
  .await
  .map_err(|_| "The daemon did not publish the native session to the SDK catalog")??;
  assert_eq!(Some(indexed.session_key.as_str()), snapshot.session_key.as_deref());

  let reopened = client.session_by_key(indexed.session_key);
  let mut window = reopened
    .read_window(tokn_session_sdk::viewer::UpdateLevel::All, None)
    .await?;
  while !window.timeline().any(|entry| entry.summary.contains(INITIAL_PROMPT)) {
    let older = window
      .state()
      .previous_cursor
      .as_deref()
      .ok_or("Missing initial prompt in session")?;
    let next = reopened
      .read_window(tokn_session_sdk::viewer::UpdateLevel::All, Some(older))
      .await?;
    assert_ne!(next.state().previous_cursor.as_deref(), Some(older));
    window = next;
  }
  let prompt = window
    .timeline()
    .find(|entry| entry.summary.contains(INITIAL_PROMPT))
    .unwrap();
  assert_eq!(prompt.event_type, "message");
  assert_eq!(prompt.role.as_deref(), Some("user"));
  let detail = window.detail(&prompt.event_key).ok_or("Missing prompt detail")?;
  assert_eq!(detail.event_key, prompt.event_key);
  assert_eq!(detail.event["text"], INITIAL_PROMPT);
  Ok(())
}

fn fixture_config(model: &ModelServer, permission: serde_json::Value) -> serde_json::Value {
  let model_config = json!({
    "name": "SDK fixture model",
    "tool_call": true,
    "modalities": {"input": ["text"], "output": ["text"]},
    "limit": {"context": 32768, "output": 1024}
  });
  json!({
    "model": format!("local/{MODEL}"),
    "autoupdate": false,
    "share": "disabled",
    "snapshot": false,
    "enabled_providers": ["local"],
    "provider": {
      "local": {
        "name": "SDK loopback model",
        "npm": "@ai-sdk/openai-compatible",
        "options": {"baseURL": model.url(), "apiKey": "only-loopback"},
        "models": { MODEL: model_config, SELECTED_MODEL: model_config }
      }
    },
    "permission": permission
  })
}

fn configure(root: &Path, model: &ModelServer, permission: serde_json::Value) -> TestResult {
  write_fixture_config(root, fixture_config(model, permission))
}

fn write_fixture_config(root: &Path, config: serde_json::Value) -> TestResult {
  std::fs::write(root.join("opencode.json"), serde_json::to_vec(&config)?)?;
  std::fs::write(root.join("models.json"), "{}")?;
  Ok(())
}

async fn wait_for_initial_model_requests(session: &Session, model: &ModelServer) -> TestResult {
  // Include time for native startup, API discovery, and the first turn.
  if let Err(error) = model.wait_for_requests_with_timeout(2, Duration::from_secs(60)).await {
    let snapshot = session.snapshot().await;
    return Err(format!("{error}. Managed OpenCode creation: {snapshot:?}").into());
  }
  Ok(())
}

async fn check_creation_event(mut events: tokn_session_sdk::Events, request_id: Uuid) -> TestResult {
  tokio::time::timeout(Duration::from_secs(10), async {
    while let Some(event) = events.next().await? {
      if matches!(event, Event::ManagedSessionChanged(snapshot) if snapshot.request_id == request_id) {
        return Ok::<_, Box<dyn std::error::Error + Send + Sync>>(());
      }
    }
    Err("The SDK stream ended before the managed session changed".into())
  })
  .await??;
  Ok(())
}

async fn exercise_interactions(
  client: Client,
  session: Session,
  request_id: Uuid,
  initial: SessionSnapshot,
  model: &ModelServer,
  project_dir: &Path,
) -> TestResult {
  let session_key = initial.session_key.as_deref().ok_or("Missing managed session key")?;
  let mut attention = client.events().await?;
  assert!(matches!(attention.next().await?, Some(Event::Ready)));
  let question_message = Message::new(Uuid::new_v4(), FOLLOW_UP_PROMPT);
  assert_eq!(
    session.input_receipt(&question_message).await?.status,
    InputDeliveryStatus::Unknown
  );
  let lookup = session.prepare_input_receipt(&question_message).await?;
  assert_eq!(
    session.lookup_input_receipt(&lookup).await?.status,
    InputDeliveryStatus::Unknown
  );
  let saved_lookup = serde_json::to_vec(&lookup)?;
  assert_admitted(session.send(&question_message).await?.status);
  drop(question_message);
  wait_for_attention(&mut attention, session_key).await?;
  let first_pending = wait_for_interaction(&session, InteractionKind::Question).await?;
  let requests = model.requests();
  let follow_up = requests
    .iter()
    .find(|request| request["messages"].to_string().contains(FOLLOW_UP_PROMPT))
    .ok_or("OpenCode model fixture did not receive the follow-up prompt")?;
  assert_eq!(follow_up["model"], SELECTED_MODEL, "OpenCode changed its session model");
  let first_native = native(&first_pending);
  assert_eq!(first_native.questions.len(), 1);
  assert_eq!(first_native.questions[0].options[1].label, "Blue");
  drop(attention);
  drop(session);
  drop(client);

  let client = Client::connect()
    .await?
    .ok_or("Managed daemon exited with its first client")?;
  let session = client.session(request_id);
  assert_eq!(
    session
      .snapshot()
      .await?
      .ok_or("Managed receipt disappeared")?
      .session_id,
    initial.session_id
  );
  let question = wait_for_interaction(&session, InteractionKind::Question).await?;
  assert_eq!(native(&question).interaction_id, first_native.interaction_id);
  let restored: tokn_session_sdk::InputReceiptLookup = serde_json::from_slice(&saved_lookup)?;
  assert_admitted(session.lookup_input_receipt(&restored).await?.status);
  let selected = InteractionResponse::Answers {
    answers: vec![QuestionAnswer {
      question_id: native(&question).questions[0].question_id.clone(),
      answers: vec!["Blue".into()],
      custom: None,
    }],
  };
  let answer_id = Uuid::new_v4();
  let wrong_session = client.session_by_key("another-session");
  assert!(matches!(
    wrong_session.lookup_input_receipt(&restored).await,
    Err(tokn_session_sdk::Error::InvalidRequest(_)),
  ));
  assert!(
    wrong_session
      .respond(&question, answer_id, selected.clone())
      .await
      .is_err()
  );
  assert!(
    wrong_session
      .interaction_receipt(&question, answer_id, &selected)
      .await
      .is_err()
  );
  assert_eq!(
    session
      .interaction_receipt(&question, answer_id, &selected)
      .await?
      .status,
    InputDeliveryStatus::Unknown,
  );
  assert_eq!(
    model.requests().len(),
    3,
    "a receipt lookup released the pending question"
  );
  assert_admitted(native_status(
    session.respond(&question, answer_id, selected.clone()).await?,
  ));
  model.wait_for_requests(4).await?;
  wait_ready(&session).await?;
  assert!(model.requests()[3]["messages"].to_string().contains("Blue"));
  assert_eq!(
    session
      .interaction_receipt(&question, answer_id, &selected)
      .await?
      .status,
    InputDeliveryStatus::Accepted,
  );
  assert_eq!(
    session
      .interaction_receipt(&question, answer_id, &InteractionResponse::Reject)
      .await?
      .status,
    InputDeliveryStatus::Unknown,
  );

  // An exact retry returns the same admission. A new response for a retired
  // native request has no matching interaction and cannot reach the agent.
  assert_admitted(native_status(
    session.respond(&question, answer_id, selected.clone()).await?,
  ));
  let retired = session.respond(&question, Uuid::new_v4(), selected).await?;
  assert_eq!(native_status(retired), InputDeliveryStatus::NotSent);
  assert_eq!(
    model.requests().len(),
    4,
    "reconnecting or retrying replayed the question turn"
  );

  assert_admitted(
    session
      .send(&Message::new(Uuid::new_v4(), "Request one approved execution."))
      .await?
      .status,
  );
  let allow = wait_for_interaction(&session, InteractionKind::Permission).await?;
  assert!(
    !project_dir.join("sdk-allowed.txt").exists(),
    "command executed before approval"
  );
  let permission_id = Uuid::new_v4();
  let approve = InteractionResponse::Permission {
    decision: PermissionDecision::AllowOnce,
  };
  assert_eq!(
    session
      .interaction_receipt(&allow, permission_id, &approve)
      .await?
      .status,
    InputDeliveryStatus::Unknown,
  );
  assert!(!project_dir.join("sdk-allowed.txt").exists());
  assert_admitted(native_status(
    session.respond(&allow, permission_id, approve.clone()).await?,
  ));
  model.wait_for_requests(6).await?;
  assert_eq!(
    session
      .interaction_receipt(&allow, permission_id, &approve)
      .await?
      .status,
    InputDeliveryStatus::Accepted,
  );
  wait_ready(&session).await?;
  assert_eq!(
    std::fs::read_to_string(project_dir.join("sdk-allowed.txt"))?,
    "executed"
  );

  assert_admitted(
    session
      .send(&Message::new(Uuid::new_v4(), "Request one rejected execution."))
      .await?
      .status,
  );
  let deny = wait_for_interaction(&session, InteractionKind::Permission).await?;
  assert_ne!(native(&allow).interaction_id, native(&deny).interaction_id);
  assert_admitted(native_status(
    session
      .respond(
        &deny,
        Uuid::new_v4(),
        InteractionResponse::Permission {
          decision: PermissionDecision::Deny,
        },
      )
      .await?,
  ));
  wait_ready(&session).await?;
  assert!(
    !project_dir.join("sdk-denied.txt").exists(),
    "a previous allow-once escaped its request or denial ran"
  );
  assert_eq!(model.requests().len(), 7, "OpenCode should stop the declined turn");

  assert_admitted(
    session
      .send(&Message::new(Uuid::new_v4(), "Hold this turn until cancellation."))
      .await?
      .status,
  );
  model.wait_for_requests(8).await?;
  wait_for_status(&session, ManagedSessionStatus::Running).await?;
  assert_admitted(
    session
      .cancel_turn(Uuid::new_v4(), &session.control_status().await?)
      .await?
      .status,
  );
  assert_eq!(wait_ready(&session).await?.session_id, initial.session_id);
  assert_eq!(model.requests().len(), 8, "an operation unexpectedly replayed a turn");
  client.shutdown().await?;
  assert!(Client::connect().await?.is_none());
  Ok(())
}

async fn wait_for_attention(events: &mut tokn_session_sdk::Events, session_key: &str) -> TestResult {
  tokio::time::timeout(Duration::from_secs(25), async {
    while let Some(event) = events.next().await? {
      if matches!(event, Event::InteractionsChanged { .. }) && event.session_key() == Some(session_key) {
        return Ok::<_, Box<dyn std::error::Error + Send + Sync>>(());
      }
    }
    Err("The SDK stream ended before reporting attention for the session".into())
  })
  .await
  .map_err(|_| "The SDK stream did not report attention for the session")?
}

fn assert_admitted(status: InputDeliveryStatus) {
  assert!(
    matches!(status, InputDeliveryStatus::Accepted | InputDeliveryStatus::Pending),
    "{status:?}"
  );
}

fn native(pending: &PendingInteraction) -> &NativeInteraction {
  let PendingRequest::Native(native) = &pending.request else {
    panic!("Expected an OpenCode native request");
  };
  native
}

fn native_status(receipt: ResponseReceipt) -> InputDeliveryStatus {
  let ResponseReceipt::Native(receipt) = receipt else {
    panic!("Expected an OpenCode native response receipt");
  };
  receipt.status
}

async fn wait_ready(session: &Session) -> TestResult<SessionSnapshot> {
  wait_for_status(session, ManagedSessionStatus::Idle).await
}

async fn wait_for_status(session: &Session, expected: ManagedSessionStatus) -> TestResult<SessionSnapshot> {
  tokio::time::timeout(Duration::from_secs(25), async {
    loop {
      if let Some(snapshot) = session.snapshot().await? {
        if snapshot.status == ManagedSessionStatus::Failed {
          return Err(
            format!(
              "Native session failed: {:?} {:?}",
              snapshot.message, snapshot.last_turn_error
            )
            .into(),
          );
        }
        if snapshot.status == expected && snapshot.session_key.is_some() {
          return Ok(snapshot);
        }
      }
      tokio::time::sleep(Duration::from_millis(80)).await;
    }
  })
  .await
  .map_err(|_| format!("The managed OpenCode session did not publish a {expected:?} snapshot"))?
}

async fn wait_for_interaction(session: &Session, kind: InteractionKind) -> TestResult<PendingInteraction> {
  tokio::time::timeout(Duration::from_secs(25), async {
    loop {
      if let Some(pending) = session
        .pending_interactions()
        .await?
        .into_iter()
        .find(|pending| matches!(&pending.request, PendingRequest::Native(native) if native.kind == kind))
      {
        return Ok(pending);
      }
      tokio::time::sleep(Duration::from_millis(80)).await;
    }
  })
  .await
  .map_err(|_| format!("The daemon did not offer native {kind:?}"))?
}
