use super::{
  LOOKUP_TOOL, MODEL, READY, assert_connected, configure, has_current_prompt, has_mcp_tool, is_native_web_search,
  launch, mcp_reply, model_tools, only_runtime, profile_input, send_probe, wait_idle,
};
use axum::{
  Json, Router,
  extract::{Path, State},
  http::{HeaderMap, StatusCode},
  response::{IntoResponse, Response},
  routing::post,
};
use serde_json::{Value, json};
use std::{
  collections::BTreeMap,
  env, fs,
  path::PathBuf,
  sync::{Arc, Mutex},
};
use tokn_interaction_tests::{ModelServer, ModelStep, TestResult};
use tokn_session_sdk::{
  Client, Uuid,
  codex::{CodexMcpServer, CodexMcpTransport, CodexWebSearchPolicy},
};

const PROFILE_NAME: &str = "Offline Codex managed MCP fixture";
const USER_HEADER: &str = "x-fixture-user";
const MANAGED_HEADER: &str = "x-fixture-managed";
const USER_VALUE: &str = "synthetic-user-mcp-header";
const INITIAL_VALUE: &str = "synthetic-initial-managed-mcp-header";
const ROTATED_VALUE: &str = "synthetic-rotated-managed-mcp-header";
const INITIAL_ENV: &str = "TOKN_TEST_CODEX_MANAGED_MCP_HEADER";
const ROTATED_ENV: &str = "TOKN_TEST_CODEX_ROTATED_MCP_HEADER";
const INITIAL_TOOL: &str = "managed_fixture_lookup";
const ROTATED_TOOL: &str = "rotated_fixture_lookup";
const TOOL_RESULT: &str = "The rotated MCP endpoint returned the local fixture document.";
const FIRST: &str = "Reply briefly using the original managed MCP catalog.";
const COLD: &str = "Reply briefly after recovering the original managed MCP catalog.";
const LIVE: &str = "Reply briefly using the catalog on the still-running Codex instance.";
const ROTATED: &str = "Reply briefly after cold resuming with the rotated MCP catalog.";
const COLLISION: &str = "This fixture prompt must not reach the model.";

