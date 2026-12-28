//! Exercise the public SDK against Codex in an isolated home with a local model.
#[path = "sdk_codex/app_dynamic_tools.rs"]
mod app_dynamic_tools;
#[path = "sdk_codex/child_attention.rs"]
mod child_attention;
#[path = "sdk_codex/delayed_history.rs"]
mod delayed_history;
#[path = "sdk_codex/external_writer.rs"]
mod external_writer;
#[path = "sdk_codex/live_binding_recovery.rs"]
mod live_binding_recovery;
#[path = "sdk_codex/live_subagents.rs"]
mod live_subagents;
#[path = "sdk_codex/mcp_overlay.rs"]
mod mcp_overlay;
#[path = "sdk_codex/restart_receipts.rs"]
mod restart_receipts;
#[cfg(unix)]
#[path = "sdk_codex/shared_owner.rs"]
mod shared_owner;
#[path = "sdk_codex/subagents.rs"]
mod subagents;
#[path = "sdk_codex/view_image_policy.rs"]
mod view_image_policy;
#[path = "sdk_codex/web_policy.rs"]
mod web_policy;

use axum::{
  Json, Router,
  extract::State,
  http::StatusCode,
  response::{IntoResponse, Response},
  routing::{any, post},
};
use serde_json::{Value, json};
use std::{
  collections::BTreeMap,
  env, fs,
  path::{Path, PathBuf},
  sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
  },
  time::Duration,
};
use tokn_interaction_tests::{ModelServer, ModelStep, TestResult};
use tokn_session_sdk::{
  AgentRuntime, Client, CodexMcpServerState, CreateSession, Error, ErrorKind, HistoryProvider, InputDeliveryStatus,
  ManagedSessionStatus, Message, Project, Provider, RuntimeMode, RuntimeProfileInput, Session, SessionAttachment,
  SessionMcpAvailability, SessionMcpCapabilities, SessionMcpRuntime, SessionQuery, SessionSnapshot, Uuid,
};

const READY: &str = "fixture_ready";
const DISABLED: &str = "fixture_disabled";
const MISSING: &str = "fixture_not_configured";
const PROFILE_NAME: &str = "Offline Codex MCP fixture";
const PROMPT: &str = "Reply with a short local fixture result.";
const LOOKUP_TOOL: &str = "fixture_lookup";
const MODEL: &str = "gpt-5.4";

