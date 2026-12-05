use super::{configure, is_foreground, wait_idle};
use serde_json::{Value, json};
use std::{
  collections::BTreeSet,
  env, fs,
  path::PathBuf,
  sync::{Arc, Mutex, OnceLock},
  time::Duration,
};
use tokn_interaction_tests::{ModelGate, ModelServer, ModelStep, ModelToolCall, TestResult};
use tokn_session_sdk::{
  Client, DeliveryMode, Error, ErrorKind, InputDeliveryStatus, Message, MutationReceiptStatus, Project, Provider,
  Session, Subagent, SubagentCancellation, Subagents, Uuid,
};

const PROFILE: &str = "Offline ZCode child execution control";
const PARENT_BOOT: &str = "Initialize the ZCode child fixture parent.";
const UNRELATED_BOOT: &str = "Initialize the unrelated ZCode root.";
const SPAWN: &str = "Start the two independent fixture children.";
const RESUME: &str = "Resume the selected fixture child.";
const LEFT: Child = Child {
  description: "Fixture child left",
  prompt: "Hold the initial left fixture child reply.",
  reply: "The original left fixture child finished.",
};
const RIGHT: Child = Child {
  description: "Fixture child right",
  prompt: "Hold the right fixture child reply.",
  reply: "The right fixture child completed independently.",
};
const RESUMED: Child = Child {
  description: LEFT.description,
  prompt: "Hold the resumed left fixture child reply.",
  reply: "The resumed left fixture child finished.",
};

