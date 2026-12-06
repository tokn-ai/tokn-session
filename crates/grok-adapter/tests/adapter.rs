use std::{collections::BTreeMap, path::PathBuf, sync::OnceLock, time::Duration};
use tempfile::TempDir;
use tokio::sync::broadcast;
use tokn_grok_adapter::{GrokAdapter, LaunchOptions};
use tokn_grok_protocol::{GrokWebPolicy, subagents::GrokSubagent};
use tokn_interaction_core::*;

#[path = "scenarios/child_permissions.rs"]
mod child_permissions;
#[path = "scenarios/questions.rs"]
mod questions;

fn peer() -> &'static PathBuf {
  static PEER: OnceLock<(TempDir, PathBuf)> = OnceLock::new();
  &PEER
    .get_or_init(|| {
      let directory = tempfile::tempdir().unwrap();
      let path = directory
        .path()
        .join(format!("acp-peer{}", std::env::consts::EXE_SUFFIX));
      let status = std::process::Command::new("rustc")
        .args(["--edition=2024", "-o"])
        .arg(&path)
        .arg(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/acp_peer.rs"))
        .status()
        .unwrap();
      assert!(status.success());
      (directory, path)
    })
    .1
}
fn launch_options(scenario: &str) -> (LaunchOptions, TempDir) {
  let directory = tempfile::tempdir().unwrap();
  let options = LaunchOptions {
    runtime_id: "fixture-runtime".into(),
    executable: peer().clone(),
    arguments: Vec::new(),
    directory: directory.path().to_owned(),
    environment: BTreeMap::from([
      ("ACP_FIXTURE_SCENARIO".into(), scenario.into()),
      (
        "ACP_FIXTURE_TRACE".into(),
        directory.path().join("methods.txt").to_string_lossy().into_owned(),
      ),
    ]),
  };
  (options, directory)
}

async fn launch(scenario: &str) -> (GrokAdapter, TempDir) {
  let (options, directory) = launch_options(scenario);
  let adapter = GrokAdapter::launch(options).await.unwrap();
  (adapter, directory)
}
fn request(target: &SessionTarget, command: Command) -> InteractionRequest {
  InteractionRequest {
    request_id: uuid::Uuid::new_v4().to_string(),
    target: target.clone(),
    command,
  }
}
fn message(target: &SessionTarget, delivery: DeliveryMode) -> InteractionRequest {
  request(
    target,
    Command::Message {
      input: MessageInput {
        text: "fixture prompt".into(),
        ..Default::default()
      },
      delivery,
    },
  )
}

#[tokio::test]
async fn web_policy_sets_the_native_flag_and_preserves_configuration() {
  let (mut options, project) = launch_options("web-policy-verified");
  let config = project.path().join("config.toml");
  let existing = b"[features]\nweb_fetch = true\n";
  std::fs::write(&config, existing).unwrap();
  options
    .environment
    .insert("GROK_CONFIG_PATH".into(), config.to_str().unwrap().into());
  options.environment.insert("GROK_WEB_FETCH".into(), "true".into());
  let adapter = GrokAdapter::launch_with_web_policy(options, GrokWebPolicy::DisableSearchAndFetch)
    .await
    .unwrap();
  adapter.close().await.unwrap();
  assert_eq!(std::fs::read(&config).unwrap(), existing);
  assert_eq!(
    std::fs::read_to_string(project.path().join("methods.txt")).unwrap(),
    "initialize\nclosed\n"
  );

  let (adapter, project) = launch("web-policy-inherit").await;
  adapter.close().await.unwrap();
  assert_eq!(
    std::fs::read_to_string(project.path().join("methods.txt")).unwrap(),
    "initialize\nclosed\n"
  );
}

#[tokio::test]
async fn requested_web_policy_reaps_an_unverified_native_peer() {
  for scenario in [
    "web-policy-unknown-version",
    "web-policy-missing-version",
    "web-policy-missing-shell",
    "web-policy-incompatible-acp",
  ] {
    let (options, project) = launch_options(scenario);
    let failure = GrokAdapter::launch_with_web_policy_and_cleanup(options, GrokWebPolicy::DisableSearchAndFetch)
      .await
      .err()
      .expect("unverified runtimes cannot accept an explicit web policy");
    assert_eq!(failure.error.kind, ErrorKind::Unsupported, "{scenario}");
    assert!(failure.cleanup_confirmed, "{scenario}");
    assert_eq!(
      std::fs::read_to_string(project.path().join("methods.txt")).unwrap(),
      "initialize\nclosed\n",
      "{scenario}"
    );
  }
}

#[tokio::test]
async fn grok_launch_cleanup_is_confirmed_for_preflight_errors() {
  let (mut options, project) = launch_options("web-policy-verified");
  options.arguments.push("--disable-web-search".into());
  let failure = GrokAdapter::launch_with_web_policy_and_cleanup(options, GrokWebPolicy::Inherit)
    .await
    .err()
    .expect("native flags must use the typed policy");
  assert_eq!(failure.error.kind, ErrorKind::InvalidRequest);
  assert!(failure.cleanup_confirmed);
  assert!(!project.path().join("methods.txt").exists());
}

#[tokio::test]
async fn grok_launch_does_not_claim_cleanup_when_the_transport_cannot_return_a_child() {
  let (mut options, project) = launch_options("web-policy-verified");
  options.executable = project.path().join("missing-executable");
  let failure = GrokAdapter::launch_with_web_policy_and_cleanup(options, GrokWebPolicy::Inherit)
    .await
    .err()
    .expect("the executable must exist");
  assert_eq!(failure.error.kind, ErrorKind::Unavailable);
  assert!(!failure.cleanup_confirmed);
}