#[tokio::test]
#[ignore = "requires the pinned Codex CLI package in the network-disabled SDK Docker runner"]
async fn sdk_reads_codex_named_mcp_status_on_the_observed_instance() -> TestResult {
  let root = PathBuf::from(env::var_os("TOKN_SDK_TEST_ROOT").ok_or("Missing fixture home")?);
  let cli = PathBuf::from(env::var_os("TOKN_SDK_TEST_CLI").ok_or("Missing fixture CLI")?);
  let codex_home = PathBuf::from(env::var_os("CODEX_HOME").ok_or("Missing isolated Codex home")?);
  let executable = env::var("TOKN_SESSION_CODEX_EXECUTABLE")?;
  let project_dir = root.join("codex-mcp-project");
  fs::create_dir(&project_dir)?;
  let model = ModelServer::start(vec![ModelStep::text("Local Codex fixture result.")]).await?;
  let mcp = McpFixture::start().await?;
  configure(
    &codex_home,
    &project_dir,
    &model,
    &mcp.base_url,
    "fixture-model",
    "disabled",
  )?;

  assert!(Client::connect().await?.is_none());
  let client = Client::connect_or_start(&cli).await?;
  let project = client.register_project(&project_dir).await?;
  let profiles = client
    .save_runtime_profile(
      client.runtime_profiles().await?.revision,
      profile_input(PROFILE_NAME, executable, &project_dir, &codex_home, false),
    )
    .await?;
  let profile = profiles
    .profiles
    .iter()
    .find(|profile| profile.name == PROFILE_NAME)
    .ok_or("Missing Codex profile")?;
  let runtime = client
    .start_runtime(Uuid::new_v4(), &profile.profile_id, profiles.revision)
    .await?;
  let draft = client
    .prepare_session_using(
      &project,
      Provider::Codex,
      Some(&profile.profile_id),
      Uuid::new_v4(),
      PROMPT,
    )
    .await?;
  let session = client.create_session(&draft).await?;
  model.wait_for_requests(1).await?;
  let first = wait_idle(&session).await?;
  let native_id = first.session_id.ok_or("Missing native Codex thread ID")?;
  let key = first.session_key.ok_or("Missing verified Codex session key")?;
  let requests = model.requests();
  assert_eq!(requests.len(), 1, "Expected only the scripted initial model prompt");
  assert!(requests[0]["input"].to_string().contains(PROMPT));

  let observed = session.attach().await?;
  assert_eq!(observed.session_key, key);
  assert_eq!(observed.instance_id, runtime.instance_id);
  let by_key = client.session_by_key(key.clone());
  let bound_capabilities = SessionMcpCapabilities {
    session_key: key.clone(),
    runtime: Some(SessionMcpRuntime {
      runtime_id: runtime.runtime_id.clone(),
      instance_id: runtime.instance_id.clone(),
    }),
    saved_configuration: SessionMcpAvailability::Unsupported,
    live_catalog: SessionMcpAvailability::Unsupported,
    live_replacement: SessionMcpAvailability::Unsupported,
    apply_saved_configuration: SessionMcpAvailability::Unsupported,
    named_server_status: SessionMcpAvailability::Available,
  };
  assert_connected(&by_key, &observed, READY).await?;
  assert_named_status(&by_key, &observed, DISABLED, CodexMcpServerState::Disabled).await?;
  assert_named_status(&by_key, &observed, MISSING, CodexMcpServerState::NotReported).await?;
  assert_eq!(
    model.requests().len(),
    requests.len(),
    "Named MCP status sent a model prompt"
  );
  let first_mcp = mcp.traffic.snapshot();
  assert!(first_mcp.initializations > 0 && first_mcp.tool_lists > 0);
  assert_eq!(first_mcp.disabled_requests, 0);
  assert_eq!(by_key.mcp_capabilities().await?, bound_capabilities);
  assert_eq!(mcp.traffic.snapshot(), first_mcp);
  assert_eq!(model.requests().len(), requests.len());

  assert!(client.close_runtime(Uuid::new_v4(), &runtime).await?);
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  let closed_mcp = mcp.traffic.snapshot();
  assert_eq!(
    by_key.mcp_capabilities().await?,
    SessionMcpCapabilities {
      runtime: None,
      named_server_status: SessionMcpAvailability::NeedsAttachment,
      ..bound_capabilities
    }
  );
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  assert_eq!(mcp.traffic.snapshot(), closed_mcp);
  assert_eq!(model.requests().len(), requests.len());
  assert_stale(&by_key, &observed).await?;
  assert!(
    client.runtime_inventory().await?.runtimes.is_empty(),
    "Stale status started a provider"
  );
  assert_eq!(
    mcp.traffic.snapshot(),
    closed_mcp,
    "Stale status contacted the MCP endpoint"
  );
  assert_eq!(model.requests().len(), requests.len());

  let attached = by_key.attach().await?;
  assert_eq!(attached.session_key, key);
  assert_ne!(attached.instance_id, observed.instance_id);
  assert_eq!(
    wait_idle(&session).await?.session_id.as_deref(),
    Some(native_id.as_str())
  );
  assert_stale(&by_key, &observed).await?;
  assert_connected(&by_key, &attached, READY).await?;
  assert_eq!(
    model.requests().len(),
    requests.len(),
    "Attaching and inspecting MCP replayed the prompt"
  );
  let resumed_mcp = mcp.traffic.snapshot();
  assert!(resumed_mcp.initializations > closed_mcp.initializations);
  assert!(resumed_mcp.tool_lists > closed_mcp.tool_lists);
  assert_eq!(resumed_mcp.disabled_requests, 0);
  client.shutdown().await?;
  assert!(Client::connect().await?.is_none());
  Ok(())
}

