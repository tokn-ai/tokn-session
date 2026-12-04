//! Validate the managed OpenCode extension configuration at the model boundary.
use super::*;
use axum::{
  Json, Router,
  extract::{Path as RoutePath, State},
  http::{HeaderMap, StatusCode},
  response::{IntoResponse, Response},
  routing::{get, post},
};
use serde_json::Value;
use std::{
  collections::BTreeMap,
  sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
  },
};
use tokn_session_sdk::{
  AgentRuntime, McpServer, Project, RuntimeMode, RuntimeProfileInput,
  opencode::{Extensions, SubagentDefinition},
};

const SUBAGENT_DESCRIPTION: &str = "SDK-specific explore agent for the isolated document";
const SUBAGENT_PROMPT: &str = "When exploring, use the SDK fixture's custom instructions.";
const SUBAGENT_TASK: &str = "Reply with the local fixture result.";
const SUBAGENT_REPLY: &str = "Isolated explore subagent completed.";
const DOCUMENT: &str = "The SDK replacement fetched this fixture document.";
const MCP_TOOL: &str = "sdk_fetch_fetch_document";
const CALLER_TOKEN: &str = "sdk-local-caller-token";
const BASE_DESCRIPTION: &str = "Private profile's original explore agent";
const TEMPORARY_DESCRIPTION: &str = "Temporary SDK-only audit agent";
const BASE_PROMPT: &str = "Read the document with the saved profile's original MCP tool.";
const LIVE_PROMPT: &str = "Inspect tools while the original runtime remains connected.";
const RESTORED_PROMPT: &str = "Read the document with the restored profile's original MCP tool.";