#[tokio::test]
async fn configured_subagents_use_a_private_package_at_create_and_exact_resume() {
  let definitions = [GrokSubagent::new("reviewer", "Review fixture code", "Read the fixture.").unwrap()];
  let (options, project) = launch_options("plugins-web-policy");
  let adapter =
    GrokAdapter::launch_with_extensions_and_cleanup(options, GrokWebPolicy::DisableSearchAndFetch, &definitions)
      .await
      .unwrap();
  adapter.validate_startup_subagents(&definitions).unwrap();
  let mut changed = definitions.clone();
  changed[0].prompt = "Read a different fixture.".into();
  assert_eq!(
    adapter.validate_startup_subagents(&changed).unwrap_err().kind,
    ErrorKind::Conflict,
  );
  assert_eq!(
    adapter.create_session(None).await.unwrap_err().kind,
    ErrorKind::Conflict
  );
  assert_eq!(
    adapter.create_session_with_mcp(None, &[]).await.unwrap_err().kind,
    ErrorKind::Conflict,
  );
  let created = adapter
    .create_session_with_extensions(None, &[], &definitions)
    .await
    .unwrap();
  let native_id = created.target.session_id.as_deref().unwrap();
  let path = read_plugin_path(&project);
  let checkout = project.path().canonicalize().unwrap();
  assert!(!path.starts_with(checkout));
  #[cfg(unix)]
  {
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(path.metadata().unwrap().permissions().mode() & 0o077, 0);
  }
  let manifest: serde_json::Value = serde_json::from_slice(&std::fs::read(path.join("plugin.json")).unwrap()).unwrap();
  assert_eq!(manifest, serde_json::json!({"name":"tokn-session"}));
  assert_eq!(
    std::fs::read_to_string(path.join("agents/reviewer.md")).unwrap(),
    definitions[0].render().unwrap().markdown()
  );
  let resumed = adapter
    .resume_session_with_extensions(native_id, Some(&[]), &definitions)
    .await
    .unwrap();
  assert_eq!(resumed.target, created.target);
  assert_eq!(
    adapter.resume_session(native_id).await.unwrap_err().kind,
    ErrorKind::Conflict
  );
  let error = adapter
    .resume_session_with_extensions(native_id, None, &[])
    .await
    .unwrap_err();
  assert_eq!(error.kind, ErrorKind::Conflict);
  assert_eq!(
    std::fs::read_to_string(project.path().join("methods.txt")).unwrap(),
    "initialize\nsession/new\n_x.ai/plugins/list\n"
  );
  adapter.close().await.unwrap();
  assert!(!path.exists());
  assert!(
    std::fs::read_to_string(project.path().join("methods.txt"))
      .unwrap()
      .ends_with("closed\n")
  );

  let (options, project) = launch_options("plugins");
  let adapter = GrokAdapter::launch_with_extensions_and_cleanup(options, GrokWebPolicy::Inherit, &definitions)
    .await
    .unwrap();
  let resumed = adapter
    .resume_session_with_extensions(native_id, None, &definitions)
    .await
    .unwrap();
  assert_eq!(resumed.target.session_id.as_deref(), Some(native_id));
  assert_eq!(
    std::fs::read_to_string(project.path().join("methods.txt")).unwrap(),
    "initialize\nsession/resume\n_x.ai/plugins/list\n"
  );
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn private_subagents_require_negotiation_and_exact_native_discovery() {
  let definitions = [GrokSubagent::new("reviewer", "Review fixture code", "Read the fixture.").unwrap()];
  for scenario in ["plugins-non-shell", "plugins-other-version"] {
    let (options, project) = launch_options(scenario);
    let failure = GrokAdapter::launch_with_extensions_and_cleanup(options, GrokWebPolicy::Inherit, &definitions)
      .await
      .err()
      .expect("the runtime could not verify startup plugin support");
    assert_eq!(failure.error.kind, ErrorKind::Unsupported);
    assert!(failure.cleanup_confirmed);
    assert_eq!(
      std::fs::read_to_string(project.path().join("methods.txt")).unwrap(),
      "initialize\nclosed\n"
    );
    assert!(!read_plugin_path(&project).exists());
  }
  for scenario in ["plugins-wrong-root", "plugins-conflict"] {
    let (options, project) = launch_options(scenario);
    let adapter = GrokAdapter::launch_with_extensions_and_cleanup(options, GrokWebPolicy::Inherit, &definitions)
      .await
      .unwrap();
    let error = adapter
      .create_session_with_extensions(None, &[], &definitions)
      .await
      .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Uncertain);
    assert_eq!(
      std::fs::read_to_string(project.path().join("methods.txt")).unwrap(),
      "initialize\nsession/new\n_x.ai/plugins/list\n"
    );
    let path = read_plugin_path(&project);
    assert!(path.is_dir());
    adapter.close().await.unwrap();
    assert!(!path.exists());
  }
  let (adapter, project) = launch("prefer-standard").await;
  assert_eq!(
    adapter
      .create_session_with_extensions(None, &[], &definitions)
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Conflict
  );
  assert_eq!(
    std::fs::read_to_string(project.path().join("methods.txt")).unwrap(),
    "initialize\n"
  );
  adapter.close().await.unwrap();
}

fn read_plugin_path(project: &TempDir) -> PathBuf {
  serde_json::from_slice(&std::fs::read(project.path().join("plugin-path.json")).unwrap()).unwrap()
}

