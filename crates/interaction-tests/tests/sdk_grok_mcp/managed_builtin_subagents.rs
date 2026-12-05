use super::{
  GrokFixtureSpawn, configure_model, execute_grok_fixture_foreground_child, has_user_message, is_title_request,
  native_id, reattach_after_close, wait_for_idle_instance, wait_for_ready_session,
};
use serde_json::json;
use std::{
  collections::BTreeSet,
  env, fs,
  io::ErrorKind,
  path::{Path, PathBuf},
  sync::Mutex,
};
use tokn_interaction_tests::{ModelServer, ModelStep, TestResult};
use tokn_session_sdk::{
  Client, Error, ErrorKind as InteractionErrorKind, Provider, Session, Uuid,
  grok::{GrokBuiltinSubagent, GrokProjectSubagentState, GrokSubagent},
};

const BUILTIN: GrokBuiltinSubagent = GrokBuiltinSubagent::Explore;
const MANAGED_PATH: &str = ".grok/agents/explore.md";
const CALLER_PATH: &str = ".claude/agents/explore.md";
const DESCRIPTION: &str = "Run the project Explore fixture child";
const CALLER_INSTRUCTIONS: &str = "Follow this caller-owned Explore fixture instruction.";
const INSTALLED_INSTRUCTIONS: &str = "Follow the first managed Explore fixture instruction.";
const UPDATED_INSTRUCTIONS: &str = "Follow the updated managed Explore fixture instruction.";
const FOREIGN_INSTRUCTIONS: &str = "Follow the external project Explore fixture instruction.";
const PHASES: [&str; 5] = ["caller", "installed", "updated", "cleared", "reapplied"];

