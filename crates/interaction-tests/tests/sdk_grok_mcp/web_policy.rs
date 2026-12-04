use super::{
  MCP_FIXTURE, configure_model, foreground_requests, is_title_request, native_id, wait_for_idle_instance,
  wait_for_input_admission, wait_for_ready_session,
};
use axum::{Router, routing::get};
use serde_json::{Value, json};
use std::{
  collections::{BTreeMap, BTreeSet},
  env, fs,
  path::PathBuf,
  sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
  },
  time::Duration,
};
use tokn_interaction_tests::{ModelServer, ModelStep, TestResult};
use tokn_session_sdk::{
  AgentRuntime, Client, CreateSession, InputDeliveryStatus, InteractionKind, InteractionResponse, McpServer,
  McpTransport, Message, PendingRequest, PermissionDecision, Project, Provider, ResponseReceipt, RuntimeMode,
  RuntimeProfileInput, Session, Uuid, grok::GrokWebPolicy,
};

const INHERITED_PROFILE: &str = "Grok inherited web tools fixture";
const DISABLED_PROFILE: &str = "Grok disabled web tools fixture";
const APP_SERVER: &str = "app_web_fixture";
const APP_TOOL: &str = "fetch_fixture_document";
const APP_QUALIFIED: &str = "app_web_fixture__fetch_fixture_document";
const DOCUMENT_ID: &str = "fixture-document";
const DOCUMENT: &str = "The local replacement fixture document.";
const INHERITED_PROMPT: &str = "List the native tools in the inherited web policy fixture.";
const DISABLED_PROMPT: &str = "List the native tools in the disabled web policy fixture.";
const COLD_PROMPT: &str = "List the native tools after attaching the restricted session.";
const FETCH_PROMPT: &str = "Fetch the known document through the app replacement tool.";
const LIVE_PROMPT: &str = "Inspect the web tool policy in the original running fixture.";
const RESTORED_PROMPT: &str = "Inspect the web tool policy after restarting the fixture.";

