//! Exercise native Grok MCP, project subagents, and queued input with the SDK.
#[path = "sdk_grok_mcp/builtin_subagents.rs"]
mod builtin_subagents;
#[path = "sdk_grok_mcp/child_attention.rs"]
mod child_attention;
#[path = "sdk_grok_mcp/managed_builtin_subagents.rs"]
mod managed_builtin_subagents;
#[path = "sdk_grok_mcp/questions.rs"]
mod questions;
#[path = "sdk_grok_mcp/queue.rs"]
mod queue;
#[path = "sdk_grok_mcp/session_subagents.rs"]
mod session_subagents;
#[path = "sdk_grok_mcp/web_policy.rs"]
mod web_policy;

use serde_json::{Value, json};
use std::{
  env,
  path::{Path, PathBuf},
  sync::atomic::{AtomicUsize, Ordering},
  time::Duration,
};
use tokn_interaction_tests::{ModelServer, ModelStep, TestResult};
use tokn_session_sdk::{
  Client, Error, ErrorKind, InputDeliveryStatus, InputReceipt, InteractionKind, InteractionResponse,
  ManagedSessionStatus, McpReplacementReceiptStatus, McpServer, McpServerState, McpServers, McpTransport, Message,
  PendingRequest, PermissionDecision, Provider, ResponseReceipt, Session, SessionMcpAvailability,
  SessionMcpCapabilities, SessionMcpRuntime, Uuid,
};

