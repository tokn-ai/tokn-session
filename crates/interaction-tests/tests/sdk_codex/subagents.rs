use super::{MODEL, has_current_prompt, launch, model_config, only_runtime, profile_input, send_probe, wait_idle};
use serde_json::{Value, json};
use std::{collections::BTreeSet, env, fs, path::PathBuf, sync::Mutex};
use tokn_interaction_tests::{ModelServer, ModelStep, TestResult};
use tokn_session_sdk::{Client, Session, SessionSnapshot, Uuid, codex::CodexSubagent};

const ORDINARY_PROFILE: &str = "Offline Codex profile with native roles";
const MANAGED_PROFILE: &str = "Offline Codex profile with managed child roles";
const CUSTOM: &str = "app_fixture";
const EXPLORER: &str = "explorer";
const USER: &str = "user_fixture";
const CUSTOM_DESCRIPTION: &str = "Benign app-supplied fixture role";
const EXPLORER_DESCRIPTION: &str = "Benign replacement of the explorer role";
const CUSTOM_MARKER: &str = "PRIVATE-CUSTOM-ROLE-MARKER";
const EXPLORER_MARKER: &str = "PRIVATE-EXPLORER-ROLE-MARKER";
const USER_MARKER: &str = "BASELINE-USER-ROLE-MARKER";
const MARKERS: [&str; 3] = [CUSTOM_MARKER, EXPLORER_MARKER, USER_MARKER];
const ORDINARY: Probe = Probe::new("ordinary", EXPLORER, None, false);
const FIRST: Probe = Probe::new("custom", CUSTOM, Some(CUSTOM_MARKER), true);
const REPLACED: Probe = Probe::new("replaced", EXPLORER, Some(EXPLORER_MARKER), true);
const CALLER: Probe = Probe::new("caller", USER, Some(USER_MARKER), true);
const COLD: Probe = Probe::new("cold", CUSTOM, Some(CUSTOM_MARKER), true);
const LIVE: Probe = Probe::new("live", EXPLORER, Some(EXPLORER_MARKER), true);
const RESTORED: Probe = Probe::new("restored", EXPLORER, None, false);
const PROBES: [Probe; 7] = [ORDINARY, FIRST, REPLACED, CALLER, COLD, LIVE, RESTORED];