#[tokio::test]
#[ignore = "run the isolated native provider with scripts/test-sdk-docker.sh"]
async fn sdk_applies_opencode_extensions_to_a_managed_runtime() -> TestResult {
  let root = PathBuf::from(std::env::var_os("TOKN_SDK_TEST_ROOT").ok_or("Run scripts/test-sdk-docker.sh")?);
  let cli = PathBuf::from(std::env::var_os("TOKN_SDK_TEST_CLI").ok_or("Run scripts/test-sdk-docker.sh")?);
  let executable = std::env::var("TOKN_SESSION_OPENCODE_EXECUTABLE")?;
  let project_dir = root.join("extensions");
  std::fs::create_dir(&project_dir)?;

  let document = DocumentFixture::start().await?;
  let document_url = document.state.url.clone();
  let stock_url = document.stock_url.clone();
  let attempts = Arc::new(AtomicUsize::new(0));
  let script_attempts = attempts.clone();
  let model = ModelServer::start_with_request_override(
    vec![
      ModelStep::text("SDK extension fixture"),
      ModelStep::text("Ready for the configured tool."),
      ModelStep::tool_call(MCP_TOOL, json!({"url": document.state.url})),
      ModelStep::text("Custom fetch complete."),
      ModelStep::tool_call(
        "subagent",
        json!({"agent": "explore", "description": "Check the fixture", "prompt": SUBAGENT_TASK}),
      ),
      ModelStep::text("The fixture subagent started."),
    ],
    move |request| {
      if has_message(request, "user", LIVE_PROMPT) {
        Some(ModelStep::text("The original profile is still active."))
      } else if [BASE_PROMPT, RESTORED_PROMPT]
        .iter()
        .any(|prompt| has_message(request, "user", prompt))
      {
        if advertises_tool(request, MCP_TOOL) && !has_message(request, "tool", DOCUMENT) {
          Some(ModelStep::tool_call(MCP_TOOL, json!({"url": document_url})))
        } else {
          Some(ModelStep::text("The saved profile's MCP tool is available."))
        }
      } else if is_subagent_request(request) {
        if script_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
          Some(ModelStep::tool_call(
            "webfetch",
            json!({"url": stock_url, "format": "text"}),
          ))
        } else {
          Some(ModelStep::text(SUBAGENT_REPLY))
        }
      } else if has_message(request, "user", SUBAGENT_REPLY) {
        Some(ModelStep::text("The parent received its child result."))
      } else {
        None
      }
    },
  )
  .await?;
  // The base configuration allows webfetch globally and for explore. The
  // profile must deny both while preserving the unrelated MCP policy.
  configure(
    &root,
    &model,
    json!({"*": "deny", "sdk_fetch_*": "allow", "sdk_temporary_*": "allow", "caller_*": "allow",
      "subagent": "allow", "task": "allow", "webfetch": "allow"}),
  )?;
  let config_path = root.join("opencode.json");
  let mut base: Value = serde_json::from_slice(&std::fs::read(&config_path)?)?;
  base["agent"] = json!({"explore": {
    "mode": "subagent", "description": "Prior explore", "permission": {"webfetch": "allow"}
  }});
  base["mcp"] = json!({
    "sdk_fetch": {"type": "remote", "enabled": true, "url": document.mcp_url("unused")},
    "unrelated": {"type": "remote", "enabled": true, "url": document.mcp_url("unused")}
  });
  base["policies"] = json!([{"action": "mcp.use", "resource": "unrelated", "effect": "deny"}]);
  std::fs::write(&config_path, serde_json::to_vec(&base)?)?;
  let client = Client::connect_or_start(&cli).await?;
  let project = client.register_project(&project_dir).await?;
  let profile = RuntimeProfileInput {
    name: "SDK OpenCode private profile".into(),
    provider: Provider::OpenCode,
    mode: RuntimeMode::Managed,
    executable: Some(executable),
    working_directory: Some(project_dir.to_string_lossy().into_owned()),
    arguments: Vec::new(),
    profile_id: None,
    endpoint: None,
    environment: Some(BTreeMap::from([
      ("OPENCODE_CONFIG_CONTENT".into(), original_inline_config(&document)),
      ("TOKN_SDK_FIXTURE_TOKEN".into(), CALLER_TOKEN.into()),
    ])),
    credentials: None,
    is_default: false,
  };
  let revision = client.runtime_profiles().await?.revision;
  let saved = client.save_runtime_profile(revision, profile).await?;
  let profile = saved
    .profiles
    .iter()
    .find(|profile| profile.name == "SDK OpenCode private profile" && profile.provider == Provider::OpenCode)
    .ok_or("Could not recover the profile saved through the public SDK")?;
  let profile_id = &profile.profile_id;
  assert!(!serde_json::to_string(&saved)?.contains(CALLER_TOKEN));

  let original = client.start_runtime(Uuid::new_v4(), profile_id, saved.revision).await?;
  let original_session = launch_session(&client, &project, &original, BASE_PROMPT).await?;
  check_original_config(&original_session, &model, BASE_PROMPT, 0, true).await?;
  let original_request_id = original_session
    .snapshot()
    .await?
    .ok_or("Missing original session snapshot")?
    .request_id;
  assert_eq!(document.activity("base").calls(), 1);
  assert_eq!(document.state.reads.load(Ordering::SeqCst), 1);
  assert_eq!(document.activity("overlay").requests(), 0);

  let extensions = Extensions {
    deny_native_web_fetch: true,
    mcp_servers: vec![
      McpServer::http("sdk_fetch", document.mcp_url("overlay")),
      McpServer::http("sdk_temporary", document.mcp_url("temporary")),
    ],
    subagents: BTreeMap::from([
      (
        "explore".into(),
        SubagentDefinition {
          description: SUBAGENT_DESCRIPTION.into(),
          prompt: SUBAGENT_PROMPT.into(),
        },
      ),
      (
        "sdk_audit".into(),
        SubagentDefinition {
          description: TEMPORARY_DESCRIPTION.into(),
          prompt: "Inspect the fixture document.".into(),
        },
      ),
    ]),
  };
  let empty = Extensions::default();
  assert_eq!(
    check_saved_overlay(&client, profile_id, &empty, true).await?,
    saved.revision
  );
  assert_eq!(
    check_saved_overlay(&client, profile_id, &extensions, false).await?,
    saved.revision
  );
  assert!(
    client
      .set_opencode_extensions(revision, profile_id, &extensions)
      .await
      .is_err()
  );
  // Discard the write response and recover the persisted intent from a new SDK client.
  drop(
    client
      .set_opencode_extensions(saved.revision, profile_id, &extensions)
      .await?,
  );
  drop(original_session);
  drop(client);
  let client = Client::connect()
    .await?
    .ok_or("OpenCode profile daemon did not survive reconnect")?;
  let updated_revision = check_saved_overlay(&client, profile_id, &extensions, true).await?;
  assert_eq!(updated_revision, saved.revision + 1);
  let changed = Extensions {
    mcp_servers: extensions.mcp_servers.clone(),
    subagents: extensions.subagents.clone(),
    deny_native_web_fetch: false,
  };
  assert_eq!(
    check_saved_overlay(&client, profile_id, &changed, false).await?,
    updated_revision
  );
  let updated = client.runtime_profiles().await?;
  assert_eq!(
    updated.revision, updated_revision,
    "comparing overlays changed the profile revision"
  );
  assert_eq!(
    updated.profiles, saved.profiles,
    "the overlay changed public profile fields"
  );
  assert!(!serde_json::to_string(&updated)?.contains(CALLER_TOKEN));

  let request_count = model.requests().len();
  let original_session = client.session(original_request_id);
  assert_admitted(
    original_session
      .send(&Message::new(Uuid::new_v4(), LIVE_PROMPT))
      .await?
      .status,
  );
  check_original_config(&original_session, &model, LIVE_PROMPT, request_count, false).await?;
  assert_eq!(
    original_session.control_status().await?.instance_id.as_deref(),
    Some(original.instance_id.as_str())
  );
  assert_eq!(
    document.activity("overlay").requests(),
    0,
    "saving the overlay changed the running process"
  );
  drop(original_session);

  assert!(client.close_runtime(Uuid::new_v4(), &original).await?);
  let base_requests = document.activity("base").requests();
  let updated_runtime = client
    .start_runtime(Uuid::new_v4(), profile_id, updated.revision)
    .await?;
  assert_ne!(original.instance_id, updated_runtime.instance_id);
  let request_count = model.requests().len();
  let session = launch_session(&client, &project, &updated_runtime, "Start with the SDK extensions.").await?;
  exercise_overlay(&session, &model, &document, request_count).await?;
  assert_eq!(
    session.control_status().await?.instance_id.as_deref(),
    Some(updated_runtime.instance_id.as_str())
  );
  assert_eq!(
    document.activity("base").requests(),
    base_requests,
    "the superseded private MCP endpoint was contacted"
  );

  drop(
    client
      .set_opencode_extensions(updated.revision, profile_id, &empty)
      .await?,
  );
  drop(session);
  drop(client);
  let client = Client::connect()
    .await?
    .ok_or("OpenCode profile daemon did not survive clearing the overlay")?;
  let cleared_revision = check_saved_overlay(&client, profile_id, &empty, true).await?;
  assert_eq!(cleared_revision, updated.revision + 1);
  assert_eq!(
    check_saved_overlay(&client, profile_id, &extensions, false).await?,
    cleared_revision
  );
  let cleared = client.runtime_profiles().await?;
  assert_eq!(
    cleared.revision, cleared_revision,
    "comparing cleared overlays changed the profile revision"
  );
  assert_eq!(cleared.profiles, saved.profiles);
  assert!(client.close_runtime(Uuid::new_v4(), &updated_runtime).await?);
  let overlay_requests = document.activity("overlay").requests();
  let temporary_requests = document.activity("temporary").requests();
  let restored = client
    .start_runtime(Uuid::new_v4(), profile_id, cleared.revision)
    .await?;
  assert_ne!(restored.instance_id, updated_runtime.instance_id);
  let request_count = model.requests().len();
  let restored_session = launch_session(&client, &project, &restored, RESTORED_PROMPT).await?;
  check_original_config(&restored_session, &model, RESTORED_PROMPT, request_count, true).await?;
  assert_eq!(
    restored_session.control_status().await?.instance_id.as_deref(),
    Some(restored.instance_id.as_str())
  );
  assert_eq!(
    document.activity("base").calls(),
    2,
    "clearing the overlay failed to restore the original tool"
  );
  assert_eq!(document.state.reads.load(Ordering::SeqCst), 3);
  assert_eq!(document.activity("overlay").requests(), overlay_requests);
  assert_eq!(document.activity("temporary").requests(), temporary_requests);
  assert_eq!(
    document.activity("unused").requests(),
    0,
    "the superseded or policy-denied MCP endpoint was contacted"
  );
  client.shutdown().await?;
  Ok(())
}

