use super::{MODEL, configure_with_models, install_native_trace, wait_idle};
use serde_json::{Value, json};
use std::{
  collections::BTreeSet,
  env, fs,
  path::{Path, PathBuf},
  sync::Mutex,
  time::Duration,
};
use tokn_interaction_tests::{ModelServer, ModelStep, ModelToolCall, TestResult};
use tokn_session_sdk::{Client, DeliveryMode, FirstInputState, InputDeliveryStatus, Message, Provider, Session, Uuid};

const PROFILE: &str = "Offline ZCode initial tool visibility";
const SIBLING: &str = "Check which tools the ordinary sibling sees.";
const MASKED: &str = "Check which tools the parent sees on its masked first prompt.";
const CHILD: &str = "Check which tools the permission fixture child sees.";
const FOLLOW_UP: &str = "Check which tools the same parent sees on its ordinary follow-up.";
const SIBLING_READ: &str = "call_fixture_sibling_read";
const MASKED_READ: &str = "call_fixture_masked_read";
const CHILD_READ: &str = "call_fixture_child_read";
const ROLE: &str = "fixture-web-visibility";
const ROLE_MARKER: &str = "FIXTURE_ZCODE_FIRST_PROMPT_CHILD_ROLE";
const SENTINEL: &str = "FIXTURE_ZCODE_SAVED_READ_DENIAL";
const WEB_TOOLS: [&str; 2] = ["WebFetch", "WebSearch"];

