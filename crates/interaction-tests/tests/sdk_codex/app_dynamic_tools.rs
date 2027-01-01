use super::{MODEL, has_current_prompt, launch, model_config, model_tools, only_runtime, profile_input, wait_idle};
use serde_json::{Value, json};
use std::{env, fs, path::PathBuf, time::Duration};
use tokn_interaction_tests::{ModelGate, ModelServer, ModelStep, ModelToolCall, TestResult};
use tokn_session_sdk::{
  AppToolReceiptStatus, AppToolResult, Client, Error, ErrorKind, Event, Events, InputDeliveryStatus, Message,
  PendingAppToolCall, Provider, Session, Uuid, codex::CodexDynamicTool,
};

const PROFILE: &str = "Offline Codex app tool fixture";
const NAMESPACE: &str = "fixture";
const LOOKUP: &str = "lookup";
const DESCRIPTION: &str = "Look up a synthetic fixture note.";
const PLAIN: &str = "Reply without calling an app tool.";
const FINISHED: &str = "Offline Codex app tool fixture turn finished.";

struct AppTurn {
  prompt: &'static str,
  call_id: &'static str,
  note: &'static str,
}

const FIRST: AppTurn = AppTurn {
  prompt: "Ask the fixture app for the first synthetic note.",
  call_id: "call_app_fixture_first",
  note: "first-offline-note",
};
const COLD: AppTurn = AppTurn {
  prompt: "Ask the fixture app for the note after reopening.",
  call_id: "call_app_fixture_cold",
  note: "cold-offline-note",
};
const INTERRUPT: AppTurn = AppTurn {
  prompt: "Ask the fixture app for the note that will be interrupted.",
  call_id: "call_app_fixture_interrupted",
  note: "interrupted-offline-note",
};