#[tokio::test]
#[ignore = "requires pinned native Grok in the network-disabled SDK Docker runner"]
async fn sdk_manages_grok_builtin_subagent_lifecycle() -> TestResult {
  let root = PathBuf::from(env::var_os("TOKN_SDK_TEST_ROOT").ok_or("Missing fixture home")?);
  let cli = PathBuf::from(env::var_os("TOKN_SDK_TEST_CLI").ok_or("Missing fixture CLI")?);
  let grok_home = PathBuf::from(env::var_os("GROK_HOME").ok_or("Missing isolated Grok home")?);
  let model = fixture_model().await?;
  let config = configure_model(&grok_home, &model)?;
  let project_dir = root.join("managed-builtin");
  let caller = project_dir.join(CALLER_PATH);
  let managed = project_dir.join(MANAGED_PATH);
  let notes = project_dir.join("notes.txt");
  let note = b"Existing project fixture bytes.\n";
  let original = definition(CALLER_INSTRUCTIONS).render()?;
  fs::create_dir_all(caller.parent().ok_or("Missing caller agent directory")?)?;
  fs::write(&caller, original.markdown())?;
  fs::write(&notes, note)?;

  assert!(Client::connect().await?.is_none());
  let client = Client::connect_or_start(&cli).await?;
  let project = client.register_project(&project_dir).await?;
  let available = client.grok_project_subagent_configuration(&project, BUILTIN).await?;
  assert_eq!(available.state, GrokProjectSubagentState::Available);
  assert_eq!(available.project_id, project.project_id);
  assert_eq!(available.builtin, BUILTIN);
  assert_eq!(Path::new(&available.relative_path), Path::new(MANAGED_PATH));

  let draft = client
    .prepare_session(&project, Provider::Grok, "Initialize the project Explore fixture.")
    .await?;
  let session = client.create_session(&draft).await?;
  wait_for_ready_session(&session).await?;
  let original_native = native_id(&session).await?;
  let original_instance = wait_for_idle_instance(&session).await?;
  execute_explore(&session, &model, "caller", CALLER_INSTRUCTIONS).await?;

  let first = definition(INSTALLED_INSTRUCTIONS);
  let second = definition(UPDATED_INSTRUCTIONS);
  let installed = client
    .set_grok_project_subagent_configuration(&available, Uuid::new_v4(), &first)
    .await?;
  assert_eq!(installed.state, GrokProjectSubagentState::Active);
  assert_eq!(installed.project_instance, available.project_instance);
  assert_ne!(installed.revision, available.revision);
  assert_eq!(Path::new(&installed.relative_path), Path::new(MANAGED_PATH));
  let matched = client
    .compare_grok_project_subagent_configuration(&project, BUILTIN, Some(&first))
    .await?;
  assert!(matched.matches_current);
  assert_eq!(matched.configuration.revision, installed.revision);
  let marker = fs::read_link(&managed)?;
  let marker_metadata = fs::symlink_metadata(&managed)?;
  assert!(marker.is_relative(), "The visible marker included an absolute path");
  assert!(marker_metadata.file_type().is_symlink());
  let private_root = project_dir.canonicalize()?.join(".grok");
  let first_version = managed.canonicalize()?;
  assert!(
    first_version.starts_with(&private_root),
    "The managed definition escaped the project .grok directory"
  );
  let first_bytes = fs::read(&first_version)?;
  assert_protected(&caller, original.markdown().as_bytes())?;
  let installed_instance = attach_same_native(&client, &session, &model, &original_instance, &original_native).await?;
  execute_explore(&session, &model, "installed", INSTALLED_INSTRUCTIONS).await?;

  let updated = client
    .set_grok_project_subagent_configuration(&installed, Uuid::new_v4(), &second)
    .await?;
  assert_eq!(updated.state, GrokProjectSubagentState::Active);
  assert_eq!(updated.project_instance, installed.project_instance);
  assert_ne!(updated.revision, installed.revision);
  let matched = client
    .compare_grok_project_subagent_configuration(&project, BUILTIN, Some(&second))
    .await?;
  assert!(matched.matches_current);
  assert_eq!(matched.configuration.revision, updated.revision);
  let stale = client
    .compare_grok_project_subagent_configuration(&project, BUILTIN, Some(&first))
    .await?;
  assert!(!stale.matches_current);
  assert_eq!(stale.configuration.revision, updated.revision);
  assert_same_marker(&managed, &marker, &marker_metadata)?;
  let second_version = managed.canonicalize()?;
  assert_ne!(second_version, first_version);
  assert!(second_version.starts_with(&private_root));
  assert_eq!(
    fs::read(&first_version)?,
    first_bytes,
    "Updating rewrote the previous immutable definition"
  );
  assert_protected(&caller, original.markdown().as_bytes())?;
  let updated_instance = attach_same_native(&client, &session, &model, &installed_instance, &original_native).await?;
  execute_explore(&session, &model, "updated", UPDATED_INSTRUCTIONS).await?;

  let cleared = client
    .clear_grok_project_subagent_configuration(&updated, Uuid::new_v4())
    .await?;
  assert_eq!(cleared.state, GrokProjectSubagentState::Cleared);
  assert_eq!(cleared.project_instance, installed.project_instance);
  assert_ne!(cleared.revision, updated.revision);
  let matched = client
    .compare_grok_project_subagent_configuration(&project, BUILTIN, None)
    .await?;
  assert!(matched.matches_current);
  assert_eq!(matched.configuration.revision, cleared.revision);
  assert_same_marker(&managed, &marker, &marker_metadata)?;
  assert_eq!(
    fs::read(&managed).unwrap_err().kind(),
    ErrorKind::NotFound,
    "A cleared marker resolved to an agent body"
  );
  assert_protected(&caller, original.markdown().as_bytes())?;
  let cleared_instance = attach_same_native(&client, &session, &model, &updated_instance, &original_native).await?;
  execute_explore(&session, &model, "cleared", CALLER_INSTRUCTIONS).await?;

  let reapplied = client
    .set_grok_project_subagent_configuration(&cleared, Uuid::new_v4(), &first)
    .await?;
  assert_eq!(reapplied.state, GrokProjectSubagentState::Active);
  assert_eq!(reapplied.project_instance, installed.project_instance);
  assert_ne!(reapplied.revision, cleared.revision);
  assert_same_marker(&managed, &marker, &marker_metadata)?;
  assert_eq!(fs::read(&managed)?, first_bytes);
  assert_protected(&caller, original.markdown().as_bytes())?;
  attach_same_native(&client, &session, &model, &cleared_instance, &original_native).await?;
  execute_explore(&session, &model, "reapplied", INSTALLED_INSTRUCTIONS).await?;

  let external = definition(FOREIGN_INSTRUCTIONS).render()?;
  fs::remove_file(&managed)?;
  fs::write(&managed, external.markdown())?;
  let external = external.markdown().as_bytes();
  let foreign = client.grok_project_subagent_configuration(&project, BUILTIN).await?;
  assert_eq!(foreign.state, GrokProjectSubagentState::Detached);
  let clear_error = client
    .clear_grok_project_subagent_configuration(&reapplied, Uuid::new_v4())
    .await
    .expect_err("A stale clear must preserve the caller's replacement");
  assert!(matches!(clear_error, Error::Interaction(error) if error.kind == InteractionErrorKind::Conflict));
  assert_protected(&managed, external)?;
  let set_error = client
    .set_grok_project_subagent_configuration(&foreign, Uuid::new_v4(), &second)
    .await
    .expect_err("Setting a detached marker must preserve the caller's replacement");
  assert!(matches!(set_error, Error::Interaction(error) if error.kind == InteractionErrorKind::Conflict));
  assert_protected(&managed, external)?;
  assert_protected(&caller, original.markdown().as_bytes())?;
  assert_eq!(fs::read(&notes)?.as_slice(), note);
  assert_eq!(fs::read_to_string(grok_home.join("config.toml"))?, config);
  client.shutdown().await?;
  Ok(())
}

