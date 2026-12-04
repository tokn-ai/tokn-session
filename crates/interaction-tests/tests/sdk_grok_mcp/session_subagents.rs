use super::{
  GrokFixtureSpawn, configure_model, foreground_requests, has_user_message, is_title_request,
  wait_for_grok_fixture_child, wait_for_idle_instance, wait_for_input_admission, wait_for_ready_session,
};
use serde_json::json;
use std::{
  collections::BTreeSet,
  env, fs,
  path::{Path, PathBuf},
  sync::Mutex,
};
use tokn_interaction_tests::{ModelServer, ModelStep, TestResult};
use tokn_session_sdk::{
  Client, CreateSession, InputDeliveryStatus, Message, Provider, Session, Uuid, grok::GrokSubagent,
};

const NAMESPACE: &str = "tokn-session";
const PROJECT_AGENT: &str = "project-only-fixture";
const INITIAL_AGENT: &str = "initial-session-fixture";
const REPLACEMENT_AGENT: &str = "replacement-session-fixture";
const FIRST_PROMPT: &str = "Inspect custom subagents on the first fixture turn.";
const PLAIN_PROMPT: &str = "Inspect custom subagents in the independent fixture session.";
const PLAIN_ATTACHED_PROMPT: &str = "Inspect custom subagents after manually reattaching the plain fixture session.";
const BOUND_PROMPT: &str = "Inspect custom subagents before reattaching this session.";
const REPLACED_PROMPT: &str = "Inspect custom subagents after replacing the saved definitions.";
const CLEARED_PROMPT: &str = "Inspect custom subagents after clearing the saved definitions.";
const SPAWN_DESCRIPTION: &str = "Run the registered local fixture child";

#[derive(Clone, Copy)]
struct ChildProbe {
  name: &'static str,
  parent_prompt: &'static str,
  child_prompt: &'static str,
  child_result: &'static str,
}

const INITIAL_CHILD: ChildProbe = ChildProbe {
  name: INITIAL_AGENT,
  parent_prompt: "Run the first registered fixture subagent.",
  child_prompt: "Produce the initial scoped fixture response.",
  child_result: "Initial scoped child result from the loopback model.",
};
const REPLACEMENT_CHILD: ChildProbe = ChildProbe {
  name: REPLACEMENT_AGENT,
  parent_prompt: "Run the replacement registered fixture subagent.",
  child_prompt: "Produce the replacement scoped fixture response.",
  child_result: "Replacement scoped child result from the loopback model.",
};