fn profile_input(
  name: &str,
  executable: String,
  project: &Path,
  codex_home: &Path,
  is_default: bool,
) -> RuntimeProfileInput {
  RuntimeProfileInput {
    profile_id: None,
    name: name.into(),
    provider: Provider::Codex,
    mode: RuntimeMode::Managed,
    executable: Some(executable),
    arguments: Vec::new(),
    working_directory: Some(project.to_string_lossy().into_owned()),
    endpoint: None,
    environment: Some(BTreeMap::from([(
      "CODEX_HOME".into(),
      codex_home.to_string_lossy().into_owned(),
    )])),
    credentials: None,
    is_default,
  }
}

fn configure(
  codex_home: &Path,
  project: &Path,
  model: &ModelServer,
  mcp_url: &str,
  model_name: &str,
  web_search: &str,
) -> TestResult {
  fs::create_dir_all(codex_home)?;
  fs::write(
    codex_home.join("config.toml"),
    format!(
      "{base}\n[mcp_servers.{READY}]\nurl = {ready_url:?}\nstartup_timeout_sec = 5\n\n\
       [mcp_servers.{DISABLED}]\nenabled = false\nurl = {disabled_url:?}\n",
      base = model_config(project, model, model_name, web_search),
      ready_url = format!("{mcp_url}/ready"),
      disabled_url = format!("{mcp_url}/disabled"),
    ),
  )?;
  Ok(())
}

fn model_config(project: &Path, model: &ModelServer, model_name: &str, web_search: &str) -> String {
  format!(
    r#"model = {model_name:?}
model_provider = "fixture"
approval_policy = "never"
sandbox_mode = "read-only"
web_search = {web_search:?}

[analytics]
enabled = false

[model_providers.fixture]
name = "Offline fixture"
base_url = {model_url:?}
wire_api = "responses"
requires_openai_auth = false
request_max_retries = 0
stream_max_retries = 0
supports_websockets = false

[projects.{project:?}]
trust_level = "trusted"
"#,
    model_url = model.url(),
    project = project.to_string_lossy(),
  )
}

fn fixture_host() -> TestResult<PathBuf> {
  Ok(
    env::var_os("TOKN_TEST_DESKTOP")
      .or_else(|| env::var_os("TOKN_SDK_TEST_CLI"))
      .ok_or("Missing fixture daemon executable")?
      .into(),
  )
}

async fn wait_for_codex_key(client: &Client, id: &str) -> TestResult<String> {
  let query = SessionQuery {
    providers: vec![HistoryProvider::Codex],
    ..Default::default()
  };
  tokio::time::timeout(Duration::from_secs(20), async {
    loop {
      let page = client.list_sessions(&query, None, 10).await?;
      if let Some(row) = page
        .sessions
        .into_iter()
        .find(|row| row.session_id == id && !row.discovery_pending)
      {
        return Ok(row.session_key);
      }
      tokio::time::sleep(Duration::from_millis(100)).await;
    }
  })
  .await
  .map_err(|_| "The daemon did not verify the native Codex thread")?
}

