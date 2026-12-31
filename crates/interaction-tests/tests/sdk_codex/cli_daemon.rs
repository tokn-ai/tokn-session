//! Exercise the stock CLI daemon with a disposable home and a scripted local model.
use super::managed_history::{ANSWER, SECOND, contains, has_deltas, source_generation, wait_for};
use super::*;
use tokn_session_sdk::UpdateLevel;

const PLUGIN_TOOL: &str = "fixture_plugin_lookup";
const PLUGIN_RESULT: &str = "local-plugin-result";

fn plugin_namespace(tools: &[Value]) -> Option<&str> {
  tools.iter().filter_map(|tool| tool["name"].as_str()).find(|name| {
    name
      .strip_prefix("mcp__")
      .is_some_and(|server| server.contains("cli_probe") && has_mcp_tool(tools, server, PLUGIN_TOOL))
  })
}

fn call_plugin(request: &Value) -> Option<ModelStep> {
  if !has_current_prompt(request, PROMPT)
    || request["input"]
      .as_array()?
      .iter()
      .any(|item| item["type"] == "function_call_output")
  {
    return None;
  }
  let namespace = plugin_namespace(request["tools"].as_array()?)?;
  Some(ModelStep::responses_tool_call(namespace, PLUGIN_TOOL, json!({})))
}

fn install_local_plugin(root: &Path, codex: &Path, mcp: &McpFixture) -> TestResult {
  let source = root.join("marketplace");
  let plugin = source.join("plugins/fixture-tools");
  fs::create_dir_all(source.join(".agents/plugins"))?;
  fs::create_dir_all(plugin.join(".codex-plugin"))?;
  fs::write(
    source.join(".agents/plugins/marketplace.json"),
    json!({"name":"local-fixture","plugins":[{
      "name":"fixture-tools","source":{"source":"local","path":"./plugins/fixture-tools"}
    }]})
    .to_string(),
  )?;
  fs::write(
    plugin.join(".codex-plugin/plugin.json"),
    json!({"name":"fixture-tools","version":"0.1.0","description":"Local fixture"}).to_string(),
  )?;
  fs::write(
    plugin.join(".mcp.json"),
    json!({"mcpServers":{"cli_probe":{"url":format!("{}/ready",mcp.base_url)}}}).to_string(),
  )?;
  let run = |args: &[&str]| -> TestResult {
    let result = std::process::Command::new(codex)
      .current_dir(root)
      .args(args)
      .output()?;
    if !result.status.success() {
      return Err(
        format!(
          "Local Codex plugin setup failed: {}",
          String::from_utf8_lossy(&result.stderr)
        )
        .into(),
      );
    }
    Ok(())
  };
  run(&[
    "plugin",
    "marketplace",
    "add",
    source.to_str().ok_or("Missing marketplace path")?,
  ])?;
  run(&["plugin", "add", "fixture-tools@local-fixture", "--json"])
}