#[tokio::test]
async fn queue_admission_is_early_and_permissions_follow_native_generations() {
  let (adapter, _) = launch("queue").await;
  let mut events = adapter.subscribe();
  let target = adapter.create_session(None).await.unwrap().target;
  assert!(adapter.descriptor().capabilities.supports(Operation::Queue));
  let idle_queue = adapter
    .execute(message(&target, DeliveryMode::Queue))
    .await
    .unwrap_err();
  assert_eq!(idle_queue.kind, ErrorKind::Conflict);
  let active = {
    let adapter = adapter.clone();
    let request = message(&target, DeliveryMode::Prompt);
    tokio::spawn(async move { adapter.execute(request).await })
  };
  let before = event(&mut events, |kind| {
    matches!(kind, RuntimeEventKind::InteractionRequested(_))
  })
  .await;
  let RuntimeEventKind::InteractionRequested(first) = before.kind else {
    unreachable!()
  };
  let mut queued_ids = Vec::new();
  for count in 1..=2 {
    let queued = message(&target, DeliveryMode::Queue);
    let Reply::Admission(receipt) = tokio::time::timeout(Duration::from_secs(3), adapter.execute(queued.clone()))
      .await
      .unwrap()
      .unwrap()
    else {
      panic!("Missing queue admission")
    };
    assert_eq!(receipt.disposition, InputDisposition::Queued);
    assert_eq!(receipt.native_id.as_deref(), Some(queued.request_id.as_str()));
    queued_ids.push(queued.request_id);
    let Reply::State(state) = adapter.execute(request(&target, Command::State)).await.unwrap() else {
      panic!("Missing Grok queue state")
    };
    assert_eq!(state.pending_inputs, Some(count));
  }
  assert!(!active.is_finished(), "Ordinary Prompt must await its terminal result");
  let overlapping = adapter
    .execute(message(&target, DeliveryMode::Prompt))
    .await
    .unwrap_err();
  assert_eq!(overlapping.kind, ErrorKind::Conflict);
  while let Ok(event) = events.try_recv() {
    let description = format!("{event:?}");
    assert!(!description.contains("private queue"));
  }
  adapter.execute(request(&target, Command::CancelTurn)).await.unwrap();
  let next = event(&mut events, |kind| {
    matches!(kind, RuntimeEventKind::InteractionRequested(_))
  })
  .await;
  let RuntimeEventKind::InteractionRequested(second) = next.kind else {
    unreachable!()
  };
  assert_ne!(first.interaction_id, second.interaction_id);
  assert!(matches!(
    active.await.unwrap().unwrap(),
    Reply::Admission(InputReceipt {
      disposition: InputDisposition::Accepted,
      ..
    })
  ));
  let approve = |interaction_id| {
    request(
      &target,
      Command::Respond {
        interaction_id,
        response: InteractionResponse::Permission {
          decision: PermissionDecision::AllowOnce,
        },
      },
    )
  };
  let stale = adapter.execute(approve(first.interaction_id)).await.unwrap_err();
  assert_eq!(stale.kind, ErrorKind::StaleTarget);

  // The ordinary prompt is settled. B remains active awaiting permission,
  // and C waits in the native queue across the ordinary turn timeout.
  tokio::time::pause();
  tokio::time::advance(Duration::from_secs(60 * 60 + 1)).await;
  tokio::task::yield_now().await;
  tokio::time::resume();
  adapter.execute(approve(second.interaction_id.clone())).await.unwrap();
  let third = event(&mut events, |kind| {
    matches!(kind, RuntimeEventKind::InteractionRequested(_))
  })
  .await;
  let RuntimeEventKind::InteractionRequested(third) = third.kind else {
    unreachable!()
  };
  assert_ne!(second.interaction_id, third.interaction_id);
  adapter.execute(approve(third.interaction_id)).await.unwrap();
  event(&mut events, |kind| {
    matches!(kind, RuntimeEventKind::Native(value) if value["type"] == "grok.prompt_result" && value["prompt_id"] == queued_ids[1])
  })
  .await;
  event(&mut events, |kind| {
    matches!(kind, RuntimeEventKind::State(state) if state.status == ExecutionState::Running && state.pending_inputs == Some(1))
  }).await;
  let unowned = adapter
    .execute(request(&target, Command::CancelTurn))
    .await
    .unwrap_err();
  assert_eq!(unowned.kind, ErrorKind::Conflict);
}

#[tokio::test]
async fn foreign_queue_event_and_removed_terminal_do_not_confirm_admission() {
  let (adapter, _) = launch("queue-no-admission").await;
  let mut events = adapter.subscribe();
  let target = adapter.create_session(None).await.unwrap().target;
  let active = {
    let adapter = adapter.clone();
    let request = message(&target, DeliveryMode::Prompt);
    tokio::spawn(async move { adapter.execute(request).await })
  };
  event(&mut events, |kind| {
    matches!(kind, RuntimeEventKind::InteractionRequested(_))
  })
  .await;
  let missing = adapter
    .execute(message(&target, DeliveryMode::Queue))
    .await
    .unwrap_err();
  assert_eq!(missing.kind, ErrorKind::Uncertain);
  adapter.execute(request(&target, Command::CancelTurn)).await.unwrap();
  assert!(active.await.unwrap().is_ok());
}

#[tokio::test]
async fn queue_stop_settles_on_the_exact_terminal_reply_without_a_clear_snapshot() {
  let (adapter, _directory) = launch("queue-stop-without-snapshot").await;
  let mut events = adapter.subscribe();
  let target = adapter.create_session(None).await.unwrap().target;
  let sender = adapter.clone();
  let input = message(&target, DeliveryMode::Prompt);
  let token = input.request_id.clone();
  let active = tokio::spawn(async move { sender.execute(input).await });
  event(&mut events, |kind| {
    matches!(kind, RuntimeEventKind::InteractionRequested(_))
  })
  .await;
  adapter.execute(request(&target, Command::CancelTurn)).await.unwrap();
  assert!(active.await.unwrap().is_ok());
  event(&mut events, |kind| {
    matches!(kind, RuntimeEventKind::Native(value) if value["prompt_id"] == token && value["stop_reason"] == "cancelled")
  })
  .await;
  idle(&mut events).await;
  adapter.close().await.unwrap();
}