#[tokio::test]
#[ignore = "requires the pinned Codex CLI package in the network-disabled SDK Docker runner"]
async fn sdk_manages_codex_profile_mcp_servers() -> TestResult {
  let root = PathBuf::from(env::var_os("TOKN_SDK_TEST_ROOT").ok_or("Missing fixture home")?);
  let cli = PathBuf::from(env::var_os("TOKN_SDK_TEST_CLI").ok_or("Missing fixture CLI")?);
  let codex_home = PathBuf::from(env::var_os("CODEX_HOME").ok_or("Missing isolated Codex home")?);
  let executable = env::var("TOKN_SESSION_CODEX_EXECUTABLE")?;
  let project_dir = root.join("codex-mcp-overlay-project");
  fs::create_dir(&project_dir)?;
  let notes = project_dir.join("notes.txt");
  let notes_bytes = b"An existing offline Codex project file.\n";
  fs::write(&notes, notes_bytes)?;

  let mcp = OverlayMcpFixture::start().await?;
  let model = ModelServer::start_with_request_override(
    (0..4)
      .map(|_| ModelStep::text("Local Codex MCP fixture result."))
      .collect(),
    rotated_tool_step,
  )
  .await?;
  configure(&codex_home, &project_dir, &model, &mcp.base_url, MODEL, "cached")?;
  let config_path = codex_home.join("config.toml");
  let config = format!(
    "{}\n[mcp_servers.{READY}.http_headers]\n{USER_HEADER:?} = {USER_VALUE:?}\n",
    fs::read_to_string(&config_path)?
  );
  fs::write(&config_path, &config)?;
  let initial = mcp.registration("initial", INITIAL_ENV);
  let rotated = mcp.registration("rotated", ROTATED_ENV);

  assert!(Client::connect().await?.is_none());
  let client = Client::connect_or_start(&cli).await?;
  let project = client.register_project(&project_dir).await?;
  let mut profile = profile_input(PROFILE_NAME, executable, &project_dir, &codex_home, false);
  let environment = profile
    .environment
    .as_mut()
    .ok_or("Missing fixture profile environment")?;
  environment.extend([
    (INITIAL_ENV.into(), INITIAL_VALUE.into()),
    (ROTATED_ENV.into(), ROTATED_VALUE.into()),
  ]);
  let profiles = client
    .save_codex_runtime_profile(
      client.runtime_profiles().await?.revision,
      profile,
      CodexWebSearchPolicy::Disabled,
    )
    .await?;
  let profile_id = profiles
    .profiles
    .iter()
    .find(|profile| profile.name == PROFILE_NAME)
    .ok_or("Missing Codex fixture profile")?
    .profile_id
    .clone();
  let configured = client
    .set_codex_mcp_servers(profiles.revision, &profile_id, vec![initial.clone()])
    .await?;
  assert_eq!(configured.revision, profiles.revision + 1);
  let first_native = native_name(&configured, &profile_id)?;
  assert_ne!(first_native, READY);
  let redacted = serde_json::to_string(&configured)?;
  for private_value in [INITIAL_VALUE, ROTATED_VALUE, mcp.url("initial").as_str()] {
    assert!(
      !redacted.contains(private_value),
      "Public profile exposed managed MCP transport details"
    );
  }
  assert!(mcp.requests().is_empty());
  let (draft, session) = launch(&client, &project, &profile_id, FIRST).await?;
  let original = wait_idle(&session).await?;
  let native_id = original.session_id.ok_or("Missing native Codex thread ID")?;
  let session_key = original.session_key.ok_or("Missing verified Codex session key")?;
  let runtime = only_runtime(&client, &profile_id, configured.revision).await?;
  assert_catalog(&model, 1, FIRST, &first_native, INITIAL_TOOL, None).await?;
  let first_init = mcp.checkpoint(Endpoint::Initial);
  assert!(first_init > 0);
  assert_eq!(mcp.checkpoint(Endpoint::Rotated), 0);

  assert!(client.close_runtime(Uuid::new_v4(), &runtime).await?);
  client.shutdown().await?;
  assert!(Client::connect().await?.is_none());
  let client = Client::connect_or_start(&cli).await?;
  let match_initial = client
    .compare_codex_mcp_servers(&profile_id, std::slice::from_ref(&initial))
    .await?;
  assert_eq!(match_initial.profile_id, profile_id);
  assert_eq!(match_initial.revision, configured.revision);
  assert!(match_initial.matches_current);
  let session = client
    .recover_session(&draft, Some(&session_key))
    .await?
    .ok_or("Missing prepared Codex creation receipt")?;
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  assert_eq!(model.requests().len(), 1, "Passive profile read recovered a model turn");
  assert_eq!(mcp.checkpoint(Endpoint::Initial), first_init);
  let observed = session.attach().await?;
  let cold_runtime = only_runtime(&client, &profile_id, configured.revision).await?;
  assert_eq!(observed.session_key, session_key);
  assert_eq!(observed.instance_id, cold_runtime.instance_id);
  assert_ne!(observed.instance_id, runtime.instance_id);
  assert_eq!(model.requests().len(), 1, "Cold attach sent model input");
  assert_connected(&session, &observed, &first_native).await?;
  send_probe(&session, COLD).await?;
  assert_catalog(&model, 2, COLD, &first_native, INITIAL_TOOL, None).await?;
  assert_eq!(
    wait_idle(&session).await?.session_id.as_deref(),
    Some(native_id.as_str())
  );
  assert!(mcp.checkpoint(Endpoint::Initial) > first_init);

  client
    .set_codex_mcp_servers(configured.revision, &profile_id, vec![rotated.clone()])
    .await?;
  let client = Client::connect().await?.ok_or("Missing running fixture daemon")?;
  let current = client.runtime_profiles().await?;
  assert_eq!(current.revision, configured.revision + 1);
  let second_native = native_name(&current, &profile_id)?;
  assert_ne!(second_native, first_native);
  assert_ne!(second_native, READY);
  for (candidate, expected) in [(&initial, false), (&rotated, true)] {
    let comparison = client
      .compare_codex_mcp_servers(&profile_id, std::slice::from_ref(candidate))
      .await?;
    assert_eq!(comparison.profile_id, profile_id);
    assert_eq!(comparison.revision, current.revision);
    assert_eq!(comparison.matches_current, expected);
  }
  assert_eq!(model.requests().len(), 2);
  assert_eq!(mcp.checkpoint(Endpoint::Rotated), 0);
  send_probe(&session, LIVE).await?;
  assert_catalog(
    &model,
    3,
    LIVE,
    &first_native,
    INITIAL_TOOL,
    Some((&second_native, ROTATED_TOOL)),
  )
  .await?;
  wait_idle(&session).await?;
  let live = only_runtime(&client, &profile_id, configured.revision).await?;
  assert_eq!(live.instance_id, cold_runtime.instance_id);
  let initial_before_rotation = mcp.checkpoint(Endpoint::Initial);
  assert!(client.close_runtime(Uuid::new_v4(), &live).await?);
  assert!(client.runtime_inventory().await?.runtimes.is_empty());

  send_probe(&session, ROTATED).await?;
  assert_catalog(
    &model,
    5,
    ROTATED,
    &second_native,
    ROTATED_TOOL,
    Some((&first_native, INITIAL_TOOL)),
  )
  .await?;
  let resumed = wait_idle(&session).await?;
  assert_eq!(resumed.session_id.as_deref(), Some(native_id.as_str()));
  assert_eq!(resumed.session_key.as_deref(), Some(session_key.as_str()));
  let runtime = only_runtime(&client, &profile_id, current.revision).await?;
  assert_ne!(runtime.instance_id, live.instance_id);
  assert_eq!(mcp.checkpoint(Endpoint::Initial), initial_before_rotation);
  assert!(mcp.checkpoint(Endpoint::Rotated) > 0);
  assert!(mcp.checkpoint(Endpoint::User) > 0);
  assert_eq!(mcp.tool_calls(), [Endpoint::Rotated]);
  let requests = model.requests();
  assert!(
    function_outputs(&requests[4])
      .any(|item| { item["call_id"] == "call_local_fixture_4" && item["output"].to_string().contains(TOOL_RESULT) }),
    "Codex did not return the rotated tool result to the model"
  );
  mcp.assert_header_isolation();
  assert_eq!(fs::read_to_string(&config_path)?, config);
  assert_eq!(fs::read(&notes)?, notes_bytes);
  assert_eq!(fs::read_dir(&project_dir)?.count(), 1);

  assert!(client.close_runtime(Uuid::new_v4(), &runtime).await?);
  let collision_config = format!(
    "{config}\n[mcp_servers.{second_native}]\nurl = {:?}\n",
    mcp.url("collision")
  );
  fs::write(&config_path, &collision_config)?;
  let managed_before_collision = mcp.checkpoint(Endpoint::Rotated);
  let refused = match launch(&client, &project, &profile_id, COLLISION).await {
    Ok((_, session)) => wait_idle(&session)
      .await
      .expect_err("A caller-owned native alias allowed a managed Codex thread to start")
      .to_string(),
    Err(error) => error.to_string(),
  };
  assert!(
    refused.to_ascii_lowercase().contains("collid"),
    "Unexpected Codex thread failure after planting native alias: {refused}"
  );
  assert_eq!(model.requests().len(), 5, "Alias collision sent model input");
  assert_eq!(mcp.checkpoint(Endpoint::Rotated), managed_before_collision);
  assert_eq!(mcp.checkpoint(Endpoint::Collision), 0);
  assert_eq!(fs::read_to_string(&config_path)?, collision_config);
  client.shutdown().await?;
  assert!(Client::connect().await?.is_none());
  fs::write(config_path, config)?;
  Ok(())
}