#[tokio::test]
#[ignore = "requires an isolated Codex CLI home with daemon support and the local model fixture"]
async fn inherits_native_tools_and_follows_a_second_client() -> TestResult {
  use tokn_codex_adapter::{CodexAdapter, EndpointOptions};
  use tokn_interaction_core::{Command, DeliveryMode, InteractionAdapter, InteractionRequest, MessageInput, Ownership};
  use tokn_session_sdk::{MessageDeliveryMode, codex::CodexDynamicTool};

  let root = PathBuf::from(env::var_os("TOKN_SDK_TEST_ROOT").ok_or("Missing fixture home")?);
  let cli = PathBuf::from(env::var_os("TOKN_SDK_TEST_CLI").ok_or("Missing fixture CLI")?);
  let home = PathBuf::from(env::var_os("CODEX_HOME").ok_or("Missing isolated Codex home")?);
  let codex = PathBuf::from(env::var_os("TOKN_SESSION_CODEX_EXECUTABLE").ok_or("Missing Codex CLI")?);
  assert_eq!(home, root.join("codex"));
  fs::create_dir_all(&home)?;
  let cwd = root.join("cli-project");
  fs::create_dir(&cwd)?;
  let (held, gate) = ModelStep::gated_text("through the stream gate.");
  let model = ModelServer::start_with_request_override(
    vec![
      ModelStep::text("Native tools ready."),
      held,
      ModelStep::text("Same tools after reattach."),
    ],
    call_plugin,
  )
  .await?;
  let mcp = McpFixture::start().await?;
  let plugin = McpFixture::start_with_tool(
    PLUGIN_TOOL,
    Some(json!({"content":[{"type":"text","text":PLUGIN_RESULT}],"isError":false})),
  )
  .await?;
  configure(&home, &cwd, &model, &mcp.base_url, MODEL, "disabled")?;
  let config_path = home.join("config.toml");
  let role = home.join("reviewer.toml");
  fs::write(&role, "developer_instructions = \"Review the local fixture.\"\n")?;
  let config = format!(
    "{}\n[features]\ndaemon_updates = false\nplugins = true\nmulti_agent_v2 = true\n\n[agents.cli_reviewer]\n\
     description = \"Local CLI reviewer\"\nconfig_file = {role:?}\n",
    fs::read_to_string(&config_path)?,
  );
  fs::write(&config_path, &config)?;
  install_local_plugin(&root, &codex, &plugin)?;
  let config = fs::read_to_string(&config_path)?;
  let client = Client::connect_or_start(&cli).await?;
  let project = client.register_project(&cwd).await?;
  let private = client
    .prepare_session(&project, Provider::Codex, "Private tool test")
    .await?
    .with_codex_dynamic_tools(vec![CodexDynamicTool {
      namespace: "fixture".into(),
      name: "private_tool".into(),
      description: "Private callback".into(),
      input_schema: json!({"type":"object","properties":{},"additionalProperties":false}),
    }])?;
  assert!(matches!(client.create_session(&private).await,
    Err(Error::Creation { may_have_started: false, message, .. }) if message.contains("managed Codex")));
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  assert!(model.requests().is_empty());
  let launch = client.prepare_session(&project, Provider::Codex, PROMPT).await?;
  let session = client.create_session(&launch).await?;
  let first = wait_idle(&session).await?;
  let id = first.session_id.ok_or("Missing native thread")?;
  let inventory = client.runtime_inventory().await?;
  let [runtime] = inventory.runtimes.as_slice() else {
    return Err("Expected a single Codex client".into());
  };
  assert_eq!(runtime.ownership, Ownership::Attached);
  assert!(runtime.capabilities.native_session_history);
  let live = session.control_status().await?;
  assert!(live.available && live.connected && !live.read_only);
  assert_eq!(live.instance_id.as_ref(), Some(&runtime.instance_id));
  assert!(live.cancel_target.is_none());
  let check_tools = |tools: &[Value]| {
    assert!(has_mcp_tool(tools, READY, LOOKUP_TOOL), "Missing native MCP tool");
    assert!(plugin_namespace(tools).is_some(), "Missing plugin MCP tool");
    assert!(
      tools.iter().any(|tool| tool.to_string().contains("cli_reviewer")),
      "Missing CLI role"
    );
    assert!(!tools.iter().any(|tool| tool.to_string().contains("private_tool")));
  };
  check_tools(&model_tools(&model, 2, PROMPT).await?);
  assert_eq!(plugin.traffic.tool_calls.load(Ordering::SeqCst), 1);
  assert_eq!(mcp.traffic.tool_calls.load(Ordering::SeqCst), 0);
  assert!(
    model.requests()[1]["input"]
      .as_array()
      .unwrap()
      .iter()
      .any(|item| { item["type"] == "function_call_output" && item["output"].to_string().contains(PLUGIN_RESULT) })
  );
  let mut feed = session.follow(UpdateLevel::All).await?;
  wait_for(&mut feed, has_deltas).await?;
  assert_eq!(
    feed.view().state().history_source,
    tokn_session_sdk::HistorySource::Native
  );
  let mut complete = session
    .follow_with_delivery(UpdateLevel::All, MessageDeliveryMode::Completed)
    .await?;
  assert!(!has_deltas(complete.view()));
  assert!(contains(complete.view(), "Native tools ready."));

  // Use a second native connection. No Tokn input is sent for this turn.
  let other = CodexAdapter::connect_cli_daemon(EndpointOptions::new("other-client"), &codex, &cwd).await?;
  let target = other.resume_thread(&id).await?;
  other
    .execute(InteractionRequest {
      request_id: Uuid::new_v4().to_string(),
      target: target.clone(),
      command: Command::Message {
        input: MessageInput {
          text: SECOND.into(),
          ..Default::default()
        },
        delivery: DeliveryMode::StartOrSteer,
      },
    })
    .await?;
  wait_for(&mut feed, |view| view.state().is_running && contains(view, "working")).await?;
  wait_for(&mut complete, |view| view.state().is_running && contains(view, SECOND)).await?;
  assert!(!has_deltas(complete.view()));
  assert!(!contains(complete.view(), "working"));
  let during = session
    .read_window_with_delivery(UpdateLevel::All, None, MessageDeliveryMode::Completed)
    .await?;
  assert!(during.state().is_running);
  let busy = session.control_status().await?;
  assert!(busy.connected);
  assert_eq!(busy.is_running, Some(true));
  assert!(busy.cancel_target.is_some());
  assert!(!has_deltas(&during) && !contains(&during, "working"));
  gate.release();
  wait_for(&mut feed, |view| !view.state().is_running && contains(view, ANSWER)).await?;
  wait_for(&mut complete, |view| !view.state().is_running && contains(view, ANSWER)).await?;
  assert!(!has_deltas(complete.view()));
  assert_eq!(
    complete
      .view()
      .timeline()
      .filter(|row| row.summary.contains(ANSWER))
      .count(),
    1
  );
  complete.close().await?;
  assert_eq!(
    feed
      .view()
      .timeline()
      .filter(|row| row.summary.contains(ANSWER))
      .count(),
    1
  );
  assert!(client.close_runtime(Uuid::new_v4(), runtime).await?);
  wait_for(&mut feed, |view| !has_deltas(view) && contains(view, ANSWER)).await?;
  other.verify_resident_session(&target).await?;
  // The other client still owns its connection. Observing history through
  // Tokn must neither advertise its control nor silently attach again.
  let history = session.control_status().await?;
  assert!(history.available && !history.connected);
  assert!(history.runtime_id.is_none() && history.instance_id.is_none() && history.cancel_target.is_none());
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  assert_eq!(model.requests().len(), 3);
  let before = source_generation(feed.view())
    .ok_or("Missing detached history generation")?
    .to_owned();
  let attached = session.attach().await?;
  assert_ne!(attached.instance_id, runtime.instance_id);
  let resumed = session.control_status().await?;
  assert!(resumed.connected);
  assert_eq!(resumed.instance_id.as_ref(), Some(&attached.instance_id));
  wait_for(&mut feed, |view| {
    source_generation(view).is_some_and(|id| id != before) && contains(view, ANSWER)
  })
  .await?;
  let third = "Check tools after reconnecting.";
  send_probe(&session, third).await?;
  check_tools(&model_tools(&model, 4, third).await?);
  wait_for(&mut feed, |view| {
    !view.state().is_running && contains(view, "Same tools after reattach.")
  })
  .await?;
  assert!(has_deltas(feed.view()));
  assert_eq!(
    feed
      .view()
      .timeline()
      .filter(|row| row.summary.contains(ANSWER))
      .count(),
    1
  );
  assert_eq!(fs::read_to_string(config_path)?, config);
  feed.close().await?;
  client.shutdown().await?;
  other.verify_resident_session(&target).await?;
  other.close().await?;
  Ok(())
}