#[tokio::test]
#[ignore = "requires pinned ZCode CLI 0.18.0 in the network-disabled SDK Docker runner"]
async fn sdk_hides_zcode_tools_for_the_exact_first_prompt() -> TestResult {
  let root = PathBuf::from(env::var("TOKN_SDK_TEST_ROOT")?);
  let cli = PathBuf::from(env::var("TOKN_SDK_TEST_CLI")?);
  let project_dir = root.join("zcode-initial-tool-visibility");
  let agent_dir = project_dir.join(".zcode/agents");
  fs::create_dir_all(&agent_dir)?;
  let role_path = agent_dir.join(format!("{ROLE}.md"));
  let role = format!(
    "---\nname: {ROLE}\ndescription: Synthetic web visibility fixture\ntools: [Read, WebFetch, WebSearch]\n---\n{ROLE_MARKER}\n"
  );
  fs::write(&role_path, &role)?;
  let test_file = project_dir.join("fixture.txt");
  fs::write(&test_file, SENTINEL)?;
  let model = scripted_model(&test_file).await?;
  let mut profile = configure_with_models(&root, &project_dir, &model, &[MODEL], true)?;
  profile.name = PROFILE.into();
  let trace = install_native_trace(&root, &mut profile, true)?;
  let native_config = PathBuf::from(env::var("HOME")?).join(".zcode/cli/config.json");
  let mut config: Value = serde_json::from_slice(&fs::read(&native_config)?)?;
  config["permission"]["disallowedTools"] = json!(["Read"]);
  let config_bytes = serde_json::to_vec(&config)?;
  fs::write(&native_config, &config_bytes)?;
  let model_config = root.join("builtin.json");
  let mut model_rules: Value = serde_json::from_slice(&fs::read(&model_config)?)?;
  model_rules["config"]["modelConfigRules"]["modelRules"][0]["config"]["properties"]["supportsNativeWebSearch"] =
    json!(true);
  fs::write(&model_config, serde_json::to_vec(&model_rules)?)?;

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
    .ok_or("Missing ZCode fixture profile")?;
  let sibling_draft = client
    .prepare_session_using(
      &project,
      Provider::ZCode,
      Some(&profile.profile_id),
      Uuid::new_v4(),
      SIBLING,
    )
    .await?;
  let draft = client
    .prepare_session_using(
      &project,
      Provider::ZCode,
      Some(&profile.profile_id),
      Uuid::new_v4(),
      MASKED,
    )
    .await?
    .with_initial_hidden_tools(WEB_TOOLS)?;
  let serialized = serde_json::to_vec(&draft)?;

  let sibling = client.create_session(&sibling_draft).await?;
  let baseline = observe_root_tools(&model, SIBLING).await?;
  prove_read_denied(&model, SIBLING_READ).await?;
  let sibling_snapshot = wait_idle(&sibling).await?;
  let sibling_id = sibling_snapshot
    .session_id
    .as_deref()
    .ok_or("Missing native sibling session")?;
  let sibling_control = sibling.control_status().await?;
  assert!(
    ["Read", "Agent", "Write", "WebFetch", "WebSearch"]
      .iter()
      .all(|name| baseline.contains(*name))
  );

  let session = client.create_session(&draft).await?;
  let masked_tools = observe_root_tools(&model, MASKED).await?;
  let expected: BTreeSet<_> = baseline
    .iter()
    .filter(|tool| !WEB_TOOLS.contains(&tool.as_str()))
    .cloned()
    .collect();
  assert_eq!(masked_tools, expected);
  prove_read_denied(&model, MASKED_READ).await?;

  let child_request = find_model_request(&model, |request| {
    current_user_has(request, CHILD) && tool(request, "Read").is_some()
  })
  .await?;
  assert!(child_request["messages"].to_string().contains(ROLE_MARKER));
  let child_tools = names(&child_request)?;
  assert_eq!(
    child_tools,
    BTreeSet::from(["Read", "RespondToCoordinator", "WebFetch", "WebSearch"].map(str::to_owned))
  );
  prove_read_denied(&model, CHILD_READ).await?;
  let snapshot = wait_idle_with_children(&session).await?;
  assert_eq!(snapshot.request_id, draft.request_id);
  assert_eq!(snapshot.creation_input_state, Some(FirstInputState::Accepted));
  let key = snapshot.session_key.ok_or("Missing verified ZCode session key")?;
  let native_id = snapshot.session_id.ok_or("Missing native masked session")?;
  assert_ne!(native_id, sibling_id);
  let control = session.control_status().await?;
  assert_eq!(control.runtime_id, sibling_control.runtime_id);
  assert!(control.runtime_id.is_some());
  assert_eq!(control.instance_id, sibling_control.instance_id);
  let instance = control.instance_id.ok_or("Missing shared ZCode instance")?;

  let follow_up = Message::new(Uuid::new_v4(), FOLLOW_UP).with_delivery(DeliveryMode::Queue);
  assert_eq!(session.send(&follow_up).await?.status, InputDeliveryStatus::Accepted);
  assert_eq!(observe_root_tools(&model, FOLLOW_UP).await?, baseline);
  assert_eq!(
    wait_idle(&session).await?.session_id.as_deref(),
    Some(native_id.as_str())
  );

  let wire = fs::read_to_string(&trace)?;
  assert_eq!(wire.lines().filter(|line| *line == "launch").count(), 1);
  let creates = frames(&wire, "create ")?;
  assert_eq!(creates.len(), 2, "Expected one native create for each sibling");
  assert_eq!(
    creates
      .iter()
      .filter_map(|create| create["session"].as_str())
      .collect::<BTreeSet<_>>(),
    BTreeSet::from([sibling_id, native_id.as_str()]),
  );
  assert!(creates.iter().all(|create| create.get("tool_denylist").is_none()));
  let inputs = frames(&wire, "send_text ")?;
  let replies = frames(&wire, "input_accepted ")?;
  assert_eq!((inputs.len(), replies.len()), (3, 3));
  for (id, request, prompt, mask) in [
    (sibling_id, sibling_draft.request_id, SIBLING, &[][..]),
    (native_id.as_str(), draft.request_id, MASKED, &WEB_TOOLS[..]),
    (native_id.as_str(), follow_up.request_id, FOLLOW_UP, &[][..]),
  ] {
    let request = request.to_string();
    let input = inputs
      .iter()
      .find(|row| row["command"] == request)
      .ok_or("Missing exact native input")?;
    assert_eq!(input["session"], id);
    assert_eq!(input["client"], instance);
    assert_eq!(input["prompt"], prompt);
    assert_eq!(
      input["requested_delivery"],
      if prompt == SIBLING { "guide" } else { "queue" }
    );
    assert_eq!(input["hidden"], json!(mask));
    let reply = replies
      .iter()
      .find(|row| row["rpc_id"] == input["rpc_id"])
      .ok_or("Missing native input receipt")?;
    assert_eq!(reply["status"], "accepted");
    assert_eq!(reply["command"], request);
    assert_eq!(reply["input"], request);
    if prompt == MASKED {
      assert_eq!(reply["delivery"], "startNow");
    }
  }

  client.shutdown().await?;
  assert!(Client::connect().await?.is_none());
  drop((client, sibling, session));
  let model_requests = model.requests().len();
  let retained_wire = fs::read_to_string(&trace)?;
  let client = Client::connect_or_start(&cli).await?;
  let draft: tokn_session_sdk::CreateSession = serde_json::from_slice(&serialized)?;
  let changed = draft.clone().with_initial_hidden_tools(["WebFetch"])?;
  let error = match client.recover_session(&changed, Some(&key)).await {
    Err(error) => error,
    Ok(_) => return Err("Changed first-prompt tool mask was accepted by receipt recovery".into()),
  };
  assert!(error.to_string().contains("different content"), "{error}");
  let exact = draft.with_initial_hidden_tools(["WebSearch", "WebFetch"])?;
  let recovered = client
    .recover_session(&exact, Some(&key))
    .await?
    .ok_or("Missing exact first-prompt receipt")?;
  let snapshot = recovered.snapshot().await?.ok_or("Missing recovered ZCode session")?;
  assert_eq!(snapshot.request_id, exact.request_id);
  assert_eq!(snapshot.creation_input_state, Some(FirstInputState::Accepted));
  assert_eq!(snapshot.session_key.as_deref(), Some(key.as_str()));
  assert_eq!(snapshot.session_id.as_deref(), Some(native_id.as_str()));
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  assert_eq!(model.requests().len(), model_requests);
  assert_eq!(fs::read_to_string(&trace)?, retained_wire);
  assert_eq!(fs::read(&native_config)?, config_bytes);
  assert_eq!(fs::read_to_string(&role_path)?, role);
  assert_eq!(fs::read_to_string(&test_file)?, SENTINEL);
  client.shutdown().await?;
  assert!(Client::connect().await?.is_none());
  Ok(())
}

