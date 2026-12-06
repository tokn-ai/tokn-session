use super::{
  MODEL, has_current_prompt, is_child_request, launch, model_config, only_runtime, profile_input, spawn_agent_step,
  wait_idle,
};
use std::{env, fs, path::PathBuf, sync::Mutex, time::Duration};
use tokn_interaction_tests::{ModelGate, ModelServer, ModelStep, TestResult};
use tokn_session_sdk::{Client, Error, ErrorKind, Session, Subagent, Subagents, Uuid};

const PROFILE: &str = "Offline Codex active child inspection";
const EXPLORER: Fixture = Fixture {
  parent_prompt: "Spawn the first fixture child and reply locally.",
  child_prompt: "Synthetic active child under the first parent.",
  task: "fixture_roster_explorer",
  role: "explorer",
};
const WORKER: Fixture = Fixture {
  parent_prompt: "Spawn the second fixture child and reply locally.",
  child_prompt: "Synthetic active child under the second parent.",
  task: "fixture_roster_worker",
  role: "worker",
};

#[tokio::test]
#[ignore = "requires the pinned Codex CLI package in the network-disabled SDK Docker runner"]
async fn sdk_reads_active_codex_children_for_the_exact_parent() -> TestResult {
  let root = PathBuf::from(env::var_os("TOKN_SDK_TEST_ROOT").ok_or("Missing fixture home")?);
  let cli = PathBuf::from(env::var_os("TOKN_SDK_TEST_CLI").ok_or("Missing fixture CLI")?);
  let codex_home = PathBuf::from(env::var_os("CODEX_HOME").ok_or("Missing isolated Codex home")?);
  let executable = env::var("TOKN_SESSION_CODEX_EXECUTABLE")?;
  let project_dir = root.join("codex-live-children-project");
  fs::create_dir(&project_dir)?;
  fs::create_dir_all(&codex_home)?;
  let (model, explorer_gate, worker_gate) = scripted_model().await?;
  let config_path = codex_home.join("config.toml");
  let config = format!(
    "{}\n[features]\nmulti_agent_v2 = true\n",
    model_config(&project_dir, &model, MODEL, "disabled"),
  );
  fs::write(&config_path, &config)?;

  assert!(Client::connect().await?.is_none());
  let client = Client::connect_or_start(&cli).await?;
  let project = client.register_project(&project_dir).await?;
  let saved = client
    .save_runtime_profile(
      client.runtime_profiles().await?.revision,
      profile_input(PROFILE, executable, &project_dir, &codex_home, false),
    )
    .await?;
  let profile = saved
    .profiles
    .iter()
    .find(|profile| profile.name == PROFILE)
    .ok_or("Missing saved Codex fixture profile")?;
  let runtime = client
    .start_runtime(Uuid::new_v4(), &profile.profile_id, saved.revision)
    .await?;

  let (_, first) = launch(&client, &project, &profile.profile_id, EXPLORER.parent_prompt).await?;
  model.wait_for_requests(3).await?;
  let first_id = wait_idle(&first)
    .await?
    .session_id
    .ok_or("Missing first Codex parent ID")?;
  let first_observation = wait_for_roster(&first, 1, EXPLORER).await?;
  let first_child = assert_child(&first_observation, EXPLORER)?;
  let (_, second) = launch(&client, &project, &profile.profile_id, WORKER.parent_prompt).await?;
  model.wait_for_requests(6).await?;
  let second_id = wait_idle(&second)
    .await?
    .session_id
    .ok_or("Missing second Codex parent ID")?;
  assert_ne!(first_id, second_id);
  let inventory = only_runtime(&client, &profile.profile_id, saved.revision).await?;
  assert_eq!(inventory.instance_id, runtime.instance_id);
  for parent in [&first, &second] {
    let control = parent.control_status().await?;
    assert_eq!(control.instance_id.as_deref(), Some(runtime.instance_id.as_str()));
  }

  let first_observation = first.subagents().await?;
  let second_observation = wait_for_roster(&second, 1, WORKER).await?;
  let second_child = assert_child(&second_observation, WORKER)?;
  assert_eq!(assert_child(&first_observation, EXPLORER)?.id, first_child.id);
  assert_ne!(first_child.session_id, second_child.session_id);
  for child in [&first_child, &second_child] {
    assert_ne!(child.session_id, first_id);
    assert_ne!(child.session_id, second_id);
  }
  let has_both_children = model.requests();
  assert_eq!(
    has_both_children.len(),
    6,
    "Inspecting the roster sent extra model input"
  );
  for fixture in [EXPLORER, WORKER] {
    let child_requests = has_both_children
      .iter()
      .filter(|request| is_child_request(request, fixture.child_prompt))
      .count();
    assert_eq!(child_requests, 1, "Expected one held native {} child", fixture.role);
  }

  match first
    .cancel_subagent(&first_observation, &first_child.id, Uuid::new_v4())
    .await
  {
    Err(Error::Interaction(error)) if error.kind == ErrorKind::Unsupported => {}
    result => return Err(format!("Unexpected Codex child cancellation result: {result:?}").into()),
  }
  assert_eq!(assert_child(&first.subagents().await?, EXPLORER)?.id, first_child.id);
  assert_eq!(
    model.requests().len(),
    6,
    "Unsupported child cancellation sent model input"
  );

  explorer_gate.release();
  let completed = wait_for_roster(&first, 0, EXPLORER).await?;
  assert!(!completed.can_cancel());
  assert_eq!(assert_child(&second.subagents().await?, WORKER)?.id, second_child.id);
  assert_eq!(model.requests().len(), 6, "Roster reads sent new model input");

  assert!(client.close_runtime(Uuid::new_v4(), &runtime).await?);
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  for parent in [&first, &second] {
    match parent.subagents().await {
      Err(Error::Interaction(error)) if error.kind == ErrorKind::Unavailable => {}
      result => return Err(format!("Expected the retired Codex binding to be unavailable: {result:?}").into()),
    }
  }
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  assert_eq!(model.requests().len(), 6, "Reading the retired roster resumed Codex");
  worker_gate.release();
  client.shutdown().await?;
  assert!(Client::connect().await?.is_none());
  assert_eq!(fs::read_to_string(config_path)?, config);
  Ok(())
}