#[tokio::test]
#[ignore = "requires pinned ZCode CLI 0.18.0 in the network-disabled SDK Docker runner"]
async fn sdk_stops_only_the_observed_zcode_child_execution() -> TestResult {
  let root = PathBuf::from(env::var("TOKN_SDK_TEST_ROOT")?);
  let cli = PathBuf::from(env::var("TOKN_SDK_TEST_CLI")?);
  let project_dir = root.join("zcode-child-executions");
  fs::create_dir(&project_dir)?;
  let (model, [left_gate, right_gate, resumed_gate], resume_target) = scripted_model().await?;
  let mut profile = configure(&root, &project_dir, &model)?;
  profile.name = PROFILE.into();
  let config_path = PathBuf::from(env::var("HOME")?).join(".zcode/cli/config.json");
  let mut config: Value = serde_json::from_slice(&fs::read(&config_path)?)?;
  config["features"]["subagent"] = json!(true);
  config["permission"] = json!({
    "mode": "build", "allowedTools": [], "disallowedTools": [], "autoApproveHighRisk": false
  });
  let initial_config = serde_json::to_vec(&config)?;
  fs::write(&config_path, &initial_config)?;

  assert!(Client::connect().await?.is_none());
  let client = Client::connect_or_start(&cli).await?;
  let project = client.register_project(&project_dir).await?;
  let profiles = client
    .save_runtime_profile(client.runtime_profiles().await?.revision, profile)
    .await?;
  let profile = profiles
    .profiles
    .iter()
    .find(|profile| profile.name == PROFILE)
    .ok_or("Missing ZCode child fixture profile")?;
  let parent = launch(&client, &project, &profile.profile_id, &model, PARENT_BOOT).await?;
  let unrelated = launch(&client, &project, &profile.profile_id, &model, UNRELATED_BOOT).await?;
  let parent_config = parent.mcp_configuration().await?;
  let unrelated_config = unrelated.mcp_configuration().await?;
  // Preparing an apply reads the exact resident native generation. This
  // fixture never applies settings or activates a session through that route.
  let parent_activation = parent
    .prepare_mcp_configuration_apply(&parent_config, Uuid::new_v4())
    .await?;
  let unrelated_activation = unrelated
    .prepare_mcp_configuration_apply(&unrelated_config, Uuid::new_v4())
    .await?;
  let parent_id = parent
    .snapshot()
    .await?
    .and_then(|snapshot| snapshot.session_id)
    .ok_or("Missing ZCode parent ID")?;
  let unrelated_id = unrelated
    .snapshot()
    .await?
    .and_then(|snapshot| snapshot.session_id)
    .ok_or("Missing unrelated ZCode parent ID")?;
  assert_ne!(parent_id, unrelated_id);
  assert_eq!(parent_activation.instance_id, unrelated_activation.instance_id);
  assert_eq!(parent_activation.runtime_id, unrelated_activation.runtime_id);
  assert_ne!(parent_activation.session_key, unrelated_activation.session_key);

  send(&parent, SPAWN).await?;
  wait_stream(&left_gate, true, LEFT.prompt).await?;
  wait_stream(&right_gate, true, RIGHT.prompt).await?;
  wait_idle(&parent).await?;
  let before_reads = foreground_count(&model);
  let observed = wait_roster(&parent, "both original children", |active| {
    active.len() == 2 && active.iter().all(|child| child.execution_id.is_some())
  })
  .await?;
  let left = child_named(&observed, LEFT.description)?;
  let right = child_named(&observed, RIGHT.description)?;
  assert_eq!(left.kind, "general-purpose");
  assert_eq!(right.kind, "general-purpose");
  assert_ne!(left.id, right.id);
  assert_ne!(left.execution_id, right.execution_id);
  assert_eq!(
    BTreeSet::from([&parent_id, &unrelated_id, &left.session_id, &right.session_id]).len(),
    4
  );
  assert!(observed.can_cancel());
  assert!(unrelated.subagents().await?.active().is_empty());

  let original = observed.cancellation(&left.id, Uuid::new_v4())?;
  let stale = observed.cancellation(&left.id, Uuid::new_v4())?;
  let serialized = serde_json::to_vec(&original)?;
  assert_eq!(
    parent.subagent_cancellation_receipt(&original).await?,
    MutationReceiptStatus::Unknown
  );
  let wrong_session = unrelated.submit_subagent_cancellation(&original).await;
  assert!(
    matches!(wrong_session, Err(Error::InvalidRequest(_))),
    "{wrong_session:?}"
  );
  let mut forged_parent = serde_json::to_value(&original)?;
  forged_parent["session_key"] = json!(unrelated_activation.session_key);
  forged_parent["request_id"] = json!(Uuid::new_v4());
  let forged_parent: SubagentCancellation = serde_json::from_value(forged_parent)?;
  expect_error(
    unrelated.submit_subagent_cancellation(&forged_parent).await,
    ErrorKind::StaleTarget,
  )?;
  assert!(left_gate.stream_is_open());
  assert!(right_gate.stream_is_open());
  assert_eq!(
    foreground_count(&model),
    before_reads,
    "Observing or rejecting Stop sent model input"
  );

  parent.submit_subagent_cancellation(&original).await?;
  assert_eq!(
    parent.subagent_cancellation_receipt(&original).await?,
    MutationReceiptStatus::Acknowledged
  );
  wait_stream(&left_gate, false, LEFT.prompt).await?;
  assert!(
    right_gate.stream_is_open(),
    "Stopping the left child closed the right child stream"
  );
  wait_roster(&parent, "only the right child after Stop", |active| {
    active == [right.clone()]
  })
  .await?;

  resume_target
    .set(left.id.clone())
    .map_err(|_| "Fixture selected the resume target twice")?;
  send(&parent, RESUME).await?;
  wait_stream(&resumed_gate, true, RESUMED.prompt).await?;
  wait_idle(&parent).await?;
  let resumed = wait_roster(&parent, "the same child with a new execution", |active| {
    active.len() == 2
      && active.contains(&right)
      && active.iter().any(|child| {
        child.id == left.id
          && child.session_id == left.session_id
          && child.execution_id.is_some()
          && child.execution_id != left.execution_id
      })
  })
  .await?;
  assert!(unrelated.subagents().await?.active().is_empty());

  // Receipt replay refers to the first execution. The same UUID cannot be
  // silently reused for the second execution of this same native child.
  let reconnect = Client::connect().await?.ok_or("The SDK daemon stopped unexpectedly")?;
  let parent = reconnect.session_by_key(parent_activation.session_key.clone());
  let original: SubagentCancellation = serde_json::from_slice(&serialized)?;
  let before_stale = foreground_count(&model);
  assert_eq!(
    parent.subagent_cancellation_receipt(&original).await?,
    MutationReceiptStatus::Acknowledged
  );
  parent.submit_subagent_cancellation(&original).await?;
  let reused = resumed.cancellation(&left.id, original.request_id())?;
  expect_error(parent.subagent_cancellation_receipt(&reused).await, ErrorKind::Conflict)?;
  expect_error(parent.submit_subagent_cancellation(&reused).await, ErrorKind::Conflict)?;
  expect_error(
    parent.submit_subagent_cancellation(&stale).await,
    ErrorKind::StaleTarget,
  )?;
  assert!(
    resumed_gate.stream_is_open(),
    "An old receipt or execution stopped the resumed child"
  );
  assert!(right_gate.stream_is_open(), "A stale Stop changed the sibling");
  assert_eq!(
    foreground_count(&model),
    before_stale,
    "Receipt recovery or stale Stop sent model input"
  );

  let new_stop = resumed.cancellation(&left.id, Uuid::new_v4())?;
  parent.submit_subagent_cancellation(&new_stop).await?;
  assert_eq!(
    parent.subagent_cancellation_receipt(&new_stop).await?,
    MutationReceiptStatus::Acknowledged
  );
  wait_stream(&resumed_gate, false, RESUMED.prompt).await?;
  assert!(
    right_gate.stream_is_open(),
    "Stopping the resumed child closed the sibling's stream"
  );
  wait_roster(&parent, "only the sibling after resumed Stop", |active| {
    active == [right.clone()]
  })
  .await?;
  right_gate.release();
  wait_stream(&right_gate, false, RIGHT.prompt).await?;
  wait_for_child_reply(&reconnect, &parent, &parent_id, &right).await?;
  wait_roster(&parent, "no children after the sibling completed", |active| {
    active.is_empty()
  })
  .await?;
  for (session, original) in [(&parent, &parent_activation), (&unrelated, &unrelated_activation)] {
    let current = session
      .prepare_mcp_configuration_apply(&session.mcp_configuration().await?, Uuid::new_v4())
      .await?;
    assert_eq!(current.session_key, original.session_key);
    assert_eq!(current.runtime_id, original.runtime_id);
    assert_eq!(current.instance_id, original.instance_id);
    assert_eq!(current.expected_generation, original.expected_generation);
  }
  let requests = model.requests();
  for child in [LEFT, RIGHT, RESUMED] {
    assert_eq!(
      requests
        .iter()
        .filter(|request| has_current_user(request, child.prompt))
        .count(),
      1,
      "Expected one native model stream for {}",
      child.prompt
    );
  }
  assert_eq!(fs::read(config_path)?, initial_config);
  let inventory = reconnect.runtime_inventory().await?;
  let [runtime] = inventory.runtimes.as_slice() else {
    return Err("Expected only the original ZCode runtime".into());
  };
  assert_eq!(runtime.instance_id, parent_activation.instance_id);
  assert!(reconnect.close_runtime(Uuid::new_v4(), runtime).await?);
  let after_close = model.requests().len();
  expect_error(parent.subagents().await, ErrorKind::Unavailable)?;
  for receipt in [&original, &new_stop] {
    assert_eq!(
      parent.subagent_cancellation_receipt(receipt).await?,
      MutationReceiptStatus::Acknowledged
    );
  }
  assert!(
    reconnect.runtime_inventory().await?.runtimes.is_empty(),
    "Inspection reactivated ZCode"
  );
  assert_eq!(model.requests().len(), after_close);
  reconnect.shutdown().await?;
  assert!(Client::connect().await?.is_none());
  Ok(())
}