fn mcp_server() -> McpServer {
  McpServer {
    name: "docs".into(),
    transport: McpTransport::Stdio {
      command: "fixture-mcp".into(),
      args: vec!["--test".into()],
      env: BTreeMap::from([("TEST".into(), "fixture".into())]),
    },
  }
}

#[tokio::test]
async fn initial_mcp_is_configured_on_create_and_waits_before_the_first_prompt() {
  let (adapter, directory) = launch("mcp-initial").await;
  let created = adapter.create_session_with_mcp(None, &[mcp_server()]).await.unwrap();
  adapter
    .execute(message(&created.target, DeliveryMode::Prompt))
    .await
    .unwrap();
  let trace = std::fs::read_to_string(directory.path().join("methods.txt")).unwrap();
  assert_eq!(
    trace.lines().collect::<Vec<_>>(),
    [
      "initialize",
      "session/new",
      "_x.ai/mcp/list",
      "_x.ai/mcp/list",
      "session/prompt",
    ]
  );
}

#[tokio::test]
async fn same_name_mcp_with_a_conflicting_ready_endpoint_cannot_admit_a_prompt() {
  let (adapter, directory) = launch("mcp-initial-collision").await;
  let created = adapter.create_session_with_mcp(None, &[mcp_server()]).await.unwrap();
  let error = adapter
    .execute(message(&created.target, DeliveryMode::Prompt))
    .await
    .unwrap_err();
  assert_eq!(error.kind, ErrorKind::Conflict);
  assert!(error.message.contains("Use a unique session MCP server name"));
  let trace = std::fs::read_to_string(directory.path().join("methods.txt")).unwrap();
  assert_eq!(
    trace.lines().collect::<Vec<_>>(),
    ["initialize", "session/new", "_x.ai/mcp/list"]
  );
}

#[tokio::test]
async fn explicit_mcp_resume_reuses_the_authorized_resident_baseline() {
  let (adapter, directory) = launch("mcp-initial").await;
  let servers = [mcp_server()];
  let restored = adapter
    .resume_session_with_mcp("fixture-session", &servers)
    .await
    .unwrap();
  assert_eq!(
    adapter
      .resume_session_with_mcp("fixture-session", &servers)
      .await
      .unwrap()
      .target,
    restored.target,
  );
  assert_eq!(
    adapter
      .resume_session_with_mcp("fixture-session", &[])
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Conflict,
  );
  adapter
    .execute(request(
      &restored.target,
      Command::ReplaceMcpServers {
        servers: servers.to_vec(),
      },
    ))
    .await
    .unwrap();
  assert_eq!(
    adapter
      .resume_session_with_mcp("fixture-session", &servers)
      .await
      .unwrap()
      .target,
    restored.target,
  );
  adapter
    .execute(message(&restored.target, DeliveryMode::Prompt))
    .await
    .unwrap();
  let trace = std::fs::read_to_string(directory.path().join("methods.txt")).unwrap();
  assert_eq!(
    trace.lines().collect::<Vec<_>>(),
    [
      "initialize",
      "session/resume",
      "_x.ai/session/update_mcp_servers",
      "session/prompt"
    ]
  );
}

#[tokio::test]
async fn initial_mcp_validates_transport_and_sends_remote_auth_only_on_native_create() {
  let (adapter, directory) = launch("mcp-initial-http").await;
  let mut server = McpServer {
    name: "docs".into(),
    transport: McpTransport::Sse {
      url: "https://localhost/mcp".into(),
      headers: BTreeMap::new(),
    },
  };
  assert_eq!(
    adapter
      .create_session_with_mcp(None, std::slice::from_ref(&server))
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Unsupported,
  );
  server.transport = McpTransport::Http {
    url: "https://localhost/mcp".into(),
    headers: BTreeMap::from([("Authorization".into(), "Bearer fixture".into())]),
  };
  let created = adapter.create_session_with_mcp(None, &[server]).await.unwrap();
  adapter
    .execute(message(&created.target, DeliveryMode::Prompt))
    .await
    .unwrap();
  let trace = std::fs::read_to_string(directory.path().join("methods.txt")).unwrap();
  assert_eq!(
    trace.lines().collect::<Vec<_>>(),
    ["initialize", "session/new", "_x.ai/mcp/list", "session/prompt"]
  );
}