#[tokio::test]
#[ignore = "requires the pinned Codex CLI package in the network-disabled SDK Docker runner"]
async fn sdk_manages_codex_profile_subagent_roles() -> TestResult {
  let root = PathBuf::from(env::var_os("TOKN_SDK_TEST_ROOT").ok_or("Missing fixture home")?);
  let cli = PathBuf::from(env::var_os("TOKN_SDK_TEST_CLI").ok_or("Missing fixture CLI")?);
  let codex_home = PathBuf::from(env::var_os("CODEX_HOME").ok_or("Missing isolated Codex home")?);
  let executable = env::var("TOKN_SESSION_CODEX_EXECUTABLE")?;
  let project_dir = root.join("codex-child-roles-project");
  fs::create_dir(&project_dir)?;
  let notes = project_dir.join("notes.txt");
  let notes_bytes = b"An existing offline Codex project file.\n";
  fs::write(&notes, notes_bytes)?;

  fs::create_dir_all(&codex_home)?;
  let user_role = codex_home.join("caller-role.toml");
  let user_role_config = format!("developer_instructions = \"Answer locally. {USER_MARKER}\"\n");
  fs::write(&user_role, &user_role_config)?;
  let config_path = codex_home.join("config.toml");
  let model = scripted_model().await?;
  let config = format!(
    "{}\n[features]\nmulti_agent_v2 = true\n\n[agents.{USER}]\n\
     description = \"Benign existing user fixture role\"\nconfig_file = {:?}\n",
    model_config(&project_dir, &model, MODEL, "disabled"),
    user_role.to_string_lossy(),
  );
  fs::write(&config_path, &config)?;
  let roles = vec![
    CodexSubagent {
      name: CUSTOM.into(),
      description: CUSTOM_DESCRIPTION.into(),
      developer_instructions: format!("Answer locally. {CUSTOM_MARKER}"),
    },
    CodexSubagent {
      name: EXPLORER.into(),
      description: EXPLORER_DESCRIPTION.into(),
      developer_instructions: format!("Answer locally. {EXPLORER_MARKER}"),
    },
  ];

  assert!(Client::connect().await?.is_none());
  let client = Client::connect_or_start(&cli).await?;
  let project = client.register_project(&project_dir).await?;
  let ordinary = client
    .save_runtime_profile(
      client.runtime_profiles().await?.revision,
      profile_input(ORDINARY_PROFILE, executable.clone(), &project_dir, &codex_home, true),
    )
    .await?;
  let ordinary_id = profile_id(&ordinary, ORDINARY_PROFILE)?;
  let profiles = client
    .save_runtime_profile(
      ordinary.revision,
      profile_input(MANAGED_PROFILE, executable, &project_dir, &codex_home, false),
    )
    .await?;
  let managed_id = profile_id(&profiles, MANAGED_PROFILE)?;
  client
    .set_codex_subagents(profiles.revision, &managed_id, roles.clone())
    .await?;
  let client = Client::connect().await?.ok_or("Missing running fixture daemon")?;
  let saved = client.runtime_profiles().await?;
  assert_eq!(saved.revision, profiles.revision + 1);
  assert_role_names(&saved, ORDINARY_PROFILE, &[])?;
  assert_role_names(&saved, MANAGED_PROFILE, &[CUSTOM, EXPLORER])?;
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  assert!(model.requests().is_empty());
  let (_, ordinary_session) = launch(&client, &project, &ordinary_id, &ORDINARY.prompt()).await?;
  let ordinary_thread = wait_for_parent(&ordinary_session, ORDINARY).await?.session_id;
  assert_probe(&model, ORDINARY, 0).await?;
  let ordinary_runtime = only_runtime(&client, &ordinary_id, saved.revision).await?;
  assert!(client.close_runtime(Uuid::new_v4(), &ordinary_runtime).await?);

  let (draft, parent) = launch(&client, &project, &managed_id, &FIRST.prompt()).await?;
  let initial = wait_for_parent(&parent, FIRST).await?;
  let session_key = initial.session_key.ok_or("Missing Codex parent session key")?;
  let thread_id = initial.session_id.ok_or("Missing native Codex parent thread")?;
  assert_ne!(ordinary_thread.as_deref(), Some(thread_id.as_str()));
  let runtime = only_runtime(&client, &managed_id, saved.revision).await?;
  assert_probe(&model, FIRST, 3).await?;
  for (probe, previous) in [(REPLACED, 6), (CALLER, 9)] {
    send_probe(&parent, &probe.prompt()).await?;
    assert_probe(&model, probe, previous).await?;
    assert_parent(wait_for_parent(&parent, probe).await?, &session_key, &thread_id);
  }

  assert!(client.close_runtime(Uuid::new_v4(), &runtime).await?);
  client.shutdown().await?;
  assert!(Client::connect().await?.is_none());
  let client = Client::connect_or_start(&cli).await?;
  let recovered = client
    .recover_session(&draft, Some(&session_key))
    .await?
    .ok_or("Missing original Codex parent creation receipt")?;
  assert_parent(
    recovered.snapshot().await?.ok_or("Missing recovered native parent")?,
    &session_key,
    &thread_id,
  );
  let mut different = roles.clone();
  different[0]
    .developer_instructions
    .push_str(" Use a different fixture instruction.");
  for (candidate, expected) in [(roles.as_slice(), true), (different.as_slice(), false)] {
    let comparison = client.compare_codex_subagents(&managed_id, candidate).await?;
    assert_eq!(comparison.profile_id, managed_id);
    assert_eq!(comparison.revision, saved.revision);
    assert_eq!(comparison.matches_current, expected);
  }
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  assert_eq!(model.requests().len(), 12, "Passive recovery sent model input");
  let attachment = recovered.attach().await?;
  let cold_runtime = only_runtime(&client, &managed_id, saved.revision).await?;
  assert_eq!(attachment.session_key, session_key);
  assert_eq!(attachment.instance_id, cold_runtime.instance_id);
  assert_ne!(attachment.instance_id, runtime.instance_id);
  assert_eq!(model.requests().len(), 12, "Cold attach sent model input");
  send_probe(&recovered, &COLD.prompt()).await?;
  assert_probe(&model, COLD, 12).await?;
  assert_parent(wait_for_parent(&recovered, COLD).await?, &session_key, &thread_id);

  assert!(
    client
      .set_codex_subagents(profiles.revision, &managed_id, Vec::new())
      .await
      .is_err(),
    "A stale revision cleared the Codex roles"
  );
  assert_eq!(client.runtime_profiles().await?, saved);
  let cleared = client
    .set_codex_subagents(saved.revision, &managed_id, Vec::new())
    .await?;
  assert_eq!(cleared.revision, saved.revision + 1);
  assert_role_names(&cleared, MANAGED_PROFILE, &[])?;
  let comparison = client.compare_codex_subagents(&managed_id, &[]).await?;
  assert_eq!(comparison.profile_id, managed_id);
  assert_eq!(comparison.revision, cleared.revision);
  assert!(comparison.matches_current);
  send_probe(&recovered, &LIVE.prompt()).await?;
  assert_probe(&model, LIVE, 15).await?;
  wait_for_parent(&recovered, LIVE).await?;
  let live = only_runtime(&client, &managed_id, saved.revision).await?;
  assert_eq!(live.instance_id, cold_runtime.instance_id);
  assert!(client.close_runtime(Uuid::new_v4(), &live).await?);
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  send_probe(&recovered, &RESTORED.prompt()).await?;
  assert_probe(&model, RESTORED, 18).await?;
  assert_parent(wait_for_parent(&recovered, RESTORED).await?, &session_key, &thread_id);
  let restored = only_runtime(&client, &managed_id, cleared.revision).await?;
  assert_ne!(restored.instance_id, live.instance_id);

  client.shutdown().await?;
  assert!(Client::connect().await?.is_none());
  assert_eq!(fs::read_to_string(config_path)?, config);
  assert_eq!(fs::read_to_string(user_role)?, user_role_config);
  assert_eq!(fs::read(notes)?, notes_bytes);
  assert_eq!(fs::read_dir(project_dir)?.count(), 1);
  Ok(())
}

