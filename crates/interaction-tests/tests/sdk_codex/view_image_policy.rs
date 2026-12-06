use super::{
  LOOKUP_TOOL, MODEL, McpFixture, READY, configure, has_current_prompt, has_mcp_tool, is_native_web_search, launch,
  model_config, model_tools, only_runtime, profile_input, send_probe, wait_idle,
};
use serde_json::{Value, json};
use std::{collections::BTreeSet, env, fs, path::PathBuf};
use tokn_interaction_tests::{ModelServer, ModelStep, TestResult};
use tokn_session_sdk::{
  Client, ManagedSessionStatus, RuntimeProfile, RuntimeProfiles, Uuid,
  codex::{CodexMcpServer, CodexMcpTransport, CodexViewImagePolicy, CodexWebSearchPolicy},
};

const BASELINE: &str = "Offline Codex inherited view_image";
const TARGET: &str = "Offline Codex managed view_image";
const REQUIRED: &str = "Offline Codex enterprise view_image requirement";
const INHERITED_PROMPT: &str = "Reply for the inherited local image tool baseline.";
const FIRST_PROMPT: &str = "Reply for the disabled stock image tool baseline.";
const COLD_PROMPT: &str = "Read the synthetic image through the app MCP tool.";
const LIVE_PROMPT: &str = "Reply on the still-running restricted image-tool session.";
const RESTORED_PROMPT: &str = "Reply after restoring the native image tool.";
const REFUSED_PROMPT: &str = "The enterprise conflict must prevent this model request.";
const IMAGE_SERVER: &str = "app_image_fixture";
const IMAGE_TOOL: &str = "read_fixture_image";
const STOCK_TOOL: &str = "view_image";
const IMAGE_CALL_ID: &str = "call_local_fixture_3";
// A solid 32 × 32 PNG served from the loopback MCP fixture.
const PNG_BASE64: &str = concat!(
  "iVBORw0KGgoAAAANSUhEUgAAACAAAAAgCAIAAAD8GO2jAAAAMUlEQVR4nGN4PU2Zpohh1ILRIBpNRaP5YLSoGC1NR+uD0SpztFUx2i4",
  "abTpOGyL5AACBMpBbO7oAlQAAAABJRU5ErkJggg=="
);