#[tokio::test]
async fn cancels_only_the_current_child_from_the_exact_parent_roster() {
  let (adapter, directory) = launch("subagents").await;
  let created = adapter.create_session(None).await.unwrap();
  let target = &created.target;
  let interactions = InteractionService::default();
  interactions.register(std::sync::Arc::new(adapter.clone())).unwrap();
  let reply = interactions
    .execute(request(target, Command::ListSubagents))
    .await
    .unwrap();
  let Reply::Subagents(children) = reply else {
    panic!("Expected child roster")
  };
  assert_eq!(
    children,
    vec![Subagent {
      id: "fixture-agent".into(),
      session_id: "fixture-child".into(),
      kind: "explore".into(),
      description: "Read the fixture".into(),
      codex: None,
      execution_id: None,
    }]
  );
  let cancel = |child_session_id: &str| {
    request(
      target,
      Command::CancelSubagent {
        subagent_id: children[0].id.clone(),
        child_session_id: child_session_id.into(),
        execution_id: None,
      },
    )
  };
  assert_eq!(
    interactions
      .execute(cancel("previous-fixture-child"))
      .await
      .unwrap_err()
      .kind,
    ErrorKind::StaleTarget
  );
  let cancel = cancel(&children[0].session_id);
  for _ in 0..2 {
    assert!(matches!(
      interactions.execute(cancel.clone()).await.unwrap(),
      Reply::Acknowledged
    ));
  }
  assert!(
    matches!(interactions.execute(request(target, Command::ListSubagents)).await.unwrap(),
    Reply::Subagents(children) if children.is_empty())
  );
  let trace = std::fs::read_to_string(directory.path().join("methods.txt")).unwrap();
  assert_eq!(
    trace
      .lines()
      .filter(|method| *method == "_x.ai/subagent/cancel")
      .count(),
    1
  );
}

#[tokio::test]
async fn refuses_to_cancel_a_child_reported_under_a_different_parent() {
  let (adapter, directory) = launch("subagents-foreign").await;
  let created = adapter.create_session(None).await.unwrap();
  let cancel = request(
    &created.target,
    Command::CancelSubagent {
      subagent_id: "fixture-agent".into(),
      child_session_id: "fixture-child".into(),
      execution_id: None,
    },
  );
  assert_eq!(adapter.execute(cancel).await.unwrap_err().kind, ErrorKind::Unavailable);
  let trace = std::fs::read_to_string(directory.path().join("methods.txt")).unwrap();
  assert!(!trace.lines().any(|method| method == "_x.ai/subagent/cancel"));
}

#[tokio::test]
async fn updates_one_mcp_set_once_and_projects_catalog_without_native_configuration() {
  let (adapter, directory) = launch("mcp").await;
  let descriptor = adapter.descriptor();
  assert!(descriptor.capabilities.supports(Operation::ListMcpServers));
  assert!(descriptor.capabilities.supports(Operation::ReplaceMcpServers));
  let created = adapter.create_session(None).await.unwrap();
  let target = &created.target;
  let interactions = InteractionService::default();
  interactions.register(std::sync::Arc::new(adapter.clone())).unwrap();
  let replace = request(
    target,
    Command::ReplaceMcpServers {
      servers: vec![mcp_server()],
    },
  );
  for _ in 0..2 {
    assert!(matches!(
      interactions.execute(replace.clone()).await.unwrap(),
      Reply::Acknowledged
    ));
  }
  let reply = interactions
    .execute(request(target, Command::ListMcpServers))
    .await
    .unwrap();
  assert!(!serde_json::to_string(&reply).unwrap().contains("private-marker"));
  let Reply::McpServers(catalog) = reply else {
    panic!("Expected MCP catalog")
  };
  assert!(catalog.resolved);
  assert_eq!(
    catalog.servers,
    vec![McpServerStatus {
      name: "docs".into(),
      state: McpServerState::Ready,
      tools: vec![McpToolStatus {
        name: "echo".into(),
        enabled: true
      }],
    }]
  );
  interactions
    .execute(request(target, Command::ReplaceMcpServers { servers: Vec::new() }))
    .await
    .unwrap();
  assert!(
    matches!(interactions.execute(request(target, Command::ListMcpServers)).await.unwrap(),
    Reply::McpServers(catalog) if catalog.servers.is_empty())
  );
  let trace = std::fs::read_to_string(directory.path().join("methods.txt")).unwrap();
  assert_eq!(
    trace
      .lines()
      .filter(|method| *method == "_x.ai/session/update_mcp_servers")
      .count(),
    2
  );
}

#[tokio::test]
async fn rejects_stale_and_unnegotiated_mcp_targets_and_keeps_uncertain_mutations() {
  let (adapter, _directory) = launch("mcp-ambiguous").await;
  let created = adapter.create_session(None).await.unwrap();
  let mut stale = created.target.clone();
  stale.instance_id = uuid::Uuid::new_v4().to_string();
  assert_eq!(
    adapter
      .execute(request(&stale, Command::ListMcpServers))
      .await
      .unwrap_err()
      .kind,
    ErrorKind::StaleTarget
  );
  let target = &created.target;
  let sse = McpServer {
    name: "docs".into(),
    transport: McpTransport::Sse {
      url: "http://localhost/mcp".into(),
      headers: BTreeMap::new(),
    },
  };
  assert_eq!(
    adapter
      .execute(request(target, Command::ReplaceMcpServers { servers: vec![sse] }))
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Unsupported
  );
  assert_eq!(
    adapter
      .execute(request(
        target,
        Command::ReplaceMcpServers {
          servers: vec![mcp_server()]
        }
      ))
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Uncertain
  );
}

#[tokio::test]
async fn native_method_not_found_retires_the_mcp_capability() {
  let (adapter, directory) = launch("mcp-unsupported").await;
  let created = adapter.create_session(None).await.unwrap();
  for _ in 0..2 {
    assert_eq!(
      adapter
        .execute(request(&created.target, Command::ListMcpServers))
        .await
        .unwrap_err()
        .kind,
      ErrorKind::Unsupported
    );
  }
  assert!(!adapter.descriptor().capabilities.supports(Operation::ListMcpServers));
  let trace = std::fs::read_to_string(directory.path().join("methods.txt")).unwrap();
  assert_eq!(trace.lines().filter(|method| *method == "_x.ai/mcp/list").count(), 1);
}