#[derive(Clone, Copy)]
struct Child {
  description: &'static str,
  prompt: &'static str,
  reply: &'static str,
}

struct Script {
  child_replies: [Option<ModelStep>; 3],
  spawned: bool,
  resumed: bool,
}

async fn scripted_model() -> TestResult<(ModelServer, [ModelGate; 3], Arc<OnceLock<String>>)> {
  let (left, left_gate) = ModelStep::gated_text(LEFT.reply);
  let (right, right_gate) = ModelStep::gated_text(RIGHT.reply);
  let (resumed, resumed_gate) = ModelStep::gated_text(RESUMED.reply);
  let script = Mutex::new(Script {
    child_replies: [Some(left), Some(right), Some(resumed)],
    spawned: false,
    resumed: false,
  });
  let resume_target = Arc::new(OnceLock::<String>::new());
  let target = resume_target.clone();
  let model = ModelServer::start_with_request_override(Vec::new(), move |request| {
    let mut script = script.lock().unwrap();
    if let Some(index) = [LEFT, RIGHT, RESUMED]
      .iter()
      .position(|child| has_current_user(request, child.prompt))
    {
      return script.child_replies[index].take();
    }
    if has_current_user(request, SPAWN)
      && !script.spawned
      && let Some(agent) = tool_definition(request, "Agent")
    {
      script.spawned = true;
      let accepts_background = agent["parameters"]["properties"].get("run_in_background").is_some();
      return Some(ModelStep::ToolCalls(
        [LEFT, RIGHT]
          .into_iter()
          .enumerate()
          .map(|(index, child)| {
            let mut arguments = json!({
              "description": child.description, "prompt": child.prompt, "subagent_type": "general-purpose"
            });
            if accepts_background {
              arguments["run_in_background"] = json!(true);
            }
            ModelToolCall {
              id: Some(format!("call_fixture_child_{index}")),
              namespace: None,
              name: "Agent".into(),
              arguments,
            }
          })
          .collect(),
      ));
    }
    if has_current_user(request, RESUME)
      && !script.resumed
      && tool_definition(request, "SendMessage").is_some()
      && let Some(id) = target.get()
    {
      script.resumed = true;
      return Some(ModelStep::tool_call_with_id(
        "call_fixture_resume_left",
        "SendMessage",
        json!({"to":id,"message":RESUMED.prompt}),
      ));
    }
    Some(ModelStep::text("Synthetic local ZCode child fixture reply."))
  })
  .await?;
  Ok((model, [left_gate, right_gate, resumed_gate], resume_target))
}

