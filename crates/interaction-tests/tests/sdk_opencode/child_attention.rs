use super::{
  assert_admitted,
  extensions::{has_current_prompt, has_message, tool_result, wait_for_fixture_request},
  fixture_config, native, native_status, wait_for_attention, wait_ready, write_fixture_config,
};
use serde_json::{Value, json};
use std::{
  env, fs,
  path::PathBuf,
  sync::atomic::{AtomicBool, AtomicUsize, Ordering},
  time::Duration,
};
use tokn_interaction_tests::{ModelServer, ModelStep, TestResult};
use tokn_session_sdk::{
  Client, Error, Event, InputDeliveryStatus, InteractionKind, InteractionResponse, Message, PendingInteraction,
  PendingRequest, PermissionDecision, Project, Provider, QuestionAnswer, Session, SessionSnapshot, Uuid,
};

const FIRST_PROMPT: &str = "Prepare the root that will launch the child attention fixture.";
const UNRELATED_PROMPT: &str = "Prepare an unrelated root on the same fixture runtime.";
const SPAWN_PROMPT: &str = "Start the native OpenCode child attention fixture.";
const CHILD_PROMPT: &str = "Ask the synthetic child question, then request the two local fixture writes.";
const QUESTION: &str = "Which color should the native child use?";
const ANSWER: &str = "Blue child fixture";
const ALLOWED_PATH: &str = "sdk-child-allowed.txt";
const DENIED_PATH: &str = "sdk-child-denied.txt";
const ALLOWED_CONTENT: &str = "child-fixture-allowed";
const DENIED_CONTENT: &str = "child-fixture-denied";

