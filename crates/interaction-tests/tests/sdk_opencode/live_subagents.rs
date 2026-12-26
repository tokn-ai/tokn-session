use super::{
  assert_admitted,
  child_attention::{has_child_prompt, launch_root, native_child_id, wait_for_child_history},
  extensions::{has_current_prompt, has_message, wait_for_fixture_request},
  fixture_config, wait_for_status, wait_ready, write_fixture_config,
};
use serde_json::{Value, json};
use std::{collections::BTreeSet, env, fs, path::PathBuf, sync::Mutex, time::Duration};
use tokn_interaction_tests::{ModelGate, ModelServer, ModelStep, TestResult};
use tokn_session_sdk::{
  Client, Error, ErrorKind, ManagedSessionStatus, Message, MutationReceiptStatus, Session, SubagentCancellation,
  Subagents, Uuid,
};

const PARENT_PROMPT: &str = "Prepare the parent for the OpenCode child roster fixture.";
const UNRELATED_PARENT_PROMPT: &str = "Prepare a separate root on the OpenCode child roster runtime.";
const HOLD_PARENT: &str = "Hold this independent native parent reply.";
const PARENT_REPLY: &str = "The independent parent completed its reply.";
const CHILD_AGENT: &str = "roster_child";
const FIRST: Fixture = Fixture {
  spawn: "Spawn the child selected for the fixture interrupt.",
  child: "Hold the selected native child model reply.",
  description: "Selected native roster child",
  reply: "The selected child unexpectedly completed normally.",
};
const SECOND: Fixture = Fixture {
  spawn: "Spawn the sibling child that must keep working.",
  child: "Hold the native sibling model reply.",
  description: "Native roster sibling",
  reply: "The held sibling completed normally.",
};
const UNRELATED: Fixture = Fixture {
  spawn: "Spawn a child under the separate fixture root.",
  child: "Hold the child model reply under the separate root.",
  description: "Native child under the separate root",
  reply: "The unrelated child completed normally.",
};