fn has_current_user(request: &Value, prompt: &str) -> bool {
  request["messages"]
    .as_array()
    .and_then(|messages| messages.iter().rfind(|message| message["role"] == "user"))
    .is_some_and(|message| message["content"].to_string().contains(prompt))
}

fn tool_definition<'a>(request: &'a Value, name: &str) -> Option<&'a Value> {
  request["tools"]
    .as_array()?
    .iter()
    .filter_map(|tool| tool.get("function"))
    .find(|function| function["name"] == name)
}

fn foreground_count(model: &ModelServer) -> usize {
  model.requests().iter().filter(|request| is_foreground(request)).count()
}

async fn launch(
  client: &Client,
  project: &Project,
  profile_id: &str,
  model: &ModelServer,
  prompt: &str,
) -> TestResult<Session> {
  let draft = client
    .prepare_session_using(project, Provider::ZCode, Some(profile_id), Uuid::new_v4(), prompt)
    .await?;
  let session = client.create_session(&draft).await?;
  tokio::time::timeout(Duration::from_secs(30), async {
    while !model
      .requests()
      .iter()
      .any(|request| is_foreground(request) && has_current_user(request, prompt))
    {
      tokio::time::sleep(Duration::from_millis(50)).await;
    }
  })
  .await
  .map_err(|_| format!("ZCode did not request the fixture prompt {prompt:?}"))?;
  wait_idle(&session).await?;
  Ok(session)
}

async fn send(session: &Session, prompt: &str) -> TestResult {
  let receipt = session
    .send(&Message::new(Uuid::new_v4(), prompt).with_delivery(DeliveryMode::Queue))
    .await?;
  assert_eq!(receipt.status, InputDeliveryStatus::Accepted, "{receipt:?}");
  Ok(())
}

async fn wait_stream(gate: &ModelGate, open: bool, prompt: &str) -> TestResult {
  tokio::time::timeout(Duration::from_secs(25), async {
    while gate.stream_is_open() != open {
      tokio::time::sleep(Duration::from_millis(50)).await;
    }
  })
  .await
  .map_err(|_| format!("ZCode model stream for {prompt:?} did not become open={open}"))?;
  Ok(())
}

async fn wait_roster(
  session: &Session,
  description: &str,
  accepts: impl Fn(&[Subagent]) -> bool,
) -> TestResult<Subagents> {
  tokio::time::timeout(Duration::from_secs(25), async {
    loop {
      let roster = session.subagents().await?;
      if accepts(roster.active()) {
        return Ok(roster);
      }
      tokio::time::sleep(Duration::from_millis(50)).await;
    }
  })
  .await
  .map_err(|_| format!("ZCode did not report {description}"))?
}

fn child_named(roster: &Subagents, description: &str) -> TestResult<Subagent> {
  roster
    .active()
    .iter()
    .find(|child| child.description == description)
    .cloned()
    .ok_or_else(|| format!("Missing {description} in {roster:?}").into())
}

async fn wait_for_child_reply(client: &Client, parent: &Session, parent_id: &str, child: &Subagent) -> TestResult {
  tokio::time::timeout(Duration::from_secs(30), async {
    loop {
      let children = parent.children(None, 8).await?;
      if let Some(record) = children
        .sessions
        .iter()
        .find(|session| session.session_id == child.session_id)
      {
        assert_eq!(record.parent_session_id.as_deref(), Some(parent_id));
        if client
          .session_by_key(record.session_key.clone())
          .history(None, 50)
          .await?
          .events
          .iter()
          .any(|event| event.role.as_deref() == Some("assistant") && event.summary.contains(RIGHT.reply))
        {
          return Ok(());
        }
      }
      tokio::time::sleep(Duration::from_millis(50)).await;
    }
  })
  .await
  .map_err(|_| "The sibling's native completion was not visible in its indexed history")?
}

fn expect_error<T: std::fmt::Debug>(result: Result<T, Error>, expected_kind: ErrorKind) -> TestResult {
  match result {
    Err(Error::Interaction(error)) if error.kind == expected_kind => Ok(()),
    result => Err(format!("Expected {expected_kind:?}, got {result:?}").into()),
  }
}