async fn check_saved_overlay(
  client: &Client,
  profile_id: &str,
  desired: &Extensions,
  expected_match: bool,
) -> TestResult<u64> {
  let observed = client.compare_opencode_extensions(profile_id, desired).await?;
  assert_eq!(observed.profile_id, profile_id);
  assert_eq!(observed.matches_current, expected_match);
  Ok(observed.revision)
}

fn original_inline_config(document: &DocumentFixture) -> String {
  let config = json!({
    "agent": {"explore": {
      "mode": "subagent", "description": BASE_DESCRIPTION,
      "permission": {"caller_*": "deny"}
    }},
    "mcp": {
      "sdk_fetch": {"type": "remote", "enabled": true, "url": document.mcp_url("base")},
      "caller": {"type": "remote", "enabled": true, "url": document.mcp_url("caller"),
        "headers": {"x-sdk-fixture-token": "{env:TOKN_SDK_FIXTURE_TOKEN}"}}
    }
  });
  let config = config.to_string();
  format!(
    "{{\n// Configuration supplied privately by the app.\n{},\n}}",
    &config[1..config.len() - 1]
  )
}

async fn launch_session(
  client: &Client,
  project: &Project,
  runtime: &AgentRuntime,
  prompt: &str,
) -> TestResult<Session> {
  let launch = client
    .prepare_session_using(
      project,
      Provider::OpenCode,
      Some(&runtime.profile_id),
      Uuid::new_v4(),
      prompt,
    )
    .await?;
  let session = client.create_session(&launch).await?;
  Ok(session)
}

