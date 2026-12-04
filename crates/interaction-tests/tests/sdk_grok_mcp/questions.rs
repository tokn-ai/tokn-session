use super::{
  configure_model, foreground_requests, has_current_prompt, is_title_request, native_id, wait_for_idle_instance,
  wait_for_input_admission, wait_for_ready_session,
};
use serde_json::{Value, json};
use std::{collections::BTreeSet, env, fs, path::PathBuf, sync::Mutex, time::Duration};
use tokn_interaction_tests::{ModelServer, ModelStep, TestResult};
use tokn_session_sdk::{
  Client, Error, Event, Events, InputDeliveryStatus, InteractionKind, InteractionResponse, Message, PendingInteraction,
  PendingRequest, Provider, QuestionAnswer, QuestionItem, ResponseReceipt, Session, Uuid,
};

const QUESTION_TOOL: &str = "ask_user_question";
const ACCEPT: Round = Round {
  prompt: "Open the local Grok question fixture for an answer.",
  call_id: "fixture-question-accept",
};
const CANCEL: Round = Round {
  prompt: "Open the local Grok question fixture for cancellation.",
  call_id: "fixture-question-cancel",
};
const QUESTIONS: [Field; 3] = [
  Field {
    prompt: "Which fixture color?",
    options: &["Blue", "Gold"],
    multiple: false,
  },
  Field {
    prompt: "Which fixture shapes?",
    options: &["Circle", "Square", "Triangle"],
    multiple: true,
  },
  Field {
    prompt: "What fixture note?",
    options: &["Default note", "Short note"],
    multiple: false,
  },
];
const NOTE: &str = "Disposable fixture note";
const COLOR_NOTE: &str = "Keep the gold label";

#[tokio::test]
#[ignore = "requires pinned native Grok in the network-disabled SDK Docker runner"]
async fn sdk_answers_and_cancels_native_grok_root_questions() -> TestResult {
  let root = PathBuf::from(env::var_os("TOKN_SDK_TEST_ROOT").ok_or("Missing fixture home")?);
  let cli = PathBuf::from(env::var_os("TOKN_SDK_TEST_CLI").ok_or("Missing fixture CLI")?);
  let grok_home = PathBuf::from(env::var_os("GROK_HOME").ok_or("Missing isolated Grok home")?);
  let project_dir = root.join("grok-questions");
  fs::create_dir(&project_dir)?;
  let notes = project_dir.join("notes.txt");
  let project_text = "The local question fixture leaves the project unchanged.\n";
  fs::write(&notes, project_text)?;
  let model = scripted_model().await?;
  let config = configure_model(&grok_home, &model)?;

  assert!(Client::connect().await?.is_none());
  let client = Client::connect_or_start(&cli).await?;
  let project = client.register_project(&project_dir).await?;
  let draft = client
    .prepare_session(&project, Provider::Grok, "Initialize the local question fixture.")
    .await?;
  let session = client.create_session(&draft).await?;
  wait_for_ready_session(&session).await?;
  let unrelated = client
    .prepare_session(&project, Provider::Grok, "Initialize the unrelated root.")
    .await?;
  let unrelated = client.create_session(&unrelated).await?;
  wait_for_ready_session(&unrelated).await?;
  let native = native_id(&session).await?;
  let key = session.session_key().await?;
  let unrelated_key = unrelated.session_key().await?;
  let instance = wait_for_idle_instance(&session).await?;
  assert_ne!(native, native_id(&unrelated).await?);
  assert_eq!(wait_for_idle_instance(&unrelated).await?, instance);

  let (message, pending) = ask(&client, &session, &model, &key, ACCEPT).await?;
  let (question_id, fields) = question(&pending)?;
  let [color, shapes, note] = fields else {
    return Err("Expected the exact three Grok fixture question fields".into());
  };
  let answers = InteractionResponse::Answers {
    answers: vec![
      QuestionAnswer {
        question_id: color.question_id.clone(),
        answers: vec!["Gold".into()],
        custom: Some(COLOR_NOTE.into()),
      },
      QuestionAnswer {
        question_id: shapes.question_id.clone(),
        answers: vec!["Circle".into(), "Triangle".into()],
        custom: None,
      },
      QuestionAnswer {
        question_id: note.question_id.clone(),
        answers: Vec::new(),
        custom: Some(NOTE.into()),
      },
    ],
  };
  assert!(session.pending_child_interactions().await?.is_empty());
  let answer_id = Uuid::new_v4();
  check_unrelated_root(&unrelated, &pending, answer_id, &answers).await?;
  assert_eq!(
    session.interaction_receipt(&pending, answer_id, &answers).await?.status,
    InputDeliveryStatus::Unknown
  );
  let still_pending = session.pending_interactions().await?;
  let [still_pending] = still_pending.as_slice() else {
    return Err("The original Grok question did not remain pending".into());
  };
  assert_eq!(question(still_pending)?.0, question_id);
  assert_held(&session, &model, &message, ACCEPT).await?;

  let saved = serde_json::to_vec(&pending)?;
  respond(&session, &pending, answer_id, answers.clone()).await?;
  let output = await_result(&session, &model, &message, ACCEPT).await?;
  for expected in [
    "\"Which fixture color?\"=\"Gold\" user notes: Keep the gold label",
    "\"Which fixture shapes?\"=\"Circle, Triangle\"",
    "\"What fixture note?\"=\"Other\" user notes: Disposable fixture note",
  ] {
    assert!(
      output.contains(expected),
      "Grok did not forward the expected answer to the model: {output}"
    );
  }
  assert!(session.pending_interactions().await?.is_empty());

  let before_reconnect = foreground_requests(&model).len();
  drop((client, session, unrelated));
  let client = Client::connect()
    .await?
    .ok_or("The Grok fixture daemon did not survive reconnect")?;
  let session = client.session(draft.request_id);
  let unrelated = client.session_by_key(unrelated_key);
  assert_eq!(native_id(&session).await?, native);
  assert_eq!(session.session_key().await?, key);
  assert_eq!(wait_for_idle_instance(&session).await?, instance);
  let original_question: PendingInteraction = serde_json::from_slice(&saved)?;
  assert_eq!(question(&original_question)?.0, question_id);
  assert_eq!(
    session
      .interaction_receipt(&original_question, answer_id, &answers)
      .await?
      .status,
    InputDeliveryStatus::Accepted
  );
  assert_eq!(
    session
      .interaction_receipt(&original_question, answer_id, &InteractionResponse::Reject)
      .await?
      .status,
    InputDeliveryStatus::Unknown
  );
  assert_eq!(
    respond(&session, &original_question, answer_id, answers).await?,
    InputDeliveryStatus::Accepted
  );
  assert_eq!(
    foreground_requests(&model).len(),
    before_reconnect,
    "Looking up or replaying an exact answer started another model turn"
  );

  let (message, cancellation) = ask(&client, &session, &model, &key, CANCEL).await?;
  assert_ne!(question(&cancellation)?.0, question_id);
  let cancel_id = Uuid::new_v4();
  check_unrelated_root(&unrelated, &cancellation, cancel_id, &InteractionResponse::Reject).await?;
  assert_held(&session, &model, &message, CANCEL).await?;
  respond(&session, &cancellation, cancel_id, InteractionResponse::Reject).await?;
  assert_eq!(
    await_result(&session, &model, &message, CANCEL).await?,
    "User declined to answer the questions. Continue with the task using your best judgment, or ask different questions.",
  );
  assert_eq!(
    session
      .interaction_receipt(&cancellation, cancel_id, &InteractionResponse::Reject)
      .await?
      .status,
    InputDeliveryStatus::Accepted
  );
  assert!(session.pending_interactions().await?.is_empty());
  assert!(unrelated.pending_interactions().await?.is_empty());
  assert_eq!(wait_for_idle_instance(&session).await?, instance);
  assert_eq!(native_id(&session).await?, native);
  client.shutdown().await?;
  assert!(Client::connect().await?.is_none());
  assert_eq!(fs::read_to_string(notes)?, project_text);
  assert_eq!(fs::read_to_string(grok_home.join("config.toml"))?, config);
  Ok(())
}

