use super::{configure, foreground_count, is_foreground, wait_for_tools, wait_idle};
use serde_json::{Value, json};
use std::{
  env, fs,
  path::{Path, PathBuf},
  time::Duration,
};
use tokn_interaction_tests::{ModelServer, ModelStep, TestResult};
use tokn_session_sdk::{
  Client, Error, InputDeliveryStatus, InteractionKind, InteractionResponse, McpFormFieldKind, McpFormResponse,
  McpFormValue, McpServer, McpTransport, Message, PendingInteraction, PendingRequest, PermissionDecision, Provider,
  ResponseReceipt, Session, Uuid,
};

const PROFILE: &str = "Offline ZCode MCP forms";
const SERVER: &str = "fixture_forms";
const TOOL: &str = "mcp__fixture_forms__collect_form";
const BOOT: &str = "Initialize the local form fixture.";
const SIBLING_BOOT: &str = "Initialize the unrelated sibling session.";
const ACCEPT: &str = "Request the accepted synthetic settings form.";
const DECLINE: &str = "Request the declined synthetic settings form.";
const CANCEL: &str = "Request an explicitly cancelled synthetic settings form.";
const STOP: &str = "Open a form whose tool-reading turn will be stopped.";

#[tokio::test]
#[ignore = "requires pinned ZCode CLI 0.18.0 in the network-disabled SDK Docker runner"]
async fn sdk_answers_zcode_mcp_forms_in_the_exact_session() -> TestResult {
  let root = PathBuf::from(env::var("TOKN_SDK_TEST_ROOT")?);
  let cli = PathBuf::from(env::var("TOKN_SDK_TEST_CLI")?);
  let project_dir = root.join("zcode-mcp-form");
  fs::create_dir(&project_dir)?;
  let model = ModelServer::start_with_request_override(
    vec![
      ModelStep::text("The form fixture is ready."),
      ModelStep::text("The sibling fixture is ready."),
      ModelStep::tool_call(TOOL, json!({"scenario": "accept"})),
      ModelStep::text("The accepted form is complete."),
      ModelStep::tool_call(TOOL, json!({"scenario": "decline"})),
      ModelStep::text("The declined form is complete."),
      ModelStep::tool_call(TOOL, json!({"scenario": "cancel"})),
      ModelStep::text("The cancelled form is complete."),
      ModelStep::tool_call(TOOL, json!({"scenario": "stop"})),
    ],
    |request| (!is_foreground(request)).then(|| ModelStep::text("ZCode fixture")),
  )
  .await?;
  let mut profile = configure(&root, &project_dir, &model)?;
  profile.name = PROFILE.into();
  let config_path = PathBuf::from(env::var("HOME")?).join(".zcode/cli/config.json");
  let mut config: Value = serde_json::from_slice(&fs::read(&config_path)?)?;
  config["features"]["mcp"] = json!(true);
  config["permission"] = json!({
    "mode": "build", "allowedTools": [], "disallowedTools": [], "autoApproveHighRisk": false
  });
  let initial_config = serde_json::to_vec(&config)?;
  fs::write(&config_path, &initial_config)?;
  let (server, trace) = form_fixture(&root)?;

  assert!(Client::connect().await?.is_none());
  let client = Client::connect_or_start(&cli).await?;
  let project = client.register_project(&project_dir).await?;
  let profiles = client
    .save_runtime_profile(client.runtime_profiles().await?.revision, profile)
    .await?;
  let profile = profiles
    .profiles
    .iter()
    .find(|profile| profile.name == PROFILE)
    .ok_or("Missing ZCode MCP forms profile")?;
  let draft = client
    .prepare_session_using(
      &project,
      Provider::ZCode,
      Some(&profile.profile_id),
      Uuid::new_v4(),
      BOOT,
    )
    .await?
    .with_initial_mcp_servers(vec![server])?;
  let session = client.create_session(&draft).await?;
  wait_for_tools(&session, &model, 1, BOOT).await?;
  wait_idle(&session).await?;
  let opened = session.attach().await?;
  let sibling_draft = client
    .prepare_session_using(
      &project,
      Provider::ZCode,
      Some(&profile.profile_id),
      Uuid::new_v4(),
      SIBLING_BOOT,
    )
    .await?;
  let sibling = client.create_session(&sibling_draft).await?;
  assert!(!wait_for_tools(&sibling, &model, 2, SIBLING_BOOT).await?.contains(TOOL));
  wait_idle(&sibling).await?;
  let sibling_live = sibling.attach().await?;
  assert_ne!(opened.session_key, sibling_live.session_key);
  assert_eq!(opened.instance_id, sibling_live.instance_id);
  wait_trace(&trace, "catalog", None).await?;
  assert_eq!(wait_trace(&trace, "initialize", None).await?["form"], true);

  let accepted_form = open_form(&session, &model, &trace, 3, ACCEPT).await?;
  let form = accepted_form.mcp_form().ok_or("Missing typed ZCode MCP form")?;
  assert_eq!(form.server_name, SERVER);
  assert_eq!(form.message, "Choose synthetic preview settings (accept).");
  assert_eq!(form.fields.len(), 4);
  for (name, required) in [("enabled", true), ("color", true), ("count", true), ("note", false)] {
    let field = form
      .fields
      .iter()
      .find(|field| field.name == name)
      .ok_or_else(|| format!("Missing typed ZCode MCP field {name}"))?;
    assert_eq!(field.required, required);
    match (&field.kind, name) {
      (McpFormFieldKind::Boolean, "enabled") => {
        assert_eq!(field.title.as_deref(), Some("Enable preview"));
      }
      (McpFormFieldKind::Choice { options }, "color") => {
        let choices: Vec<_> = options
          .iter()
          .map(|choice| (choice.value.as_str(), choice.label.as_str()))
          .collect();
        assert_eq!(choices, [("navy", "Night"), ("mint", "Leaf")]);
      }
      (McpFormFieldKind::Integer { minimum, maximum }, "count") => {
        assert_eq!((*minimum, *maximum), (Some(1.0), Some(8.0)));
      }
      (McpFormFieldKind::String { .. }, "note") => {
        assert_eq!(
          field.default.as_ref(),
          Some(&McpFormValue::String("client suggested default".into()))
        );
      }
      _ => panic!("Wrong typed ZCode MCP field {field:?}"),
    }
  }
  let accept_id = Uuid::new_v4();
  let accept = InteractionResponse::McpForm {
    response: McpFormResponse::Accept {
      values: [
        ("enabled".into(), McpFormValue::Boolean(true)),
        ("color".into(), McpFormValue::String("mint".into())),
        ("count".into(), McpFormValue::Integer(4)),
      ]
      .into(),
    },
  };
  assert!(sibling.pending_interactions().await?.is_empty());
  assert!(matches!(
    sibling.respond(&accepted_form, accept_id, accept.clone()).await,
    Err(Error::InvalidRequest(_))
  ));
  let invalid = InteractionResponse::McpForm {
    response: McpFormResponse::Accept {
      values: Default::default(),
    },
  };
  assert_eq!(
    native_status(session.respond(&accepted_form, Uuid::new_v4(), invalid).await?)?,
    InputDeliveryStatus::NotSent
  );
  assert_eq!(
    foreground_count(&model),
    3,
    "The model continued without a valid form answer"
  );
  assert!(read_trace(&trace)?.iter().all(|entry| entry["event"] != "form_result"));
  // The pinned app-server reannounces unanswered forms after one second.
  // The original SDK handle must still route to the one observed form.
  tokio::time::sleep(Duration::from_millis(1200)).await;
  let reannounced = session.pending_interactions().await?;
  assert_eq!(reannounced.len(), 1, "Unexpected pending form roster: {reannounced:?}");
  assert_eq!(reannounced[0].mcp_form(), Some(form));
  assert_admitted(session.respond(&accepted_form, accept_id, accept.clone()).await?)?;
  assert_form_result(
    &trace,
    &model,
    "accept",
    json!({"action":"accept","content":{"enabled":true,"color":"mint","count":4}}),
    4,
    &session,
  )
  .await?;

  // Recover the exact receipt through a newly connected client. A replay
  // of the retained request is safe after the form has been retired.
  let reconnect = Client::connect()
    .await?
    .ok_or("The private daemon unexpectedly stopped")?;
  let session = reconnect.session_by_key(opened.session_key.clone());
  assert_eq!(
    session
      .interaction_receipt(&accepted_form, accept_id, &accept)
      .await?
      .status,
    InputDeliveryStatus::Accepted
  );
  assert_eq!(
    native_status(session.respond(&accepted_form, accept_id, accept.clone()).await?)?,
    InputDeliveryStatus::Accepted
  );
  assert!(session.pending_interactions().await?.is_empty());
  let declined_form = open_form(&session, &model, &trace, 5, DECLINE).await?;
  assert_eq!(
    native_status(session.respond(&accepted_form, Uuid::new_v4(), accept.clone()).await?)?,
    InputDeliveryStatus::NotSent,
    "An answer for a retired form targeted the next turn"
  );
  assert_eq!(
    foreground_count(&model),
    5,
    "The model continued before the form was declined"
  );
  let decline = InteractionResponse::McpForm {
    response: McpFormResponse::Decline,
  };
  assert_admitted(session.respond(&declined_form, Uuid::new_v4(), decline).await?)?;
  assert_form_result(&trace, &model, "decline", json!({"action":"decline"}), 6, &session).await?;

  let cancelled_form = open_form(&session, &model, &trace, 7, CANCEL).await?;
  let cancel = InteractionResponse::McpForm {
    response: McpFormResponse::Cancel,
  };
  assert_admitted(session.respond(&cancelled_form, Uuid::new_v4(), cancel).await?)?;
  assert_form_result(&trace, &model, "cancel", json!({"action":"cancel"}), 8, &session).await?;

  let stopped_form = open_form(&session, &model, &trace, 9, STOP).await?;
  assert_eq!(
    session
      .cancel_turn(Uuid::new_v4(), &session.control_status().await?)
      .await?
      .status,
    InputDeliveryStatus::Accepted
  );
  // A pinned native probe observed form callbacks reannounced with new
  // envelopes after stop. Leave time for the 1s and 2s reannouncement timers.
  tokio::time::sleep(Duration::from_millis(3200)).await;
  assert_eq!(session.control_status().await?.is_running, Some(false));
  assert!(session.pending_interactions().await?.is_empty());
  assert_eq!(
    native_status(session.respond(&stopped_form, Uuid::new_v4(), accept).await?)?,
    InputDeliveryStatus::NotSent
  );
  assert_eq!(foreground_count(&model), 9, "A stopped form continued its model turn");
  let trace_entries = read_trace(&trace)?;
  assert!(!trace_entries.iter().any(|entry| {
    entry["event"] == "form_result" && entry["scenario"] == "stop" && entry["result"]["action"] == "accept"
  }));
  let tool_calls: Vec<_> = trace_entries
    .iter()
    .filter(|entry| entry["event"] == "tool_started")
    .map(|entry| &entry["scenario"])
    .collect();
  assert_eq!(
    tool_calls,
    [&json!("accept"), &json!("decline"), &json!("cancel"), &json!("stop")]
  );
  assert!(session.pending_interactions().await?.is_empty());
  assert_eq!(session.attach().await?.instance_id, opened.instance_id);
  assert_eq!(fs::read(config_path)?, initial_config);
  client.shutdown().await?;
  assert!(Client::connect().await?.is_none());
  Ok(())
}