async fn check_original_config(
  session: &Session,
  model: &ModelServer,
  prompt: &str,
  request_count: usize,
  fetch_document: bool,
) -> TestResult {
  let expected_count = request_count + if fetch_document { 2 } else { 1 };
  if let Err(error) = model
    .wait_for_requests_with_timeout(expected_count, Duration::from_secs(60))
    .await
  {
    return Err(
      format!(
        "{error}. Managed OpenCode profile at {prompt:?}: {:?}",
        session.snapshot().await
      )
      .into(),
    );
  }
  let requests = model.requests();
  let request = requests[request_count..]
    .iter()
    .find(|request| has_message(request, "user", prompt) && request["tools"].is_array())
    .ok_or("OpenCode sent no tool inventory for the original profile")?;
  assert!(advertises_tool(request, MCP_TOOL));
  assert!(
    advertises_tool(request, "caller_fetch_document"),
    "the caller-owned private MCP header was lost"
  );
  assert!(!advertises_tool(request, "sdk_temporary_fetch_document"));
  assert!(advertises_subagent(request, BASE_DESCRIPTION));
  assert!(!advertises_subagent(request, SUBAGENT_DESCRIPTION));
  assert!(!advertises_subagent(request, TEMPORARY_DESCRIPTION));
  if fetch_document {
    model.wait_for_requests(expected_count + 1).await?;
    assert!(
      model.requests()[request_count..]
        .iter()
        .any(|request| has_message(request, "tool", DOCUMENT))
    );
  }
  wait_ready(session).await?;
  Ok(())
}