#[tokio::test]
#[ignore = "run the isolated native provider with scripts/test-sdk-docker.sh"]
async fn sdk_interrupts_only_the_selected_opencode_child() -> TestResult {
  let root = PathBuf::from(env::var_os("TOKN_SDK_TEST_ROOT").ok_or("Run scripts/test-sdk-docker.sh")?);
  let cli = PathBuf::from(env::var_os("TOKN_SDK_TEST_CLI").ok_or("Run scripts/test-sdk-docker.sh")?);
  let project_dir = root.join("live-child-roster");
  fs::create_dir(&project_dir)?;
  let (model, parent_gate, [first_gate, second_gate, unrelated_gate]) = scripted_model().await?;
  let mut config = fixture_config(&model, json!({"*": "deny", "subagent": "allow"}));
  config["agent"] = json!({CHILD_AGENT: {"mode": "subagent", "description": "Wait for a local test response"}});
  write_fixture_config(&root, config)?;

  assert!(Client::connect().await?.is_none());
  let client = Client::connect_or_start(&cli).await?;
  let project = client.register_project(&project_dir).await?;
  let (parent_request, parent, snapshot) = launch_root(&client, &project, &model, PARENT_PROMPT).await?;
  let parent_id = snapshot.session_id.ok_or("Missing exact native parent")?;
  let (_, unrelated, snapshot) = launch_root(&client, &project, &model, UNRELATED_PARENT_PROMPT).await?;
  let unrelated_id = snapshot.session_id.ok_or("Missing unrelated native parent")?;
  assert_ne!(parent_id, unrelated_id);
  let control = parent.control_status().await?;
  let instance = control.instance_id.ok_or("Missing exact native OpenCode instance")?;
  assert_eq!(
    unrelated.control_status().await?.instance_id.as_deref(),
    Some(instance.as_str())
  );

  let first = spawn_child(&parent, &parent_id, &model, FIRST, None).await?;
  let second = spawn_child(&parent, &parent_id, &model, SECOND, Some(&first)).await?;
  let other = spawn_child(&unrelated, &unrelated_id, &model, UNRELATED, None).await?;
  assert_eq!(
    BTreeSet::from([&parent_id, &unrelated_id, &first, &second, &other]).len(),
    5
  );

  let offset = model.requests().len();
  assert_admitted(parent.send(&Message::new(Uuid::new_v4(), HOLD_PARENT)).await?.status);
  wait_for_fixture_request(&model, offset, |request| has_current_prompt(request, HOLD_PARENT)).await?;
  wait_for_status(&parent, ManagedSessionStatus::Running).await?;

  let before_reads = model_turns(&model);
  let observed = wait_for_roster(&parent, &[&first, &second], &[&first, &second]).await?;
  assert!(observed.can_cancel());
  wait_for_roster(&unrelated, &[&other], &[&other]).await?;
  let cancellation = observed.cancellation(&first, Uuid::new_v4())?;
  let serialized = serde_json::to_vec(&cancellation)?;
  assert_eq!(
    parent.subagent_cancellation_receipt(&cancellation).await?,
    MutationReceiptStatus::Unknown,
  );
  assert!(matches!(
    unrelated.submit_subagent_cancellation(&cancellation).await,
    Err(Error::InvalidRequest(_)),
  ));
  assert_eq!(
    model_turns(&model),
    before_reads,
    "Roster or receipt lookup sent model input"
  );

  parent.submit_subagent_cancellation(&cancellation).await?;
  assert_eq!(
    parent.subagent_cancellation_receipt(&cancellation).await?,
    MutationReceiptStatus::Acknowledged,
  );
  wait_for_roster(&parent, &[&first, &second], &[&second]).await?;
  wait_for_roster(&unrelated, &[&other], &[&other]).await?;
  assert_eq!(
    parent.snapshot().await?.map(|snapshot| snapshot.status),
    Some(ManagedSessionStatus::Running)
  );

  // The original admission survives settlement. A different request must prove
  // that the original child is still active, even using the old observation.
  parent.submit_subagent_cancellation(&cancellation).await?;
  let fresh = observed.cancellation(&first, Uuid::new_v4())?;
  match parent.submit_subagent_cancellation(&fresh).await {
    Err(Error::Interaction(error)) if error.kind == ErrorKind::StaleTarget => {}
    result => return Err(format!("Unexpected fresh interrupt result for the inactive child: {result:?}").into()),
  }

  parent_gate.release();
  wait_for_child_report(&model, offset, &first, "cancelled", "Subagent cancelled").await?;
  wait_for_parent_reply(&parent).await?;
  wait_for_roster(&parent, &[&second], &[&second]).await?;
  second_gate.release();
  wait_for_child_report(&model, offset, &second, "completed", SECOND.reply).await?;
  unrelated_gate.release();
  wait_for_child_report(&model, offset, &other, "completed", UNRELATED.reply).await?;
  wait_for_roster(&parent, &[&second], &[]).await?;
  wait_for_roster(&unrelated, &[&other], &[]).await?;
  wait_ready(&parent).await?;
  wait_ready(&unrelated).await?;
  let requests = model.requests();
  for fixture in [FIRST, SECOND, UNRELATED] {
    assert_eq!(
      requests
        .iter()
        .filter(|request| has_child_prompt(request, fixture.child))
        .count(),
      1,
      "Expected exactly one model turn for {}",
      fixture.description,
    );
  }

  let inventory = client.runtime_inventory().await?;
  let [runtime] = inventory.runtimes.as_slice() else {
    return Err("Expected one installed OpenCode runtime instance".into());
  };
  assert_eq!(runtime.instance_id, instance);
  assert!(client.close_runtime(Uuid::new_v4(), runtime).await?);
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  drop((client, parent, unrelated));
  let client = Client::connect()
    .await?
    .ok_or("The SDK daemon did not survive runtime retirement")?;
  let parent = client.session(parent_request);
  let retired: SubagentCancellation = serde_json::from_slice(&serialized)?;
  let before_recovery = model_turns(&model);
  assert_eq!(
    parent.subagent_cancellation_receipt(&retired).await?,
    MutationReceiptStatus::Acknowledged
  );
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  assert_eq!(
    model_turns(&model),
    before_recovery,
    "Recovering the receipt resumed OpenCode"
  );
  first_gate.release();
  client.shutdown().await?;
  assert!(Client::connect().await?.is_none());
  Ok(())
}

#[derive(Clone, Copy)]
struct Fixture {
  spawn: &'static str,
  child: &'static str,
  description: &'static str,
  reply: &'static str,
}

struct ChildScript {
  fixture: Fixture,
  response: Option<ModelStep>,
  spawned: bool,
}

impl ChildScript {
  fn held(fixture: Fixture) -> (Self, ModelGate) {
    let (response, gate) = ModelStep::gated_text(fixture.reply);
    (
      Self {
        fixture,
        response: Some(response),
        spawned: false,
      },
      gate,
    )
  }
}