async fn wait_idle(session: &Session) -> TestResult<SessionSnapshot> {
  let mut latest = None;
  tokio::time::timeout(Duration::from_secs(40), async {
    loop {
      if let Some(snapshot) = session.snapshot().await? {
        if snapshot.status == ManagedSessionStatus::Failed || snapshot.last_turn_error.is_some() {
          return Err(
            format!(
              "Codex fixture session failed: {:?} {:?}",
              snapshot.message, snapshot.last_turn_error
            )
            .into(),
          );
        }
        if snapshot.status == ManagedSessionStatus::Idle && snapshot.session_key.is_some() {
          return Ok(snapshot);
        }
        latest = Some(snapshot);
      }
      tokio::time::sleep(Duration::from_millis(80)).await;
    }
  })
  .await
  .map_err(|_| format!("Codex fixture never became idle: {latest:?}"))?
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

async fn model_tools(model: &ModelServer, count: usize, prompt: &str) -> TestResult<Vec<Value>> {
  model.wait_for_requests(count).await?;
  let mut requests = model.requests();
  assert_eq!(
    requests.len(),
    count,
    "Unexpected extra Codex model request for {prompt:?}"
  );
  let mut request = requests.pop().ok_or("Missing expected Codex model request")?;
  assert_eq!(request["model"], MODEL);
  assert!(
    has_current_prompt(&request, prompt),
    "Expected Codex prompt {prompt:?} at model request {count}"
  );
  match request["tools"].take() {
    Value::Array(tools) => Ok(tools),
    _ => Err("Missing native Codex model tools".into()),
  }
}

fn has_current_prompt(request: &Value, prompt: &str) -> bool {
  request["input"]
    .as_array()
    .and_then(|items| items.iter().rev().find(|item| item["role"] == "user"))
    .and_then(|item| item["content"].as_array())
    .is_some_and(|parts| parts.iter().any(|part| part["text"] == prompt))
}

fn is_child_request(request: &Value, prompt: &str) -> bool {
  request["input"].as_array().is_some_and(|items| {
    items
      .iter()
      .any(|item| item["type"] == "agent_message" && item.to_string().contains(prompt))
  })
}

fn spawn_agent_step(task_name: &str, role: &str, prompt: &str) -> ModelStep {
  ModelStep::responses_tool_call(
    "collaboration",
    "spawn_agent",
    json!({
      "message": prompt,
      "task_name": task_name,
      "agent_type": role,
      "fork_turns": "none",
    }),
  )
}

fn has_mcp_tool(tools: &[Value], server: &str, name: &str) -> bool {
  let namespace = format!("mcp__{server}");
  tools.iter().any(|tool| {
    tool["type"] == "namespace"
      && tool["name"] == namespace
      && tool["tools"]
        .as_array()
        .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == name))
  })
}

fn is_native_web_search(tool: &Value) -> bool {
  matches!(tool["type"].as_str(), Some("web_search" | "web_search_preview"))
}

async fn assert_connected(session: &Session, observed: &SessionAttachment, name: &str) -> TestResult {
  let mut latest = None;
  tokio::time::timeout(Duration::from_secs(20), async {
    loop {
      let status = session.codex_mcp_server_status(observed, name).await?;
      if status.state == CodexMcpServerState::Connected {
        assert_projection(
          serde_json::to_value(status)?,
          observed,
          name,
          CodexMcpServerState::Connected,
        );
        return Ok::<_, Box<dyn std::error::Error + Send + Sync>>(());
      }
      latest = Some(status.state);
      tokio::time::sleep(Duration::from_millis(80)).await;
    }
  })
  .await
  .map_err(|_| format!("Codex MCP server never became connected: {latest:?}"))??;
  Ok(())
}

async fn assert_named_status(
  session: &Session,
  observed: &SessionAttachment,
  name: &str,
  state: CodexMcpServerState,
) -> TestResult {
  let status = session.codex_mcp_server_status(observed, name).await?;
  assert_projection(serde_json::to_value(status)?, observed, name, state);
  Ok(())
}

fn assert_projection(status: Value, observed: &SessionAttachment, name: &str, state: CodexMcpServerState) {
  assert_eq!(
    status,
    json!({
      "session_key": observed.session_key,
      "instance_id": observed.instance_id,
      "server_name": name,
      "state": state,
    })
  );
}

async fn assert_stale(session: &Session, observed: &SessionAttachment) -> TestResult {
  match session.codex_mcp_server_status(observed, READY).await {
    Err(Error::Interaction(error)) if error.kind == ErrorKind::StaleTarget => Ok(()),
    result => Err(format!("Expected stale Codex attachment, got {result:?}").into()),
  }
}