#[derive(Clone, Copy)]
struct Round {
  prompt: &'static str,
  call_id: &'static str,
}

struct Field {
  prompt: &'static str,
  options: &'static [&'static str],
  multiple: bool,
}

fn description(label: &str) -> String {
  format!("{label} fixture description")
}

async fn scripted_model() -> TestResult<ModelServer> {
  let started = Mutex::new(BTreeSet::new());
  ModelServer::start_with_request_override(Vec::new(), move |request| {
    if is_title_request(request) {
      return Some(ModelStep::tool_call(
        "session_title",
        json!({"session_title": "Grok question fixture"}),
      ));
    }
    let round = [ACCEPT, CANCEL]
      .into_iter()
      .find(|round| has_current_prompt(request, round.prompt));
    if let Some(round) = round
      && request["tools"]
        .as_array()
        .is_some_and(|tools| tools.iter().any(|tool| tool["function"]["name"] == QUESTION_TOOL))
      && started.lock().unwrap().insert(round.call_id)
    {
      let questions: Vec<_> = QUESTIONS
        .iter()
        .map(|field| {
          let options: Vec<_> = field
            .options
            .iter()
            .map(|label| json!({"label": label, "description": description(label)}))
            .collect();
          json!({"question": field.prompt, "options": options, "multi_select": field.multiple})
        })
        .collect();
      return Some(ModelStep::tool_call_with_id(
        round.call_id,
        QUESTION_TOOL,
        json!({"questions": questions}),
      ));
    }
    Some(ModelStep::text("The local question fixture is complete."))
  })
  .await
}