#[tokio::test]
async fn refuses_to_change_mcp_servers_during_a_running_turn() {
  let (adapter, directory) = launch("mcp-running").await;
  let created = adapter.create_session(None).await.unwrap();
  let target = &created.target;
  let mut events = adapter.subscribe();
  let running = adapter.clone();
  let prompt = message(target, DeliveryMode::Prompt);
  let task = tokio::spawn(async move { running.execute(prompt).await });
  event(
    &mut events,
    |kind| matches!(kind, RuntimeEventKind::State(state) if state.status == ExecutionState::Running),
  )
  .await;
  assert_eq!(
    adapter
      .execute(request(
        target,
        Command::ReplaceMcpServers {
          servers: vec![mcp_server()]
        }
      ))
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Conflict,
  );
  adapter.execute(request(target, Command::CancelTurn)).await.unwrap();
  let _ = task.await.unwrap();
  let trace = std::fs::read_to_string(directory.path().join("methods.txt")).unwrap();
  assert!(!trace.lines().any(|method| method == "_x.ai/session/update_mcp_servers"));
}
async fn event(
  events: &mut broadcast::Receiver<RuntimeEvent>,
  predicate: impl Fn(&RuntimeEventKind) -> bool,
) -> RuntimeEvent {
  tokio::time::timeout(Duration::from_secs(5), async {
    loop {
      let event = events.recv().await.unwrap();
      if predicate(&event.kind) {
        return event;
      }
    }
  })
  .await
  .unwrap()
}
async fn idle(events: &mut broadcast::Receiver<RuntimeEvent>) {
  event(
    events,
    |kind| matches!(kind, RuntimeEventKind::State(state) if state.status == ExecutionState::Idle),
  )
  .await;
}