fn form_fixture(root: &Path) -> TestResult<(McpServer, PathBuf)> {
  let trace = root.join("mcp-form.jsonl");
  let script = root.join("mcp-form-fixture.mjs");
  fs::write(&script, include_str!("mcp_form_fixture.mjs"))?;
  fs::write(&trace, [])?;
  let server = McpServer {
    name: SERVER.into(),
    transport: McpTransport::Stdio {
      command: PathBuf::from(env::var("TOKN_SDK_TEST_ZCODE_NODE")?),
      args: vec![
        script.to_string_lossy().into_owned(),
        trace.to_string_lossy().into_owned(),
      ],
      env: Default::default(),
    },
  };
  Ok((server, trace))
}

async fn open_form(
  session: &Session,
  model: &ModelServer,
  trace: &Path,
  phase: usize,
  prompt: &str,
) -> TestResult<PendingInteraction> {
  let previous = read_trace(trace)?
    .iter()
    .filter(|entry| entry["event"] == "tool_started")
    .count();
  let sent = session.send(&Message::new(Uuid::new_v4(), prompt)).await?;
  assert!(matches!(
    sent.status,
    InputDeliveryStatus::Pending | InputDeliveryStatus::Accepted
  ));
  assert!(wait_for_tools(session, model, phase, prompt).await?.contains(TOOL));
  let permission = wait_interaction(session, InteractionKind::Permission).await?;
  let PendingRequest::Native(request) = &permission.request else {
    return Err("Expected an independent native MCP tool permission".into());
  };
  assert!(request.title.contains(TOOL), "{request:?}");
  assert!(request.permission_decisions.contains(&PermissionDecision::AllowOnce));
  assert!(permission.mcp_form().is_none());
  assert_eq!(
    read_trace(trace)?
      .iter()
      .filter(|entry| entry["event"] == "tool_started")
      .count(),
    previous,
    "The MCP tool ran before one-time approval"
  );
  let approve = InteractionResponse::Permission {
    decision: PermissionDecision::AllowOnce,
  };
  assert_admitted(session.respond(&permission, Uuid::new_v4(), approve).await?)?;
  let form = wait_interaction(session, InteractionKind::McpForm).await?;
  let PendingRequest::Native(typed) = &form.request else {
    return Err("Expected a native MCP form after tool approval".into());
  };
  assert_ne!(request.interaction_id, typed.interaction_id);
  assert!(typed.permission_decisions.is_empty());
  assert!(typed.questions.is_empty());
  Ok(form)
}