async fn scripted_model(test_file: &Path) -> TestResult<ModelServer> {
  let test_file = test_file.to_path_buf();
  let given = Mutex::new(BTreeSet::new());
  ModelServer::start_with_request_override(Vec::new(), move |request| {
    if let Some((prompt, read_id)) = [(SIBLING, SIBLING_READ), (MASKED, MASKED_READ), (CHILD, CHILD_READ)]
      .into_iter()
      .find(|(prompt, _)| current_user_has(request, prompt))
      && tool(request, "Read").is_some()
      && given.lock().unwrap().insert(prompt)
    {
      let mut calls = vec![ModelToolCall {
        id: Some(read_id.into()),
        namespace: None,
        name: "Read".into(),
        arguments: json!({"file_path": test_file}),
      }];
      if prompt == MASKED
        && let Some(agent) = tool(request, "Agent")
      {
        let mut arguments = json!({"description":"Verify fixture child tools", "prompt":CHILD, "subagent_type":ROLE});
        if agent["parameters"]["properties"].get("run_in_background").is_some() {
          arguments["run_in_background"] = json!(true);
        }
        calls.push(ModelToolCall {
          id: Some("call_fixture_tool_scope_child".into()),
          namespace: None,
          name: "Agent".into(),
          arguments,
        });
      }
      return Some(ModelStep::ToolCalls(calls));
    }
    Some(ModelStep::text("The local visibility fixture finished."))
  })
  .await
}

fn tool<'a>(request: &'a Value, name: &str) -> Option<&'a Value> {
  request["tools"]
    .as_array()?
    .iter()
    .map(|tool| &tool["function"])
    .find(|tool| tool["name"] == name)
}

fn current_user_has(request: &Value, prompt: &str) -> bool {
  request["messages"]
    .as_array()
    .and_then(|messages| messages.iter().rfind(|message| message["role"] == "user"))
    .is_some_and(|message| message["content"].to_string().contains(prompt))
}

fn names(request: &Value) -> TestResult<BTreeSet<String>> {
  assert_eq!(request["model"], MODEL);
  request["tools"]
    .as_array()
    .ok_or("Missing native model tool list")?
    .iter()
    .map(|tool| {
      tool["function"]["name"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| "Missing native tool name".into())
    })
    .collect()
}

async fn find_model_request(model: &ModelServer, predicate: impl Fn(&Value) -> bool) -> TestResult<Value> {
  tokio::time::timeout(Duration::from_secs(30), async {
    loop {
      if let Some(request) = model.requests().into_iter().find(&predicate) {
        return request;
      }
      tokio::time::sleep(Duration::from_millis(50)).await;
    }
  })
  .await
  .map_err(|_| "Missing expected local ZCode model request".into())
}

async fn observe_root_tools(model: &ModelServer, prompt: &str) -> TestResult<BTreeSet<String>> {
  let request = find_model_request(model, |request| {
    current_user_has(request, prompt) && tool(request, "Agent").is_some()
  })
  .await
  .map_err(|error| format!("{error} for {prompt:?}"))?;
  names(&request)
}

fn tool_result<'a>(request: &'a Value, id: &str) -> Option<&'a Value> {
  request["messages"]
    .as_array()?
    .iter()
    .find(|message| message["role"] == "tool" && message["tool_call_id"] == id)
    .map(|result| &result["content"])
}

async fn prove_read_denied(model: &ModelServer, id: &str) -> TestResult {
  let request = find_model_request(model, |request| tool_result(request, id).is_some())
    .await
    .map_err(|error| format!("{error} for native Read result {id}"))?;
  let result = tool_result(&request, id)
    .ok_or("Missing exact native Read result")?
    .to_string();
  assert!(
    result.contains("Permission to use Read has been denied."),
    "{id}: {result}"
  );
  assert!(!result.contains(SENTINEL), "{id} returned the file contents");
  Ok(())
}

async fn wait_idle_with_children(session: &Session) -> TestResult<tokn_session_sdk::SessionSnapshot> {
  tokio::time::timeout(Duration::from_secs(30), async {
    loop {
      let snapshot = wait_idle(session).await?;
      if session.subagents().await?.active().is_empty() {
        return Ok(snapshot);
      }
      tokio::time::sleep(Duration::from_millis(50)).await;
    }
  })
  .await
  .map_err(|_| "ZCode fixture child did not finish")?
}

fn frames(trace: &str, prefix: &str) -> TestResult<Vec<Value>> {
  trace
    .lines()
    .filter_map(|line| line.strip_prefix(prefix))
    .map(|line| Ok(serde_json::from_str(line)?))
    .collect()
}