#[tokio::test]
#[ignore = "requires the pinned Codex CLI package in the network-disabled SDK Docker runner"]
async fn sdk_completes_codex_app_tool_calls_on_the_exact_session() -> TestResult {
  let root = PathBuf::from(env::var_os("TOKN_SDK_TEST_ROOT").ok_or("Missing fixture home")?);
  let cli = PathBuf::from(env::var_os("TOKN_SDK_TEST_CLI").ok_or("Missing fixture CLI")?);
  let codex_home = PathBuf::from(env::var_os("CODEX_HOME").ok_or("Missing isolated Codex home")?);
  let executable = env::var("TOKN_SESSION_CODEX_EXECUTABLE")?;
  let project_dir = root.join("codex-app-tool-project");
  fs::create_dir(&project_dir)?;
  let notes = project_dir.join("notes.txt");
  let note_bytes = b"An untouched local fixture project file.\n";
  fs::write(&notes, note_bytes)?;
  let cold_continuation = ModelGate::default();
  let model = ModelServer::start_with_request_override(Vec::new(), {
    let gate = cold_continuation.clone();
    move |request| model_step(request, &gate)
  })
  .await?;
  fs::create_dir_all(&codex_home)?;
  let config_path = codex_home.join("config.toml");
  let config = model_config(&project_dir, &model, MODEL, "disabled");
  fs::write(&config_path, &config)?;

  assert!(Client::connect().await?.is_none());
  let client = Client::connect_or_start(&cli).await?;
  let project = client.register_project(&project_dir).await?;
  let profiles = client
    .save_runtime_profile(
      client.runtime_profiles().await?.revision,
      profile_input(PROFILE, executable, &project_dir, &codex_home, false),
    )
    .await?;
  let profile_id = &profiles
    .profiles
    .iter()
    .find(|profile| profile.name == PROFILE)
    .ok_or("Missing fixture profile")?
    .profile_id;
  let (_, sibling) = launch(&client, &project, profile_id, PLAIN).await?;
  let plain_tools = model_tools(&model, 1, PLAIN).await?;
  assert!(plain_tools.iter().all(|tool| tool["name"] != NAMESPACE));
  wait_idle(&sibling).await?;
  let runtime = only_runtime(&client, profile_id, profiles.revision).await?;
  let sibling_attachment = sibling.attach().await?;
  assert_eq!(sibling_attachment.instance_id, runtime.instance_id);
  let sibling_key = sibling_attachment.session_key;

  let draft = client
    .prepare_session_using(
      &project,
      Provider::Codex,
      Some(profile_id),
      Uuid::new_v4(),
      FIRST.prompt,
    )
    .await?
    .with_codex_dynamic_tools(vec![CodexDynamicTool {
      namespace: NAMESPACE.into(),
      name: LOOKUP.into(),
      description: DESCRIPTION.into(),
      input_schema: schema(),
    }])?;
  let mut events = ready_events(&client).await?;
  let session = client.create_session(&draft).await?;
  let announced_key = wait_for_launch_binding(&mut events, draft.request_id).await?;
  let observed = wait_for_app_turn(&session, &model, 2, &FIRST).await?;
  let key = session.session_key().await?;
  assert_eq!(announced_key, key);
  drop(events);
  let first_native_id = session
    .snapshot()
    .await?
    .and_then(|snapshot| snapshot.session_id)
    .ok_or("Missing native Codex thread ID")?;
  assert_eq!(
    session.control_status().await?.instance_id.as_deref(),
    Some(runtime.instance_id.as_str())
  );
  assert!(sibling.pending_app_tool_calls().await?.is_empty());
  assert!(session.pending_interactions().await?.is_empty());

  let request_id = Uuid::new_v4();
  let result = AppToolResult {
    success: true,
    text: "First synthetic result supplied by the fixture app.".into(),
  };
  let saved = serde_json::to_vec(&observed)?;
  let client = Client::connect().await?.ok_or("Missing running fixture daemon")?;
  let events = ready_events(&client).await?;
  let by_key = client.session_by_key(key.clone());
  let observed: PendingAppToolCall = serde_json::from_slice(&saved)?;
  let recovered = by_key.pending_app_tool_calls().await?;
  assert_eq!(recovered.len(), 1);
  assert_eq!(recovered[0].call(), observed.call());
  drop(events);
  let warm = by_key.attach().await?;
  assert_eq!(warm.session_key, key);
  assert_eq!(warm.instance_id, runtime.instance_id);
  assert_eq!(
    by_key.control_status().await?.runtime_id.as_deref(),
    Some(runtime.runtime_id.as_str())
  );
  assert_eq!(
    session
      .snapshot()
      .await?
      .and_then(|snapshot| snapshot.session_id)
      .as_deref(),
    Some(first_native_id.as_str())
  );
  let after_attach = by_key.pending_app_tool_calls().await?;
  assert_eq!(after_attach.len(), 1);
  assert_eq!(after_attach[0].call(), observed.call());
  assert_eq!(model.requests().len(), 2, "Warm attachment replayed model input");
  assert_eq!(
    by_key.app_tool_receipt(&observed, request_id, &result).await?,
    AppToolReceiptStatus::Unknown
  );
  assert!(matches!(
    sibling
      .respond_to_app_tool_call(&observed, request_id, result.clone())
      .await,
    Err(Error::InvalidRequest(_))
  ));
  assert_eq!(
    model.requests().len(),
    2,
    "Observation or wrong-thread response advanced the model"
  );
  assert_eq!(
    by_key
      .respond_to_app_tool_call(&observed, request_id, result.clone())
      .await?,
    AppToolReceiptStatus::Sent
  );
  let client = Client::connect().await?.ok_or("Missing running fixture daemon")?;
  let receipt_session = client.session_by_key(key.clone());
  assert_eq!(
    receipt_session.app_tool_receipt(&observed, request_id, &result).await?,
    AppToolReceiptStatus::Sent
  );
  assert_eq!(
    session
      .respond_to_app_tool_call(&observed, request_id, result.clone())
      .await?,
    AppToolReceiptStatus::Sent
  );
  assert!(matches!(
    session
      .respond_to_app_tool_call(
        &observed,
        request_id,
        AppToolResult {
          success: true,
          text: "Conflicting synthetic response for the same request ID.".into(),
        }
      )
      .await,
    Err(Error::Interaction(error)) if error.kind == ErrorKind::Conflict
  ));
  assert_model_result(&model, 3, &FIRST, &result).await?;
  wait_idle(&session).await?;
  assert!(by_key.pending_app_tool_calls().await?.is_empty());
  assert_eq!(model.requests().len(), 3, "Retry sent another result to the model");

  assert!(client.close_runtime(Uuid::new_v4(), &runtime).await?);
  client.shutdown().await?;
  assert!(Client::connect().await?.is_none());
  let client = Client::connect_or_start(&cli).await?;
  let session = client
    .recover_session(&draft, Some(&key))
    .await?
    .ok_or("Missing saved Codex launch receipt")?;
  assert!(session.pending_app_tool_calls().await?.is_empty());
  assert!(matches!(
    session.app_tool_receipt(&observed, request_id, &result).await,
    Err(Error::Interaction(error)) if error.kind == ErrorKind::StaleTarget
  ));
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  assert_eq!(model.requests().len(), 3);
  let attached = session.attach().await?;
  assert_eq!(attached.session_key, key);
  assert_ne!(attached.instance_id, runtime.instance_id);
  assert_eq!(
    only_runtime(&client, profile_id, profiles.revision).await?.instance_id,
    attached.instance_id
  );
  assert_eq!(
    wait_idle(&session).await?.session_id.as_deref(),
    Some(first_native_id.as_str())
  );
  assert_eq!(model.requests().len(), 3, "Cold attachment sent model input");
  let sibling = client.session_by_key(sibling_key.clone());
  assert_eq!(sibling.attach().await?.instance_id, attached.instance_id);
  assert_eq!(model.requests().len(), 3, "Cold sibling attachment sent model input");

  let mut events = ready_events(&client).await?;
  begin_app_turn(&session, &COLD).await?;
  wait_for_tool_hint(&mut events, &key, &sibling_key, "cold call arrival").await?;
  let current = wait_for_app_turn(&session, &model, 4, &COLD).await?;
  assert!(sibling.pending_app_tool_calls().await?.is_empty());
  assert!(session.pending_interactions().await?.is_empty());
  drop(events);
  assert_ne!(observed.call().turn_id, current.call().turn_id);
  assert!(matches!(
    session
      .respond_to_app_tool_call(&observed, Uuid::new_v4(), result)
      .await,
    Err(Error::Interaction(error)) if error.kind == ErrorKind::StaleTarget
  ));
  assert_eq!(model.requests().len(), 4, "Retired observation advanced the model");
  let result = AppToolResult {
    success: true,
    text: "Cold synthetic result supplied by the fixture app.".into(),
  };
  // Subscribe after the arrival so only a new event can witness removal.
  let mut events = ready_events(&client).await?;
  assert_eq!(
    session
      .respond_to_app_tool_call(&current, Uuid::new_v4(), result.clone())
      .await?,
    AppToolReceiptStatus::Sent
  );
  wait_for_tool_hint(&mut events, &key, &sibling_key, "cold call removal").await?;
  assert_model_result(&model, 5, &COLD, &result).await?;
  assert!(session.pending_app_tool_calls().await?.is_empty());
  assert_eq!(session.control_status().await?.is_running, Some(true));
  drop(events);
  cold_continuation.release();
  wait_idle(&session).await?;

  let mut events = ready_events(&client).await?;
  begin_app_turn(&session, &INTERRUPT).await?;
  wait_for_tool_hint(&mut events, &key, &sibling_key, "interruptible call arrival").await?;
  let interrupted = wait_for_app_turn(&session, &model, 6, &INTERRUPT).await?;
  drop(events);
  let mut events = ready_events(&client).await?;
  let cancel = session
    .cancel_turn(Uuid::new_v4(), &session.control_status().await?)
    .await?;
  assert_eq!(cancel.status, InputDeliveryStatus::Accepted, "{}", cancel.message);
  wait_for_tool_hint(&mut events, &key, &sibling_key, "interrupted call retirement").await?;
  tokio::time::timeout(Duration::from_secs(25), async {
    loop {
      if session.pending_app_tool_calls().await?.is_empty() && session.control_status().await?.is_running == Some(false)
      {
        return Ok::<_, Error>(());
      }
      tokio::time::sleep(Duration::from_millis(80)).await;
    }
  })
  .await
  .map_err(|_| "Interrupted Codex app tool call remained pending")??;
  drop(events);
  assert!(sibling.pending_app_tool_calls().await?.is_empty());
  assert!(session.pending_interactions().await?.is_empty());
  assert!(matches!(
    session
      .respond_to_app_tool_call(&interrupted, Uuid::new_v4(), result)
      .await,
    Err(Error::Interaction(error)) if error.kind == ErrorKind::StaleTarget
  ));
  assert_eq!(
    model.requests().len(),
    6,
    "Interrupted tool call caused another model request"
  );
  assert_eq!(fs::read_to_string(&config_path)?, config);
  assert_eq!(fs::read(notes)?, note_bytes);
  assert_eq!(fs::read_dir(project_dir)?.count(), 1);
  client.shutdown().await?;
  assert!(Client::connect().await?.is_none());
  Ok(())
}