#[tokio::test]
#[ignore = "requires pinned native Grok in the network-disabled SDK Docker runner"]
async fn sdk_preserves_grok_session_subagent_isolation() -> TestResult {
  let root = PathBuf::from(env::var_os("TOKN_SDK_TEST_ROOT").ok_or("Missing fixture home")?);
  let cli = PathBuf::from(env::var_os("TOKN_SDK_TEST_CLI").ok_or("Missing fixture CLI")?);
  let grok_home = PathBuf::from(env::var_os("GROK_HOME").ok_or("Missing isolated Grok home")?);
  let model = fixture_model().await?;
  let config = configure_model(&grok_home, &model)?;
  let project_dir = root.join("session-subagents");
  let project_definition = definition(PROJECT_AGENT)?.render()?;
  let project_path = project_dir.join(project_definition.relative_path());
  fs::create_dir_all(project_path.parent().ok_or("Missing project definition directory")?)?;
  fs::write(&project_path, project_definition.markdown())?;

  assert!(Client::connect().await?.is_none());
  let client = Client::connect_or_start(&cli).await?;
  let project = client.register_project(&project_dir).await?;
  let initial = vec![definition(INITIAL_AGENT)?];
  let replacement = vec![definition(REPLACEMENT_AGENT)?];
  let draft = client
    .prepare_session(&project, Provider::Grok, FIRST_PROMPT)
    .await?
    .with_initial_grok_subagents(initial.clone())?;
  let draft: CreateSession = serde_json::from_value(serde_json::to_value(draft)?)?;
  let session = client.create_session(&draft).await?;
  wait_for_ready_session(&session).await?;
  check_model_subagents(&model, FIRST_PROMPT, Some(INITIAL_AGENT))?;
  let key = session.session_key().await?;
  let original_native = native_id(&session).await?;
  let original_instance = wait_for_idle_instance(&session).await?;
  execute_child(&session, &model, INITIAL_CHILD).await?;
  let expected = session.grok_subagent_configuration().await?;
  assert_eq!(expected.session_key, key);
  assert_eq!(expected.agent_names, [format!("{NAMESPACE}:{INITIAL_AGENT}")]);
  check_saved_subagents(&session, expected.revision, &initial, true).await?;
  let altered_draft = draft.clone().with_initial_grok_subagents(replacement.clone())?;
  assert_eq!(draft.request_id, altered_draft.request_id);
  assert!(client.recover_session(&altered_draft, Some(&key)).await.is_err());

  let plain_draft = client.prepare_session(&project, Provider::Grok, PLAIN_PROMPT).await?;
  let plain = client.create_session(&plain_draft).await?;
  wait_for_ready_session(&plain).await?;
  let plain_native = native_id(&plain).await?;
  let plain_instance = wait_for_idle_instance(&plain).await?;
  assert_ne!(plain_native, original_native);
  assert_ne!(plain_instance, original_instance);
  assert!(plain.grok_subagent_configuration().await?.agent_names.is_empty());
  check_model_subagents(&model, PLAIN_PROMPT, None)?;

  let plain_instance = reattach_after_close(&client, &plain, &model, &plain_instance).await?;
  assert_eq!(native_id(&plain).await?, plain_native);
  assert_ne!(plain_instance, original_instance);
  send_probe(&plain, PLAIN_ATTACHED_PROMPT).await?;
  check_model_subagents(&model, PLAIN_ATTACHED_PROMPT, None)?;
  check_project_definition(&project_path, project_definition.markdown().as_bytes())?;

  let saved = session
    .set_grok_subagent_configuration(&expected, replacement.clone())
    .await?;
  assert_eq!(saved.session_key, key);
  assert_eq!(saved.revision, expected.revision + 1);
  assert_eq!(saved.agent_names, [format!("{NAMESPACE}:{REPLACEMENT_AGENT}")]);
  check_saved_subagents(&session, saved.revision, &replacement, true).await?;
  check_saved_subagents(&session, saved.revision, &initial, false).await?;
  assert!(
    session
      .set_grok_subagent_configuration(&expected, initial.clone())
      .await
      .is_err()
  );
  assert_eq!(session.grok_subagent_configuration().await?.revision, saved.revision);
  send_probe(&session, BOUND_PROMPT).await?;
  assert_eq!(wait_for_idle_instance(&session).await?, original_instance);
  check_model_subagents(&model, BOUND_PROMPT, Some(INITIAL_AGENT))?;

  let updated_instance = reattach_after_close(&client, &session, &model, &original_instance).await?;
  assert_eq!(native_id(&session).await?, original_native);
  assert_ne!(updated_instance, plain_instance);
  send_probe(&session, REPLACED_PROMPT).await?;
  check_model_subagents(&model, REPLACED_PROMPT, Some(REPLACEMENT_AGENT))?;
  execute_child(&session, &model, REPLACEMENT_CHILD).await?;

  let cleared = session.set_grok_subagent_configuration(&saved, Vec::new()).await?;
  assert_eq!(cleared.session_key, key);
  assert_eq!(cleared.revision, saved.revision + 1);
  assert!(cleared.agent_names.is_empty());
  check_saved_subagents(&session, cleared.revision, &[], true).await?;
  check_saved_subagents(&session, cleared.revision, &replacement, false).await?;
  assert_eq!(session.grok_subagent_configuration().await?.revision, cleared.revision);

  let cleared_instance = reattach_after_close(&client, &session, &model, &updated_instance).await?;
  assert_eq!(
    cleared_instance, plain_instance,
    "Clearing the plugin should restore the ordinary project runtime"
  );
  let recovered = client
    .recover_session(&draft, Some(&key))
    .await?
    .ok_or("Missing original prepared launch receipt")?;
  assert_eq!(native_id(&recovered).await?, original_native);
  send_probe(&recovered, CLEARED_PROMPT).await?;
  check_model_subagents(&model, CLEARED_PROMPT, None)?;
  check_project_definition(&project_path, project_definition.markdown().as_bytes())?;
  assert_eq!(fs::read_to_string(grok_home.join("config.toml"))?, config);
  client.shutdown().await?;
  Ok(())
}

fn definition(name: &str) -> TestResult<GrokSubagent> {
  Ok(GrokSubagent::new(
    name,
    format!("Harmless definition for {name}"),
    instructions(name),
  )?)
}

fn instructions(name: &str) -> String {
  format!("Use the registered fixture instructions for {name}.")
}

async fn check_saved_subagents(
  session: &Session,
  revision: u64,
  desired: &[GrokSubagent],
  expected_match: bool,
) -> TestResult {
  let compared = session.compare_grok_subagent_configuration(desired.to_vec()).await?;
  assert_eq!(compared.revision, revision);
  assert_eq!(compared.matches_current, expected_match);
  Ok(())
}

async fn fixture_model() -> TestResult<ModelServer> {
  let spawned = Mutex::new(BTreeSet::new());
  ModelServer::start_with_request_override(Vec::new(), move |request| {
    if is_title_request(request) {
      return Some(ModelStep::tool_call(
        "session_title",
        json!({"session_title": "Grok session subagent fixture"}),
      ));
    }
    let mut spawned = spawned.lock().unwrap();
    for child in [INITIAL_CHILD, REPLACEMENT_CHILD] {
      if has_user_message(request, child.child_prompt) {
        return Some(ModelStep::text(child.child_result));
      }
      if has_user_message(request, child.parent_prompt) && spawned.insert(child.parent_prompt) {
        return Some(ModelStep::tool_call(
          "spawn_subagent",
          json!({
            "subagent_type": format!("{NAMESPACE}:{}", child.name),
            "description": SPAWN_DESCRIPTION,
            "prompt": child.child_prompt,
            "run_in_background": false,
          }),
        ));
      }
    }
    Some(ModelStep::text("Local fixture response."))
  })
  .await
}