async fn scripted_model() -> TestResult<(ModelServer, ModelGate, [ModelGate; 3])> {
  let (first, first_gate) = ChildScript::held(FIRST);
  let (second, second_gate) = ChildScript::held(SECOND);
  let (unrelated, unrelated_gate) = ChildScript::held(UNRELATED);
  let scripts = Mutex::new([first, second, unrelated]);
  let (parent_reply, parent_gate) = ModelStep::gated_text(PARENT_REPLY);
  let parent_reply = Mutex::new(Some(parent_reply));
  let model = ModelServer::start_with_request_override(Vec::new(), move |request| {
    if is_title_request(request) {
      return Some(ModelStep::text("OpenCode child roster fixture"));
    }
    if has_current_prompt(request, HOLD_PARENT) {
      if let Some(step) = parent_reply.lock().unwrap().take() {
        return Some(step);
      }
    }
    let mut scripts = scripts.lock().unwrap();
    if let Some(script) = scripts
      .iter_mut()
      .find(|script| has_child_prompt(request, script.fixture.child))
    {
      return script.response.take();
    }
    if let Some(script) = scripts
      .iter_mut()
      .find(|script| !script.spawned && has_current_prompt(request, script.fixture.spawn))
    {
      script.spawned = true;
      return Some(ModelStep::tool_call(
        "subagent",
        json!({
          "agent": CHILD_AGENT,
          "description": script.fixture.description,
          "prompt": script.fixture.child,
        }),
      ));
    }
    Some(ModelStep::text("Local OpenCode parent fixture reply."))
  })
  .await?;
  Ok((model, parent_gate, [first_gate, second_gate, unrelated_gate]))
}

async fn spawn_child(
  parent: &Session,
  parent_id: &str,
  model: &ModelServer,
  fixture: Fixture,
  previous: Option<&str>,
) -> TestResult<String> {
  let offset = model.requests().len();
  assert_admitted(parent.send(&Message::new(Uuid::new_v4(), fixture.spawn)).await?.status);
  let spawned = wait_for_fixture_request(model, offset, |request| {
    has_current_prompt(request, fixture.spawn)
      && native_child_id(request).is_some_and(|child| Some(child.as_str()) != previous)
  })
  .await
  .map_err(|error| format!("Missing native spawn output for {}: {error}", fixture.description))?;
  let child_id = native_child_id(&spawned).ok_or("Missing native spawned child ID")?;
  wait_for_child_history(parent, parent_id, &child_id).await?;
  wait_for_fixture_request(model, offset, |request| has_child_prompt(request, fixture.child))
    .await
    .map_err(|error| format!("Missing held child response for {}: {error}", fixture.description))?;
  wait_ready(parent).await?;
  Ok(child_id)
}

async fn wait_for_roster(session: &Session, allowed: &[&str], expected: &[&str]) -> TestResult<Subagents> {
  tokio::time::timeout(Duration::from_secs(25), async {
    let expected: BTreeSet<&str> = expected.iter().copied().collect();
    loop {
      let roster = session.subagents().await?;
      let mut ids = BTreeSet::new();
      for child in roster.active() {
        assert_eq!(child.id, child.session_id);
        assert!(
          allowed.contains(&child.id.as_str()),
          "Roster reported a foreign child: {child:?}"
        );
        assert!(
          ids.insert(child.id.as_str()),
          "Duplicate child in the roster: {child:?}"
        );
      }
      if ids == expected {
        return Ok(roster);
      }
      tokio::time::sleep(Duration::from_millis(80)).await;
    }
  })
  .await
  .map_err(|_| {
    format!(
      "OpenCode roster did not converge to the expected {} active children",
      expected.len()
    )
  })?
}

async fn wait_for_child_report(model: &ModelServer, offset: usize, id: &str, state: &str, body: &str) -> TestResult {
  let report = format!("<subagent sessionID=\"{id}\" state=\"{state}\"");
  wait_for_fixture_request(model, offset, |request| {
    has_message(request, "user", &report) && has_message(request, "user", body)
  })
  .await
  .map_err(|error| format!("Missing native {state} child report: {error}"))?;
  Ok(())
}

async fn wait_for_parent_reply(parent: &Session) -> TestResult {
  tokio::time::timeout(Duration::from_secs(25), async {
    loop {
      if parent
        .read_window(tokn_session_sdk::viewer::UpdateLevel::Messages, None)
        .await?
        .timeline()
        .any(|row| {
          row.event_type == "message" && row.role.as_deref() == Some("assistant") && row.summary.contains(PARENT_REPLY)
        })
      {
        return Ok(());
      }
      tokio::time::sleep(Duration::from_millis(80)).await;
    }
  })
  .await
  .map_err(|_| "Interrupting the child prevented the held parent reply from completing")?
}

fn is_title_request(request: &Value) -> bool {
  has_message(
    request,
    "system",
    "You name conversations so the user can find them later",
  )
}

fn model_turns(model: &ModelServer) -> usize {
  model
    .requests()
    .iter()
    .filter(|request| !is_title_request(request))
    .count()
}
