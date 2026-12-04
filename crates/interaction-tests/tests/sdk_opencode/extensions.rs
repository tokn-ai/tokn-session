//! Validate the managed OpenCode extension configuration at the model boundary.
use super::*;
use axum::{
  Json, Router,
  extract::State,
  http::StatusCode,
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
  McpServer, RuntimeMode, RuntimeProfileInput,
  opencode::{Extensions, SubagentDefinition},
};

const SUBAGENT_DESCRIPTION: &str = "SDK-specific explore agent for the isolated document";
const SUBAGENT_PROMPT: &str = "When exploring, use the SDK fixture's custom instructions.";
const SUBAGENT_TASK: &str = "Reply with the local fixture result.";
const SUBAGENT_REPLY: &str = "Isolated explore subagent completed.";
const DOCUMENT: &str = "The SDK replacement fetched this fixture document.";
const MCP_TOOL: &str = "sdk_fetch_fetch_document";

#[tokio::test]
#[ignore = "run the isolated native provider with scripts/test-sdk-docker.sh"]
async fn sdk_applies_opencode_extensions_to_a_managed_runtime() -> TestResult {
  let root = PathBuf::from(std::env::var_os("TOKN_SDK_TEST_ROOT").ok_or("Run scripts/test-sdk-docker.sh")?);
  let cli = PathBuf::from(std::env::var_os("TOKN_SDK_TEST_CLI").ok_or("Run scripts/test-sdk-docker.sh")?);
  let executable = std::env::var("TOKN_SESSION_OPENCODE_EXECUTABLE")?;
  let project_dir = root.join("extensions");
  std::fs::create_dir(&project_dir)?;

  let document = DocumentFixture::start().await?;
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
      if is_subagent_request(request) {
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
    json!({"*": "deny", "sdk_fetch_*": "allow", "subagent": "allow", "task": "allow", "webfetch": "allow"}),
  )?;
  let config_path = root.join("opencode.json");
  let mut base: Value = serde_json::from_slice(&std::fs::read(&config_path)?)?;
  base["agent"] = json!({"explore": {
    "mode": "subagent", "description": "Prior explore", "permission": {"webfetch": "allow"}
  }});
  base["mcp"] = json!({
    "sdk_fetch": {"type": "remote", "enabled": true, "url": document.unused_mcp_url},
    "unrelated": {"type": "remote", "enabled": true, "url": document.unused_mcp_url}
  });
  base["policies"] = json!([{"action": "mcp.use", "resource": "unrelated", "effect": "deny"}]);
  std::fs::write(&config_path, serde_json::to_vec(&base)?)?;
  let client = Client::connect_or_start(&cli).await?;
  let project = client.register_project(&project_dir).await?;
  let mut profile = RuntimeProfileInput {
    name: "SDK OpenCode extensions".into(),
    provider: Provider::OpenCode,
    mode: RuntimeMode::Managed,
    executable: Some(executable),
    working_directory: Some(project_dir.to_string_lossy().into_owned()),
    arguments: Vec::new(),
    profile_id: None,
    endpoint: None,
    environment: None,
    credentials: None,
    is_default: false,
  };
  Extensions {
    deny_native_web_fetch: true,
    mcp_servers: vec![McpServer::http("sdk_fetch", &document.mcp_url)],
    subagents: BTreeMap::from([(
      "explore".into(),
      SubagentDefinition {
        description: SUBAGENT_DESCRIPTION.into(),
        prompt: SUBAGENT_PROMPT.into(),
      },
    )]),
  }
  .apply_to(&mut profile)?;
  let revision = client.runtime_profiles().await?.revision;
  let saved = client.save_runtime_profile(revision, profile).await?;
  let profile = saved
    .profiles
    .iter()
    .find(|profile| profile.name == "SDK OpenCode extensions" && profile.provider == Provider::OpenCode)
    .ok_or("Could not recover the profile saved through the public SDK")?;
  let launch = client
    .prepare_session_using(
      &project,
      Provider::OpenCode,
      Some(&profile.profile_id),
      Uuid::new_v4(),
      "Start with the SDK extensions.",
    )
    .await?;
  let session = client.create_session(&launch).await?;
  wait_for_initial_model_requests(&session, &model).await?;
  wait_ready(&session).await?;

  assert_admitted(
    session
      .send(&Message::new(Uuid::new_v4(), "Read the known local fixture document."))
      .await?
      .status,
  );
  model.wait_for_requests(3).await?;
  let requests = model.requests();
  let tools = requests[2]["tools"]
    .as_array()
    .ok_or("OpenCode sent the model no tools")?;
  assert!(
    tools.iter().any(|tool| tool["function"]["name"] == MCP_TOOL),
    "OpenCode did not advertise the replacement MCP tool"
  );
  assert!(
    tools.iter().all(|tool| tool["function"]["name"] != "webfetch"),
    "OpenCode still advertised the denied stock webfetch tool"
  );
  assert!(
    tools.iter().any(|tool| {
      matches!(tool["function"]["name"].as_str(), Some("task" | "subagent"))
        && tool["function"]["description"]
          .as_str()
          .is_some_and(|description| description.contains(SUBAGENT_DESCRIPTION))
    }),
    "OpenCode did not advertise the overridden explore subagent"
  );
  model.wait_for_requests(4).await?;
  wait_ready(&session).await?;
  let requests = model.requests();
  assert!(
    requests[3]["messages"].to_string().contains(DOCUMENT),
    "OpenCode did not return the fetched document to its model"
  );
  assert_eq!(
    document.state.reads.load(Ordering::SeqCst),
    1,
    "the replacement fetch should read the local document once"
  );
  assert_eq!(requests.len(), 4, "the managed runtime unexpectedly reran the tool");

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
  assert_eq!(
    document.state.unused_mcp_connections.load(Ordering::SeqCst),
    0,
    "the superseded or policy-denied MCP endpoint was contacted"
  );
  wait_ready(&session).await?;
  client.shutdown().await?;
  Ok(())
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
  unused_mcp_connections: Arc<AtomicUsize>,
  client: reqwest::Client,
}

struct DocumentFixture {
  state: DocumentState,
  mcp_url: String,
  stock_url: String,
  unused_mcp_url: String,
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
      unused_mcp_connections: Arc::new(AtomicUsize::new(0)),
      client: reqwest::Client::builder().no_proxy().build()?,
    };
    let app = Router::new()
      .route("/mcp", post(mcp_request))
      .route("/unused-mcp", post(unused_mcp_request))
      .route("/stock", get(stock_document_request))
      .route("/document", get(document_request))
      .with_state(state.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Ok(Self {
      state,
      mcp_url: format!("{root}/mcp"),
      stock_url: format!("{root}/stock"),
      unused_mcp_url: format!("{root}/unused-mcp"),
      task,
    })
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

async fn unused_mcp_request(State(state): State<DocumentState>, Json(request): Json<Value>) -> Response {
  state.unused_mcp_connections.fetch_add(1, Ordering::SeqCst);
  mcp_request(State(state), Json(request)).await
}

async fn document_request(State(state): State<DocumentState>) -> &'static str {
  state.reads.fetch_add(1, Ordering::SeqCst);
  DOCUMENT
}

async fn mcp_request(State(state): State<DocumentState>, Json(request): Json<Value>) -> Response {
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
