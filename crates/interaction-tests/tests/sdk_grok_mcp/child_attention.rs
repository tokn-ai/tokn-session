use super::{
  configure_model, foreground_requests, has_user_message, is_title_request, last_tool_output, native_id,
  wait_for_idle_instance, wait_for_input_admission, wait_for_ready_session,
};
use axum::{
  Json, Router,
  extract::State,
  http::StatusCode,
  response::{IntoResponse, Response},
  routing::post,
};
use serde_json::{Value, json};
use std::{
  env, fs,
  path::PathBuf,
  sync::{Arc, Mutex},
  time::Duration,
};
use tokn_interaction_tests::{ModelServer, ModelStep, TestResult};
use tokn_session_sdk::{
  Client, Error, Event, Events, InputDeliveryStatus, InteractionKind, InteractionResponse, McpServer, McpTransport,
  Message, NativeInteraction, PendingInteraction, PendingRequest, PermissionDecision, Provider, ResponseReceipt,
  Session, Uuid, grok::GrokSubagent,
};

const AGENT: &str = "permission-origin";
const DESCRIPTION: &str = "Run the isolated child approval fixture";
const INSTRUCTIONS: &str = "Use the inherited local lookup fixture only.";
const PARENT_PROMPT: &str = "Start the Grok child approval fixture.";
const CHILD_PROMPT: &str = "Request the inert lookup tool through the local child fixture.";
const SHARED_CALL_ID: &str = "fixture_shared_parent_and_child_call";
const SERVER: &str = "probe_scope";
const TOOL: &str = "permission_origin_probe";
const QUALIFIED_TOOL: &str = "probe_scope__permission_origin_probe";