#[derive(Clone, Copy)]
struct Fixture {
  parent_prompt: &'static str,
  child_prompt: &'static str,
  task: &'static str,
  role: &'static str,
}

struct ScriptEntry {
  fixture: Fixture,
  response: Option<ModelStep>,
  spawned: bool,
}

impl ScriptEntry {
  fn held(fixture: Fixture) -> (Self, ModelGate) {
    let (response, gate) = ModelStep::gated_text("The held child is complete.");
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

async fn scripted_model() -> TestResult<(ModelServer, ModelGate, ModelGate)> {
  let (explorer, explorer_gate) = ScriptEntry::held(EXPLORER);
  let (worker, worker_gate) = ScriptEntry::held(WORKER);
  let entries = Mutex::new([explorer, worker]);
  let model = ModelServer::start_with_request_override(Vec::new(), move |request| {
    let mut entries = entries.lock().unwrap();
    if let Some(entry) = entries
      .iter_mut()
      .find(|entry| is_child_request(request, entry.fixture.child_prompt))
    {
      return entry.response.take();
    }
    let entry = entries
      .iter_mut()
      .find(|entry| has_current_prompt(request, entry.fixture.parent_prompt))?;
    if entry.spawned {
      return Some(ModelStep::text("A harmless local parent reply."));
    }
    entry.spawned = true;
    Some(spawn_agent_step(
      entry.fixture.task,
      entry.fixture.role,
      entry.fixture.child_prompt,
    ))
  })
  .await?;
  Ok((model, explorer_gate, worker_gate))
}

async fn wait_for_roster(session: &Session, expected: usize, fixture: Fixture) -> TestResult<Subagents> {
  tokio::time::timeout(Duration::from_secs(20), async {
    loop {
      let roster = session.subagents().await?;
      assert!(
        roster.active().len() <= 1,
        "Codex returned another child for the {}",
        fixture.role
      );
      if roster.active().len() == expected {
        return Ok(roster);
      }
      tokio::time::sleep(Duration::from_millis(80)).await;
    }
  })
  .await
  .map_err(|_| format!("Expected {expected} active child rows for the {} parent", fixture.role))?
}

fn assert_child(observed: &Subagents, fixture: Fixture) -> TestResult<&Subagent> {
  assert!(!observed.can_cancel(), "The Codex roster advertised child cancellation");
  let [child] = observed.active() else {
    return Err(format!("Expected one active {} child, got {observed:?}", fixture.role).into());
  };
  assert_eq!(child.kind, fixture.role);
  assert_eq!(child.id, child.session_id);
  assert!(!Uuid::parse_str(&child.id)?.is_nil());
  let status = child.codex.as_ref().ok_or("Missing native Codex child status")?;
  assert!(!status.ephemeral, "A durable parent reported an ephemeral child");
  assert!(!status.waiting_on_approval);
  assert!(!status.waiting_on_user_input);
  Ok(child)
}