const SERVER: &str = "sdk_fixture";
const ORIGINAL: &str = "fixture_original";
const REPLACEMENT: &str = "fixture_replacement";
const INITIAL_PROMPT: &str = "Discover the original fixture tool on this first turn.";
const FOLLOW_UP_PROMPT: &str = "Discover the tool after the daemon restart.";
const SAVED_PROMPT: &str = "Run the replacement from the recovered MCP configuration.";
const PLAIN_PROMPT: &str = "Start the unrelated Grok fixture session.";
const FIXTURE_RESULT_ENV: &str = "TOKN_SDK_FIXTURE_RESULT";
const FIXTURE_TRACE_ENV: &str = "TOKN_SDK_FIXTURE_MCP_TRACE";
const CANDIDATE_A_RESULT: &str = "Local result from MCP configuration candidate A";
const CANDIDATE_B_RESULT: &str = "Local result from MCP configuration candidate B";
// A solid 32×32 PNG, large enough for the native Grok vision input.
const FIXTURE_PNG: &[u8] = &[
  137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 32, 0, 0, 0, 32, 8, 2, 0, 0, 0, 252, 24, 237,
  163, 0, 0, 0, 49, 73, 68, 65, 84, 120, 156, 99, 168, 61, 17, 73, 83, 196, 48, 106, 193, 104, 16, 141, 166, 162, 209,
  124, 48, 90, 84, 140, 150, 166, 163, 245, 193, 104, 149, 57, 218, 170, 24, 109, 23, 141, 54, 29, 79, 12, 145, 124, 0,
  0, 104, 134, 120, 91, 140, 229, 211, 230, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

#[tokio::test]
#[ignore = "requires a native Grok executable in an isolated, network-disabled container"]
async fn sdk_replaces_mcp_tools_in_one_grok_session() -> TestResult {
  let root = PathBuf::from(env::var_os("TOKN_SDK_TEST_ROOT").ok_or("Missing fixture home")?);
  let cli = PathBuf::from(env::var_os("TOKN_SDK_TEST_CLI").ok_or("Missing fixture CLI")?);
  let grok_home = PathBuf::from(env::var_os("GROK_HOME").ok_or("Missing isolated Grok home")?);
  let bun = PathBuf::from(env::var_os("TOKN_SDK_TEST_BUN").ok_or("Missing Bun fixture executable")?);
  let project_dir = root.join("project");
  std::fs::create_dir(&project_dir)?;
  let discover_tool = |tool| ModelStep::tool_call("search_tool", json!({"query":format!("{SERVER} {tool}")}));
  let saved_steps = AtomicUsize::new(0);
  let qualified = format!("{SERVER}__{REPLACEMENT}");
  let saved_tool = qualified.clone();
  let model = ModelServer::start_with_request_override(
    vec![
      discover_tool(ORIGINAL),
      ModelStep::text("The original fixture tool is ready"),
      discover_tool(REPLACEMENT),
      ModelStep::text("The replacement fixture tool is ready"),
    ],
    move |request| {
      if is_title_request(request) {
        Some(ModelStep::tool_call(
          "session_title",
          json!({"session_title":"Grok MCP SDK fixture"}),
        ))
      } else if has_current_prompt(request, SAVED_PROMPT) {
        Some(match saved_steps.fetch_add(1, Ordering::SeqCst) {
          0 => discover_tool(REPLACEMENT),
          1 => ModelStep::tool_call("use_tool", json!({"tool_name": saved_tool, "tool_input": {}})),
          _ => ModelStep::text("The saved MCP tool returned its result."),
        })
      } else if has_current_prompt(request, PLAIN_PROMPT) {
        Some(ModelStep::text("The unrelated session is ready."))
      } else {
        None
      }
    },
  )
  .await?;
  let config = configure_model(&grok_home, &model)?;
  let mcp_fixture = root.join("fixture.ts");
  std::fs::write(&mcp_fixture, MCP_FIXTURE)?;
  let mcp_trace = root.join("mcp-methods.txt");
  std::fs::write(&mcp_trace, [])?;
  let fixture_server = |tool: &str, result: Option<&str>| McpServer {
    name: SERVER.into(),
    transport: McpTransport::Stdio {
      command: bun.clone(),
      args: vec![mcp_fixture.to_string_lossy().into_owned(), tool.into()],
      env: result
        .into_iter()
        .map(|value| (FIXTURE_RESULT_ENV.into(), value.into()))
        .chain([(FIXTURE_TRACE_ENV.into(), mcp_trace.to_string_lossy().into_owned())])
        .collect(),
    },
  };
  let original_servers = vec![fixture_server(ORIGINAL, None)];
  let candidate_a = vec![fixture_server(REPLACEMENT, Some(CANDIDATE_A_RESULT))];
  let candidate_b = vec![fixture_server(REPLACEMENT, Some(CANDIDATE_B_RESULT))];

  assert!(Client::connect().await?.is_none());
  let client = Client::connect_or_start(&cli).await?;
  let project = client.register_project(&project_dir).await?;
  let upload_id = Uuid::new_v4();
  let upload = client.project_image_upload(&project, upload_id)?;
  let first_image = upload.stage(FIXTURE_PNG, "image/png", Some("initial.png")).await?;
  assert_eq!(
    upload
      .stage(FIXTURE_PNG, "image/png", Some("initial.png"))
      .await?
      .image_id(),
    first_image.image_id()
  );
  let another_path = root.join("another-project");
  std::fs::create_dir(&another_path)?;
  let another_project = client.register_project(&another_path).await?;
  let cross_project = client.project_image_upload(&another_project, upload_id)?;
  assert!(
    cross_project
      .stage(FIXTURE_PNG, "image/png", Some("initial.png"))
      .await
      .is_err()
  );
  let draft = client
    .prepare_session(&project, Provider::Grok, INITIAL_PROMPT)
    .await?
    .with_images(std::slice::from_ref(&first_image))?
    .with_initial_mcp_servers(original_servers.clone())?;
  assert!(matches!(
    client
      .session(draft.request_id)
      .compare_mcp_configuration(&original_servers)
      .await,
    Err(Error::SessionNotReady)
  ));
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  assert!(model.requests().is_empty());
  let session = client.create_session(&draft).await?;
  wait_for_ready_session(&session).await?;
  let first_turn = wait_for_foreground(&model, 2).await?;
  assert!(contains_search_result(&first_turn[1], ORIGINAL));
  assert!(prompt_has_image(&first_turn[0], INITIAL_PROMPT));
  assert!(
    session
      .attach_images(Message::new(Uuid::new_v4(), "Wrong image target"), &[first_image])
      .await
      .is_err()
  );
  upload.release().await?;
  let key = session.session_key().await?;
  let native = native_id(&session).await?;
  let initial = wait_for_catalog(&session, Some(ORIGINAL)).await?;
  let original_instance = wait_for_idle_instance(&session).await?;
  let runtime_id = session
    .control_status()
    .await?
    .runtime_id
    .ok_or("Missing Grok runtime ID")?;
  let before_capabilities = (model.requests().len(), std::fs::metadata(&mcp_trace)?.len());
  assert!(
    before_capabilities.1 > 0,
    "The MCP trace did not record the native fixture discovery"
  );
  let bound_capabilities = SessionMcpCapabilities {
    session_key: key.clone(),
    runtime: Some(SessionMcpRuntime {
      runtime_id,
      instance_id: original_instance.clone(),
    }),
    saved_configuration: SessionMcpAvailability::Available,
    live_catalog: SessionMcpAvailability::Available,
    live_replacement: SessionMcpAvailability::Available,
    apply_saved_configuration: SessionMcpAvailability::Unsupported,
    named_server_status: SessionMcpAvailability::Unsupported,
  };
  assert_eq!(session.mcp_capabilities().await?, bound_capabilities);
  assert_eq!(
    (model.requests().len(), std::fs::metadata(&mcp_trace)?.len()),
    before_capabilities
  );
  let replace_id = Uuid::new_v4();
  session
    .replace_mcp_servers(&initial, replace_id, candidate_a.clone())
    .await?;
  session
    .replace_mcp_servers(&initial, replace_id, candidate_a.clone())
    .await?;
  let replaced = wait_for_catalog(&session, Some(REPLACEMENT)).await?;
  let clear_id = Uuid::new_v4();
  session.replace_mcp_servers(&replaced, clear_id, Vec::new()).await?;
  let cleared_live = wait_for_catalog(&session, None).await?;
  let before_receipts = model.requests().len();
  let replace_observation = serde_json::to_vec(&initial)?;
  let clear_observation = serde_json::to_vec(&replaced)?;
  drop(session);
  drop(client);

  let client = Client::connect()
    .await?
    .ok_or("The SDK daemon stopped during client reconnect")?;
  let session = client.session_by_key(key.clone());
  let initial: McpServers = serde_json::from_slice(&replace_observation)?;
  let replaced: McpServers = serde_json::from_slice(&clear_observation)?;
  let unknown_id = Uuid::new_v4();
  for (observed, request_id, payload, status) in [
    (
      &initial,
      replace_id,
      candidate_a.as_slice(),
      McpReplacementReceiptStatus::Acknowledged,
    ),
    (&replaced, clear_id, &[][..], McpReplacementReceiptStatus::Acknowledged),
    (
      &initial,
      unknown_id,
      candidate_a.as_slice(),
      McpReplacementReceiptStatus::Unknown,
    ),
    (
      &initial,
      unknown_id,
      candidate_b.as_slice(),
      McpReplacementReceiptStatus::Unknown,
    ),
  ] {
    let receipt = session.mcp_replacement_receipt(observed, request_id, payload).await?;
    assert_eq!(
      serde_json::to_value(&receipt)?,
      json!({
        "session_key": key,
        "instance_id": original_instance,
        "request_id": request_id,
        "status": status,
      })
    );
  }
  assert!(matches!(
    session.mcp_replacement_receipt(&initial, replace_id, &candidate_b).await,
    Err(Error::Interaction(error)) if error.kind == ErrorKind::Conflict
  ));
  assert_eq!(session.mcp_servers().await?.catalog, cleared_live.catalog);
  assert_eq!(wait_for_idle_instance(&session).await?, original_instance);
  assert_saved_mcp_compare(&session, &key, 0, &original_servers, true).await?;
  assert_eq!(
    model.requests().len(),
    before_receipts,
    "Reading live MCP receipts sent a prompt"
  );
  assert_eq!(std::fs::read_to_string(grok_home.join("config.toml"))?, config);
  assert_eq!(
    foreground_requests(&model).len(),
    2,
    "Unexpected model traffic before shutdown: {:?}",
    describe_requests(&model)
  );
  client.shutdown().await?;
  assert!(Client::connect().await?.is_none());

  let client = Client::connect_or_start(&cli).await?;
  let session = client
    .recover_session(&draft, Some(&key))
    .await?
    .ok_or("Missing original session")?;
  assert_eq!(session.session_key().await?, key);
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  let before_capabilities = (model.requests().len(), std::fs::metadata(&mcp_trace)?.len());
  let cold_capabilities = SessionMcpCapabilities {
    runtime: None,
    live_catalog: SessionMcpAvailability::NeedsAttachment,
    live_replacement: SessionMcpAvailability::NeedsAttachment,
    ..bound_capabilities
  };
  assert_eq!(session.mcp_capabilities().await?, cold_capabilities);
  assert_eq!(
    client.session_by_key(key.clone()).mcp_capabilities().await?,
    cold_capabilities
  );
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  assert_eq!(
    (model.requests().len(), std::fs::metadata(&mcp_trace)?.len()),
    before_capabilities
  );
  assert_eq!(
    foreground_requests(&model).len(),
    2,
    "Recovery must leave foreground traffic unchanged: {:?}",
    describe_requests(&model)
  );
  let before_attach = model.requests().len();
  let attached = session.attach().await?;
  assert_eq!(attached.session_key, key);
  assert_ne!(attached.instance_id, original_instance);
  assert_eq!(session.attach().await?, attached);
  assert!(matches!(
    session.mcp_replacement_receipt(&initial, replace_id, &candidate_a).await,
    Err(Error::Interaction(error)) if error.kind == ErrorKind::StaleTarget
  ));
  let restored = wait_for_catalog(&session, Some(ORIGINAL)).await?;
  session
    .replace_mcp_servers(&restored, Uuid::new_v4(), candidate_a.clone())
    .await?;
  wait_for_catalog(&session, Some(REPLACEMENT)).await?;
  assert_eq!(
    model.requests().len(),
    before_attach,
    "Attaching and refreshing tools must not send a model request: {:?}",
    describe_requests(&model)
  );

  let follow_up_upload = session.image_upload(Uuid::new_v4()).await?;
  let follow_up_image = follow_up_upload
    .stage(FIXTURE_PNG, "image/png", Some("follow-up.png"))
    .await?;
  let follow_up = session
    .attach_images(Message::new(Uuid::new_v4(), FOLLOW_UP_PROMPT), &[follow_up_image])
    .await?;
  let receipt = session.send(&follow_up).await?;
  assert!(
    matches!(
      receipt.status,
      InputDeliveryStatus::Accepted | InputDeliveryStatus::Pending
    ),
    "{}",
    receipt.message
  );
  let requests = wait_for_foreground(&model, 4).await?;
  assert!(contains_search_result(&requests[3], REPLACEMENT));
  assert_eq!(requests.len(), 4);
  assert!(prompt_has_image(&requests[2], FOLLOW_UP_PROMPT));
  let restored_instance = wait_for_idle_instance(&session).await?;
  assert_eq!(restored_instance, attached.instance_id);
  assert_eq!(
    session.input_receipt(&follow_up).await?.status,
    InputDeliveryStatus::Accepted
  );
  follow_up_upload.release().await?;
  let live_a = wait_for_catalog(&session, Some(REPLACEMENT)).await?;
  assert_eq!(std::fs::read_to_string(grok_home.join("config.toml"))?, config);

  let before_compare = model.requests().len();
  let initial = session.mcp_configuration().await?;
  assert_eq!(initial.revision, 0);
  assert_eq!(initial.server_count, 1);
  assert_saved_mcp_compare(&session, &key, 0, &original_servers, true).await?;
  assert_saved_mcp_compare(&session, &key, 0, &candidate_a, false).await?;
  drop(session.set_mcp_configuration(&initial, candidate_a.clone()).await?);
  let saved_a = session.mcp_configuration().await?;
  assert_eq!(saved_a.revision, initial.revision + 1);
  assert_eq!(saved_a.server_count, initial.server_count);
  assert_saved_mcp_compare(&session, &key, saved_a.revision, &candidate_a, true).await?;
  assert_saved_mcp_compare(&session, &key, saved_a.revision, &candidate_b, false).await?;
  drop(session.set_mcp_configuration(&saved_a, candidate_b.clone()).await?);
  assert_eq!(
    live_a.catalog,
    wait_for_catalog(&session, Some(REPLACEMENT)).await?.catalog
  );
  assert_eq!(model.requests().len(), before_compare);
  client.shutdown().await?;
  assert!(Client::connect().await?.is_none());

  let client = Client::connect_or_start(&cli).await?;
  let session = client
    .recover_session(&draft, Some(&key))
    .await?
    .ok_or("Missing original session after save")?;
  assert_eq!(session.session_key().await?, key);
  assert_eq!(native_id(&session).await?, native);
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  let revision = saved_a.revision + 1;
  assert_saved_mcp_compare(&session, &key, revision, &candidate_b, true).await?;
  assert_saved_mcp_compare(&session, &key, revision, &candidate_a, false).await?;
  let saved = session.mcp_configuration().await?;
  assert_eq!(saved.revision, revision);
  assert_eq!(saved.server_count, saved_a.server_count);
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  assert_eq!(
    model.requests().len(),
    before_compare,
    "Saved comparison contacted the model"
  );

  let attached_b = session.attach().await?;
  assert_eq!(attached_b.session_key, key);
  assert_ne!(attached_b.instance_id, restored_instance);
  assert_eq!(model.requests().len(), before_compare);
  assert_eq!(
    live_a.catalog,
    wait_for_catalog(&session, Some(REPLACEMENT)).await?.catalog
  );
  let result = execute_grok_fixture_mcp_tool(
    &session,
    &model,
    GrokFixtureMcpCall {
      prompt: SAVED_PROMPT,
      qualified_tool: &qualified,
      input: json!({}),
      expected_result: CANDIDATE_B_RESULT,
    },
    || {},
  )
  .await?;
  assert!(!result.contains(CANDIDATE_A_RESULT));
  assert_eq!(native_id(&session).await?, native);

  let plain_draft = client
    .prepare_session(&another_project, Provider::Grok, PLAIN_PROMPT)
    .await?;
  let plain = client.create_session(&plain_draft).await?;
  wait_for_ready_session(&plain).await?;
  wait_for_idle_instance(&plain).await?;
  let plain_key = plain.session_key().await?;
  assert_ne!(plain_key, key);
  assert_ne!(native_id(&plain).await?, native);
  wait_for_catalog(&plain, None).await?;
  let before_plain_compare = model.requests().len();
  let plain_configuration = plain.mcp_configuration().await?;
  assert_eq!(plain_configuration.server_count, 0);
  assert_eq!(plain_configuration.revision, 0);
  assert_saved_mcp_compare(&plain, &plain_key, 0, &[], false).await?;
  assert_saved_mcp_compare(&plain, &plain_key, 0, &candidate_b, false).await?;
  assert_saved_mcp_compare(&session, &key, revision, &candidate_b, true).await?;
  assert_eq!(model.requests().len(), before_plain_compare);

  let before_clear = model.requests().len();
  let cleared = session.set_mcp_configuration(&saved, Vec::new()).await?;
  assert_eq!(cleared.revision, saved.revision + 1);
  assert_eq!(cleared.server_count, 0);
  assert_eq!(session.set_mcp_configuration(&saved, Vec::new()).await?, cleared);
  assert_saved_mcp_compare(&session, &key, cleared.revision, &[], true).await?;
  assert_saved_mcp_compare(&session, &key, cleared.revision, &candidate_b, false).await?;
  wait_for_catalog(&session, Some(REPLACEMENT)).await?;
  assert_eq!(model.requests().len(), before_clear);
  client.shutdown().await?;

  let client = Client::connect_or_start(&cli).await?;
  let session = client
    .recover_session(&draft, Some(&key))
    .await?
    .ok_or("Missing original session after durable clear")?;
  assert_eq!(native_id(&session).await?, native);
  assert_eq!(session.mcp_configuration().await?, cleared);
  assert_saved_mcp_compare(&session, &key, cleared.revision, &[], true).await?;
  assert_saved_mcp_compare(&session, &key, cleared.revision, &candidate_b, false).await?;
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  let after_clear = session.attach().await?;
  assert_eq!(after_clear.session_key, key);
  assert_ne!(after_clear.instance_id, attached_b.instance_id);
  wait_for_catalog(&session, None).await?;
  assert_eq!(
    model.requests().len(),
    before_clear,
    "Restoring a durable clear must not send a model request"
  );
  assert_eq!(std::fs::read_to_string(grok_home.join("config.toml"))?, config);
  client.shutdown().await?;
  Ok(())
}

async fn assert_saved_mcp_compare(
  session: &Session,
  key: &str,
  revision: u64,
  candidate: &[McpServer],
  expected_match: bool,
) -> TestResult {
  let observed = session.compare_mcp_configuration(candidate).await?;
  assert_eq!(
    serde_json::to_value(&observed)?,
    json!({"session_key": key, "revision": revision, "matches_current": expected_match})
  );
  Ok(())
}

fn configure_model(grok_home: &Path, model: &ModelServer) -> TestResult<String> {
  std::fs::create_dir(grok_home)?;
  let config = format!(
    "[models]\ndefault = \"rpc-test-model\"\n[model.rpc-test-model]\nmodel = \"rpc-test-model\"\napi_key = \"loopback-fixture-key\"\nbase_url = {:?}\napi_backend = \"chat_completions\"\ncontext_window = 32768\n\n[features]\nturn_summary = false\n\n[marketplace]\ndefault_skills_installs_purged = true\n",
    model.url(),
  );
  std::fs::write(grok_home.join("config.toml"), &config)?;
  Ok(config)
}

async fn wait_for_ready_session(session: &Session) -> TestResult {
  tokio::time::timeout(Duration::from_secs(45), async {
    loop {
      if let Some(snapshot) = session.snapshot().await? {
        if snapshot.status == ManagedSessionStatus::Failed || snapshot.last_turn_error.is_some() {
          return Err(
            format!(
              "Grok fixture failed: {:?} {:?}",
              snapshot.message, snapshot.last_turn_error
            )
            .into(),
          );
        }
        if snapshot.status == ManagedSessionStatus::Idle && snapshot.session_key.is_some() {
          return Ok(());
        }
      }
      tokio::time::sleep(Duration::from_millis(80)).await;
    }
  })
  .await
  .map_err(|_| "Grok fixture did not publish an idle session")?
}

async fn wait_for_idle_instance(session: &Session) -> TestResult<String> {
  Ok(
    tokio::time::timeout(Duration::from_secs(25), async {
      loop {
        let status = session.control_status().await?;
        if let Some(instance) = status.instance_id
          && status.is_running == Some(false)
        {
          return Ok::<_, tokn_session_sdk::Error>(instance);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
      }
    })
    .await??,
  )
}

async fn wait_for_input_admission(session: &Session, message: &Message) -> TestResult<InputReceipt> {
  tokio::time::timeout(Duration::from_secs(25), async {
    loop {
      let receipt = session.input_receipt(message).await?;
      match receipt.status {
        InputDeliveryStatus::Accepted => return Ok(receipt),
        InputDeliveryStatus::Pending => tokio::time::sleep(Duration::from_millis(80)).await,
        status => return Err(format!("Grok fixture input {status:?}: {}", receipt.message).into()),
      }
    }
  })
  .await
  .map_err(|_| format!("Grok did not confirm fixture input {}", message.request_id))?
}

fn is_title_request(request: &Value) -> bool {
  request["tools"]
    .as_array()
    .is_some_and(|tools| tools.len() == 1 && tools[0]["function"]["name"] == "session_title")
}

struct GrokFixtureMcpCall<'a> {
  prompt: &'a str,
  qualified_tool: &'a str,
  input: Value,
  expected_result: &'a str,
}

async fn execute_grok_fixture_mcp_tool(
  session: &Session,
  model: &ModelServer,
  call: GrokFixtureMcpCall<'_>,
  before_approval: impl Fn(),
) -> TestResult<String> {
  let message = Message::new(Uuid::new_v4(), call.prompt);
  assert_eq!(session.begin_send(&message).await?.status, InputDeliveryStatus::Pending);
  let result = tokio::time::timeout(Duration::from_secs(25), async {
    let mut approved = false;
    loop {
      if let Some(result) = foreground_requests(model)
        .iter()
        .filter(|request| has_current_prompt(request, call.prompt))
        .filter_map(last_tool_output)
        .find(|result| result.contains(call.expected_result))
      {
        assert!(approved, "The MCP tool ran before approval");
        return Ok::<_, Box<dyn std::error::Error + Send + Sync>>(result);
      }
      for pending in session.pending_interactions().await? {
        let PendingRequest::Native(ref native) = pending.request else {
          return Err("Unexpected managed Grok dialog".into());
        };
        if native.response_pending {
          continue;
        }
        assert!(!approved, "Repeated MCP tool permission");
        assert_eq!(native.kind, InteractionKind::Permission);
        assert_eq!(native.title, call.qualified_tool);
        let details: Value = serde_json::from_str(native.details.as_deref().ok_or("Missing MCP permission preview")?)?;
        assert_eq!(
          details["input"],
          json!({"variant": "UseTool", "tool_name": call.qualified_tool, "tool_input": call.input})
        );
        assert!(native.permission_decisions.contains(&PermissionDecision::AllowOnce));
        before_approval();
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
          return Err("Missing approval receipt for the MCP tool".into());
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
      "Grok did not return the expected result for {}. Last tool output: {:?}",
      call.qualified_tool,
      foreground_requests(model).last().and_then(last_tool_output)
    )
  })??;
  wait_for_input_admission(session, &message).await?;
  wait_for_idle_instance(session).await?;
  Ok(result)
}

struct GrokFixtureSpawn<'a> {
  agent: &'a str,
  prompt: &'a str,
  description: &'a str,
  background: bool,
}

async fn wait_for_grok_fixture_child(
  session: &Session,
  model: &ModelServer,
  spawn: GrokFixtureSpawn<'_>,
) -> TestResult<Value> {
  tokio::time::timeout(Duration::from_secs(45), async {
    let mut approved = false;
    loop {
      if let Some(request) = foreground_requests(model)
        .into_iter()
        .find(|request| has_user_message(request, spawn.prompt))
      {
        assert!(approved, "Grok started the fixture child before exact approval");
        return Ok(request);
      }
      let pending = session
        .pending_interactions()
        .await
        .map_err(|error| format!("Could not observe fixture permissions for {}: {error}", spawn.agent))?;
      for pending in pending {
        let PendingRequest::Native(ref native) = pending.request else {
          return Err("Unexpected managed dialog before spawning the Grok fixture child".into());
        };
        if native.response_pending {
          continue;
        }
        assert!(!approved, "Repeated Grok child permission");
        assert_eq!(native.kind, InteractionKind::Permission);
        assert_eq!(native.title, spawn.description);
        let details: Value = serde_json::from_str(native.details.as_deref().ok_or("Missing Grok permission preview")?)?;
        let input = &details["input"];
        assert_eq!(input["variant"], "Task");
        assert_eq!(input["description"], spawn.description);
        assert_eq!(input["prompt"], spawn.prompt);
        assert_eq!(input["subagent_type"], spawn.agent);
        assert_eq!(input["run_in_background"], spawn.background);
        assert!(native.permission_decisions.contains(&PermissionDecision::AllowOnce));
        let ResponseReceipt::Native(receipt) = session
          .respond(
            &pending,
            Uuid::new_v4(),
            InteractionResponse::Permission {
              decision: PermissionDecision::AllowOnce,
            },
          )
          .await
          .map_err(|error| format!("Could not approve fixture child {}: {error}", spawn.agent))?
        else {
          return Err("Expected a receipt for the exact Grok child permission".into());
        };
        assert!(matches!(
          receipt.status,
          InputDeliveryStatus::Accepted | InputDeliveryStatus::Pending
        ));
        approved = true;
      }
      tokio::time::sleep(Duration::from_millis(100)).await;
    }
  })
  .await
  .map_err(|_| format!("Grok did not reach the model for fixture child {}", spawn.agent))?
}

async fn execute_grok_fixture_foreground_child(
  session: &Session,
  model: &ModelServer,
  parent_prompt: &str,
  spawn: GrokFixtureSpawn<'_>,
  instructions: &str,
  result: &str,
) -> TestResult<Value> {
  let parent = Message::new(Uuid::new_v4(), parent_prompt);
  assert_eq!(session.begin_send(&parent).await?.status, InputDeliveryStatus::Pending);
  let agent = spawn.agent;
  let child_prompt = spawn.prompt;
  let child = wait_for_grok_fixture_child(session, model, spawn).await?;
  assert!(
    child["messages"].as_array().is_some_and(|messages| {
      messages
        .iter()
        .any(|message| message["role"] == "system" && message["content"].to_string().contains(instructions))
    }),
    "The native child model did not receive the expected instructions for {agent}"
  );
  wait_for_input_admission(session, &parent).await?;
  wait_for_idle_instance(session).await?;
  let requests = foreground_requests(model);
  assert!(
    requests.iter().any(|request| has_user_message(request, parent_prompt)
      && request["messages"].as_array().is_some_and(|messages| messages
        .iter()
        .any(|message| { message["role"] == "tool" && message["content"].to_string().contains(result) }))),
    "The native parent model did not receive the child result for {agent}"
  );
  assert_eq!(
    requests
      .iter()
      .filter(|request| has_user_message(request, child_prompt))
      .count(),
    1,
    "The fixture prompted the native child more than once"
  );
  Ok(child)
}

async fn native_id(session: &Session) -> TestResult<String> {
  session
    .snapshot()
    .await?
    .and_then(|snapshot| snapshot.session_id)
    .ok_or_else(|| "Grok did not record a native session ID".into())
}

async fn reattach_after_close(
  client: &Client,
  session: &Session,
  model: &ModelServer,
  instance_id: &str,
) -> TestResult<String> {
  let inventory = client.runtime_inventory().await?;
  let runtime = inventory
    .runtimes
    .iter()
    .find(|runtime| runtime.instance_id == instance_id)
    .ok_or("Could not find the observed Grok runtime")?;
  assert!(client.close_runtime(Uuid::new_v4(), runtime).await?);
  let count = model.requests().len();
  let attachment = session.attach().await?;
  assert_eq!(attachment.session_key, session.session_key().await?);
  assert_ne!(attachment.instance_id, instance_id);
  assert_eq!(
    model.requests().len(),
    count,
    "Reattaching should leave model requests unchanged"
  );
  Ok(attachment.instance_id)
}

fn has_user_message(request: &Value, text: &str) -> bool {
  request["messages"].as_array().is_some_and(|messages| {
    messages
      .iter()
      .any(|message| message["role"] == "user" && message["content"].to_string().contains(text))
  })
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

fn foreground_requests(model: &ModelServer) -> Vec<Value> {
  model
    .requests()
    .into_iter()
    .filter(|request| !is_title_request(request))
    .collect()
}

fn describe_requests(model: &ModelServer) -> Vec<Value> {
  model
    .requests()
    .iter()
    .map(|request| {
      let messages = request["messages"].to_string();
      json!({
        "initial_prompt": messages.contains(INITIAL_PROMPT),
        "follow_up_prompt": messages.contains(FOLLOW_UP_PROMPT),
        "title_request": is_title_request(request),
        "tool_count": request["tools"].as_array().map(Vec::len),
        "original_tool": contains_search_result(request, ORIGINAL),
        "replacement_tool": contains_search_result(request, REPLACEMENT),
      })
    })
    .collect()
}

async fn wait_for_foreground(model: &ModelServer, count: usize) -> TestResult<Vec<Value>> {
  Ok(
    tokio::time::timeout(Duration::from_secs(25), async {
      loop {
        let requests = foreground_requests(model);
        if requests.len() >= count {
          break requests;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
      }
    })
    .await?,
  )
}

fn contains_search_result(request: &Value, tool: &str) -> bool {
  let expected = format!("{SERVER}__{tool}");
  last_tool_output(request).is_some_and(|output| output.contains(&expected))
}

fn prompt_has_image(request: &Value, prompt: &str) -> bool {
  request["messages"].as_array().is_some_and(|messages| {
    messages.iter().any(|message| {
      message["role"] == "user"
        && message["content"].as_array().is_some_and(|blocks| {
          blocks
            .iter()
            .any(|block| block["type"] == "text" && block["text"].as_str().is_some_and(|text| text.contains(prompt)))
            && blocks.iter().any(|block| {
              block["type"] == "image_url"
                && block["image_url"]["url"]
                  .as_str()
                  .is_some_and(|url| url.starts_with("data:image/png;base64,"))
            })
        })
    })
  })
}

async fn wait_for_catalog(session: &Session, tool: Option<&str>) -> TestResult<McpServers> {
  Ok(
    tokio::time::timeout(Duration::from_secs(25), async {
      loop {
        let observed = session.mcp_servers().await?;
        let server = observed.catalog.servers.iter().find(|entry| entry.name == SERVER);
        if match (server, tool) {
          (None, None) => observed.catalog.resolved,
          (Some(server), Some(tool)) => {
            server.state == McpServerState::Ready && server.tools.len() == 1 && server.tools[0].name == tool
          }
          _ => false,
        } {
          return Ok::<_, Box<dyn std::error::Error + Send + Sync>>(observed);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
      }
    })
    .await??,
  )
}

const MCP_FIXTURE: &str = r#"
import { appendFileSync } from "node:fs";
import { createInterface } from "node:readline";

const [toolName, documentUrl, documentId] = Bun.argv.slice(2);
const trace = Bun.env.TOKN_SDK_FIXTURE_MCP_TRACE;
for await (const line of createInterface({ input: process.stdin })) {
  const request = JSON.parse(line);
  const { id, method, params } = request;
  if (trace) appendFileSync(trace, method + "\n");
  if (!Object.hasOwn(request, "id")) continue;
  let result;
  switch (method) {
    case "initialize":
      result = {
        protocolVersion: params.protocolVersion,
        capabilities: { tools: {} },
        serverInfo: { name: "sdk-fixture", version: "1.0.0" },
      };
      break;
    case "tools/list":
      result = {
        tools: [{
          name: toolName,
          description: documentUrl ? "Fetch the local fixture document." : "Isolated SDK tool.",
          inputSchema: documentUrl
            ? { type: "object", properties: { document: { type: "string" } }, required: ["document"] }
            : { type: "object", properties: {} },
        }],
      };
      break;
    case "tools/call":
      if (!documentUrl) {
        result = { content: [{ type: "text", text: Bun.env.TOKN_SDK_FIXTURE_RESULT ?? "Isolated fixture" }] };
      } else if (params.name !== toolName || params.arguments?.document !== documentId) {
        result = { isError: true, content: [{ type: "text", text: "Unexpected fixture document" }] };
      } else {
        const response = await fetch(documentUrl);
        result = { isError: !response.ok, content: [{ type: "text", text: await response.text() }] };
      }
      break;
    case "ping":
      result = {};
      break;
    default:
      Bun.stdout.write(JSON.stringify({ jsonrpc: "2.0", id, error: { code: -32601, message: "Unsupported method" } }) + "\n");
      continue;
  }
  Bun.stdout.write(JSON.stringify({ jsonrpc: "2.0", id, result }) + "\n");
}
"#;