#[tokio::test]
#[ignore = "requires pinned native Grok in the network-disabled SDK Docker runner"]
async fn sdk_denies_grok_child_approval_through_its_exact_parent() -> TestResult {
  let root = PathBuf::from(env::var_os("TOKN_SDK_TEST_ROOT").ok_or("Missing fixture home")?);
  let cli = PathBuf::from(env::var_os("TOKN_SDK_TEST_CLI").ok_or("Missing fixture CLI")?);
  let grok_home = PathBuf::from(env::var_os("GROK_HOME").ok_or("Missing isolated Grok home")?);
  let project_dir = root.join("grok-child-attention");
  let agent = GrokSubagent::new(AGENT, DESCRIPTION, INSTRUCTIONS)?.render()?;
  let definition = project_dir.join(agent.relative_path());
  fs::create_dir_all(definition.parent().ok_or("Missing fixture agent directory")?)?;
  fs::write(&definition, agent.markdown())?;
  let project_file = project_dir.join("notes.txt");
  let project_bytes = b"The local project stays unchanged during the denied child request.\n";
  fs::write(&project_file, project_bytes)?;

  let mcp = InertMcp::start().await?;
  let model = scripted_model().await?;
  let config = configure_model(&grok_home, &model)?;
  assert!(Client::connect().await?.is_none());
  let client = Client::connect_or_start(&cli).await?;
  let project = client.register_project(&project_dir).await?;
  let unrelated = client
    .prepare_session(&project, Provider::Grok, "Initialize an unrelated Grok root.")
    .await?;
  let unrelated = client.create_session(&unrelated).await?;
  wait_for_ready_session(&unrelated).await?;
  let draft = client
    .prepare_session(&project, Provider::Grok, "Initialize the Grok approval fixture parent.")
    .await?
    .with_initial_mcp_servers(vec![mcp.registration()])?;
  let parent = client.create_session(&draft).await?;
  wait_for_ready_session(&parent).await?;
  let parent_id = native_id(&parent).await?;
  let unrelated_id = native_id(&unrelated).await?;
  assert_ne!(parent_id, unrelated_id);
  let parent_key = parent.session_key().await?;
  let unrelated_key = unrelated.session_key().await?;
  let instance = wait_for_idle_instance(&parent).await?;
  assert_eq!(wait_for_idle_instance(&unrelated).await?, instance);

  let mut events = client.events().await?;
  assert!(matches!(events.next().await?, Some(Event::Ready)));
  let prompt = Message::new(Uuid::new_v4(), PARENT_PROMPT);
  assert_eq!(parent.begin_send(&prompt).await?.status, InputDeliveryStatus::Pending);
  let root_request = wait_for_permission_event(&mut events, &parent, &parent_key, Scope::Parent)
    .await
    .map_err(|error| {
      format!(
        "{error}; foreground model requests: {}",
        foreground_requests(&model).len()
      )
    })?;
  assert!(root_request.child_session_id().is_none());
  let root_native = permission(&root_request)?;
  assert_eq!(root_native.title, DESCRIPTION);
  let input = preview(root_native)?;
  assert_eq!(input["variant"], "Task");
  assert_eq!(input["subagent_type"], AGENT);
  assert_eq!(input["prompt"], CHILD_PROMPT);
  assert_eq!(input["description"], DESCRIPTION);
  assert_eq!(input["run_in_background"], false);
  assert!(
    root_native
      .permission_decisions
      .contains(&PermissionDecision::AllowOnce)
  );
  assert!(parent.pending_child_interactions().await?.is_empty());
  assert!(unrelated.pending_interactions().await?.is_empty());
  assert!(unrelated.pending_child_interactions().await?.is_empty());
  assert!(
    !foreground_requests(&model)
      .iter()
      .any(|request| has_user_message(request, CHILD_PROMPT))
  );
  respond(&parent, &root_request, Uuid::new_v4(), PermissionDecision::AllowOnce).await?;

  let child_request = wait_for_permission_event(&mut events, &parent, &parent_key, Scope::Child)
    .await
    .map_err(|error| {
      let requests = foreground_requests(&model);
      let child_requests = requests
        .iter()
        .filter(|request| has_user_message(request, CHILD_PROMPT))
        .count();
      format!(
        "{error}; model requests: {}, child requests: {child_requests}",
        requests.len()
      )
    })?;
  let child_id = child_request
    .child_session_id()
    .ok_or("Missing exact native child identity")?;
  assert_ne!(child_id, parent_id);
  assert_ne!(child_id, unrelated_id);
  let child_native = permission(&child_request)?;
  assert_ne!(root_native.interaction_id, child_native.interaction_id);
  assert_eq!(child_native.title, QUALIFIED_TOOL);
  assert_eq!(
    preview(child_native)?,
    json!({"variant": "UseTool", "tool_name": QUALIFIED_TOOL, "tool_input": {}})
  );
  assert!(child_native.permission_decisions.contains(&PermissionDecision::Deny));
  let request_count = foreground_requests(&model).len();
  let roster = parent.subagents().await?;
  let [child] = roster.active() else {
    return Err(format!("Expected one exact live Grok child, got {roster:?}").into());
  };
  assert_eq!(child.session_id, child_id);
  assert!(unrelated.subagents().await?.active().is_empty());
  assert!(parent.pending_interactions().await?.is_empty());
  assert!(unrelated.pending_interactions().await?.is_empty());
  assert!(unrelated.pending_child_interactions().await?.is_empty());
  assert_eq!(
    foreground_requests(&model).len(),
    request_count,
    "Observation started another model turn"
  );
  mcp.assert_inert();

  let decision = InteractionResponse::Permission {
    decision: PermissionDecision::Deny,
  };
  let request_id = Uuid::new_v4();
  assert!(matches!(
    unrelated.respond(&child_request, request_id, decision.clone()).await,
    Err(Error::InvalidRequest(_))
  ));
  assert!(matches!(
    unrelated
      .interaction_receipt(&child_request, request_id, &decision)
      .await,
    Err(Error::InvalidRequest(_))
  ));
  assert_eq!(
    parent
      .interaction_receipt(&child_request, request_id, &decision)
      .await?
      .status,
    InputDeliveryStatus::Unknown
  );
  let still_pending = parent.pending_child_interactions().await?;
  let [still_pending] = still_pending.as_slice() else {
    return Err("A read or unrelated response changed the held child request".into());
  };
  assert_eq!(still_pending.child_session_id(), Some(child_id));
  assert_eq!(permission(still_pending)?.interaction_id, child_native.interaction_id);
  let retained = serde_json::to_vec(&child_request)?;
  respond(&parent, &child_request, request_id, PermissionDecision::Deny).await?;
  wait_for_input_admission(&parent, &prompt).await?;
  assert_eq!(wait_for_idle_instance(&parent).await?, instance);
  assert!(parent.pending_child_interactions().await?.is_empty());
  let requests = foreground_requests(&model);
  let child_requests: Vec<_> = requests
    .iter()
    .filter(|request| has_user_message(request, CHILD_PROMPT))
    .collect();
  assert_eq!(
    child_requests.len(),
    2,
    "Expected one child discovery and one attempted MCP call"
  );
  assert!(child_requests[0]["messages"].as_array().is_some_and(|messages| {
    messages
      .iter()
      .any(|item| item["role"] == "system" && item["content"].to_string().contains(INSTRUCTIONS))
  }));
  assert!(last_tool_output(child_requests[1]).is_some_and(|output| output.contains(QUALIFIED_TOOL)));
  assert!(
    requests
      .iter()
      .filter(|request| has_user_message(request, PARENT_PROMPT))
      .any(|request| {
        request["messages"].as_array().is_some_and(|messages| {
          messages.iter().any(|message| {
            message["role"] == "tool"
              && message["tool_call_id"] == SHARED_CALL_ID
              && message["content"]
                .to_string()
                .contains("Subagent turn was cancelled: user rejected permission")
          })
        })
      }),
    "The parent model did not receive the native child denial in its spawn result"
  );

  drop((events, client, parent, unrelated));
  let client = Client::connect()
    .await?
    .ok_or("The daemon did not survive SDK reconnect")?;
  let parent = client.session(draft.request_id);
  let unrelated = client.session_by_key(unrelated_key);
  let pending: PendingInteraction = serde_json::from_slice(&retained)?;
  assert_eq!(pending.child_session_id(), Some(child_id));
  assert_eq!(native_id(&parent).await?, parent_id);
  assert_eq!(parent.session_key().await?, parent_key);
  assert_eq!(wait_for_idle_instance(&parent).await?, instance);
  assert_eq!(
    parent
      .interaction_receipt(&pending, request_id, &decision)
      .await?
      .status,
    InputDeliveryStatus::Accepted
  );
  assert_eq!(
    parent
      .interaction_receipt(
        &pending,
        request_id,
        &InteractionResponse::Permission {
          decision: PermissionDecision::AllowOnce
        }
      )
      .await?
      .status,
    InputDeliveryStatus::Unknown,
  );
  assert_eq!(
    respond(&parent, &pending, request_id, PermissionDecision::Deny).await?,
    InputDeliveryStatus::Accepted
  );
  assert!(parent.pending_interactions().await?.is_empty());
  assert!(parent.pending_child_interactions().await?.is_empty());
  assert!(unrelated.pending_child_interactions().await?.is_empty());
  assert_eq!(
    foreground_requests(&model).len(),
    requests.len(),
    "Receipt recovery sent additional model input"
  );
  client.shutdown().await?;
  assert!(Client::connect().await?.is_none());
  mcp.assert_inert();
  assert_eq!(fs::read(project_file)?, project_bytes);
  assert_eq!(fs::read_to_string(definition)?, agent.markdown());
  assert_eq!(fs::read_to_string(grok_home.join("config.toml"))?, config);
  Ok(())
}

