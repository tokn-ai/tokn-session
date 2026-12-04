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
  let model = ModelServer::start(vec![
    ModelStep::text("SDK extension fixture"),
    ModelStep::text("Ready for the configured tool."),
    ModelStep::tool_call("sdk_fetch_fetch_document", json!({"url": document.state.url})),
    ModelStep::text("Custom fetch complete."),
  ])
  .await?;
  // The project's base configuration allows webfetch explicitly. The inline
  // managed profile must override it while preserving the named MCP permission.
  configure(
    &root,
    &model,
    json!({"*": "deny", "sdk_fetch_*": "allow", "subagent": "allow", "task": "allow", "webfetch": "allow"}),
  )?;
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
        prompt: "Read the fixture with the supplied MCP tool.".into(),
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
  client.shutdown().await?;
  Ok(())
}

#[derive(Clone)]
struct DocumentState {
  url: String,
  reads: Arc<AtomicUsize>,
  client: reqwest::Client,
}

struct DocumentFixture {
  state: DocumentState,
  mcp_url: String,
  task: tokio::task::JoinHandle<()>,
}

impl DocumentFixture {
  async fn start() -> TestResult<Self> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let root = format!("http://{}", listener.local_addr()?);
    let state = DocumentState {
      url: format!("{root}/document"),
      reads: Arc::new(AtomicUsize::new(0)),
      client: reqwest::Client::builder().no_proxy().build()?,
    };
    let app = Router::new()
      .route("/mcp", post(mcp_request))
      .route("/document", get(document_request))
      .with_state(state.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Ok(Self {
      state,
      mcp_url: format!("{root}/mcp"),
      task,
    })
  }
}

impl Drop for DocumentFixture {
  fn drop(&mut self) {
    self.task.abort();
  }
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