async fn exercise_overlay(
  session: &Session,
  model: &ModelServer,
  document: &DocumentFixture,
  offset: usize,
) -> TestResult {
  if let Err(error) = model
    .wait_for_requests_with_timeout(offset + 2, Duration::from_secs(60))
    .await
  {
    return Err(
      format!(
        "{error}. Managed OpenCode extension startup: {:?}",
        session.snapshot().await
      )
      .into(),
    );
  }
  wait_ready(session).await?;

  assert_admitted(
    session
      .send(&Message::new(Uuid::new_v4(), "Read the known local fixture document."))
      .await?
      .status,
  );
  model.wait_for_requests(offset + 3).await?;
  let requests = model.requests();
  let request = &requests[offset + 2];
  assert!(
    advertises_tool(request, MCP_TOOL),
    "OpenCode did not advertise the replacement MCP tool"
  );
  assert!(
    advertises_tool(request, "caller_fetch_document"),
    "the caller-owned private MCP header was lost"
  );
  assert!(advertises_tool(request, "sdk_temporary_fetch_document"));
  assert!(
    !advertises_tool(request, "webfetch"),
    "OpenCode still advertised the denied stock webfetch tool"
  );
  assert!(
    advertises_subagent(request, SUBAGENT_DESCRIPTION),
    "OpenCode did not advertise the overridden explore subagent"
  );
  assert!(!advertises_subagent(request, BASE_DESCRIPTION));
  assert!(advertises_subagent(request, TEMPORARY_DESCRIPTION));
  model.wait_for_requests(offset + 4).await?;
  wait_ready(session).await?;
  let requests = model.requests();
  assert!(
    has_message(&requests[offset + 3], "tool", DOCUMENT),
    "OpenCode did not return the fetched document to its model"
  );
  assert_eq!(
    document.activity("overlay").calls(),
    1,
    "the replacement fetch should read the local document once"
  );
  assert_eq!(
    requests.len(),
    offset + 4,
    "the managed runtime unexpectedly reran the tool"
  );

  assert_admitted(
    session
      .send(&Message::new(Uuid::new_v4(), "Start the configured explore subagent."))
      .await?
      .status,
  );
  tokio::time::timeout(Duration::from_secs(30), async {
    loop {
      let requests = model.requests();
      if let Some(child) = requests.iter().find(|request| is_subagent_request(request)) {
        assert!(
          !advertises_tool(child, "caller_fetch_document"),
          "the overridden explore agent lost the private permission denying the caller MCP tool"
        );
        assert!(
          has_message(child, "system", SUBAGENT_PROMPT),
          "the real child model did not receive the configured prompt"
        );
        if requests
          .iter()
          .any(|request| has_message(request, "user", SUBAGENT_REPLY))
        {
          break;
        }
      }
      tokio::time::sleep(Duration::from_millis(100)).await;
    }
  })
  .await
  .map_err(|_| "OpenCode did not return its child model result to the parent")?;
  assert!(
    model.requests().iter().any(|request| {
      is_subagent_request(request) && has_message(request, "tool", "Blocked by configuration policy")
    }),
    "the child model did not receive the native webfetch policy denial"
  );
  assert_eq!(
    document.state.stock_reads.load(Ordering::SeqCst),
    0,
    "stock webfetch reached the fixture"
  );
  wait_ready(session).await?;
  Ok(())
}

fn advertises_tool(request: &Value, name: &str) -> bool {
  request["tools"]
    .as_array()
    .is_some_and(|tools| tools.iter().any(|tool| tool["function"]["name"].as_str() == Some(name)))
}

fn advertises_subagent(request: &Value, expected_description: &str) -> bool {
  request["tools"].as_array().is_some_and(|tools| {
    tools.iter().any(|tool| {
      matches!(tool["function"]["name"].as_str(), Some("task" | "subagent"))
        && tool["function"]["description"]
          .as_str()
          .is_some_and(|description| description.contains(expected_description))
    })
  })
}

fn is_subagent_request(request: &Value) -> bool {
  has_message(request, "user", "You are a subagent spawned by another session.")
    && has_message(request, "user", SUBAGENT_TASK)
}

fn has_message(request: &Value, role: &str, text: &str) -> bool {
  request["messages"].as_array().is_some_and(|messages| {
    messages.iter().any(|message| {
      let content = &message["content"];
      message["role"] == role
        && (content.as_str().is_some_and(|content| content.contains(text))
          || content.as_array().is_some_and(|parts| {
            parts
              .iter()
              .any(|part| part["text"].as_str().is_some_and(|content| content.contains(text)))
          }))
    })
  })
}