async fn wait_interaction(session: &Session, kind: InteractionKind) -> TestResult<PendingInteraction> {
  tokio::time::timeout(Duration::from_secs(20), async {
    loop {
      if let Some(interaction) = session
        .pending_interactions()
        .await?
        .into_iter()
        .find(|pending| matches!(&pending.request, PendingRequest::Native(native) if native.kind == kind))
      {
        return Ok(interaction);
      }
      tokio::time::sleep(Duration::from_millis(50)).await;
    }
  })
  .await
  .map_err(|_| format!("Missing ZCode {kind:?}"))?
}

fn native_status(receipt: ResponseReceipt) -> TestResult<InputDeliveryStatus> {
  match receipt {
    ResponseReceipt::Native(receipt) => Ok(receipt.status),
    _ => Err("Expected an exact native ZCode response receipt".into()),
  }
}

fn assert_admitted(receipt: ResponseReceipt) -> TestResult {
  assert!(matches!(
    native_status(receipt)?,
    InputDeliveryStatus::Accepted | InputDeliveryStatus::Pending
  ));
  Ok(())
}

async fn assert_form_result(
  trace: &Path,
  model: &ModelServer,
  scenario: &str,
  expected: Value,
  expected_requests: usize,
  session: &Session,
) -> TestResult {
  let result = wait_trace(trace, "form_result", Some(scenario)).await?;
  assert!(result.get("error").is_none(), "{result}");
  assert_eq!(result["result"], expected);
  wait_idle(session).await?;
  let marker = format!("FIXTURE_FORM_{}", scenario.to_uppercase());
  let requests: Vec<_> = model.requests().into_iter().filter(is_foreground).collect();
  assert_eq!(requests.len(), expected_requests);
  let continuation = requests.last().ok_or("Missing local model continuation")?;
  assert!(
    continuation["messages"].to_string().contains(&marker),
    "The native form outcome did not reach the local model: {continuation}"
  );
  Ok(())
}

fn read_trace(trace: &Path) -> TestResult<Vec<Value>> {
  // Ignore any incomplete final line while the tool process appends.
  let content = fs::read_to_string(trace)?;
  content
    .rsplit_once('\n')
    .map_or("", |(complete, _)| complete)
    .lines()
    .map(|line| Ok(serde_json::from_str(line)?))
    .collect()
}

async fn wait_trace(path: &Path, event: &str, scenario: Option<&str>) -> TestResult<Value> {
  tokio::time::timeout(Duration::from_secs(20), async {
    loop {
      if let Some(entry) = read_trace(path)?
        .into_iter()
        .find(|entry| entry["event"] == event && scenario.is_none_or(|scenario| entry["scenario"] == scenario))
      {
        return Ok(entry);
      }
      tokio::time::sleep(Duration::from_millis(50)).await;
    }
  })
  .await
  .map_err(|_| format!("Missing ZCode MCP fixture event {event} ({scenario:?})"))?
}