fn rotated_tool_step(request: &Value) -> Option<ModelStep> {
  if !has_current_prompt(request, ROTATED) || function_outputs(request).next().is_some() {
    return None;
  }
  let tools = request["tools"].as_array()?;
  let namespace = tools.iter().filter_map(|tool| tool["name"].as_str()).find(|name| {
    name
      .strip_prefix("mcp__")
      .is_some_and(|server| has_mcp_tool(tools, server, ROTATED_TOOL))
  })?;
  Some(ModelStep::responses_tool_call(namespace, ROTATED_TOOL, json!({})))
}

fn function_outputs(request: &Value) -> impl Iterator<Item = &Value> {
  request["input"]
    .as_array()
    .into_iter()
    .flatten()
    .filter(|item| item["type"] == "function_call_output")
}

fn native_name(profiles: &tokn_session_sdk::RuntimeProfiles, profile_id: &str) -> TestResult<String> {
  let profile = profiles
    .profiles
    .iter()
    .find(|profile| profile.profile_id == profile_id)
    .ok_or("Missing saved Codex fixture profile")?;
  assert_eq!(profile.codex_web_search_policy, CodexWebSearchPolicy::Disabled);
  let [server] = profile.codex_mcp_servers.as_slice() else {
    return Err("Expected one saved managed Codex MCP registration".into());
  };
  assert_eq!(server.name, READY);
  assert_eq!(
    serde_json::to_value(server)?,
    json!({"name": READY, "native_name": server.native_name})
  );
  Ok(server.native_name.clone())
}

