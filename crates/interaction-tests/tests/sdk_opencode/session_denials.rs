//! Exercise native per-session permissions through first prompts and cold attach.
use super::*;

const STOCK_TOOL: &str = "webfetch";
const RESTRICTED_FIRST: &str = "Try the tools on the restricted session's first turn.";
const ORDINARY_FIRST: &str = "Use the tools on the ordinary session's first turn.";
const RESTRICTED_RESUMED: &str = "Try the tools again after restarting the restricted session.";
const ORDINARY_RESUMED: &str = "Use the tools again after restarting the ordinary session.";
const SPAWN: &str = "Start Explore from the restricted session.";
const DENIED_TOOLS: [&str; 2] = [MCP_TOOL, STOCK_TOOL];
const RESTRICTED_CALLS: &[&str] = &[MCP_TOOL, STOCK_TOOL, SIBLING_TOOL];

#[derive(Debug, Eq, PartialEq)]
struct SessionIdentity {
  key: String,
  native_id: String,
}

#[tokio::test]
#[ignore = "run the isolated native provider with scripts/test-sdk-docker.sh"]
async fn sdk_keeps_opencode_tool_denials_on_one_session() -> TestResult {
  let root = PathBuf::from(std::env::var_os("TOKN_SDK_TEST_ROOT").ok_or("Run scripts/test-sdk-docker.sh")?);
  let cli = PathBuf::from(std::env::var_os("TOKN_SDK_TEST_CLI").ok_or("Run scripts/test-sdk-docker.sh")?);
  let project_dir = root.join("session-denials");
  std::fs::create_dir(&project_dir)?;

  let document = DocumentFixture::start().await?;
  let model = denial_model(&document).await?;
  configure(&root, &model, json!({"*": "deny"}))?;
  // The same profile and its Build and Explore agents expressly allow the
  // tools. Only one launch receives the narrower native session rules.
  let permissions = json!({(MCP_TOOL): "allow", (SIBLING_TOOL): "allow", (STOCK_TOOL): "allow", "subagent": "allow"});
  let config = json!({
    "permission": permissions,
    "agent": {
      "build": {"mode": "primary", "permission": permissions},
      "explore": {"mode": "subagent", "permission": permissions},
    },
    "mcp": {
      "sdk_fetch": {"type": "remote", "enabled": true, "url": document.mcp_url("overlay")},
    },
  });
  let profile = RuntimeProfileInput {
    profile_id: None,
    name: "SDK OpenCode session denials fixture".into(),
    provider: Provider::OpenCode,
    mode: RuntimeMode::Managed,
    executable: Some(std::env::var("TOKN_SESSION_OPENCODE_EXECUTABLE")?),
    arguments: Vec::new(),
    working_directory: Some(project_dir.to_string_lossy().into_owned()),
    endpoint: None,
    environment: Some(BTreeMap::from([("OPENCODE_CONFIG_CONTENT".into(), config.to_string())])),
    credentials: None,
    is_default: false,
  };

  let client = Client::connect_or_start(&cli).await?;
  let project = client.register_project(&project_dir).await?;
  let profiles = client
    .save_runtime_profile(client.runtime_profiles().await?.revision, profile)
    .await?;
  let profile_id = &profiles
    .profiles
    .iter()
    .find(|profile| profile.name == "SDK OpenCode session denials fixture")
    .ok_or("Missing session fixture profile")?
    .profile_id;
  let runtime = client
    .start_runtime(Uuid::new_v4(), profile_id, profiles.revision)
    .await?;
  let restricted_draft = client
    .prepare_session_using(
      &project,
      Provider::OpenCode,
      Some(profile_id),
      Uuid::new_v4(),
      RESTRICTED_FIRST,
    )
    .await?
    .with_opencode_tool_denials(DENIED_TOOLS)?;
  let ordinary_draft = client
    .prepare_session_using(
      &project,
      Provider::OpenCode,
      Some(profile_id),
      Uuid::new_v4(),
      ORDINARY_FIRST,
    )
    .await?;
  let restricted_launch = serde_json::to_vec(&restricted_draft)?;
  let ordinary_launch = serde_json::to_vec(&ordinary_draft)?;

  let offset = model.requests().len();
  let restricted = client.create_session(&restricted_draft).await?;
  let restricted_id = verify_turn(&restricted, &model, offset, RESTRICTED_FIRST, true).await?;
  assert_calls(&document, 1, 0, 0);
  let offset = model.requests().len();
  let ordinary = client.create_session(&ordinary_draft).await?;
  let ordinary_id = verify_turn(&ordinary, &model, offset, ORDINARY_FIRST, false).await?;
  assert_calls(&document, 2, 1, 1);
  assert_ne!(restricted_id.key, ordinary_id.key);
  assert_ne!(restricted_id.native_id, ordinary_id.native_id);
  assert_shared_runtime(&client, &runtime, [&restricted, &ordinary]).await?;

  verify_child_inherits(&restricted, &model).await?;
  assert_calls(&document, 2, 1, 1);
  let count = model.requests().len();
  assert!(client.close_runtime(Uuid::new_v4(), &runtime).await?);
  client.shutdown().await?;
  assert!(Client::connect().await?.is_none());

  let client = Client::connect_or_start(&cli).await?;
  let recovered: CreateSession = serde_json::from_slice(&restricted_launch)?;
  let altered = recovered.clone().with_opencode_tool_denials(Vec::<String>::new())?;
  assert!(
    client
      .recover_session(&altered, Some(&restricted_id.key))
      .await
      .is_err(),
    "Changing the saved denial selection must not recover the original request"
  );
  let restricted = client
    .recover_session(&recovered, Some(&restricted_id.key))
    .await?
    .ok_or("Missing restricted creation receipt")?;
  let recovered: CreateSession = serde_json::from_slice(&ordinary_launch)?;
  let ordinary = client
    .recover_session(&recovered, Some(&ordinary_id.key))
    .await?
    .ok_or("Missing ordinary creation receipt")?;
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  assert_eq!(model.requests().len(), count, "Receipt recovery ran a model prompt");

  let resumed = client
    .start_runtime(Uuid::new_v4(), profile_id, profiles.revision)
    .await?;
  assert_eq!(resumed.runtime_id, runtime.runtime_id);
  assert_ne!(resumed.instance_id, runtime.instance_id);
  for (session, identity) in [(&restricted, &restricted_id), (&ordinary, &ordinary_id)] {
    let attached = session.attach().await?;
    assert_eq!(attached.session_key, identity.key);
    assert_eq!(attached.instance_id, resumed.instance_id);
    assert_eq!(session_identity(&wait_ready(session).await?)?, *identity);
  }
  assert_eq!(model.requests().len(), count, "Cold attach ran a model prompt");
  assert_shared_runtime(&client, &resumed, [&restricted, &ordinary]).await?;

  let offset = model.requests().len();
  assert_admitted(
    restricted
      .send(&Message::new(Uuid::new_v4(), RESTRICTED_RESUMED))
      .await?
      .status,
  );
  assert_eq!(
    verify_turn(&restricted, &model, offset, RESTRICTED_RESUMED, true).await?,
    restricted_id
  );
  assert_calls(&document, 3, 1, 1);
  let offset = model.requests().len();
  assert_admitted(
    ordinary
      .send(&Message::new(Uuid::new_v4(), ORDINARY_RESUMED))
      .await?
      .status,
  );
  assert_eq!(
    verify_turn(&ordinary, &model, offset, ORDINARY_RESUMED, false).await?,
    ordinary_id
  );
  assert_calls(&document, 4, 2, 2);
  client.shutdown().await?;
  Ok(())
}