#[tokio::test]
#[ignore = "requires pinned native Grok in the network-disabled SDK Docker runner"]
async fn sdk_controls_native_grok_web_tools() -> TestResult {
  let root = PathBuf::from(env::var_os("TOKN_SDK_TEST_ROOT").ok_or("Missing fixture home")?);
  let cli = PathBuf::from(env::var_os("TOKN_SDK_TEST_CLI").ok_or("Missing fixture CLI")?);
  let grok_home = PathBuf::from(env::var_os("GROK_HOME").ok_or("Missing isolated Grok home")?);
  let bun = PathBuf::from(env::var_os("TOKN_SDK_TEST_BUN").ok_or("Missing Bun fixture executable")?);
  let executable = env::var("TOKN_SESSION_GROK_EXECUTABLE")?;
  let project_dir = root.join("web-policy");
  fs::create_dir(&project_dir)?;
  let project_file = project_dir.join("notes.txt");
  let project_bytes = b"An existing Grok fixture file.\n";
  fs::write(&project_file, project_bytes)?;

  let model = ModelServer::start_with_request_override(Vec::new(), |request| Some(model_step(request))).await?;
  let config = configure_model(&grok_home, &model)?;
  let document = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
  let document_url = format!("http://{}/document", document.local_addr()?);
  let reads = Arc::new(AtomicUsize::new(0));
  let server_reads = reads.clone();
  let app = Router::new().route(
    "/document",
    get(move || {
      let reads = server_reads.clone();
      async move {
        reads.fetch_add(1, Ordering::SeqCst);
        DOCUMENT
      }
    }),
  );
  let server = tokio::spawn(async move { axum::serve(document, app).await.unwrap() });
  let script = root.join("fixture.ts");
  fs::write(&script, MCP_FIXTURE)?;
  let replacement = McpServer {
    name: APP_SERVER.into(),
    transport: McpTransport::Stdio {
      command: bun,
      args: vec![
        script.to_string_lossy().into_owned(),
        APP_TOOL.into(),
        document_url,
        DOCUMENT_ID.into(),
      ],
      env: Default::default(),
    },
  };

  assert!(Client::connect().await?.is_none());
  let client = Client::connect_or_start(&cli).await?;
  let project = client.register_project(&project_dir).await?;
  let input = RuntimeProfileInput {
    profile_id: None,
    name: INHERITED_PROFILE.into(),
    provider: Provider::Grok,
    mode: RuntimeMode::Managed,
    executable: Some(executable),
    arguments: Vec::new(),
    working_directory: Some(project_dir.to_string_lossy().into_owned()),
    endpoint: None,
    // A placeholder credential makes Grok advertise its stock web search tool.
    environment: Some(BTreeMap::from([
      ("GROK_WEB_FETCH".into(), "true".into()),
      ("XAI_API_KEY".into(), "offline-web-policy-fixture-key".into()),
    ])),
    credentials: None,
    is_default: true,
  };
  let initial_revision = client.runtime_profiles().await?.revision;
  let inherited = client
    .save_grok_runtime_profile(initial_revision, input.clone(), GrokWebPolicy::Inherit)
    .await?;
  let input = RuntimeProfileInput {
    name: DISABLED_PROFILE.into(),
    is_default: false,
    ..input
  };
  let saved = client
    .save_grok_runtime_profile(inherited.revision, input, GrokWebPolicy::DisableSearchAndFetch)
    .await?;
  let observed = client.runtime_profiles().await?;
  assert_eq!(observed, saved);
  let inherited = saved
    .profiles
    .iter()
    .find(|profile| profile.name == INHERITED_PROFILE)
    .ok_or("Missing inherited profile")?;
  let disabled = saved
    .profiles
    .iter()
    .find(|profile| profile.name == DISABLED_PROFILE)
    .ok_or("Missing disabled profile")?;
  assert_eq!(inherited.grok_web_policy, GrokWebPolicy::Inherit);
  assert_eq!(disabled.grok_web_policy, GrokWebPolicy::DisableSearchAndFetch);
  assert!(inherited.is_default);
  assert!(!disabled.is_default);

  let runtime = client
    .start_runtime(Uuid::new_v4(), &inherited.profile_id, saved.revision)
    .await?;
  let (_, baseline) = launch(&client, &project, &inherited.profile_id, &replacement, INHERITED_PROMPT).await?;
  assert_eq!(wait_for_idle_instance(&baseline).await?, runtime.instance_id);
  let stock = stock_tools(&model, INHERITED_PROMPT)?;
  assert!(
    stock.contains("web_search") && stock.contains("web_fetch"),
    "Inherited native web tools missing: {stock:?}"
  );
  assert!(client.close_runtime(Uuid::new_v4(), &runtime).await?);

  let runtime = client
    .start_runtime(Uuid::new_v4(), &disabled.profile_id, saved.revision)
    .await?;
  let (draft, session) = launch(&client, &project, &disabled.profile_id, &replacement, DISABLED_PROMPT).await?;
  assert_eq!(wait_for_idle_instance(&session).await?, runtime.instance_id);
  let disabled_tools = stock_tools(&model, DISABLED_PROMPT)?;
  let removed: Vec<_> = stock.difference(&disabled_tools).map(String::as_str).collect();
  let added: Vec<_> = disabled_tools.difference(&stock).collect();
  assert_eq!(
    removed,
    ["web_fetch", "web_search"],
    "The native policy changed unrelated stock tools"
  );
  assert!(
    added.is_empty(),
    "The native policy added unexpected model tools: {added:?}"
  );

  let original_key = session.session_key().await?;
  let original_native = native_id(&session).await?;
  let prepared_launch = serde_json::to_vec(&draft)?;
  assert!(client.close_runtime(Uuid::new_v4(), &runtime).await?);
  client.shutdown().await?;
  assert!(Client::connect().await?.is_none());

  let calls = model.requests().len();
  let client = Client::connect_or_start(&cli).await?;
  let recovered_launch: CreateSession = serde_json::from_slice(&prepared_launch)?;
  let session = client
    .recover_session(&recovered_launch, Some(&original_key))
    .await?
    .ok_or("Missing prepared Grok session receipt")?;
  assert_eq!(session.session_key().await?, original_key);
  assert_eq!(native_id(&session).await?, original_native);
  let cold = session.input_status().await?;
  assert!(
    cold.available && cold.resume_required,
    "The verified cold session was not ready to resume: {cold:?}"
  );
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  assert_eq!(
    model.requests().len(),
    calls,
    "Recovery and input status sent an implicit model prompt"
  );

  let attached = session.attach().await?;
  assert_eq!(attached.session_key, original_key);
  assert_ne!(attached.instance_id, runtime.instance_id);
  assert_eq!(
    model.requests().len(),
    calls,
    "Cold attach sent an implicit model prompt"
  );
  let runtime = only_runtime(&client, &disabled.profile_id, saved.revision).await?;
  assert_eq!(attached.instance_id, runtime.instance_id);
  assert_eq!(native_id(&session).await?, original_native);
  send_probe(&session, COLD_PROMPT).await?;
  assert_eq!(
    stock_tools(&model, COLD_PROMPT)?,
    disabled_tools,
    "Cold attachment changed the restrictive native tool policy"
  );
  exercise_replacement(&session, &model, &reads).await?;

  let updated = client
    .set_grok_web_policy(saved.revision, &disabled.profile_id, GrokWebPolicy::Inherit)
    .await?;
  assert_eq!(updated.revision, saved.revision + 1);
  let restored = updated
    .profiles
    .iter()
    .find(|profile| profile.profile_id == disabled.profile_id)
    .ok_or("Missing updated profile")?;
  assert_eq!(restored.grok_web_policy, GrokWebPolicy::Inherit);
  assert_eq!(restored.environment_keys, disabled.environment_keys);
  assert!(!restored.is_default);
  assert_eq!(client.runtime_profiles().await?, updated);
  assert!(
    client
      .start_runtime(Uuid::new_v4(), &disabled.profile_id, updated.revision)
      .await
      .is_err(),
    "Starting the updated revision should require closing the installed runtime"
  );
  send_probe(&session, LIVE_PROMPT).await?;
  assert_eq!(wait_for_idle_instance(&session).await?, runtime.instance_id);
  assert_eq!(
    stock_tools(&model, LIVE_PROMPT)?,
    disabled_tools,
    "Saving the policy changed the existing runtime's tools"
  );

  assert!(client.close_runtime(Uuid::new_v4(), &runtime).await?);
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  send_probe(&session, RESTORED_PROMPT).await?;
  let resumed = only_runtime(&client, &disabled.profile_id, updated.revision).await?;
  assert_ne!(resumed.instance_id, runtime.instance_id);
  assert_eq!(wait_for_idle_instance(&session).await?, resumed.instance_id);
  assert_eq!(session.session_key().await?, original_key);
  assert_eq!(native_id(&session).await?, original_native);
  assert_eq!(stock_tools(&model, RESTORED_PROMPT)?, stock);

  assert_eq!(reads.load(Ordering::SeqCst), 1);
  assert_eq!(fs::read(&project_file)?.as_slice(), project_bytes);
  assert_eq!(fs::read_dir(&project_dir)?.count(), 1);
  assert_eq!(fs::read_to_string(grok_home.join("config.toml"))?, config);
  client.shutdown().await?;
  server.abort();
  Ok(())
}