async fn assert_catalog(
  model: &ModelServer,
  count: usize,
  prompt: &str,
  managed_server: &str,
  managed_tool: &str,
  absent: Option<(&str, &str)>,
) -> TestResult {
  let tools = model_tools(model, count, prompt).await?;
  assert!(
    !tools.iter().any(is_native_web_search),
    "Native web search is visible for {prompt}"
  );
  assert!(
    has_mcp_tool(&tools, READY, LOOKUP_TOOL),
    "User MCP tool missing for {prompt}"
  );
  assert!(
    has_mcp_tool(&tools, managed_server, managed_tool),
    "Managed MCP tool missing for {prompt}"
  );
  if let Some((server, tool)) = absent {
    assert!(
      !has_mcp_tool(&tools, server, tool),
      "Wrong managed MCP tool visible for {prompt}"
    );
  }
  Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Endpoint {
  User,
  Initial,
  Rotated,
  Collision,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HeaderDelivery {
  Absent,
  Expected,
  Other,
}

#[derive(Debug)]
struct McpRequest {
  endpoint: Endpoint,
  method: String,
  user_header: HeaderDelivery,
  managed_header: HeaderDelivery,
}

#[derive(Default)]
struct Traffic(Mutex<Vec<McpRequest>>);

struct OverlayMcpFixture {
  base_url: String,
  traffic: Arc<Traffic>,
  task: tokio::task::JoinHandle<()>,
}

impl OverlayMcpFixture {
  async fn start() -> TestResult<Self> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base_url = format!("http://{}", listener.local_addr()?);
    let traffic = Arc::new(Traffic::default());
    let router = Router::new()
      .route("/{endpoint}", post(handle_mcp))
      .with_state(traffic.clone());
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Ok(Self {
      base_url,
      traffic,
      task,
    })
  }

  fn url(&self, endpoint: &str) -> String {
    format!("{}/{endpoint}", self.base_url)
  }

  fn registration(&self, endpoint: &str, header_env: &str) -> CodexMcpServer {
    CodexMcpServer {
      // The user's own config deliberately uses the same logical name.
      name: READY.into(),
      transport: CodexMcpTransport::StreamableHttp {
        url: self.url(endpoint),
        env_http_headers: BTreeMap::from([(MANAGED_HEADER.into(), header_env.into())]),
      },
    }
  }

  fn requests(&self) -> std::sync::MutexGuard<'_, Vec<McpRequest>> {
    self.traffic.0.lock().unwrap()
  }

  fn checkpoint(&self, endpoint: Endpoint) -> usize {
    self
      .requests()
      .iter()
      .filter(|request| request.endpoint == endpoint && request.method == "initialize")
      .count()
  }

  fn tool_calls(&self) -> Vec<Endpoint> {
    self
      .requests()
      .iter()
      .filter(|request| request.method == "tools/call")
      .map(|request| request.endpoint)
      .collect()
  }

  fn assert_header_isolation(&self) {
    use HeaderDelivery::{Absent, Expected};
    for request in self.requests().iter() {
      let expected = match request.endpoint {
        Endpoint::User => (Expected, Absent),
        Endpoint::Initial | Endpoint::Rotated => (Absent, Expected),
        Endpoint::Collision => panic!("Collision fixture received a native MCP request"),
      };
      assert_eq!(
        (request.user_header, request.managed_header),
        expected,
        "Wrong synthetic header routing for {:?} {:?}",
        request.endpoint,
        request.method
      );
    }
  }
}

impl Drop for OverlayMcpFixture {
  fn drop(&mut self) {
    self.task.abort();
  }
}

async fn handle_mcp(
  State(traffic): State<Arc<Traffic>>,
  Path(path): Path<String>,
  headers: HeaderMap,
  Json(request): Json<Value>,
) -> Response {
  let (endpoint, tool, managed_value) = match path.as_str() {
    "ready" => (Endpoint::User, LOOKUP_TOOL, ""),
    "initial" => (Endpoint::Initial, INITIAL_TOOL, INITIAL_VALUE),
    "rotated" => (Endpoint::Rotated, ROTATED_TOOL, ROTATED_VALUE),
    "collision" => (Endpoint::Collision, "collision_fixture_lookup", ""),
    _ => return StatusCode::NOT_FOUND.into_response(),
  };
  let received = McpRequest {
    endpoint,
    method: request["method"].as_str().unwrap_or_default().into(),
    user_header: delivery(&headers, USER_HEADER, USER_VALUE),
    managed_header: delivery(&headers, MANAGED_HEADER, managed_value),
  };
  let routed_call =
    endpoint == Endpoint::Rotated && received.method == "tools/call" && request["params"]["name"] == tool;
  let proper_headers =
    received.user_header == HeaderDelivery::Absent && received.managed_header == HeaderDelivery::Expected;
  traffic.0.lock().unwrap().push(received);
  if routed_call {
    if !proper_headers {
      return StatusCode::UNAUTHORIZED.into_response();
    }
    return Json(json!({
      "jsonrpc": "2.0",
      "id": request["id"],
      "result": {"content": [{"type": "text", "text": TOOL_RESULT}]},
    }))
    .into_response();
  }
  mcp_reply(&request, tool)
}

fn delivery(headers: &HeaderMap, name: &str, expected: &str) -> HeaderDelivery {
  match headers.get(name) {
    None => HeaderDelivery::Absent,
    Some(value) if value == expected => HeaderDelivery::Expected,
    Some(_) => HeaderDelivery::Other,
  }
}