fn permission(request: &PendingInteraction) -> TestResult<&NativeInteraction> {
  let PendingRequest::Native(native) = &request.request else {
    return Err("Expected a native Grok permission".into());
  };
  assert_eq!(native.kind, InteractionKind::Permission);
  assert!(!native.response_pending);
  Ok(native)
}

fn preview(native: &NativeInteraction) -> TestResult<Value> {
  let details: Value = serde_json::from_str(native.details.as_deref().ok_or("Missing native permission preview")?)?;
  Ok(details["input"].clone())
}

async fn respond(
  session: &Session,
  pending: &PendingInteraction,
  id: Uuid,
  decision: PermissionDecision,
) -> TestResult<InputDeliveryStatus> {
  let ResponseReceipt::Native(receipt) = session
    .respond(pending, id, InteractionResponse::Permission { decision })
    .await?
  else {
    return Err("Expected a native Grok response receipt".into());
  };
  assert!(
    matches!(
      receipt.status,
      InputDeliveryStatus::Accepted | InputDeliveryStatus::Pending
    ),
    "{receipt:?}"
  );
  Ok(receipt.status)
}

#[derive(Clone, Copy)]
enum Scope {
  Parent,
  Child,
}

async fn wait_for_permission_event(
  events: &mut Events,
  parent: &Session,
  key: &str,
  scope: Scope,
) -> TestResult<PendingInteraction> {
  tokio::time::timeout(Duration::from_secs(40), async {
    while let Some(event) = events.next().await? {
      if !matches!(event, Event::InteractionsChanged { .. }) || event.session_key() != Some(key) {
        continue;
      }
      let mut requests = match scope {
        Scope::Parent => parent.pending_interactions().await?,
        Scope::Child => parent.pending_child_interactions().await?,
      };
      assert!(requests.len() <= 1, "Grok exposed more than one fixture permission");
      if let Some(pending) = requests.pop() {
        return Ok(pending);
      }
    }
    Err("The SDK event stream ended before the native Grok permission".into())
  })
  .await
  .map_err(|_| match scope {
    Scope::Parent => "No parent-keyed event exposing the Grok spawn permission",
    Scope::Child => "No parent-keyed event exposing the Grok child permission",
  })?
}