async fn ready_events(client: &Client) -> TestResult<Events> {
  let mut events = client.events().await?;
  let ready = tokio::time::timeout(Duration::from_secs(20), events.next()).await??;
  assert!(matches!(ready, Some(Event::Ready)));
  Ok(events)
}

async fn wait_for_launch_binding(events: &mut Events, request_id: Uuid) -> TestResult<String> {
  tokio::time::timeout(Duration::from_secs(30), async {
    while let Some(event) = events.next().await? {
      if let Event::ManagedSessionChanged(snapshot) = event
        && snapshot.request_id == request_id
        && let Some(key) = snapshot.session_key
      {
        return Ok(key);
      }
    }
    Err("The SDK event stream ended before publishing the launch binding".into())
  })
  .await
  .map_err(|_| "The SDK event stream did not publish the launch binding")?
}

async fn wait_for_tool_hint(events: &mut Events, key: &str, sibling_key: &str, stage: &str) -> TestResult {
  tokio::time::timeout(Duration::from_secs(25), async {
    while let Some(event) = events.next().await? {
      if check_tool_hint(&event, key, sibling_key, stage)? {
        return Ok::<_, Box<dyn std::error::Error + Send + Sync>>(());
      }
    }
    Err(format!("The SDK event stream ended before {stage}").into())
  })
  .await
  .map_err(|_| format!("Missing exact app tool hint for {stage}"))??;

  // Check the rest of this observation window for hints emitted after the
  // exact hint and before the fixture moves on to the next transition.
  match tokio::time::timeout(Duration::from_millis(250), async {
    while let Some(event) = events.next().await? {
      check_tool_hint(&event, key, sibling_key, stage)?;
    }
    Err(format!("The SDK event stream ended during {stage}").into())
  })
  .await
  {
    Ok(result) => result,
    Err(_) => Ok(()),
  }
}