#[tokio::test]
async fn negotiates_caps_uses_exact_resume_and_only_cached_catalog_inspection() {
  let (adapter, _directory) = launch("basic").await;
  let descriptor = adapter.descriptor();
  assert!(descriptor.capabilities.image_input);
  assert!(!descriptor.capabilities.atomic_model_on_send);
  assert!(!descriptor.capabilities.supports(Operation::Queue));
  let global = SessionTarget {
    runtime_id: descriptor.runtime_id,
    instance_id: descriptor.instance_id,
    session_id: None,
  };
  assert_eq!(
    adapter
      .execute(request(&global, Command::Models))
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Unsupported
  );
  let created = adapter.resume_session("fixture-session").await.unwrap();
  assert_eq!(created.target.session_id.as_deref(), Some("fixture-session"));
  assert!(
    matches!(adapter.execute(request(&global,Command::Models)).await.unwrap(),Reply::Models(models) if models.len()==2 && models.iter().all(|model| !model.supports_images))
  );
  let mut events = adapter.subscribe();
  assert!(
    matches!(adapter.execute(message(&created.target,DeliveryMode::Prompt)).await.unwrap(),Reply::Admission(receipt) if receipt.disposition==InputDisposition::Accepted)
  );
  event(
    &mut events,
    |kind| matches!(kind,RuntimeEventKind::Native(value) if value["protocol"]=="acp"),
  )
  .await;
  idle(&mut events).await;
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn creation_model_is_applied_before_returning_and_delivery_modes_fail_before_prompt() {
  let (adapter, _directory) = launch("image").await;
  let created = adapter
    .create_session(Some(ModelIdentity {
      model_provider: None,
      model_id: "model-b".into(),
      display_name: None,
    }))
    .await
    .unwrap();
  assert!(
    matches!(adapter.execute(request(&created.target,Command::State)).await.unwrap(),Reply::State(state) if state.model.as_ref().unwrap().model_id=="model-b")
  );
  for delivery in [
    DeliveryMode::Start,
    DeliveryMode::Queue,
    DeliveryMode::Guide,
    DeliveryMode::Steer,
    DeliveryMode::StartOrSteer,
  ] {
    assert_eq!(
      adapter
        .execute(message(&created.target, delivery))
        .await
        .unwrap_err()
        .kind,
      ErrorKind::Unsupported
    );
  }
  let image = MessageInput {
    images: vec![ImageInput {
      mime_type: "image/png".into(),
      data: "aW1hZ2U=".into(),
    }],
    ..Default::default()
  };
  let mut events = adapter.subscribe();
  adapter
    .execute(request(
      &created.target,
      Command::Message {
        input: image,
        delivery: DeliveryMode::Prompt,
      },
    ))
    .await
    .unwrap();
  idle(&mut events).await;
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn permission_approves_only_original_envelope_and_retires_without_replaying() {
  let (adapter, _directory) = launch("permission").await;
  let target = adapter.create_session(None).await.unwrap().target;
  let mut events = adapter.subscribe();
  let sender = adapter.clone();
  let input = message(&target, DeliveryMode::Prompt);
  let send = tokio::spawn(async move { sender.execute(input).await });
  let pending = event(&mut events, |kind| {
    matches!(kind, RuntimeEventKind::InteractionRequested(_))
  })
  .await;
  let RuntimeEventKind::InteractionRequested(pending) = pending.kind else {
    unreachable!()
  };
  assert!(
    !send.is_finished(),
    "Agent activity and permission requests cannot prove admission"
  );
  assert_eq!(
    adapter
      .execute(message(&target, DeliveryMode::Prompt))
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Conflict
  );
  assert!(
    pending.native["details"]
      .as_str()
      .unwrap()
      .contains("write fixture.txt")
  );
  assert_eq!(
    pending.native["permission_decisions"],
    serde_json::json!(["allow_once", "deny"])
  );
  assert_eq!(
    adapter
      .execute(request(
        &target,
        Command::Respond {
          interaction_id: pending.interaction_id.clone(),
          response: InteractionResponse::Permission {
            decision: PermissionDecision::AllowAlways
          }
        }
      ))
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Unsupported
  );
  adapter
    .execute(request(
      &target,
      Command::Respond {
        interaction_id: pending.interaction_id.clone(),
        response: InteractionResponse::Permission {
          decision: PermissionDecision::AllowOnce,
        },
      },
    ))
    .await
    .unwrap();
  send.await.unwrap().unwrap();
  idle(&mut events).await;
  assert!(
    matches!(adapter.execute(request(&target,Command::PendingInteractions)).await.unwrap(),Reply::Interactions(pending) if pending.is_empty())
  );
  assert!(
    adapter
      .execute(request(
        &target,
        Command::Respond {
          interaction_id: pending.interaction_id,
          response: InteractionResponse::Reject
        }
      ))
      .await
      .is_err()
  );
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn stop_cancels_pending_permission_and_waits_for_native_terminal_state() {
  let (adapter, _directory) = launch("cancel").await;
  let target = adapter.create_session(None).await.unwrap().target;
  let mut events = adapter.subscribe();
  let sender = adapter.clone();
  let input = message(&target, DeliveryMode::Prompt);
  let send = tokio::spawn(async move { sender.execute(input).await });
  event(&mut events, |kind| {
    matches!(kind, RuntimeEventKind::InteractionRequested(_))
  })
  .await;
  assert!(
    !send.is_finished(),
    "Permission request cannot complete prompt admission"
  );
  adapter.execute(request(&target, Command::CancelTurn)).await.unwrap();
  send.await.unwrap().unwrap();
  event(
    &mut events,
    |kind| matches!(kind,RuntimeEventKind::Native(value) if value["stop_reason"]=="cancelled"),
  )
  .await;
  idle(&mut events).await;
  assert!(
    matches!(adapter.execute(request(&target,Command::PendingInteractions)).await.unwrap(),Reply::Interactions(pending) if pending.is_empty())
  );
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn stop_on_first_running_is_ordered_after_prompt_dispatch() {
  let (adapter, _directory) = launch("stop-order").await;
  let target = adapter.create_session(None).await.unwrap().target;
  let mut events = adapter.subscribe();
  let sender = adapter.clone();
  let input = message(&target, DeliveryMode::Prompt);
  let send = tokio::spawn(async move { sender.execute(input).await });
  event(
    &mut events,
    |kind| matches!(kind,RuntimeEventKind::State(state) if state.status==ExecutionState::Running),
  )
  .await;
  adapter.execute(request(&target, Command::CancelTurn)).await.unwrap();
  send.await.unwrap().unwrap();
  event(
    &mut events,
    |kind| matches!(kind,RuntimeEventKind::Native(value) if value["stop_reason"]=="cancelled"),
  )
  .await;
  idle(&mut events).await;
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn unsupported_reverse_requests_are_answered_promptly() {
  for scenario in ["unknown"] {
    let (adapter, _directory) = launch(scenario).await;
    let target = adapter.create_session(None).await.unwrap().target;
    let mut events = adapter.subscribe();
    adapter.execute(message(&target, DeliveryMode::Prompt)).await.unwrap();
    idle(&mut events).await;
    assert!(
      matches!(adapter.execute(request(&target,Command::PendingInteractions)).await.unwrap(),Reply::Interactions(pending) if pending.is_empty())
    );
    adapter.close().await.unwrap();
  }
}

#[tokio::test]
async fn zero_output_refusal_has_terminal_event_and_disconnect_never_fakes_admission() {
  let (adapter, _directory) = launch("zero").await;
  let target = adapter.create_session(None).await.unwrap().target;
  let mut events = adapter.subscribe();
  adapter.execute(message(&target, DeliveryMode::Prompt)).await.unwrap();
  event(
    &mut events,
    |kind| matches!(kind,RuntimeEventKind::Native(value) if value["stop_reason"]=="refusal"),
  )
  .await;
  idle(&mut events).await;
  adapter.close().await.unwrap();
  let (adapter, _directory) = launch("lost").await;
  let target = adapter.create_session(None).await.unwrap().target;
  assert_eq!(
    adapter
      .execute(message(&target, DeliveryMode::Prompt))
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Uncertain
  );
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn standard_configuration_supports_flat_grouped_and_opaque_selectors() {
  for scenario in ["grouped-model", "prefer-standard"] {
    let (adapter, directory) = launch(scenario).await;
    let target = adapter
      .create_session(Some(ModelIdentity {
        model_provider: None,
        model_id: "model-b".into(),
        display_name: None,
      }))
      .await
      .unwrap()
      .target;
    assert!(
      matches!(adapter.execute(request(&target,Command::State)).await.unwrap(),Reply::State(state) if state.model.as_ref().unwrap().model_id=="model-b")
    );
    let Reply::Admission(receipt) = adapter.execute(message(&target, DeliveryMode::Prompt)).await.unwrap() else {
      panic!("native admission required")
    };
    assert!(receipt.native_id.is_none());
    adapter.close().await.unwrap();
    let trace = std::fs::read_to_string(directory.path().join("methods.txt")).unwrap();
    assert!(trace.lines().any(|method| method == "session/set_config_option"));
    assert!(!trace.lines().any(|method| method == "session/set_model"));
  }
}

#[tokio::test]
async fn standard_setter_requires_full_confirmed_state_and_never_retries_the_legacy_setter() {
  for scenario in ["incomplete-config-result", "wrong-config-result"] {
    let (adapter, directory) = launch(scenario).await;
    let error = adapter
      .create_session(Some(ModelIdentity {
        model_provider: None,
        model_id: "model-b".into(),
        display_name: None,
      }))
      .await
      .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Uncertain);
    adapter.close().await.unwrap();
    let trace = std::fs::read_to_string(directory.path().join("methods.txt")).unwrap();
    assert_eq!(trace.lines().filter(|method| *method == "session/new").count(), 1);
    assert_eq!(
      trace
        .lines()
        .filter(|method| *method == "session/set_config_option")
        .count(),
      1
    );
    assert!(!trace.lines().any(|method| method == "session/set_model"));
  }
}

#[tokio::test]
async fn standard_model_updates_use_semantic_category_and_an_opaque_selector_id() {
  let (adapter, _directory) = launch("config-update").await;
  let target = adapter.create_session(None).await.unwrap().target;
  adapter.execute(message(&target, DeliveryMode::Prompt)).await.unwrap();
  assert!(
    matches!(adapter.execute(request(&target,Command::State)).await.unwrap(),Reply::State(state) if state.model.as_ref().unwrap().model_id=="model-b")
  );
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn resume_never_falls_back_to_restore_capable_load_or_binds_a_different_id() {
  for scenario in ["no-resume", "wrong-resume", "wrong-resume-meta"] {
    let (adapter, directory) = launch(scenario).await;
    let error = adapter.resume_session("fixture-session").await.unwrap_err();
    assert_eq!(
      error.kind,
      if scenario == "no-resume" {
        ErrorKind::Unsupported
      } else {
        ErrorKind::Uncertain
      }
    );
    adapter.close().await.unwrap();
    let trace = std::fs::read_to_string(directory.path().join("methods.txt")).unwrap();
    assert!(
      !trace
        .lines()
        .any(|method| method == "session/load" || method == "session/new")
    );
  }
}

#[tokio::test]
async fn malformed_native_rejection_does_not_pretend_the_prompt_was_definitely_unsent() {
  let (adapter, _directory) = launch("malformed-reject").await;
  let target = adapter.create_session(None).await.unwrap().target;
  assert_eq!(
    adapter
      .execute(message(&target, DeliveryMode::Prompt))
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Uncertain
  );
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn permissions_require_operation_preview_and_never_select_enable_always_approve() {
  for scenario in ["missing-preview", "broad-option"] {
    let (adapter, _directory) = launch(scenario).await;
    let target = adapter.create_session(None).await.unwrap().target;
    let mut events = adapter.subscribe();
    let sender = adapter.clone();
    let input = message(&target, DeliveryMode::Prompt);
    let send = tokio::spawn(async move { sender.execute(input).await });
    let event = event(&mut events, |kind| {
      matches!(kind, RuntimeEventKind::InteractionRequested(_))
    })
    .await;
    let RuntimeEventKind::InteractionRequested(pending) = event.kind else {
      unreachable!()
    };
    let response = if scenario == "missing-preview" {
      assert_eq!(pending.native["permission_decisions"], serde_json::json!(["deny"]));
      assert_eq!(
        adapter
          .execute(request(
            &target,
            Command::Respond {
              interaction_id: pending.interaction_id.clone(),
              response: InteractionResponse::Permission {
                decision: PermissionDecision::AllowOnce
              },
            }
          ))
          .await
          .unwrap_err()
          .kind,
        ErrorKind::InvalidRequest
      );
      PermissionDecision::Deny
    } else {
      assert_eq!(
        pending.native["permission_decisions"],
        serde_json::json!(["allow_once", "deny"])
      );
      PermissionDecision::AllowOnce
    };
    adapter
      .execute(request(
        &target,
        Command::Respond {
          interaction_id: pending.interaction_id,
          response: InteractionResponse::Permission { decision: response },
        },
      ))
      .await
      .unwrap();
    send.await.unwrap().unwrap();
    adapter.close().await.unwrap();
  }
}

/// Opt-in handshake/authentication-failure check; does not log in or submit a prompt.
#[tokio::test]
#[ignore = "requires an explicitly supplied Grok executable; uses a disposable anonymous config"]
async fn real_anonymous_handshake_and_authentication_failure() {
  let executable = std::env::var_os("TOKN_GROK_ACP_EXECUTABLE").expect("explicit Grok executable required");
  let arguments: Vec<String> =
    serde_json::from_str(&std::env::var("TOKN_GROK_ACP_ARGUMENTS").unwrap_or_else(|_| "[]".into())).unwrap();
  let directory = tempfile::tempdir().unwrap();
  let home = directory.path().join("home");
  let config = directory.path().join("config");
  let project = directory.path().join("project");
  for path in [&home, &config, &project] {
    std::fs::create_dir(path).unwrap();
  }
  let mut environment: BTreeMap<String, String> = std::env::vars()
    .filter(|(name, _)| name.starts_with("GROK") || name.starts_with("XAI"))
    .map(|(name, _)| (name, String::new()))
    .collect();
  for name in ["HOME", "USERPROFILE"] {
    environment.insert(name.into(), home.to_string_lossy().into_owned());
  }
  environment.insert("GROK_HOME".into(), config.to_string_lossy().into_owned());
  environment.insert("XAI_API_KEY".into(), String::new());
  let adapter = GrokAdapter::launch(LaunchOptions {
    runtime_id: "anonymous-smoke".into(),
    executable: executable.into(),
    arguments,
    directory: project,
    environment,
  })
  .await
  .unwrap();
  assert!(adapter.descriptor().capabilities.supports(Operation::Message));
  let error = adapter.create_session(None).await.unwrap_err();
  assert_eq!(error.kind, ErrorKind::Rejected);
  assert!(error.message.contains("authentication"));
  adapter.close().await.unwrap();
}