fn model_step(request: &Value) -> ModelStep {
  if is_title_request(request) {
    return ModelStep::tool_call("session_title", json!({"session_title": "Grok web policy fixture"}));
  }
  if !has_current_prompt(request, FETCH_PROMPT) {
    return ModelStep::text("Local web policy fixture response.");
  }
  match last_tool_output(request).as_deref() {
    None => ModelStep::tool_call("search_tool", json!({"query": format!("{APP_SERVER} {APP_TOOL}")})),
    Some(output) if output.contains("total_hidden_tools") && output.contains(APP_QUALIFIED) => ModelStep::tool_call(
      "use_tool",
      json!({"tool_name": APP_QUALIFIED, "tool_input": {"document": DOCUMENT_ID}}),
    ),
    Some(_) => ModelStep::text("Replacement tool fixture finished."),
  }
}

async fn launch(
  client: &Client,
  project: &Project,
  profile: &str,
  replacement: &McpServer,
  prompt: &str,
) -> TestResult<(CreateSession, Session)> {
  let draft = client
    .prepare_session_using(project, Provider::Grok, Some(profile), Uuid::new_v4(), prompt)
    .await?
    .with_initial_mcp_servers(vec![replacement.clone()])?;
  let session = client.create_session(&draft).await?;
  wait_for_ready_session(&session).await?;
  Ok((draft, session))
}