#[tokio::test]
#[ignore = "requires the pinned Codex CLI package in the network-disabled SDK Docker runner"]
async fn sdk_controls_native_codex_view_image() -> TestResult {
  let root = PathBuf::from(env::var("TOKN_SDK_TEST_ROOT")?);
  let cli = PathBuf::from(env::var("TOKN_SDK_TEST_CLI")?);
  let codex_home = PathBuf::from(env::var("CODEX_HOME")?);
  let executable = env::var("TOKN_SESSION_CODEX_EXECUTABLE")?;
  let directory = root.join("codex-view-image-project");
  fs::create_dir_all(directory.join(".codex"))?;
  let project_config = directory.join(".codex/config.toml");
  let view_image = b"[features]\nview_image = true\n";
  fs::write(&project_config, view_image)?;
  let model = ModelServer::start_with_request_override(
    (0..5)
      .map(|_| ModelStep::text("Offline image policy fixture result."))
      .collect(),
    replacement_image_call,
  )
  .await?;
  let user_mcp = McpFixture::start().await?;
  let substitute = McpFixture::start_with_tool(
    IMAGE_TOOL,
    Some(json!({
      "content": [{"type": "image", "data": PNG_BASE64, "mimeType": "image/png"}], "isError": false,
    })),
  )
  .await?;
  configure(&codex_home, &directory, &model, &user_mcp.base_url, MODEL, "cached")?;
  let config_path = codex_home.join("config.toml");
  let mut config = fs::read(&config_path)?;
  config.extend_from_slice(b"\n");
  config.extend_from_slice(view_image);
  fs::write(&config_path, &config)?;

  assert!(Client::connect().await?.is_none());
  let client = Client::connect_or_start(&cli).await?;
  let project = client.register_project(&directory).await?;
  let inherited_profile = client
    .save_runtime_profile(
      client.runtime_profiles().await?.revision,
      profile_input(BASELINE, executable.clone(), &directory, &codex_home, true),
    )
    .await?;
  let profiles = client
    .save_runtime_profile(
      inherited_profile.revision,
      profile_input(TARGET, executable, &directory, &codex_home, false),
    )
    .await?;
  let profile_id = named_profile(&profiles, TARGET)?.profile_id.clone();
  let with_mcp = client
    .set_codex_mcp_servers(
      profiles.revision,
      &profile_id,
      vec![CodexMcpServer {
        name: IMAGE_SERVER.into(),
        transport: CodexMcpTransport::StreamableHttp {
          url: format!("{}/ready", substitute.base_url),
          env_http_headers: Default::default(),
        },
      }],
    )
    .await?;
  assert_eq!(
    named_profile(&with_mcp, TARGET)?.codex_view_image_policy,
    CodexViewImagePolicy::Inherit
  );
  let disabled = client
    .set_codex_view_image_policy(with_mcp.revision, &profile_id, CodexViewImagePolicy::Disabled)
    .await?;
  assert_eq!(disabled.revision, with_mcp.revision + 1);
  let inherited = named_profile(&disabled, BASELINE)?;
  let restricted = named_profile(&disabled, TARGET)?;
  assert!(inherited.is_default);
  assert_eq!(inherited.codex_view_image_policy, CodexViewImagePolicy::Inherit);
  assert!(!restricted.is_default);
  assert_eq!(restricted.codex_view_image_policy, CodexViewImagePolicy::Disabled);
  assert_eq!(
    restricted.codex_mcp_servers,
    named_profile(&with_mcp, TARGET)?.codex_mcp_servers
  );
  let [mcp] = restricted.codex_mcp_servers.as_slice() else {
    return Err("Missing app MCP image registration".into());
  };
  assert_eq!(mcp.name, IMAGE_SERVER);
  let app_name = &mcp.native_name;

  let (_, baseline) = launch(&client, &project, &inherited.profile_id, INHERITED_PROMPT).await?;
  let inherited_tools = model_tools(&model, 1, INHERITED_PROMPT).await?;
  assert_catalog(&inherited_tools, true, None);
  let catalog = unrelated_tools(&inherited_tools, app_name);
  wait_idle(&baseline).await?;
  let runtime = only_runtime(&client, &inherited.profile_id, disabled.revision).await?;
  assert!(client.close_runtime(Uuid::new_v4(), &runtime).await?);

  let (draft, session) = launch(&client, &project, &profile_id, FIRST_PROMPT).await?;
  let first_tools = model_tools(&model, 2, FIRST_PROMPT).await?;
  assert_catalog(&first_tools, false, Some(app_name));
  assert_eq!(unrelated_tools(&first_tools, app_name), catalog);
  let first = wait_idle(&session).await?;
  let key = first.session_key.ok_or("Missing verified Codex session key")?;
  let native_id = first.session_id.ok_or("Missing native Codex thread ID")?;
  let initial = only_runtime(&client, &profile_id, disabled.revision).await?;
  client.shutdown().await?;
  assert!(Client::connect().await?.is_none());

  let client = Client::connect_or_start(&cli).await?;
  assert_eq!(client.runtime_profiles().await?, disabled);
  let session = client
    .recover_session(&draft, Some(&key))
    .await?
    .ok_or("Missing exact prepared Codex session")?;
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  assert_eq!(
    session
      .snapshot()
      .await?
      .and_then(|snapshot| snapshot.session_id)
      .as_deref(),
    Some(native_id.as_str())
  );
  let attached = session.attach().await?;
  let active = only_runtime(&client, &profile_id, disabled.revision).await?;
  assert_eq!(attached.session_key, key);
  assert_eq!(attached.instance_id, active.instance_id);
  assert_ne!(active.instance_id, initial.instance_id);
  assert_eq!(model.requests().len(), 2, "Cold attach sent model input");
  send_probe(&session, COLD_PROMPT).await?;
  let cold_tools = model_tools(&model, 4, COLD_PROMPT).await?;
  let requests = model.requests();
  assert!(has_current_prompt(&requests[2], COLD_PROMPT));
  let before_tool = requests[2]["tools"]
    .as_array()
    .ok_or("Missing cold initial tool catalog")?;
  assert_catalog(before_tool, false, Some(app_name));
  assert_catalog(&cold_tools, false, Some(app_name));
  assert_eq!(unrelated_tools(&cold_tools, app_name), catalog);
  assert!(
    has_image_result(&requests[3]),
    "The substitute tool's image did not reach the model"
  );
  assert_eq!(substitute.traffic.snapshot().tool_calls, 1);
  assert_eq!(user_mcp.traffic.snapshot().tool_calls, 0);
  wait_idle(&session).await?;

  assert!(
    client
      .set_codex_view_image_policy(with_mcp.revision, &profile_id, CodexViewImagePolicy::Inherit)
      .await
      .is_err()
  );
  assert_eq!(client.runtime_profiles().await?, disabled);
  let updated = client
    .set_codex_view_image_policy(disabled.revision, &profile_id, CodexViewImagePolicy::Inherit)
    .await?;
  assert_eq!(updated.revision, disabled.revision + 1);
  let restored = named_profile(&updated, TARGET)?;
  assert_eq!(restored.codex_view_image_policy, CodexViewImagePolicy::Inherit);
  assert_eq!(restored.codex_mcp_servers, restricted.codex_mcp_servers);
  assert_eq!(restored.codex_web_search_policy, CodexWebSearchPolicy::Inherit);
  assert_eq!(restored.environment_keys, restricted.environment_keys);
  send_probe(&session, LIVE_PROMPT).await?;
  let still_live = model_tools(&model, 5, LIVE_PROMPT).await?;
  assert_catalog(&still_live, false, Some(app_name));
  assert_eq!(unrelated_tools(&still_live, app_name), catalog);
  wait_idle(&session).await?;
  let runtime = only_runtime(&client, &profile_id, disabled.revision).await?;
  assert_eq!(runtime.instance_id, active.instance_id);
  assert!(client.close_runtime(Uuid::new_v4(), &runtime).await?);
  assert!(client.runtime_inventory().await?.runtimes.is_empty());

  send_probe(&session, RESTORED_PROMPT).await?;
  let restored_tools = model_tools(&model, 6, RESTORED_PROMPT).await?;
  assert_catalog(&restored_tools, true, Some(app_name));
  assert_eq!(unrelated_tools(&restored_tools, app_name), catalog);
  let final_snapshot = wait_idle(&session).await?;
  assert_eq!(final_snapshot.session_id.as_deref(), Some(native_id.as_str()));
  assert_eq!(final_snapshot.session_key.as_deref(), Some(key.as_str()));
  let reopened = only_runtime(&client, &profile_id, updated.revision).await?;
  assert_ne!(reopened.instance_id, runtime.instance_id);
  client.shutdown().await?;
  assert!(Client::connect().await?.is_none());
  assert_eq!(model.requests().len(), 6);
  assert_eq!(substitute.traffic.snapshot().tool_calls, 1);
  assert_eq!(fs::read(config_path)?, config);
  assert_eq!(fs::read(project_config)?, view_image);
  Ok(())
}

