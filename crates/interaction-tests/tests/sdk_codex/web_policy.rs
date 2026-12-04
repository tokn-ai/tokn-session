use super::{LOOKUP_TOOL, McpFixture, READY, configure, profile_input, wait_idle};
use std::{env, fs, path::PathBuf};
use tokn_interaction_tests::{ModelServer, ModelStep, TestResult};
use tokn_session_sdk::{
  AgentRuntime, Client, CreateSession, InputDeliveryStatus, Message, Project, Provider, Session, Uuid,
  codex::CodexWebSearchPolicy,
};

const MODEL: &str = "gpt-5.4";
const INHERITED_PROFILE: &str = "Offline Codex inherited web search";
const DISABLED_PROFILE: &str = "Offline Codex disabled web search";
const INHERITED_PROMPT: &str = "Reply briefly for the cached web search baseline.";
const DISABLED_PROMPT: &str = "Reply briefly for the disabled web search first turn.";
const ATTACHED_PROMPT: &str = "Reply briefly after attaching the restricted thread.";
const LIVE_PROMPT: &str = "Reply briefly while the restricted instance is still running.";
const COLD_SEND_PROMPT: &str = "Reply briefly after resuming with the saved inherited policy.";

#[tokio::test]
#[ignore = "requires the pinned Codex CLI package in the network-disabled SDK Docker runner"]
async fn sdk_controls_native_codex_web_search() -> TestResult {
  let root = PathBuf::from(env::var_os("TOKN_SDK_TEST_ROOT").ok_or("Missing fixture home")?);
  let cli = PathBuf::from(env::var_os("TOKN_SDK_TEST_CLI").ok_or("Missing fixture CLI")?);
  let codex_home = PathBuf::from(env::var_os("CODEX_HOME").ok_or("Missing isolated Codex home")?);
  let executable = env::var("TOKN_SESSION_CODEX_EXECUTABLE")?;
  let project_dir = root.join("codex-web-project");
  fs::create_dir(&project_dir)?;
  let notes = project_dir.join("notes.txt");
  let notes_bytes = b"An existing offline Codex project file.\n";
  fs::write(&notes, notes_bytes)?;

  let model = ModelServer::start(
    (0..5)
      .map(|_| ModelStep::text("Local Codex fixture response."))
      .collect(),
  )
  .await?;
  let mcp = McpFixture::start().await?;
  configure(&codex_home, &project_dir, &model, &mcp, MODEL, "cached")?;
  let config_path = codex_home.join("config.toml");
  let config = fs::read(&config_path)?;

  assert!(Client::connect().await?.is_none());
  let client = Client::connect_or_start(&cli).await?;
  let project = client.register_project(&project_dir).await?;
  let inherited = client
    .save_codex_runtime_profile(
      client.runtime_profiles().await?.revision,
      profile_input(INHERITED_PROFILE, executable.clone(), &project_dir, &codex_home, true),
      CodexWebSearchPolicy::Inherit,
    )
    .await?;
  let saved = client
    .save_codex_runtime_profile(
      inherited.revision,
      profile_input(DISABLED_PROFILE, executable, &project_dir, &codex_home, false),
      CodexWebSearchPolicy::Disabled,
    )
    .await?;
  assert_eq!(client.runtime_profiles().await?, saved);
  let stale_revision = inherited.revision;
  let inherited = saved
    .profiles
    .iter()
    .find(|profile| profile.name == INHERITED_PROFILE)
    .ok_or("Missing inherited Codex profile")?;
  let disabled = saved
    .profiles
    .iter()
    .find(|profile| profile.name == DISABLED_PROFILE)
    .ok_or("Missing disabled Codex profile")?;
  assert!(inherited.is_default);
  assert_eq!(inherited.codex_web_search_policy, CodexWebSearchPolicy::Inherit);
  assert!(!disabled.is_default);
  assert_eq!(disabled.codex_web_search_policy, CodexWebSearchPolicy::Disabled);
  let profile_id = disabled.profile_id.as_str();

  let (_, baseline) = launch(&client, &project, &inherited.profile_id, INHERITED_PROMPT).await?;
  wait_idle(&baseline).await?;
  let runtime = only_runtime(&client, &inherited.profile_id, saved.revision).await?;
  assert_catalog(&model, 1, INHERITED_PROMPT, CodexWebSearchPolicy::Inherit).await?;
  assert!(client.close_runtime(Uuid::new_v4(), &runtime).await?);

  let (draft, session) = launch(&client, &project, profile_id, DISABLED_PROMPT).await?;
  let first = wait_idle(&session).await?;
  let native_id = first.session_id.ok_or("Missing native Codex thread ID")?;
  let key = first.session_key.ok_or("Missing verified Codex session key")?;
  let initial_runtime = only_runtime(&client, profile_id, saved.revision).await?;
  assert_catalog(&model, 2, DISABLED_PROMPT, CodexWebSearchPolicy::Disabled).await?;
  let prepared_launch = serde_json::to_vec(&draft)?;

  assert!(client.close_runtime(Uuid::new_v4(), &initial_runtime).await?);
  client.shutdown().await?;
  assert!(Client::connect().await?.is_none());
  let client = Client::connect_or_start(&cli).await?;
  assert_eq!(client.runtime_profiles().await?, saved);
  let draft = serde_json::from_slice(&prepared_launch)?;
  let session = client
    .recover_session(&draft, Some(&key))
    .await?
    .ok_or("Missing prepared Codex session receipt")?;
  assert_eq!(session.session_key().await?, key);
  let recovered = session.snapshot().await?.ok_or("Missing recovered Codex snapshot")?;
  assert_eq!(recovered.session_id.as_deref(), Some(native_id.as_str()));
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  assert_eq!(model.requests().len(), 2, "Passive recovery sent model input");

  let attachment = session.attach().await?;
  let runtime = only_runtime(&client, profile_id, saved.revision).await?;
  assert_eq!(attachment.session_key, key);
  assert_eq!(attachment.instance_id, runtime.instance_id);
  assert_ne!(runtime.instance_id, initial_runtime.instance_id);
  assert_eq!(model.requests().len(), 2, "Cold attach sent model input");
  send_probe(&session, ATTACHED_PROMPT).await?;
  assert_catalog(&model, 3, ATTACHED_PROMPT, CodexWebSearchPolicy::Disabled).await?;
  wait_idle(&session).await?;

  assert!(
    client
      .set_codex_web_search_policy(stale_revision, profile_id, CodexWebSearchPolicy::Inherit)
      .await
      .is_err(),
    "A stale revision rewrote the Codex profile"
  );
  assert_eq!(client.runtime_profiles().await?, saved);
  let updated = client
    .set_codex_web_search_policy(saved.revision, profile_id, CodexWebSearchPolicy::Inherit)
    .await?;
  assert_eq!(updated.revision, saved.revision + 1);
  let restored = updated
    .profiles
    .iter()
    .find(|profile| profile.profile_id == profile_id)
    .ok_or("Missing updated Codex profile")?;
  assert_eq!(restored.codex_web_search_policy, CodexWebSearchPolicy::Inherit);
  assert_eq!(restored.environment_keys, disabled.environment_keys);
  assert!(!restored.is_default);
  send_probe(&session, LIVE_PROMPT).await?;
  assert_catalog(&model, 4, LIVE_PROMPT, CodexWebSearchPolicy::Disabled).await?;
  wait_idle(&session).await?;
  let bound = only_runtime(&client, profile_id, saved.revision).await?;
  assert_eq!(bound.instance_id, runtime.instance_id);

  assert!(client.close_runtime(Uuid::new_v4(), &bound).await?);
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  send_probe(&session, COLD_SEND_PROMPT).await?;
  assert_catalog(&model, 5, COLD_SEND_PROMPT, CodexWebSearchPolicy::Inherit).await?;
  let final_snapshot = wait_idle(&session).await?;
  assert_eq!(final_snapshot.session_id.as_deref(), Some(native_id.as_str()));
  assert_eq!(final_snapshot.session_key.as_deref(), Some(key.as_str()));
  let resumed = only_runtime(&client, profile_id, updated.revision).await?;
  assert_ne!(resumed.instance_id, bound.instance_id);
  assert_eq!(client.runtime_profiles().await?, updated);
  assert_eq!(model.requests().len(), 5);
  client.shutdown().await?;
  assert!(Client::connect().await?.is_none());
  assert_eq!(fs::read(config_path)?, config);
  assert_eq!(fs::read(notes)?, notes_bytes);
  assert_eq!(fs::read_dir(project_dir)?.count(), 1);
  Ok(())
}