async fn execute_child(session: &Session, model: &ModelServer, probe: ChildProbe) -> TestResult {
  let parent = Message::new(Uuid::new_v4(), probe.parent_prompt);
  assert_eq!(session.begin_send(&parent).await?.status, InputDeliveryStatus::Pending);
  let qualified = format!("{NAMESPACE}:{}", probe.name);
  let child = wait_for_grok_fixture_child(
    session,
    model,
    GrokFixtureSpawn {
      agent: &qualified,
      prompt: probe.child_prompt,
      description: SPAWN_DESCRIPTION,
      background: false,
    },
  )
  .await?;
  let custom_instructions = instructions(probe.name);
  assert!(
    child["messages"].as_array().is_some_and(|messages| {
      messages
        .iter()
        .any(|message| message["role"] == "system" && message["content"].to_string().contains(&custom_instructions))
    }),
    "The native child model did not receive the registered instructions for {qualified}"
  );
  wait_for_input_admission(session, &parent).await?;
  wait_for_idle_instance(session).await?;
  let requests = foreground_requests(model);
  assert!(
    requests
      .iter()
      .any(|request| has_user_message(request, probe.parent_prompt)
        && request["messages"]
          .as_array()
          .is_some_and(|messages| messages.iter().any(|message| {
            message["role"] == "tool" && message["content"].to_string().contains(probe.child_result)
          }))),
    "The native parent model did not receive the child result for {qualified}"
  );
  assert_eq!(
    requests
      .iter()
      .filter(|request| has_user_message(request, probe.child_prompt))
      .count(),
    1,
    "The fixture prompted the native child more than once"
  );
  Ok(())
}

fn model_subagents(model: &ModelServer, prompt: &str) -> TestResult<String> {
  let requests = foreground_requests(model);
  let request = requests
    .iter()
    .find(|request| request["messages"].to_string().contains(prompt))
    .ok_or_else(|| format!("No Grok model request for {prompt:?}"))?;
  let tool = request["tools"]
    .as_array()
    .and_then(|tools| tools.iter().find(|tool| tool["function"]["name"] == "spawn_subagent"))
    .ok_or("The Grok model request did not advertise spawn_subagent")?;
  Ok(tool.to_string())
}

fn check_model_subagents(model: &ModelServer, prompt: &str, expected: Option<&str>) -> TestResult {
  let catalog = model_subagents(model, prompt)?;
  assert!(
    catalog.contains(PROJECT_AGENT),
    "The existing project agent is missing for {prompt:?}"
  );
  for name in [INITIAL_AGENT, REPLACEMENT_AGENT] {
    let qualified = format!("{NAMESPACE}:{name}");
    assert_eq!(
      catalog.contains(&qualified),
      expected == Some(name),
      "Unexpected model catalog for {prompt:?}: {catalog}"
    );
  }
  Ok(())
}

async fn send_probe(session: &Session, prompt: &str) -> TestResult {
  let receipt = session.send(&Message::new(Uuid::new_v4(), prompt)).await?;
  assert_eq!(receipt.status, InputDeliveryStatus::Accepted, "{}", receipt.message);
  wait_for_idle_instance(session).await?;
  Ok(())
}

async fn native_id(session: &Session) -> TestResult<String> {
  session
    .snapshot()
    .await?
    .and_then(|snapshot| snapshot.session_id)
    .ok_or_else(|| "Grok did not record a native session ID".into())
}

async fn reattach_after_close(
  client: &Client,
  session: &Session,
  model: &ModelServer,
  instance_id: &str,
) -> TestResult<String> {
  let inventory = client.runtime_inventory().await?;
  let runtime = inventory
    .runtimes
    .iter()
    .find(|runtime| runtime.instance_id == instance_id)
    .ok_or("Could not find the observed Grok runtime")?;
  assert!(client.close_runtime(Uuid::new_v4(), runtime).await?);
  let count = model.requests().len();
  let attachment = session.attach().await?;
  assert_eq!(attachment.session_key, session.session_key().await?);
  assert_ne!(attachment.instance_id, instance_id);
  assert_eq!(
    model.requests().len(),
    count,
    "Reattaching should leave model requests unchanged"
  );
  Ok(attachment.instance_id)
}

fn check_project_definition(path: &Path, original: &[u8]) -> TestResult {
  assert_eq!(
    fs::read(path)?.as_slice(),
    original,
    "Session definitions changed the existing project agent"
  );
  let siblings: Vec<_> = fs::read_dir(path.parent().ok_or("Missing project agent directory")?)?
    .map(|entry| entry.map(|entry| entry.file_name()))
    .collect::<std::io::Result<_>>()?;
  assert_eq!(
    siblings,
    [path.file_name().ok_or("Missing project agent filename")?.to_os_string()],
    "Session definitions added files to the project agent directory"
  );
  Ok(())
}