async fn denial_model(document: &DocumentFixture) -> TestResult<ModelServer> {
  let url = document.state.url.clone();
  let stock_url = document.stock_url.clone();
  let steps = Mutex::new(BTreeMap::<&str, usize>::new());
  ModelServer::start_with_request_override(Vec::new(), move |request| {
    if has_message(
      request,
      "system",
      "You name conversations so the user can find them later",
    ) {
      return Some(ModelStep::text("SDK session denials fixture"));
    }
    let child = is_subagent_request(request);
    let (prompt, calls) = if child {
      (SUBAGENT_TASK, DENIED_TOOLS.as_slice())
    } else if let Some(turn) = [
      (RESTRICTED_FIRST, RESTRICTED_CALLS),
      (ORDINARY_FIRST, DENIED_TOOLS.as_slice()),
      (RESTRICTED_RESUMED, RESTRICTED_CALLS),
      (ORDINARY_RESUMED, DENIED_TOOLS.as_slice()),
      (SPAWN, &["subagent"][..]),
    ]
    .into_iter()
    .find(|(prompt, _)| has_current_prompt(request, prompt))
    {
      turn
    } else {
      return Some(ModelStep::text("Local session denials fixture response."));
    };
    let mut steps = steps.lock().unwrap();
    let index = steps.entry(prompt).or_default();
    let tool = calls.get(*index).copied();
    *index += 1;
    Some(match tool {
      Some(STOCK_TOOL) => ModelStep::tool_call(STOCK_TOOL, json!({"url": stock_url, "format": "text"})),
      Some("subagent") => ModelStep::tool_call(
        "subagent",
        json!({"agent": "explore", "description": "Verify inherited denials", "prompt": SUBAGENT_TASK}),
      ),
      Some(tool) => ModelStep::tool_call(tool, json!({"url": url})),
      None if child => ModelStep::text(SUBAGENT_REPLY),
      None => ModelStep::text("Local session denials fixture response."),
    })
  })
  .await
}