// The first thread predates Tokn. The second is announced to an existing
// observer. Neither receives a Tokn Send or control binding before inspection.
#[tokio::test]
#[ignore = "requires an isolated Codex CLI daemon and local model"]
async fn streams_peer_turns_without_taking_control() -> TestResult {
  use super::managed_history::{terminal_generation, wait_for_activity, wait_for_key};
  use tokn_codex_adapter::{CodexAdapter, EndpointOptions, ThreadOptions};
  use tokn_interaction_core::{Command, DeliveryMode, InteractionAdapter, InteractionRequest, MessageInput};
  use tokn_session_daemon::DaemonClient;
  use tokn_session_sdk::HistorySource;
  use tokn_session_service::{local::LocalSession, model::HistorySource as LocalHistorySource};

  let root = PathBuf::from(env::var("TOKN_SDK_TEST_ROOT")?);
  let cli = PathBuf::from(env::var("TOKN_SDK_TEST_CLI")?);
  let codex = PathBuf::from(env::var("TOKN_SESSION_CODEX_EXECUTABLE")?);
  let home = PathBuf::from(env::var("CODEX_HOME")?);
  assert_eq!(home, root.join("codex"));
  let cwd = root.join("observer-project");
  fs::create_dir(&cwd)?;
  let (first, gate1, finish1) = ModelStep::gated_delta("live ", "peer one.");
  let (second, gate2, finish2) = ModelStep::gated_delta("live ", "peer two.");
  let approval = ModelStep::tool_call(
    "exec_command",
    json!({
      "cmd":"printf fixture-only", "sandbox_permissions":"require_escalated",
      "justification":"The test writer will cancel this dummy command."
    }),
  );
  let (reopened, resume_gate, resume_finish) = ModelStep::gated_delta("again ", "after restart.");
  let model = ModelServer::start(vec![first, second, approval, reopened]).await?;
  let config = model_config(&cwd, &model, MODEL, "disabled").replace(
    "approval_policy = \"never\"",
    "approval_policy = \"on-request\"\napprovals_reviewer = \"user\"",
  ) + "\n[features]\ndaemon_updates = false\n";
  fs::write(home.join("config.toml"), &config)?;
  let writer = CodexAdapter::connect_cli_daemon(EndpointOptions::new("peer"), &codex, &cwd).await?;
  let message = |target, text: &str| InteractionRequest {
    request_id: Uuid::new_v4().to_string(),
    target,
    command: Command::Message {
      input: MessageInput {
        text: text.into(),
        ..Default::default()
      },
      delivery: DeliveryMode::StartOrSteer,
    },
  };
  let mut daemon = None;
  let mut last = None;
  for (index, (gate, finish, prompt, answer)) in [
    (gate1, finish1, PROMPT, "peer one."),
    (gate2, finish2, SECOND, "peer two."),
  ]
  .into_iter()
  .enumerate()
  {
    let target = writer
      .create_thread(ThreadOptions {
        cwd: Some(cwd.clone()),
        ephemeral: Some(false),
        ..Default::default()
      })
      .await?;
    let id = target.session_id.clone().ok_or("Expected a native thread")?;
    writer.execute(message(target.clone(), prompt)).await?;
    model_tools(&model, index + 1, prompt).await?;
    if daemon.is_none() {
      daemon = Some(Client::connect_or_start(&cli).await?);
    }
    let client = daemon.as_ref().unwrap();
    let key = wait_for_key(client, &id).await?;
    let session = client.session_by_key(&key);
    let mut feed = session.follow(UpdateLevel::All).await?;
    wait_for(&mut feed, |view| {
      view.state().history_source == HistorySource::Native
        && view.state().is_running
        && contains(view, prompt)
        && contains(view, "working")
    })
    .await?;
    wait_for_activity(client, &key, true).await?;
    let control = session.control_status().await?;
    assert!(control.available && !control.connected && control.cancel_target.is_none() && control.runtime_id.is_none());
    let terminal = LocalSession::resolve(tokn_session_core::Provider::Codex, None, &id)?
      .with_history_resolver(DaemonClient::history_resolver(tokio::runtime::Handle::current()))
      .follow()
      .await?;
    terminal_generation(&terminal, None, prompt, false).await?;
    assert_eq!(terminal.current()?.display.history_source, LocalHistorySource::Native);
    assert!(client.runtime_inventory().await?.runtimes.is_empty());
    assert_eq!(model.requests().len(), index + 1);
    writer.verify_resident_session(&target).await?;
    gate.release();
    wait_for(&mut feed, |view| {
      view.state().is_running && has_deltas(view) && contains(view, "working live")
    })
    .await?;
    terminal_generation(&terminal, None, "live", true).await?;
    assert!(gate.stream_is_open());
    finish.release();
    wait_for(&mut feed, |view| {
      view.state().history_source == HistorySource::Native && !view.state().is_running && contains(view, answer)
    })
    .await?;
    wait_for_activity(client, &key, false).await?;
    assert!(contains(feed.view(), &format!("working live {answer}")));
    terminal_generation(&terminal, None, answer, false).await?;
    assert_eq!(terminal.current()?.display.history_source, LocalHistorySource::Native);
    assert_eq!(
      feed
        .view()
        .timeline()
        .filter(|row| row.summary.contains(answer))
        .count(),
      1
    );
    assert_eq!(model.requests().len(), index + 1);
    if index == 0 {
      feed.close().await?;
    } else {
      last = Some((target, session, feed));
    }
  }
  let client = daemon.unwrap();
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  let (target, session, mut feed) = last.unwrap();
  // A second turn on the same thread must rejoin. Only the writer may
  // handle its approval, even when Codex replays the request to Tokn.
  let mut events = writer.subscribe();
  let request = "Test the writer approval.";
  writer.execute(message(target.clone(), request)).await?;
  use tokn_interaction_core::{InteractionKind, InteractionResponse, PermissionDecision, Reply, RuntimeEventKind};
  let interaction_id = tokio::time::timeout(Duration::from_secs(12), async {
    loop {
      if let RuntimeEventKind::InteractionRequested(pending) = events.recv().await?.kind
        && pending.kind == InteractionKind::Permission
      {
        return Ok::<_, tokio::sync::broadcast::error::RecvError>(pending.interaction_id);
      }
    }
  })
  .await??;
  wait_for(&mut feed, |view| {
    view.state().history_source == HistorySource::Native && view.state().is_running && contains(view, request)
  })
  .await?;
  assert!(session.pending_interactions().await?.is_empty());
  assert!(!session.control_status().await?.connected);
  assert_eq!(model.requests().len(), 3);
  assert!(matches!(
    writer
      .execute(InteractionRequest {
        request_id: Uuid::new_v4().to_string(),
        target: target.clone(),
        command: Command::Respond {
          interaction_id,
          response: InteractionResponse::Permission {
            decision: PermissionDecision::Cancel
          },
        }
      })
      .await?,
    Reply::Acknowledged
  ));
  wait_for(&mut feed, |view| !view.state().is_running && contains(view, request)).await?;
  // Explicit control wins with its own generation. Detaching leaves the
  // writer alive, and passive monitoring never recreates a control binding.
  let before = source_generation(feed.view()).unwrap().to_owned();
  session.attach().await?;
  assert!(session.control_status().await?.connected);
  wait_for(&mut feed, |view| {
    view.state().history_source == HistorySource::Native
      && source_generation(view).is_some_and(|id| id != before)
      && contains(view, "peer two.")
  })
  .await?;
  let joined = source_generation(feed.view()).unwrap().to_owned();
  let runtime = client
    .runtime_inventory()
    .await?
    .runtimes
    .pop()
    .ok_or("No active binding")?;
  assert!(client.close_runtime(Uuid::new_v4(), &runtime).await?);
  writer.verify_resident_session(&target).await?;
  wait_for(&mut feed, |view| {
    view.state().history_source == HistorySource::Native
      && source_generation(view).is_some_and(|id| id != joined)
      && contains(view, "peer two.")
  })
  .await?;
  assert!(!session.control_status().await?.connected);
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  assert_eq!(model.requests().len(), 3);
  assert_eq!(fs::read_to_string(home.join("config.toml"))?, config);
  writer.close().await?;
  let stopped = std::process::Command::new(&codex)
    .args(["app-server", "daemon", "stop"])
    .output()?;
  assert!(stopped.status.success());
  wait_for(&mut feed, |view| {
    view.state().history_source == HistorySource::Storage && contains(view, "peer two.")
  })
  .await?;
  // A new CLI daemon has no resident threads. The existing feed must
  // recover native history without bringing either writer back to life.
  let started = std::process::Command::new(&codex)
    .args(["app-server", "daemon", "start"])
    .output()?;
  assert!(started.status.success());
  wait_for(&mut feed, |view| {
    view.state().history_source == HistorySource::Native && contains(view, "peer two.")
  })
  .await?;
  assert_no_loaded_threads(&home).await?;
  assert!(!session.control_status().await?.connected);
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  assert_eq!(model.requests().len(), 3);
  // A client resumes the previously cold conversation. The same open
  // feed must switch to the peer subscription without a Viewer action.
  let saved = source_generation(feed.view()).unwrap().to_owned();
  let next = CodexAdapter::connect_cli_daemon(EndpointOptions::new("next-peer"), &codex, &cwd).await?;
  let target = next.resume_thread(target.session_id.as_deref().unwrap()).await?;
  let prompt = "Continue after restart.";
  next.execute(message(target.clone(), prompt)).await?;
  model_tools(&model, 4, prompt).await?;
  wait_for(&mut feed, |view| {
    view.state().history_source == HistorySource::Native
      && source_generation(view).is_some_and(|id| id != saved)
      && view.state().is_running
      && contains(view, prompt)
  })
  .await?;
  resume_gate.release();
  wait_for(&mut feed, |view| {
    view.state().is_running && has_deltas(view) && contains(view, "working again")
  })
  .await?;
  assert!(!session.control_status().await?.connected);
  assert!(resume_gate.stream_is_open());
  resume_finish.release();
  wait_for(&mut feed, |view| {
    !view.state().is_running && contains(view, "working again after restart.")
  })
  .await?;
  next.verify_resident_session(&target).await?;
  next.close().await?;
  assert_eq!(model.requests().len(), 4);
  feed.close().await?;
  client.shutdown().await?;
  Ok(())
}