#[tokio::test]
#[ignore = "run the isolated native provider with scripts/test-sdk-docker.sh"]
async fn sdk_answers_child_questions_and_permissions_from_the_exact_parent() -> TestResult {
  let root = PathBuf::from(env::var_os("TOKN_SDK_TEST_ROOT").ok_or("Run scripts/test-sdk-docker.sh")?);
  let cli = PathBuf::from(env::var_os("TOKN_SDK_TEST_CLI").ok_or("Run scripts/test-sdk-docker.sh")?);
  let project_dir = root.join("child-attention");
  fs::create_dir(&project_dir)?;
  let model = scripted_model().await?;
  let mut config = fixture_config(&model, json!({"*": "deny", "subagent": "allow"}));
  config["agent"] = json!({
    "fixture_child": {
      "mode": "subagent",
      "description": "Handle the local child interaction fixture",
      "permission": {"question": "allow", "bash": "ask"},
    }
  });
  write_fixture_config(&root, config)?;

  assert!(Client::connect().await?.is_none());
  let client = Client::connect_or_start(&cli).await?;
  let project = client.register_project(&project_dir).await?;
  let (parent_request, parent, original) = launch_root(&client, &project, &model, FIRST_PROMPT).await?;
  let (_, unrelated, unrelated_snapshot) = launch_root(&client, &project, &model, UNRELATED_PROMPT).await?;
  let parent_id = original.session_id.ok_or("Missing exact native parent identity")?;
  let parent_key = original.session_key.ok_or("Missing exact parent session key")?;
  let unrelated_id = unrelated_snapshot
    .session_id
    .ok_or("Missing unrelated native root identity")?;
  assert_ne!(parent_id, unrelated_id);
  let runtime = parent.control_status().await?;
  assert!(
    runtime.instance_id.is_some(),
    "Expected an exact native OpenCode runtime"
  );
  assert_eq!(unrelated.control_status().await?.instance_id, runtime.instance_id);

  let mut attention = client.events().await?;
  assert!(matches!(attention.next().await?, Some(Event::Ready)));
  let spawn = Message::new(Uuid::new_v4(), SPAWN_PROMPT);
  let offset = model.requests().len();
  assert_admitted(parent.send(&spawn).await?.status);
  let spawned = wait_for_fixture_request(&model, offset, |request| {
    !has_child_prompt(request, CHILD_PROMPT) && native_child_id(request).is_some()
  })
  .await?;
  let child_id = native_child_id(&spawned).ok_or("Native OpenCode did not return the spawned child identity")?;
  let child_id = child_id.as_str();
  wait_for_child_history(&parent, &parent_id, child_id).await?;
  wait_ready(&parent).await?;

  let question = wait_for_child_interaction(&parent, child_id, InteractionKind::Question).await?;
  wait_for_attention(&mut attention, &parent_key).await?;
  drop(attention);
  assert!(parent.pending_interactions().await?.is_empty());
  assert!(unrelated.pending_child_interactions().await?.is_empty());
  let request = native(&question);
  let [field] = request.questions.as_slice() else {
    return Err("Expected one native child question".into());
  };
  assert_eq!(field.prompt, QUESTION);
  let answer = InteractionResponse::Answers {
    answers: vec![QuestionAnswer {
      question_id: field.question_id.clone(),
      answers: vec![ANSWER.into()],
      custom: None,
    }],
  };
  let answer_id = Uuid::new_v4();
  assert!(matches!(
    unrelated.respond(&question, answer_id, answer.clone()).await,
    Err(Error::InvalidRequest(_))
  ));
  assert!(matches!(
    unrelated.interaction_receipt(&question, answer_id, &answer).await,
    Err(Error::InvalidRequest(_))
  ));
  assert_eq!(
    parent.interaction_receipt(&question, answer_id, &answer).await?.status,
    InputDeliveryStatus::Unknown
  );
  assert_eq!(
    native(&wait_for_child_interaction(&parent, child_id, InteractionKind::Question).await?).interaction_id,
    request.interaction_id
  );
  let retained_question = serde_json::to_vec(&question)?;
  assert_admitted(native_status(
    parent.respond(&question, answer_id, answer.clone()).await?,
  ));

  drop(parent);
  drop(unrelated);
  drop(client);
  let client = Client::connect()
    .await?
    .ok_or("The fixture daemon did not survive SDK reconnect")?;
  let parent = client.session(parent_request);
  let retained_question: PendingInteraction = serde_json::from_slice(&retained_question)?;
  assert_eq!(retained_question.child_session_id(), Some(child_id));
  assert_eq!(parent.session_key().await?, parent_key);
  assert_eq!(
    wait_ready(&parent).await?.session_id.as_deref(),
    Some(parent_id.as_str())
  );
  assert_eq!(parent.control_status().await?.instance_id, runtime.instance_id);
  assert_eq!(
    parent
      .interaction_receipt(&retained_question, answer_id, &answer)
      .await?
      .status,
    InputDeliveryStatus::Accepted
  );
  assert_eq!(
    parent
      .interaction_receipt(&retained_question, answer_id, &InteractionResponse::Reject)
      .await?
      .status,
    InputDeliveryStatus::Unknown
  );
  assert_admitted(native_status(
    parent.respond(&retained_question, answer_id, answer).await?,
  ));

  let allow = wait_for_child_interaction(&parent, child_id, InteractionKind::Permission).await?;
  let question_result = wait_for_fixture_request(&model, offset, |request| {
    has_child_prompt(request, CHILD_PROMPT) && tool_result(request, "question").is_some()
  })
  .await?;
  assert!(tool_result(&question_result, "question").is_some_and(|output| output.contains(ANSWER)));
  assert!(
    native(&allow)
      .details
      .as_deref()
      .is_some_and(|details| details.contains(ALLOWED_CONTENT))
  );
  assert!(
    native(&allow)
      .permission_decisions
      .contains(&PermissionDecision::AllowOnce)
  );
  assert!(
    !project_dir.join(ALLOWED_PATH).exists(),
    "The child command ran before AllowOnce"
  );
  let approve = InteractionResponse::Permission {
    decision: PermissionDecision::AllowOnce,
  };
  assert_admitted(native_status(parent.respond(&allow, Uuid::new_v4(), approve).await?));

  let deny = wait_for_child_interaction(&parent, child_id, InteractionKind::Permission).await?;
  assert_ne!(native(&allow).interaction_id, native(&deny).interaction_id);
  assert!(
    native(&deny)
      .details
      .as_deref()
      .is_some_and(|details| details.contains(DENIED_CONTENT))
  );
  assert!(native(&deny).permission_decisions.contains(&PermissionDecision::Deny));
  assert_eq!(fs::read_to_string(project_dir.join(ALLOWED_PATH))?, ALLOWED_CONTENT);
  assert!(
    !project_dir.join(DENIED_PATH).exists(),
    "AllowOnce escaped the selected child request"
  );
  assert_admitted(native_status(
    parent
      .respond(
        &deny,
        Uuid::new_v4(),
        InteractionResponse::Permission {
          decision: PermissionDecision::Deny,
        },
      )
      .await?,
  ));
  wait_until_resolved(&parent).await?;
  assert!(!project_dir.join(DENIED_PATH).exists());
  assert!(parent.pending_interactions().await?.is_empty());
  assert_eq!(parent.control_status().await?.instance_id, runtime.instance_id);
  assert_admitted(parent.input_receipt(&spawn).await?.status);

  let history = parent
    .read_window(tokn_session_sdk::viewer::UpdateLevel::Messages, None)
    .await?;
  assert_eq!(
    history
      .timeline()
      .filter(|row| row.event_type == "message"
        && row.role.as_deref() == Some("user")
        && row.summary.contains(SPAWN_PROMPT))
      .count(),
    1,
    "The parent received the spawn prompt more than once"
  );
  let children = parent.children(None, 8).await?;
  let [only_child] = children.sessions.as_slice() else {
    return Err("Expected exactly one native child after answering and retrying".into());
  };
  assert_eq!(only_child.session_id, child_id);
  assert_eq!(
    model
      .requests()
      .iter()
      .filter(|request| has_child_prompt(request, CHILD_PROMPT))
      .count(),
    3,
    "Answering or replaying responses sent an extra child model turn"
  );
  client.shutdown().await?;
  Ok(())
}