#[derive(Clone)]
struct DocumentState {
  url: String,
  reads: Arc<AtomicUsize>,
  stock_reads: Arc<AtomicUsize>,
  mcp: BTreeMap<&'static str, McpActivity>,
  client: reqwest::Client,
}

#[derive(Clone, Default)]
struct McpActivity {
  requests: Arc<AtomicUsize>,
  calls: Arc<AtomicUsize>,
}

impl McpActivity {
  fn requests(&self) -> usize {
    self.requests.load(Ordering::SeqCst)
  }

  fn calls(&self) -> usize {
    self.calls.load(Ordering::SeqCst)
  }
}

struct DocumentFixture {
  state: DocumentState,
  root: String,
  stock_url: String,
  task: tokio::task::JoinHandle<()>,
}

impl DocumentFixture {
  async fn start() -> TestResult<Self> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let root = format!("http://{}", listener.local_addr()?);
    let state = DocumentState {
      url: format!("{root}/document"),
      reads: Arc::new(AtomicUsize::new(0)),
      stock_reads: Arc::new(AtomicUsize::new(0)),
      mcp: ["base", "overlay", "temporary", "caller", "unused"]
        .into_iter()
        .map(|name| (name, McpActivity::default()))
        .collect(),
      client: reqwest::Client::builder().no_proxy().build()?,
    };
    let app = Router::new()
      .route("/mcp/{name}", post(mcp_request))
      .route("/stock", get(stock_document_request))
      .route("/document", get(document_request))
      .with_state(state.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Ok(Self {
      state,
      stock_url: format!("{root}/stock"),
      root,
      task,
    })
  }

  fn mcp_url(&self, name: &str) -> String {
    format!("{}/mcp/{name}", self.root)
  }

  fn activity(&self, name: &str) -> &McpActivity {
    &self.state.mcp[name]
  }
}

impl Drop for DocumentFixture {
  fn drop(&mut self) {
    self.task.abort();
  }
}

async fn stock_document_request(State(state): State<DocumentState>) -> &'static str {
  state.stock_reads.fetch_add(1, Ordering::SeqCst);
  "Native webfetch reached the fixture"
}

async fn document_request(State(state): State<DocumentState>) -> &'static str {
  state.reads.fetch_add(1, Ordering::SeqCst);
  DOCUMENT
}

async fn mcp_request(
  RoutePath(name): RoutePath<String>,
  State(state): State<DocumentState>,
  headers: HeaderMap,
  Json(request): Json<Value>,
) -> Response {
  let Some(activity) = state.mcp.get(name.as_str()) else {
    return StatusCode::NOT_FOUND.into_response();
  };
  activity.requests.fetch_add(1, Ordering::SeqCst);
  if name == "caller" && headers.get("x-sdk-fixture-token").and_then(|value| value.to_str().ok()) != Some(CALLER_TOKEN)
  {
    return StatusCode::FORBIDDEN.into_response();
  }
  let Some(id) = request.get("id") else {
    return StatusCode::ACCEPTED.into_response();
  };
  let result = match request["method"].as_str() {
    Some("initialize") => json!({
      "protocolVersion": request["params"]["protocolVersion"],
      "serverInfo": {"name": "sdk-fixture-fetch", "version": "1.0.0"},
      "capabilities": {"tools": {}}
    }),
    Some("tools/list") => json!({"tools": [{
      "name": "fetch_document",
      "description": "Fetch one known fixture document over loopback.",
      "inputSchema": {"type": "object", "properties": {"url": {"type": "string"}}, "required": ["url"]}
    }]}),
    Some("tools/call")
      if request["params"]["name"] == "fetch_document" && request["params"]["arguments"]["url"] == state.url =>
    {
      activity.calls.fetch_add(1, Ordering::SeqCst);
      let response = match state.client.get(&state.url).send().await {
        Ok(response) => response,
        Err(_) => return StatusCode::BAD_GATEWAY.into_response(),
      };
      let Ok(text) = response.text().await else {
        return StatusCode::BAD_GATEWAY.into_response();
      };
      json!({"content": [{"type": "text", "text": text}]})
    }
    _ => {
      return Json(
        json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Unsupported fixture request"}}),
      )
      .into_response();
    }
  };
  Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
}