fn profile_id(profiles: &tokn_session_sdk::RuntimeProfiles, name: &str) -> TestResult<String> {
  let profile = profiles
    .profiles
    .iter()
    .find(|profile| profile.name == name)
    .ok_or("Missing saved Codex fixture profile")?;
  Ok(profile.profile_id.clone())
}

fn assert_role_names(profiles: &tokn_session_sdk::RuntimeProfiles, profile_name: &str, names: &[&str]) -> TestResult {
  let profile = profiles
    .profiles
    .iter()
    .find(|profile| profile.name == profile_name)
    .ok_or("Missing saved Codex fixture profile")?;
  assert_eq!(profile.codex_subagent_names, names);
  let public = serde_json::to_string(profile)?;
  for private in MARKERS.into_iter().chain([CUSTOM_DESCRIPTION, EXPLORER_DESCRIPTION]) {
    assert!(
      !public.contains(private),
      "Public Codex profile exposed private role content"
    );
  }
  Ok(())
}

fn assert_parent(snapshot: SessionSnapshot, key: &str, native: &str) {
  assert_eq!(snapshot.session_key.as_deref(), Some(key));
  assert_eq!(snapshot.session_id.as_deref(), Some(native));
}

async fn wait_for_parent(session: &Session, probe: Probe) -> TestResult<SessionSnapshot> {
  wait_idle(session)
    .await
    .map_err(|error| format!("Codex {} role fixture: {error}", probe.task).into())
}

#[derive(Clone, Copy)]
struct Probe {
  task: &'static str,
  role: &'static str,
  marker: Option<&'static str>,
  managed_roles: bool,
}

impl Probe {
  const fn new(task: &'static str, role: &'static str, marker: Option<&'static str>, managed_roles: bool) -> Self {
    Self {
      task,
      role,
      marker,
      managed_roles,
    }
  }