async fn launch(
  client: &Client,
  project: &Project,
  profile: &str,
  prompt: &str,
) -> TestResult<(CreateSession, Session)> {
  let draft = client
    .prepare_session_using(project, Provider::Codex, Some(profile), Uuid::new_v4(), prompt)
    .await?;
  let session = client.create_session(&draft).await?;
  Ok((draft, session))
}

async fn only_runtime(client: &Client, profile: &str, revision: u64) -> TestResult<AgentRuntime> {
  let inventory = client.runtime_inventory().await?;
  let [runtime] = inventory.runtimes.as_slice() else {
    return Err(
      format!(
        "Expected one active Codex fixture runtime, got {:?}",
        inventory.runtimes
      )
      .into(),
    );
  };
  assert_eq!(runtime.provider, Provider::Codex);
  assert_eq!(runtime.profile_id, profile);
  assert_eq!(runtime.profile_revision, revision);
  Ok(runtime.clone())
}

async fn send_probe(session: &Session, prompt: &str) -> TestResult {
  let receipt = session.send(&Message::new(Uuid::new_v4(), prompt)).await?;
  assert_eq!(receipt.status, InputDeliveryStatus::Accepted, "{}", receipt.message);
  Ok(())
}

async fn assert_catalog(model: &ModelServer, count: usize, prompt: &str, expected: CodexWebSearchPolicy) -> TestResult {
  model.wait_for_requests(count).await?;
  let requests = model.requests();
  assert_eq!(
    requests.len(),
    count,
    "Unexpected extra Codex model request for {prompt:?}"
  );
  let request = &requests[count - 1];
  assert_eq!(request["model"], MODEL);
  let input = request["input"].as_array().ok_or("Missing native Codex model input")?;
  let current = input
    .iter()
    .rev()
    .find(|item| item["role"] == "user")
    .and_then(|item| item["content"].as_array())
    .ok_or("Missing current native Codex user input")?;
  assert!(
    current.iter().any(|part| part["text"] == prompt),
    "Unexpected current Codex prompt at model request {count}: {current:?}"
  );
  let tools = request["tools"].as_array().ok_or("Missing native Codex model tools")?;
  let native_search = tools
    .iter()
    .filter(|tool| matches!(tool["type"].as_str(), Some("web_search" | "web_search_preview")))
    .collect::<Vec<_>>();
  match expected {
    CodexWebSearchPolicy::Inherit => {
      let [search] = native_search.as_slice() else {
        return Err(format!("Expected cached native web search for {prompt:?}, got {native_search:?}").into());
      };
      assert_eq!(search["type"], "web_search");
      assert_eq!(search["external_web_access"], false);
    }
    CodexWebSearchPolicy::Disabled => {
      assert!(
        native_search.is_empty(),
        "Native web search is still visible for {prompt:?}"
      );
    }
  }
  let namespace = format!("mcp__{READY}");
  assert!(
    tools.iter().any(|tool| {
      tool["type"] == "namespace"
        && tool["name"] == namespace
        && tool["tools"]
          .as_array()
          .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == LOOKUP_TOOL))
    }),
    "Configured native MCP tool missing for {prompt:?}"
  );
  Ok(())
}