pub(super) async fn launch_root(
  client: &Client,
  project: &Project,
  model: &ModelServer,
  prompt: &str,
) -> TestResult<(Uuid, Session, SessionSnapshot)> {
  let offset = model.requests().len();
  let draft = client.prepare_session(project, Provider::OpenCode, prompt).await?;
  let session = client.create_session(&draft).await?;
  wait_for_fixture_request(model, offset, |request| has_current_prompt(request, prompt)).await?;
  let ready = wait_ready(&session).await?;
  Ok((draft.request_id, session, ready))
}

pub(super) async fn wait_for_child_history(parent: &Session, parent_id: &str, child_id: &str) -> TestResult {
  tokio::time::timeout(Duration::from_secs(30), async {
    loop {
      let children = parent.children(None, 8).await?;
      if let Some(child) = children.sessions.iter().find(|child| child.session_id == child_id) {
        assert_eq!(child.parent_session_id.as_deref(), Some(parent_id));
        return Ok::<_, Box<dyn std::error::Error + Send + Sync>>(());
      }
      tokio::time::sleep(Duration::from_millis(80)).await;
    }
  })
  .await
  .map_err(|_| "The exact native child was not indexed under the selected parent")?
}

async fn wait_for_child_interaction(
  parent: &Session,
  child_id: &str,
  kind: InteractionKind,
) -> TestResult<PendingInteraction> {
  tokio::time::timeout(Duration::from_secs(30), async {
    loop {
      for pending in parent.pending_child_interactions().await? {
        assert_eq!(
          pending.child_session_id(),
          Some(child_id),
          "A different native child reached this parent"
        );
        if matches!(&pending.request, PendingRequest::Native(native) if native.kind == kind) {
          return Ok(pending);
        }
      }
      tokio::time::sleep(Duration::from_millis(80)).await;
    }
  })
  .await
  .map_err(|_| format!("The native child did not expose its {kind:?}"))?
}

async fn wait_until_resolved(parent: &Session) -> TestResult {
  tokio::time::timeout(Duration::from_secs(25), async {
    loop {
      if parent.pending_child_interactions().await?.is_empty() {
        return Ok::<_, Box<dyn std::error::Error + Send + Sync>>(());
      }
      tokio::time::sleep(Duration::from_millis(80)).await;
    }
  })
  .await
  .map_err(|_| "OpenCode retained a child interaction after the exact response")?
}

pub(super) fn native_child_id(request: &Value) -> Option<String> {
  let result = tool_result(request, "subagent")?;
  let (_, after) = result.split_once("sessionID: ")?;
  let (id, _) = after.split_once(')')?;
  id.starts_with("ses_").then(|| id.to_owned())
}

pub(super) fn has_child_prompt(request: &Value, prompt: &str) -> bool {
  has_message(request, "user", prompt) && has_message(request, "user", "You are a subagent spawned by another session.")
}

async fn scripted_model() -> TestResult<ModelServer> {
  let spawned = AtomicBool::new(false);
  let child_steps = AtomicUsize::new(0);
  ModelServer::start_with_request_override(Vec::new(), move |request| {
    if has_message(
      request,
      "system",
      "You name conversations so the user can find them later",
    ) {
      return Some(ModelStep::text("OpenCode child attention fixture"));
    }
    if has_child_prompt(request, CHILD_PROMPT) {
      return match child_steps.fetch_add(1, Ordering::SeqCst) {
        0 => Some(ModelStep::tool_call(
          "question",
          json!({
            "questions": [{
              "header": "Child fixture color",
              "question": QUESTION,
              "options": [
                {"label": "Amber child fixture", "description": "First local fixture choice"},
                {"label": ANSWER, "description": "Second local fixture choice"}
              ]
            }]
          }),
        )),
        1 => Some(write_step(ALLOWED_PATH, ALLOWED_CONTENT)),
        2 => Some(write_step(DENIED_PATH, DENIED_CONTENT)),
        _ => None,
      };
    }
    if has_current_prompt(request, SPAWN_PROMPT) && !spawned.swap(true, Ordering::SeqCst) {
      return Some(ModelStep::tool_call(
        "subagent",
        json!({
          "agent": "fixture_child",
          "description": "Ask in the fixture child",
          "prompt": CHILD_PROMPT,
        }),
      ));
    }
    Some(ModelStep::text("Local OpenCode parent fixture response."))
  })
  .await
}

fn write_step(path: &str, content: &str) -> ModelStep {
  ModelStep::tool_call("shell", json!({"command": format!("printf '%s' {content} > {path}")}))
}