fn check_tool_hint(event: &Event, key: &str, sibling_key: &str, stage: &str) -> TestResult<bool> {
  match event {
    Event::AppToolCallsChanged {
      session_key: Some(event_key),
    } => {
      assert_eq!(event_key, key, "Unexpected app tool event scope during {stage}");
      assert_eq!(event.session_key(), Some(key));
      Ok(true)
    }
    Event::InteractionsChanged {
      session_key: Some(event_key),
    } if event_key == key || event_key == sibling_key => {
      Err(format!("App tool transition {stage} emitted a human interaction hint").into())
    }
    _ => Ok(false),
  }
}

async fn begin_app_turn(session: &Session, turn: &AppTurn) -> TestResult {
  let receipt = session.begin_send(&Message::new(Uuid::new_v4(), turn.prompt)).await?;
  assert!(
    matches!(
      receipt.status,
      InputDeliveryStatus::Pending | InputDeliveryStatus::Accepted
    ),
    "{}",
    receipt.message
  );
  Ok(())
}

async fn wait_for_app_turn(
  session: &Session,
  model: &ModelServer,
  request_count: usize,
  turn: &AppTurn,
) -> TestResult<PendingAppToolCall> {
  let tools = model_tools(model, request_count, turn.prompt).await?;
  let namespace = tools
    .iter()
    .find(|tool| tool["name"] == NAMESPACE)
    .ok_or("Missing app namespace in native model catalog")?;
  assert_eq!(namespace["type"], "namespace");
  let tool = namespace["tools"]
    .as_array()
    .and_then(|tools| tools.iter().find(|tool| tool["name"] == LOOKUP))
    .ok_or("Missing app function in native model catalog")?;
  assert_eq!(tool["description"], DESCRIPTION);
  assert_eq!(tool["parameters"], schema());

  tokio::time::timeout(Duration::from_secs(25), async {
    loop {
      match session.pending_app_tool_calls().await {
        Ok(calls) if calls.is_empty() => (),
        Ok(mut calls) => {
          assert_eq!(calls.len(), 1);
          let observed = calls.pop().ok_or("Missing exact app call")?;
          let call = observed.call();
          assert_eq!(call.id, turn.call_id);
          assert!(!call.turn_id.is_empty());
          assert_eq!(call.namespace, NAMESPACE);
          assert_eq!(call.name, LOOKUP);
          assert_eq!(call.arguments, turn.arguments());
          return Ok(observed);
        }
        Err(Error::SessionNotReady) => (),
        Err(error) => return Err(error.into()),
      }
      tokio::time::sleep(Duration::from_millis(80)).await;
    }
  })
  .await
  .map_err(|_| format!("Codex did not publish app tool call {}", turn.call_id))?
}