async fn ask(
  client: &Client,
  session: &Session,
  model: &ModelServer,
  key: &str,
  round: Round,
) -> TestResult<(Message, PendingInteraction)> {
  let mut events = client.events().await?;
  assert!(matches!(events.next().await?, Some(Event::Ready)));
  let message = Message::new(Uuid::new_v4(), round.prompt);
  assert_eq!(session.begin_send(&message).await?.status, InputDeliveryStatus::Pending);
  let pending = wait_for_question(&mut events, session, key).await.map_err(|error| {
    format!(
      "{}: {error}; foreground model steps: {}",
      round.prompt,
      round_requests(model, round).len()
    )
  })?;
  question(&pending)?;
  Ok((message, pending))
}

async fn wait_for_question(events: &mut Events, session: &Session, key: &str) -> TestResult<PendingInteraction> {
  tokio::time::timeout(Duration::from_secs(35), async {
    while let Some(event) = events.next().await? {
      if !matches!(event, Event::InteractionsChanged { .. }) || event.session_key() != Some(key) {
        continue;
      }
      let mut requests = session.pending_interactions().await?;
      assert!(requests.len() <= 1, "Grok exposed more than the one fixture question");
      if let Some(pending) = requests.pop() {
        return Ok(pending);
      }
    }
    Err("The SDK event stream ended before the Grok question".into())
  })
  .await
  .map_err(|_| "No keyed SDK notification exposed the Grok question")?
}

fn question(pending: &PendingInteraction) -> TestResult<(&str, &[QuestionItem])> {
  assert!(pending.child_session_id().is_none());
  let PendingRequest::Native(native) = &pending.request else {
    return Err("Expected a Grok native root question".into());
  };
  assert_eq!(native.kind, InteractionKind::Question);
  assert!(!native.response_pending);
  assert!(native.permission_decisions.is_empty());
  assert_eq!(native.questions.len(), QUESTIONS.len());
  let ids: BTreeSet<_> = native
    .questions
    .iter()
    .map(|field| field.question_id.as_str())
    .collect();
  assert_eq!(ids.len(), QUESTIONS.len());
  assert!(!ids.contains(""));
  for (native, expected) in native.questions.iter().zip(QUESTIONS) {
    assert_eq!(native.prompt, expected.prompt);
    assert_eq!(native.multiple, expected.multiple);
    assert!(native.allows_free_text);
    assert!(native.allows_option_notes);
    assert!(!native.is_secret);
    assert_eq!(native.options.len(), expected.options.len());
    for (option, label) in native.options.iter().zip(expected.options) {
      assert_eq!(option.label, *label);
      assert_eq!(option.description.as_deref(), Some(description(label).as_str()));
    }
  }
  Ok((&native.interaction_id, &native.questions))
}

async fn check_unrelated_root(
  session: &Session,
  pending: &PendingInteraction,
  id: Uuid,
  response: &InteractionResponse,
) -> TestResult {
  assert!(session.pending_interactions().await?.is_empty());
  assert!(matches!(
    session.respond(pending, id, response.clone()).await,
    Err(Error::InvalidRequest(_))
  ));
  assert!(matches!(
    session.interaction_receipt(pending, id, response).await,
    Err(Error::InvalidRequest(_))
  ));
  Ok(())
}

async fn assert_held(session: &Session, model: &ModelServer, message: &Message, round: Round) -> TestResult {
  assert_eq!(
    session.input_receipt(message).await?.status,
    InputDeliveryStatus::Pending
  );
  assert_eq!(
    round_requests(model, round).len(),
    1,
    "The model resumed before an answer to {}",
    round.prompt
  );
  Ok(())
}

async fn respond(
  session: &Session,
  pending: &PendingInteraction,
  id: Uuid,
  response: InteractionResponse,
) -> TestResult<InputDeliveryStatus> {
  let ResponseReceipt::Native(receipt) = session.respond(pending, id, response).await? else {
    return Err("Expected an exact native Grok question response receipt".into());
  };
  assert!(
    matches!(
      receipt.status,
      InputDeliveryStatus::Accepted | InputDeliveryStatus::Pending
    ),
    "{receipt:?}"
  );
  Ok(receipt.status)
}

fn round_requests(model: &ModelServer, round: Round) -> Vec<Value> {
  foreground_requests(model)
    .into_iter()
    .filter(|request| has_current_prompt(request, round.prompt))
    .collect()
}

async fn await_result(session: &Session, model: &ModelServer, message: &Message, round: Round) -> TestResult<String> {
  wait_for_input_admission(session, message).await?;
  wait_for_idle_instance(session).await?;
  let requests = round_requests(model, round);
  assert_eq!(
    requests.len(),
    2,
    "The exact question response should allow one model continuation for {}",
    round.prompt
  );
  requests[1]["messages"]
    .as_array()
    .and_then(|messages| {
      messages
        .iter()
        .rfind(|message| message["role"] == "tool" && message["tool_call_id"] == round.call_id)?["content"]
        .as_str()
    })
    .map(str::to_owned)
    .ok_or_else(|| format!("No native question tool result reached the model for {}", round.prompt).into())
}