  fn prompt(self) -> String {
    format!("Reply briefly as the parent in the {} role fixture.", self.task)
  }

  fn child_prompt(self) -> String {
    format!("Reply briefly as the child in the {} role fixture.", self.task)
  }

  fn is_child_request(self, request: &Value) -> bool {
    let prompt = self.child_prompt();
    request["input"].as_array().is_some_and(|items| {
      items
        .iter()
        .any(|item| item["type"] == "agent_message" && item.to_string().contains(&prompt))
    })
  }
}

async fn scripted_model() -> TestResult<ModelServer> {
  let spawned = Mutex::new(BTreeSet::new());
  ModelServer::start_with_request_override(Vec::new(), move |request| {
    if PROBES.iter().any(|probe| probe.is_child_request(request)) {
      return Some(ModelStep::text("A harmless local child reply."));
    }
    let probe = PROBES
      .iter()
      .find(|probe| has_current_prompt(request, &probe.prompt()))?;
    if spawned.lock().unwrap().insert(probe.task) {
      return Some(ModelStep::responses_tool_call(
        "collaboration",
        "spawn_agent",
        json!({
          "message": probe.child_prompt(),
          "task_name": format!("fixture_{}", probe.task),
          "agent_type": probe.role,
          "fork_turns": "none",
        }),
      ));
    }
    Some(ModelStep::text("A harmless local parent reply."))
  })
  .await
}

async fn assert_probe(model: &ModelServer, probe: Probe, previous: usize) -> TestResult {
  model
    .wait_for_requests(previous + 3)
    .await
    .map_err(|error| format!("Codex {} role model requests: {error}", probe.task))?;
  let requests = model.requests();
  assert_eq!(
    requests.len(),
    previous + 3,
    "Unexpected model requests for {}",
    probe.task
  );
  let first = &requests[previous];
  assert!(has_current_prompt(first, &probe.prompt()));
  assert_eq!(first["model"], MODEL);
  let spawn = first["tools"]
    .as_array()
    .and_then(|tools| {
      tools
        .iter()
        .find(|tool| tool["type"] == "namespace" && tool["name"] == "collaboration")
    })
    .and_then(|tool| tool["tools"].as_array())
    .and_then(|tools| tools.iter().find(|tool| tool["name"] == "spawn_agent"))
    .ok_or("Codex did not advertise collaboration.spawn_agent")?;
  let schema = spawn.to_string();
  assert!(
    schema.contains(probe.role),
    "Requested child role {} was not available",
    probe.role
  );
  assert!(schema.contains(USER), "Caller-owned child role disappeared");
  assert_eq!(
    schema.contains(CUSTOM),
    probe.managed_roles,
    "Wrong managed role availability"
  );

  let later = &requests[previous + 1..];
  let child = later
    .iter()
    .find(|request| probe.is_child_request(request))
    .ok_or_else(|| format!("Missing actual child model input for {}", probe.task))?;
  let instructions = json!({
    "instructions": child["instructions"],
    "developer_messages": child["input"]
      .as_array()
      .into_iter()
      .flatten()
      .filter(|item| item["role"] == "developer" || item["role"] == "system")
      .collect::<Vec<_>>(),
  })
  .to_string();
  let actual = MARKERS
    .into_iter()
    .filter(|marker| instructions.contains(marker))
    .collect::<Vec<_>>();
  assert_eq!(
    actual,
    probe.marker.into_iter().collect::<Vec<_>>(),
    "Wrong child instructions for {}",
    probe.task
  );

  let call_id = format!("call_local_fixture_{}", previous + 1);
  let output = later
    .iter()
    .find(|request| has_current_prompt(request, &probe.prompt()))
    .and_then(|request| request["input"].as_array())
    .and_then(|items| {
      items
        .iter()
        .find(|item| item["type"] == "function_call_output" && item["call_id"] == call_id)
    })
    .and_then(|item| item["output"].as_str())
    .ok_or_else(|| format!("Missing native spawn acknowledgment for {}", probe.task))?;
  let response: Value = serde_json::from_str(output)?;
  assert_eq!(response["task_name"], format!("/root/fixture_{}", probe.task));
  Ok(())
}