async fn only_runtime(client: &Client, profile: &str, revision: u64) -> TestResult<AgentRuntime> {
  let inventory = client.runtime_inventory().await?;
  let [runtime] = inventory.runtimes.as_slice() else {
    return Err(format!("Expected one active Grok fixture runtime, got {:?}", inventory.runtimes).into());
  };
  assert_eq!(runtime.provider, Provider::Grok);
  assert_eq!(runtime.profile_id, profile);
  assert_eq!(runtime.profile_revision, revision);
  Ok(runtime.clone())
}

async fn exercise_replacement(session: &Session, model: &ModelServer, reads: &AtomicUsize) -> TestResult {
  let message = Message::new(Uuid::new_v4(), FETCH_PROMPT);
  assert_eq!(session.begin_send(&message).await?.status, InputDeliveryStatus::Pending);
  tokio::time::timeout(Duration::from_secs(25), async {
    let mut approved = false;
    loop {
      if foreground_requests(model).iter().any(|request| {
        has_current_prompt(request, FETCH_PROMPT)
          && last_tool_output(request).is_some_and(|output| output.contains(DOCUMENT))
      }) {
        assert!(approved, "The replacement was not approved through the SDK fixture");
        return Ok::<_, Box<dyn std::error::Error + Send + Sync>>(());
      }
      for pending in session.pending_interactions().await? {
        let PendingRequest::Native(ref native) = pending.request else {
          return Err("Unexpected managed Grok dialog".into());
        };
        if native.response_pending {
          continue;
        }
        assert!(!approved, "Repeated replacement tool permission");
        assert_eq!(native.kind, InteractionKind::Permission);
        assert_eq!(native.title, APP_QUALIFIED);
        let details: Value = serde_json::from_str(
          native
            .details
            .as_deref()
            .ok_or("Missing replacement permission preview")?,
        )?;
        assert_eq!(
          details["input"],
          json!({"variant":"UseTool", "tool_name":APP_QUALIFIED, "tool_input":{"document":DOCUMENT_ID}})
        );
        assert!(native.permission_decisions.contains(&PermissionDecision::AllowOnce));
        assert_eq!(reads.load(Ordering::SeqCst), 0, "The MCP tool fetched before approval");
        let ResponseReceipt::Native(receipt) = session
          .respond(
            &pending,
            Uuid::new_v4(),
            InteractionResponse::Permission {
              decision: PermissionDecision::AllowOnce,
            },
          )
          .await?
        else {
          return Err("Missing approval receipt for the replacement tool".into());
        };
        assert!(matches!(
          receipt.status,
          InputDeliveryStatus::Accepted | InputDeliveryStatus::Pending
        ));
        approved = true;
      }
      tokio::time::sleep(Duration::from_millis(80)).await;
    }
  })
  .await
  .map_err(|_| {
    format!(
      "Grok did not return the replacement document to the model. Last tool output: {:?}",
      foreground_requests(model).last().and_then(last_tool_output)
    )
  })??;
  wait_for_input_admission(session, &message).await?;
  wait_for_idle_instance(session).await?;
  Ok(())
}

async fn send_probe(session: &Session, prompt: &str) -> TestResult {
  let message = Message::new(Uuid::new_v4(), prompt);
  let receipt = session.send(&message).await?;
  assert_eq!(receipt.status, InputDeliveryStatus::Accepted, "{}", receipt.message);
  Ok(())
}

fn stock_tools(model: &ModelServer, prompt: &str) -> TestResult<BTreeSet<String>> {
  let requests = foreground_requests(model);
  let request = requests
    .iter()
    .find(|request| has_current_prompt(request, prompt))
    .ok_or_else(|| format!("No native Grok model request for {prompt:?}"))?;
  let tools = request["tools"].as_array().ok_or("Missing native Grok model tools")?;
  let mut names: BTreeSet<_> = tools
    .iter()
    .map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
    .collect::<Option<_>>()
    .ok_or("Grok advertised an unnamed tool")?;
  names.remove(APP_QUALIFIED);
  Ok(names)
}

fn has_current_prompt(request: &Value, prompt: &str) -> bool {
  request["messages"]
    .as_array()
    .and_then(|messages| messages.iter().rfind(|message| message["role"] == "user"))
    .is_some_and(|message| message["content"].to_string().contains(prompt))
}

fn last_tool_output(request: &Value) -> Option<String> {
  request["messages"]
    .as_array()?
    .iter()
    .rfind(|message| message["role"] == "tool")
    .map(|message| message["content"].to_string())
}