async fn assert_model_result(model: &ModelServer, count: usize, turn: &AppTurn, result: &AppToolResult) -> TestResult {
  model_tools(model, count, turn.prompt).await?;
  let requests = model.requests();
  let outputs = requests[count - 1]["input"]
    .as_array()
    .ok_or("Missing Codex model continuation inputs")?;
  assert_eq!(
    outputs
      .iter()
      .filter(|item| item["type"] == "function_call_output"
        && item["call_id"] == turn.call_id
        && item["output"] == result.text)
      .count(),
    1
  );
  Ok(())
}

fn model_step(request: &Value, cold_continuation: &ModelGate) -> Option<ModelStep> {
  for turn in [&FIRST, &COLD, &INTERRUPT] {
    if has_current_prompt(request, turn.prompt)
      && !request["input"].as_array().is_some_and(|items| {
        items
          .iter()
          .any(|item| item["type"] == "function_call_output" && item["call_id"] == turn.call_id)
      })
    {
      return Some(ModelStep::ToolCalls(vec![ModelToolCall {
        id: Some(turn.call_id.into()),
        namespace: Some(NAMESPACE.into()),
        name: LOOKUP.into(),
        arguments: turn.arguments(),
      }]));
    }
  }
  if has_current_prompt(request, COLD.prompt) {
    return Some(ModelStep::Text {
      text: FINISHED.into(),
      delay: Duration::ZERO,
      gate: Some(cold_continuation.clone()),
    });
  }
  Some(ModelStep::text(FINISHED))
}

impl AppTurn {
  fn arguments(&self) -> Value {
    json!({"note": self.note})
  }
}

fn schema() -> Value {
  json!({
    "type": "object",
    "properties": {"note": {"type": "string"}},
    "required": ["note"],
    "additionalProperties": false,
  })
}