async fn verify_turn(
  session: &Session,
  model: &ModelServer,
  offset: usize,
  prompt: &str,
  restricted: bool,
) -> TestResult<SessionIdentity> {
  let first = wait_for_fixture_request(model, offset, |request| {
    has_current_prompt(request, prompt) && request["tools"].is_array()
  })
  .await?;
  for tool in DENIED_TOOLS {
    assert_eq!(
      advertises_tool(&first, tool),
      !restricted,
      "Unexpected visibility of {tool} for {prompt}"
    );
  }
  assert!(advertises_tool(&first, SIBLING_TOOL));
  let calls = if restricted { RESTRICTED_CALLS } else { &DENIED_TOOLS };
  let completed = wait_for_fixture_request(model, offset, |request| {
    has_current_prompt(request, prompt) && calls.iter().all(|tool| turn_tool_result(request, tool).is_some())
  })
  .await?;
  let mcp = turn_tool_result(&completed, MCP_TOOL).ok_or("Missing MCP tool result")?;
  let fetch = turn_tool_result(&completed, STOCK_TOOL).ok_or("Missing native webfetch result")?;
  if restricted {
    assert_blocked_tool(MCP_TOOL, &mcp);
    assert_blocked_tool(STOCK_TOOL, &fetch);
    assert!(turn_tool_result(&completed, SIBLING_TOOL).is_some_and(|result| result.contains(PREVIEW_DOCUMENT)));
  } else {
    assert!(
      mcp.contains(DOCUMENT),
      "Ordinary session did not invoke the replacement: {mcp}"
    );
    assert!(
      fetch.contains(STOCK_DOCUMENT),
      "Ordinary session did not invoke webfetch: {fetch}"
    );
  }
  session_identity(&wait_ready(session).await?)
}

async fn verify_child_inherits(session: &Session, model: &ModelServer) -> TestResult {
  let offset = model.requests().len();
  assert_admitted(session.send(&Message::new(Uuid::new_v4(), SPAWN)).await?.status);
  let child = wait_for_fixture_request(model, offset, is_subagent_request).await?;
  for tool in DENIED_TOOLS {
    assert!(
      !advertises_tool(&child, tool),
      "Explore did not inherit denial of {tool}"
    );
  }
  let denied = wait_for_fixture_request(model, offset, |request| {
    is_subagent_request(request)
      && DENIED_TOOLS
        .iter()
        .all(|tool| turn_tool_result(request, tool).is_some())
  })
  .await?;
  for tool in DENIED_TOOLS {
    assert_blocked_tool(
      tool,
      &turn_tool_result(&denied, tool).ok_or("Missing denied child result")?,
    );
  }
  wait_for_fixture_request(model, offset, |request| has_message(request, "user", SUBAGENT_REPLY)).await?;
  wait_ready(session).await?;
  Ok(())
}

fn turn_tool_result(request: &Value, tool: &str) -> Option<String> {
  let messages = request["messages"].as_array()?;
  let turn = messages.iter().rposition(|message| message["role"] == "user")?;
  tool_result(&json!({"messages": &messages[turn..]}), tool)
}

fn session_identity(snapshot: &SessionSnapshot) -> TestResult<SessionIdentity> {
  let key = snapshot
    .session_key
    .clone()
    .ok_or("Missing verified OpenCode session key")?;
  let native_id = snapshot
    .session_id
    .clone()
    .ok_or("Missing native OpenCode session ID")?;
  Ok(SessionIdentity { key, native_id })
}

async fn assert_shared_runtime(client: &Client, runtime: &AgentRuntime, sessions: [&Session; 2]) -> TestResult {
  let inventory = client.runtime_inventory().await?;
  let [live] = inventory.runtimes.as_slice() else {
    return Err(format!("Expected a single OpenCode runtime, found {:?}", inventory.runtimes).into());
  };
  assert_eq!(live.instance_id, runtime.instance_id);
  assert_eq!(live.profile_id, runtime.profile_id);
  for session in sessions {
    assert_eq!(
      session.control_status().await?.instance_id.as_deref(),
      Some(runtime.instance_id.as_str())
    );
  }
  Ok(())
}

fn assert_calls(document: &DocumentFixture, mcp: usize, reads: usize, stock: usize) {
  assert_eq!(document.activity("overlay").calls(), mcp, "Unexpected MCP call count");
  assert_eq!(
    document.state.reads.load(Ordering::SeqCst),
    reads,
    "Unexpected replacement document read count"
  );
  assert_eq!(
    document.state.stock_reads.load(Ordering::SeqCst),
    stock,
    "Unexpected stock webfetch read count"
  );
}