#[tokio::test]
#[ignore = "requires the pinned Codex CLI package in the network-disabled SDK Docker runner"]
async fn sdk_refuses_codex_view_image_disable_required_by_enterprise() -> TestResult {
  let root = PathBuf::from(env::var("TOKN_SDK_TEST_ROOT")?);
  let cli = PathBuf::from(env::var("TOKN_SDK_TEST_CLI")?);
  let codex_home = PathBuf::from(env::var("CODEX_HOME")?);
  let executable = env::var("TOKN_SESSION_CODEX_EXECUTABLE")?;
  let directory = root.join("codex-view-image-enterprise-project");
  fs::create_dir(&directory)?;
  fs::create_dir_all(&codex_home)?;
  let model = ModelServer::start(Vec::new()).await?;
  let config = model_config(&directory, &model, MODEL, "cached");
  let config_path = codex_home.join("config.toml");
  fs::write(&config_path, &config)?;
  let requirements = b"[features]\nview_image = true\n";
  let requirements_path = PathBuf::from(env::var("TOKN_SDK_TEST_CODEX_REQUIREMENTS")?);
  assert_eq!(fs::read(&requirements_path)?, requirements);

  assert!(Client::connect().await?.is_none());
  let client = Client::connect_or_start(&cli).await?;
  let project = client.register_project(&directory).await?;
  let profiles = client
    .save_runtime_profile(
      client.runtime_profiles().await?.revision,
      profile_input(REQUIRED, executable, &directory, &codex_home, true),
    )
    .await?;
  let profile_id = named_profile(&profiles, REQUIRED)?.profile_id.as_str();
  let saved = client
    .set_codex_view_image_policy(profiles.revision, profile_id, CodexViewImagePolicy::Disabled)
    .await?;
  assert_eq!(
    named_profile(&saved, REQUIRED)?.codex_view_image_policy,
    CodexViewImagePolicy::Disabled
  );
  let refused = match launch(&client, &project, profile_id, REFUSED_PROMPT).await {
    Ok((_, session)) => {
      let refusal = wait_idle(&session)
        .await
        .expect_err("The enterprise requirement allowed a disabled view_image turn");
      let failed = session.snapshot().await?.ok_or("Missing enterprise refusal receipt")?;
      assert_eq!(failed.status, ManagedSessionStatus::Failed);
      assert!(
        failed.session_key.is_none(),
        "The refusal exposed a native session binding"
      );
      refusal.to_string()
    }
    Err(error) => error.to_string(),
  };
  assert!(
    refused.contains("Codex managed requirements require the stock image viewer"),
    "Unexpected enterprise refusal: {refused}"
  );
  client.shutdown().await?;
  assert!(Client::connect().await?.is_none());
  assert!(model.requests().is_empty(), "The conflicting policy sent model input");
  assert_eq!(fs::read_to_string(config_path)?, config);
  assert_eq!(fs::read(requirements_path)?, requirements);
  assert_eq!(fs::read_dir(directory)?.count(), 0);
  Ok(())
}