#[derive(Debug, Eq, PartialEq)]
struct McpTrafficSnapshot {
  initializations: usize,
  tool_lists: usize,
  tool_calls: usize,
  disabled_requests: usize,
}

#[derive(Default)]
struct McpTraffic {
  initializations: AtomicUsize,
  tool_lists: AtomicUsize,
  tool_calls: AtomicUsize,
  disabled_requests: AtomicUsize,
}

impl McpTraffic {
  fn snapshot(&self) -> McpTrafficSnapshot {
    McpTrafficSnapshot {
      initializations: self.initializations.load(Ordering::SeqCst),
      tool_lists: self.tool_lists.load(Ordering::SeqCst),
      tool_calls: self.tool_calls.load(Ordering::SeqCst),
      disabled_requests: self.disabled_requests.load(Ordering::SeqCst),
    }
  }
}

struct McpFixture {
  base_url: String,
  traffic: Arc<McpTraffic>,
  task: tokio::task::JoinHandle<()>,
}

impl McpFixture {
  async fn start() -> TestResult<Self> {
    Self::start_with_tool(LOOKUP_TOOL, None).await
  }

  async fn start_with_tool(tool: &'static str, tool_result: Option<Value>) -> TestResult<Self> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base_url = format!("http://{}", listener.local_addr()?);
    let traffic = Arc::new(McpTraffic::default());
    let routes = Router::new()
      .route(
        "/ready",
        post(
          move |State(traffic): State<Arc<McpTraffic>>, Json(request): Json<Value>| {
            let tool_result = tool_result.clone();
            async move { mcp_request(&traffic, &request, tool, tool_result) }
          },
        ),
      )
      .route(
        "/disabled",
        any(|State(traffic): State<Arc<McpTraffic>>| async move {
          traffic.disabled_requests.fetch_add(1, Ordering::SeqCst);
          StatusCode::SERVICE_UNAVAILABLE
        }),
      )
      .with_state(traffic.clone());
    let task = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    Ok(Self {
      base_url,
      traffic,
      task,
    })
  }
}

impl Drop for McpFixture {
  fn drop(&mut self) {
    self.task.abort();
  }
}

fn mcp_request(traffic: &McpTraffic, request: &Value, tool: &str, tool_result: Option<Value>) -> Response {
  match request["method"].as_str() {
    Some("initialize") => {
      traffic.initializations.fetch_add(1, Ordering::SeqCst);
    }
    Some("tools/list") => {
      traffic.tool_lists.fetch_add(1, Ordering::SeqCst);
    }
    Some("tools/call") => {
      traffic.tool_calls.fetch_add(1, Ordering::SeqCst);
      if let Some(result) = tool_result
        && request["params"]["name"] == tool
      {
        return Json(json!({"jsonrpc": "2.0", "id": request["id"], "result": result})).into_response();
      }
    }
    _ => {}
  }
  mcp_reply(request, tool)
}

fn mcp_reply(request: &Value, tool: &str) -> Response {
  let Some(id) = request.get("id") else {
    return StatusCode::ACCEPTED.into_response();
  };
  let result = match request["method"].as_str() {
    Some("initialize") => {
      json!({
        "protocolVersion": request["params"]["protocolVersion"],
        "serverInfo": {"name": "codex-readiness-fixture", "version": "1"},
        "capabilities": {"tools": {}},
      })
    }
    Some("tools/list") => {
      json!({"tools": [{
        "name": tool,
        "description": "Inspect a local fixture.",
        "inputSchema": {"type": "object", "properties": {}},
        "annotations": {"readOnlyHint": true},
      }]})
    }
    Some("ping") => json!({}),
    _ => {
      return Json(json!({
        "jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Unsupported fixture method"}
      }))
      .into_response();
    }
  };
  Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
}