fn definition(instructions: &str) -> GrokSubagent {
  GrokSubagent::override_builtin(BUILTIN, DESCRIPTION, instructions)
}

fn assert_same_marker(path: &Path, target: &Path, original: &fs::Metadata) -> TestResult {
  let current = fs::symlink_metadata(path)?;
  assert!(current.file_type().is_symlink());
  assert!(original.file_type().is_symlink());
  assert_eq!(fs::read_link(path)?, target);
  #[cfg(unix)]
  {
    use std::os::unix::fs::MetadataExt;
    assert_eq!(
      (current.dev(), current.ino()),
      (original.dev(), original.ino()),
      "The visible marker was replaced"
    );
  }
  Ok(())
}

fn assert_protected(path: &Path, original: &[u8]) -> TestResult {
  assert!(
    fs::symlink_metadata(path)?.is_file(),
    "The caller's regular file was replaced"
  );
  assert_eq!(fs::read(path)?.as_slice(), original, "The caller's file was changed");
  Ok(())
}

async fn attach_same_native(
  client: &Client,
  session: &Session,
  model: &ModelServer,
  instance: &str,
  native: &str,
) -> TestResult<String> {
  let attached = reattach_after_close(client, session, model, instance).await?;
  assert_eq!(native_id(session).await?, native);
  Ok(attached)
}

fn parent_prompt(phase: &str) -> String {
  format!("Run bare Explore for the {phase} fixture phase.")
}
fn child_prompt(phase: &str) -> String {
  format!("Produce the Explore result for the {phase} fixture phase.")
}
fn child_result(phase: &str) -> String {
  format!("Local Explore child result for the {phase} fixture phase.")
}

async fn fixture_model() -> TestResult<ModelServer> {
  let started = Mutex::new(BTreeSet::new());
  ModelServer::start_with_request_override(Vec::new(), move |request| {
    if is_title_request(request) {
      return Some(ModelStep::tool_call(
        "session_title",
        json!({"session_title": "Grok managed Explore fixture"}),
      ));
    }
    let mut started = started.lock().unwrap();
    for phase in PHASES {
      let child_prompt = child_prompt(phase);
      if has_user_message(request, &child_prompt) {
        return Some(ModelStep::text(&child_result(phase)));
      }
      if has_user_message(request, &parent_prompt(phase)) && started.insert(phase) {
        return Some(ModelStep::tool_call(
          "spawn_subagent",
          json!({
            "subagent_type": BUILTIN.name(),
            "description": DESCRIPTION,
            "prompt": child_prompt,
            "run_in_background": false,
          }),
        ));
      }
    }
    Some(ModelStep::text("Local project Explore fixture response."))
  })
  .await
}

async fn execute_explore(session: &Session, model: &ModelServer, phase: &str, instructions: &str) -> TestResult {
  let parent = parent_prompt(phase);
  let child = child_prompt(phase);
  let result = child_result(phase);
  let request = execute_grok_fixture_foreground_child(
    session,
    model,
    &parent,
    GrokFixtureSpawn {
      agent: BUILTIN.name(),
      prompt: &child,
      description: DESCRIPTION,
      background: false,
    },
    instructions,
    &result,
  )
  .await?;
  let tools: BTreeSet<_> = request["tools"]
    .as_array()
    .ok_or("Missing native Explore tools")?
    .iter()
    .filter_map(|tool| tool["function"]["name"].as_str())
    .collect();
  assert!(
    ["read_file", "list_dir", "grep"]
      .into_iter()
      .all(|tool| tools.contains(tool)),
    "Explore lost its native inspection tools: {tools:?}"
  );
  assert!(
    [
      "run_terminal_command",
      "run_terminal_cmd",
      "search_replace",
      "write",
      "todo_write"
    ]
    .into_iter()
    .all(|tool| !tools.contains(tool)),
    "Explore gained unexpected native tools: {tools:?}"
  );
  Ok(())
}