fn named_profile<'a>(profiles: &'a RuntimeProfiles, name: &str) -> TestResult<&'a RuntimeProfile> {
  profiles
    .profiles
    .iter()
    .find(|profile| profile.name == name)
    .ok_or_else(|| format!("Missing Codex profile {name:?}").into())
}

fn replacement_image_call(request: &Value) -> Option<ModelStep> {
  if !has_current_prompt(request, COLD_PROMPT) || image_call_output(request).is_some() {
    return None;
  }
  let tools = request["tools"].as_array()?;
  let namespace = tools.iter().filter_map(|tool| tool["name"].as_str()).find(|name| {
    name
      .strip_prefix("mcp__")
      .is_some_and(|server| has_mcp_tool(tools, server, IMAGE_TOOL))
  })?;
  Some(ModelStep::responses_tool_call(namespace, IMAGE_TOOL, json!({})))
}

fn image_call_output(request: &Value) -> Option<&Value> {
  request["input"]
    .as_array()?
    .iter()
    .find(|item| item["type"] == "function_call_output" && item["call_id"] == IMAGE_CALL_ID)
}

fn has_image_result(request: &Value) -> bool {
  image_call_output(request)
    .and_then(|item| item["output"].as_array())
    .is_some_and(|content| {
      content.iter().any(|part| {
        part["type"] == "input_image"
          && part["image_url"]
            .as_str()
            .is_some_and(|url| url.starts_with("data:image/png;base64,"))
      })
    })
}

fn assert_catalog(tools: &[Value], stock_image: bool, substitute: Option<&str>) {
  assert_eq!(
    tools
      .iter()
      .any(|tool| tool["type"] == "function" && tool["name"] == STOCK_TOOL),
    stock_image
  );
  assert!(
    tools
      .iter()
      .any(|tool| is_native_web_search(tool) && tool["external_web_access"] == false)
  );
  assert!(has_mcp_tool(tools, READY, LOOKUP_TOOL));
  if let Some(server) = substitute {
    assert!(has_mcp_tool(tools, server, IMAGE_TOOL));
  }
}

fn unrelated_tools<'a>(tools: &'a [Value], substitute: &str) -> BTreeSet<(&'a str, &'a str)> {
  let app_namespace = format!("mcp__{substitute}");
  tools
    .iter()
    .filter_map(|tool| {
      let kind = tool["type"].as_str()?;
      let name = tool["name"].as_str().unwrap_or(kind);
      (name != STOCK_TOOL && name != app_namespace).then_some((kind, name))
    })
    .collect()
}