#[derive(Default)]
struct Script {
  spawned: bool,
  discovered: bool,
  attempted: bool,
}

async fn scripted_model() -> TestResult<ModelServer> {
  let state = Mutex::new(Script::default());
  ModelServer::start_with_request_override(Vec::new(), move |request| {
    if is_title_request(request) {
      return Some(ModelStep::tool_call(
        "session_title",
        json!({"session_title": "Grok child approval fixture"}),
      ));
    }
    let mut state = state.lock().unwrap();
    if has_user_message(request, CHILD_PROMPT) {
      if !state.discovered && advertises(request, "search_tool") {
        state.discovered = true;
        return Some(ModelStep::tool_call("search_tool", json!({"query": QUALIFIED_TOOL})));
      }
      if !state.attempted
        && advertises(request, "use_tool")
        && last_tool_output(request).is_some_and(|output| output.contains(QUALIFIED_TOOL))
      {
        state.attempted = true;
        return Some(ModelStep::tool_call_with_id(
          SHARED_CALL_ID,
          "use_tool",
          json!({"tool_name": QUALIFIED_TOOL, "tool_input": {}}),
        ));
      }
    } else if !state.spawned && has_user_message(request, PARENT_PROMPT) && advertises(request, "spawn_subagent") {
      state.spawned = true;
      return Some(ModelStep::tool_call_with_id(
        SHARED_CALL_ID,
        "spawn_subagent",
        json!({
          "subagent_type": AGENT, "description": DESCRIPTION, "prompt": CHILD_PROMPT, "run_in_background": false,
        }),
      ));
    }
    Some(ModelStep::text("The local approval fixture is complete."))
  })
  .await
}

fn advertises(request: &Value, name: &str) -> bool {
  request["tools"]
    .as_array()
    .is_some_and(|tools| tools.iter().any(|tool| tool["function"]["name"] == name))
}

struct InertMcp {
  url: String,
  methods: Arc<Mutex<Vec<String>>>,
  task: tokio::task::JoinHandle<()>,
}

impl InertMcp {
  async fn start() -> TestResult<Self> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/mcp", listener.local_addr()?);
    let methods = Arc::new(Mutex::new(Vec::new()));
    let router = Router::new()
      .route("/mcp", post(mcp_request))
      .with_state(methods.clone());
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Ok(Self { url, methods, task })
  }

  fn registration(&self) -> McpServer {
    McpServer {
      name: SERVER.into(),
      transport: McpTransport::Http {
        url: self.url.clone(),
        headers: Default::default(),
      },
    }
  }

  fn assert_inert(&self) {
    let methods = self.methods.lock().unwrap();
    assert!(
      methods.iter().any(|method| method == "tools/list"),
      "Grok never read the local MCP catalog"
    );
    assert!(
      !methods.iter().any(|method| method == "tools/call"),
      "The unapproved MCP tool was called"
    );
  }
}

impl Drop for InertMcp {
  fn drop(&mut self) {
    self.task.abort();
  }
}

async fn mcp_request(State(methods): State<Arc<Mutex<Vec<String>>>>, Json(request): Json<Value>) -> Response {
  let Some(method) = request["method"].as_str() else {
    return StatusCode::BAD_REQUEST.into_response();
  };
  methods.lock().unwrap().push(method.to_owned());
  let Some(id) = request.get("id") else {
    return StatusCode::ACCEPTED.into_response();
  };
  let result = match method {
    "initialize" => json!({
      "protocolVersion": request["params"]["protocolVersion"], "capabilities": {"tools": {}},
      "serverInfo": {"name": "inert-child-approval-fixture", "version": "1"},
    }),
    "tools/list" => json!({"tools": [{
      "name": TOOL, "description": "The inert fixture must never execute",
      "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false},
    }]}),
    "ping" => json!({}),
    _ => {
      return Json(json!({
        "jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "This fixture does not execute tools"},
      }))
      .into_response();
    }
  };
  Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
}