async fn assert_no_loaded_threads(home: &Path) -> TestResult {
  use futures_util::{SinkExt, StreamExt};
  use tokio_tungstenite::{client_async, tungstenite::Message};
  let stream = tokio::net::UnixStream::connect(home.join("app-server-control/app-server-control.sock")).await?;
  let (mut socket, _) = client_async("ws://localhost/rpc", stream).await?;
  for request in [
    json!({"id":1,"method":"initialize","params":{"clientInfo":{"name":"test","version":"1"},"capabilities":{"experimentalApi":true}}}),
    json!({"method":"initialized"}),
    json!({"id":2,"method":"thread/loaded/list","params":{"limit":16}}),
  ] {
    socket.send(Message::Text(request.to_string().into())).await?;
    if request.get("id").is_none() {
      continue;
    }
    loop {
      let frame = tokio::time::timeout(Duration::from_secs(5), socket.next())
        .await?
        .ok_or("closed")??;
      let reply: Value = serde_json::from_str(frame.to_text()?)?;
      if reply["id"] != request["id"] {
        continue;
      }
      assert!(reply.get("error").is_none(), "{reply}");
      if request["id"] == 2 {
        assert_eq!(reply["result"]["data"], json!([]));
      }
      break;
    }
  }
  socket.close(None).await?;
  Ok(())
}
