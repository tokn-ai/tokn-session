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
  collections::{BTreeMap, BTreeSet},
  sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
  },
};
use tokn_session_sdk::{
  AgentRuntime, Error, ErrorKind, McpServer, McpServerState,
  McpServerState::{Disabled, Ready, Unavailable},
  Project, RuntimeMode, RuntimeProfileInput,
  opencode::{Extensions, PermissionEffect, SubagentDefinition, ToolPolicy},
};

#[path = "session_denials.rs"]
mod session_denials;

const SUBAGENT_DESCRIPTION: &str = "SDK-specific explore agent for the isolated document";
const SUBAGENT_PROMPT: &str = "When exploring, use the SDK fixture's custom instructions.";
const SUBAGENT_TASK: &str = "Reply with the local fixture result.";
const SUBAGENT_REPLY: &str = "Isolated explore subagent completed.";
const DOCUMENT: &str = "The SDK replacement fetched this fixture document.";
const PREVIEW_DOCUMENT: &str = "The sibling MCP action returned this fixture preview.";
const STOCK_DOCUMENT: &str = "The restored OpenCode webfetch reached this fixture document.";
const MCP_TOOL: &str = "sdk_fetch_fetch_document";
const BASE_MCP_TOOL: &str = "sdk_fetch_fetch_original_document";
const SIBLING_TOOL: &str = "sdk_fetch_preview_document";
const CALLER_TOKEN: &str = "sdk-local-caller-token";
const BASE_DESCRIPTION: &str = "Private profile's original explore agent";
const TEMPORARY_DESCRIPTION: &str = "Temporary SDK-only audit agent";
const BASE_PROMPT: &str = "Read the document with the saved profile's original MCP tool.";
const LIVE_PROMPT: &str = "Inspect tools while the original runtime remains connected.";
const RESTORED_PROMPT: &str = "Read the document with the restored profile's original MCP tool.";
const OVERLAY_PROMPT: &str = "Start by reading the known document with the SDK replacement.";
const SIBLING_PROMPT: &str = "Attempt the ungranted action from the replacement MCP server.";
const WEBFETCH_PROMPT: &str = "Attempt the stock webfetch tool in the primary fixture.";
const WEBSEARCH_PROMPT: &str = "Attempt the stock websearch tool in the primary fixture.";
const CHILD_PROMPT: &str = "Start the configured explore subagent.";
const RESTORED_FETCH_PROMPT: &str = "Read the loopback document with the restored stock webfetch.";
const BASE_MCP: [(&str, McpServerState); 3] = [("caller", Ready), ("caller_disabled", Disabled), ("sdk_fetch", Ready)];
const OVERLAY_MCP: [(&str, McpServerState); 5] = [
  ("caller", Ready),
  ("caller_disabled", Disabled),
  ("sdk_fetch", Ready),
  ("sdk_temporary", Ready),
  ("sdk_unavailable", Unavailable),
];

#[tokio::test]
#[ignore = "run the isolated native provider with scripts/test-sdk-docker.sh"]
async fn sdk_applies_opencode_extensions_to_a_managed_runtime() -> TestResult {
  let root = PathBuf::from(std::env::var_os("TOKN_SDK_TEST_ROOT").ok_or("Run scripts/test-sdk-docker.sh")?);
  let cli = PathBuf::from(std::env::var_os("TOKN_SDK_TEST_CLI").ok_or("Run scripts/test-sdk-docker.sh")?);
  let executable = std::env::var("TOKN_SESSION_OPENCODE_EXECUTABLE")?;
  let project_dir = root.join("extensions");
  std::fs::create_dir(&project_dir)?;

  let document = DocumentFixture::start().await?;
  let model = fixture_model(&document).await?;
  // The prior configuration allows both native web tools globally and for
  // explore. Only the original MCP action is allowed before the SDK overlay.
  configure(
    &root,
    &model,
    json!({"*": "deny", (BASE_MCP_TOOL): "allow", "sdk_temporary_*": "allow", "caller_*": "allow",
      "subagent": "allow", "task": "allow", "webfetch": "allow", "websearch": "allow"}),
  )?;
  let config_path = root.join("opencode.json");
  let mut base: Value = serde_json::from_slice(&std::fs::read(&config_path)?)?;
  base["agent"] = json!({"explore": {
    "mode": "subagent", "description": "Prior explore",
    "permission": {"webfetch": "allow", "websearch": "allow"}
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
  check_pre_prompt_mcp(&client, &original, &model, &BASE_MCP).await?;
  assert!(document.activity("base").requests() > 0);
  assert_eq!(document.activity("base").calls(), 0);
  assert_eq!(document.activity("unused").requests(), 0);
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
      McpServer::http("sdk_unavailable", document.mcp_url("failed")),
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
  let policy = ToolPolicy {
    deny_native_web_search: true,
    mcp_permissions: BTreeMap::from([(
      "sdk_fetch".into(),
      BTreeMap::from([("fetch_document".into(), PermissionEffect::Ask)]),
    )]),
  };
  let empty = Extensions::default();
  let empty_policy = ToolPolicy::default();
  assert_eq!(
    check_saved_overlay(&client, profile_id, &empty, &empty_policy, true).await?,
    saved.revision
  );
  assert_eq!(
    check_saved_overlay(&client, profile_id, &extensions, &policy, false).await?,
    saved.revision
  );
  assert!(
    client
      .set_opencode_extensions_with_tool_policy(revision, profile_id, &extensions, &policy)
      .await
      .is_err()
  );
  // Discard the write response and recover the persisted intent from a new SDK client.
  drop(
    client
      .set_opencode_extensions_with_tool_policy(saved.revision, profile_id, &extensions, &policy)
      .await?,
  );
  drop(original_session);
  drop(client);
  let client = Client::connect()
    .await?
    .ok_or("OpenCode profile daemon did not survive reconnect")?;
  let updated_revision = check_saved_overlay(&client, profile_id, &extensions, &policy, true).await?;
  assert_eq!(updated_revision, saved.revision + 1);
  let changed = Extensions {
    mcp_servers: extensions.mcp_servers.clone(),
    subagents: extensions.subagents.clone(),
    deny_native_web_fetch: false,
  };
  assert_eq!(
    check_saved_overlay(&client, profile_id, &changed, &policy, false).await?,
    updated_revision
  );
  assert_eq!(
    check_saved_overlay(&client, profile_id, &extensions, &empty_policy, false).await?,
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
  check_runtime_mcp(&client, &original, &model, &BASE_MCP).await?;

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
  assert_stale_mcp_runtime(&client, &original).await?;
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  let base_requests = document.activity("base").requests();
  let updated_runtime = client
    .start_runtime(Uuid::new_v4(), profile_id, updated.revision)
    .await?;
  assert_eq!(original.runtime_id, updated_runtime.runtime_id);
  assert_ne!(original.instance_id, updated_runtime.instance_id);
  assert_stale_mcp_runtime(&client, &original).await?;
  check_pre_prompt_mcp(&client, &updated_runtime, &model, &OVERLAY_MCP).await?;
  assert!(document.activity("overlay").requests() > 0);
  assert!(document.activity("temporary").requests() > 0);
  assert!(document.activity("failed").requests() > 0);
  assert_eq!(document.activity("overlay").calls(), 0);
  assert_eq!(document.state.reads.load(Ordering::SeqCst), 1);
  let request_count = model.requests().len();
  let session = launch_session(&client, &project, &updated_runtime, OVERLAY_PROMPT).await?;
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
      .set_opencode_extensions_with_tool_policy(updated.revision, profile_id, &empty, &empty_policy)
      .await?,
  );
  drop(session);
  drop(client);
  let client = Client::connect()
    .await?
    .ok_or("OpenCode profile daemon did not survive clearing the overlay")?;
  let cleared_revision = check_saved_overlay(&client, profile_id, &empty, &empty_policy, true).await?;
  assert_eq!(cleared_revision, updated.revision + 1);
  assert_eq!(
    check_saved_overlay(&client, profile_id, &extensions, &policy, false).await?,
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
  let failed_requests = document.activity("failed").requests();
  let restored = client
    .start_runtime(Uuid::new_v4(), profile_id, cleared.revision)
    .await?;
  assert_eq!(restored.runtime_id, updated_runtime.runtime_id);
  assert_ne!(restored.instance_id, updated_runtime.instance_id);
  assert_stale_mcp_runtime(&client, &updated_runtime).await?;
  check_pre_prompt_mcp(&client, &restored, &model, &BASE_MCP).await?;
  assert_eq!(document.activity("base").calls(), 1);
  let request_count = model.requests().len();
  let restored_session = launch_session(&client, &project, &restored, RESTORED_PROMPT).await?;
  check_original_config(&restored_session, &model, RESTORED_PROMPT, request_count, true).await?;
  let result = probe_tool(&restored_session, &model, RESTORED_FETCH_PROMPT, "webfetch").await?;
  assert!(
    result.contains(STOCK_DOCUMENT),
    "Restored webfetch did not return the local document: {result}"
  );
  assert_eq!(document.state.stock_reads.load(Ordering::SeqCst), 1);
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
  assert_eq!(document.activity("failed").requests(), failed_requests);
  assert_eq!(
    document.activity("unused").requests(),
    0,
    "a superseded, disabled, or policy-denied MCP endpoint was contacted"
  );
  client.shutdown().await?;
  Ok(())
}

async fn check_pre_prompt_mcp(
  client: &Client,
  runtime: &AgentRuntime,
  model: &ModelServer,
  expected: &[(&str, McpServerState)],
) -> TestResult {
  check_runtime_mcp(client, runtime, model, expected).await?;
  let inventory = client.runtime_inventory().await?;
  let [observed] = inventory.runtimes.as_slice() else {
    return Err(format!("Expected one OpenCode runtime, got {:?}", inventory.runtimes).into());
  };
  assert_eq!(observed.instance_id, runtime.instance_id);
  assert_eq!(
    observed.session_count, 0,
    "MCP status inspection bound a native session"
  );
  Ok(())
}

async fn check_runtime_mcp(
  client: &Client,
  runtime: &AgentRuntime,
  model: &ModelServer,
  expected: &[(&str, McpServerState)],
) -> TestResult {
  let before = model.requests().len();
  let expected: BTreeMap<_, _> = expected
    .iter()
    .map(|(name, state)| ((*name).to_owned(), *state))
    .collect();
  let mut actual = BTreeMap::new();
  let settled = tokio::time::timeout(Duration::from_secs(35), async {
    loop {
      let status = client.opencode_mcp_servers(runtime).await?;
      assert_eq!(status.runtime_id, runtime.runtime_id);
      assert_eq!(status.instance_id, runtime.instance_id);
      actual = status
        .servers
        .iter()
        .map(|server| (server.name.clone(), server.state))
        .collect();
      assert_eq!(actual.len(), status.servers.len());
      assert!(
        !actual.contains_key("unrelated"),
        "OpenCode reported a policy-denied server"
      );
      if actual == expected {
        return Ok::<_, Error>(status);
      }
      tokio::time::sleep(Duration::from_millis(80)).await;
    }
  })
  .await
  .map_err(|_| format!("MCP servers did not settle. Expected {expected:?}; saw {actual:?}"))??;
  for server in settled.servers {
    assert_eq!(
      serde_json::to_value(&server)?,
      json!({"name": server.name, "state": server.state})
    );
  }
  assert_eq!(
    model.requests().len(),
    before,
    "MCP status inspection sent a model request"
  );
  Ok(())
}

async fn assert_stale_mcp_runtime(client: &Client, runtime: &AgentRuntime) -> TestResult {
  match client.opencode_mcp_servers(runtime).await {
    Err(Error::Interaction(error)) if error.kind == ErrorKind::StaleTarget => Ok(()),
    other => Err(format!("MCP status must reject a stale runtime instance: {other:?}").into()),
  }
}

async fn check_saved_overlay(
  client: &Client,
  profile_id: &str,
  desired: &Extensions,
  policy: &ToolPolicy,
  expected_match: bool,
) -> TestResult<u64> {
  let observed = client
    .compare_opencode_extensions_with_tool_policy(profile_id, desired, policy)
    .await?;
  assert_eq!(observed.profile_id, profile_id);
  assert_eq!(observed.matches_current, expected_match);
  Ok(observed.revision)
}

fn original_inline_config(document: &DocumentFixture) -> String {
  let config = json!({
    "agent": {"explore": {
      "mode": "subagent", "description": BASE_DESCRIPTION,
      "permission": {"caller_*": "deny", "webfetch": "allow", "websearch": "allow"}
    }},
    "mcp": {
      "sdk_fetch": {"type": "remote", "enabled": true, "url": document.mcp_url("base")},
      "caller": {"type": "remote", "enabled": true, "url": document.mcp_url("caller"),
        "headers": {"x-sdk-fixture-token": "{env:TOKN_SDK_FIXTURE_TOKEN}"}},
      "caller_disabled": {"type": "remote", "enabled": false, "url": document.mcp_url("unused")}
    }
  });
  let config = config.to_string();
  format!(
    "{{\n// Configuration supplied privately by the app.\n{},\n}}",
    &config[1..config.len() - 1]
  )
}

async fn fixture_model(document: &DocumentFixture) -> TestResult<ModelServer> {
  let document_url = document.state.url.clone();
  let stock_url = document.stock_url.clone();
  let called = Mutex::new(BTreeSet::new());
  let child_steps = AtomicUsize::new(0);
  ModelServer::start_with_request_override(Vec::new(), move |request| {
    let fetch = || json!({"url": stock_url, "format": "text"});
    let search = || json!({"query": "synthetic local OpenCode permission fixture"});
    if has_message(
      request,
      "system",
      "You name conversations so the user can find them later",
    ) {
      return Some(ModelStep::text("SDK extension fixture"));
    }
    if is_subagent_request(request) {
      return Some(match child_steps.fetch_add(1, Ordering::SeqCst) {
        0 => ModelStep::tool_call("webfetch", fetch()),
        1 => ModelStep::tool_call("websearch", search()),
        _ => ModelStep::text(SUBAGENT_REPLY),
      });
    }
    let call = [
      (BASE_PROMPT, BASE_MCP_TOOL),
      (RESTORED_PROMPT, BASE_MCP_TOOL),
      (OVERLAY_PROMPT, MCP_TOOL),
      (SIBLING_PROMPT, SIBLING_TOOL),
      (WEBFETCH_PROMPT, "webfetch"),
      (WEBSEARCH_PROMPT, "websearch"),
      (RESTORED_FETCH_PROMPT, "webfetch"),
      (CHILD_PROMPT, "subagent"),
    ]
    .into_iter()
    .find(|(prompt, _)| has_current_prompt(request, prompt) && called.lock().unwrap().insert(*prompt));
    if let Some((_, tool)) = call {
      let arguments = match tool {
        "webfetch" => fetch(),
        "websearch" => search(),
        "subagent" => json!({"agent": "explore", "description": "Check the fixture", "prompt": SUBAGENT_TASK}),
        _ => json!({"url": document_url}),
      };
      return Some(ModelStep::tool_call(tool, arguments));
    }
    Some(ModelStep::text("Local OpenCode extension fixture response."))
  })
  .await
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
  let request = wait_for_fixture_request(model, request_count, |request| {
    has_current_prompt(request, prompt) && request["tools"].is_array()
  })
  .await;
  let request = match request {
    Ok(request) => request,
    Err(error) => {
      return Err(
        format!(
          "{error}. Managed OpenCode profile at {prompt:?}: {:?}",
          session.snapshot().await
        )
        .into(),
      );
    }
  };
  assert!(advertises_tool(&request, BASE_MCP_TOOL));
  assert!(!advertises_tool(&request, MCP_TOOL));
  assert!(!advertises_tool(&request, SIBLING_TOOL));
  assert!(
    advertises_tool(&request, "caller_fetch_document"),
    "the caller-owned private MCP header was lost"
  );
  assert!(!advertises_tool(&request, "sdk_temporary_fetch_document"));
  assert!(advertises_tool(&request, "webfetch"));
  assert!(advertises_tool(&request, "websearch"));
  assert!(advertises_subagent(&request, BASE_DESCRIPTION));
  assert!(!advertises_subagent(&request, SUBAGENT_DESCRIPTION));
  assert!(!advertises_subagent(&request, TEMPORARY_DESCRIPTION));
  if fetch_document {
    wait_for_fixture_request(model, request_count, |request| {
      has_current_prompt(request, prompt) && has_message(request, "tool", DOCUMENT)
    })
    .await?;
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
  let request = wait_for_fixture_request(model, offset, |request| {
    has_current_prompt(request, OVERLAY_PROMPT) && request["tools"].is_array()
  })
  .await;
  let request = match request {
    Ok(request) => request,
    Err(error) => {
      return Err(
        format!(
          "{error}. Managed OpenCode extension startup: {:?}",
          session.snapshot().await
        )
        .into(),
      );
    }
  };
  assert!(
    advertises_tool(&request, MCP_TOOL),
    "OpenCode did not advertise the replacement MCP tool"
  );
  assert!(!advertises_tool(&request, BASE_MCP_TOOL));
  assert!(!advertises_tool(&request, SIBLING_TOOL));
  assert!(
    advertises_tool(&request, "caller_fetch_document"),
    "the caller-owned private MCP header was lost"
  );
  assert!(advertises_tool(&request, "sdk_temporary_fetch_document"));
  for tool in ["webfetch", "websearch"] {
    assert!(!advertises_tool(&request, tool), "OpenCode advertised stock {tool}");
  }
  assert!(
    advertises_subagent(&request, SUBAGENT_DESCRIPTION),
    "OpenCode did not advertise the overridden explore subagent"
  );
  assert!(!advertises_subagent(&request, BASE_DESCRIPTION));
  assert!(advertises_subagent(&request, TEMPORARY_DESCRIPTION));

  let pending = wait_for_interaction(session, InteractionKind::Permission).await?;
  let request = native(&pending);
  assert_eq!(request.title, MCP_TOOL);
  assert!(!request.response_pending);
  let details: Value = serde_json::from_str(
    request
      .details
      .as_deref()
      .ok_or("Missing native MCP permission preview")?,
  )?;
  assert_eq!(details["action"], MCP_TOOL);
  assert_eq!(details["resources"], json!(["*"]));
  assert_eq!(request.permission_decisions.len(), 2);
  assert!(request.permission_decisions.contains(&PermissionDecision::AllowOnce));
  assert!(request.permission_decisions.contains(&PermissionDecision::Deny));
  assert_eq!(document.activity("overlay").calls(), 0);
  assert_eq!(
    document.state.reads.load(Ordering::SeqCst),
    1,
    "The MCP tool fetched before approval"
  );
  let receipt = session
    .respond(
      &pending,
      Uuid::new_v4(),
      InteractionResponse::Permission {
        decision: PermissionDecision::AllowOnce,
      },
    )
    .await?;
  assert_admitted(native_status(receipt));
  wait_for_fixture_request(model, offset, |request| {
    has_current_prompt(request, OVERLAY_PROMPT)
      && tool_result(request, MCP_TOOL).is_some_and(|result| result.contains(DOCUMENT))
  })
  .await?;
  wait_ready(session).await?;

  for (prompt, tool) in [
    (SIBLING_PROMPT, SIBLING_TOOL),
    (WEBFETCH_PROMPT, "webfetch"),
    (WEBSEARCH_PROMPT, "websearch"),
  ] {
    let result = probe_tool(session, model, prompt, tool).await?;
    assert_blocked_tool(tool, &result);
  }
  assert_eq!(
    document.activity("overlay").calls(),
    1,
    "the overlay called any MCP action besides the approved fetch"
  );
  assert_eq!(document.state.reads.load(Ordering::SeqCst), 2);

  let child_offset = model.requests().len();
  assert_admitted(session.send(&Message::new(Uuid::new_v4(), CHILD_PROMPT)).await?.status);
  let child = wait_for_fixture_request(model, child_offset, is_subagent_request).await?;
  assert!(
    !advertises_tool(&child, "caller_fetch_document"),
    "the overridden explore agent lost the private permission denying the caller MCP tool"
  );
  assert!(
    has_message(&child, "system", SUBAGENT_PROMPT),
    "the real child model did not receive the configured prompt"
  );
  let blocked = wait_for_fixture_request(model, child_offset, |request| {
    is_subagent_request(request)
      && ["webfetch", "websearch"]
        .iter()
        .all(|tool| tool_result(request, tool).is_some())
  })
  .await?;
  for tool in ["webfetch", "websearch"] {
    let result = tool_result(&blocked, tool).ok_or("Missing denied child tool result")?;
    if advertises_tool(&child, tool) {
      assert!(
        result.contains("Blocked by configuration policy"),
        "An Explore allow bypassed {tool} policy: {result}"
      );
    } else {
      assert_blocked_tool(tool, &result);
    }
  }
  wait_for_fixture_request(model, child_offset, |request| {
    has_message(request, "user", SUBAGENT_REPLY)
  })
  .await?;
  assert_eq!(
    document.state.stock_reads.load(Ordering::SeqCst),
    0,
    "stock webfetch reached the fixture"
  );
  wait_ready(session).await?;
  Ok(())
}

fn assert_blocked_tool(tool: &str, result: &str) {
  assert!(
    result.contains("Blocked by configuration policy")
      || result.contains(tool)
        && (result.contains("No tool named") || result.contains("Tool is not available for this request")),
    "OpenCode did not return a native denial for {tool}: {result}"
  );
}

async fn probe_tool(session: &Session, model: &ModelServer, prompt: &str, tool: &str) -> TestResult<String> {
  let offset = model.requests().len();
  assert_admitted(session.send(&Message::new(Uuid::new_v4(), prompt)).await?.status);
  let observed = wait_for_fixture_request(model, offset, |request| {
    has_current_prompt(request, prompt) && tool_result(request, tool).is_some()
  })
  .await;
  let request = match observed {
    Ok(request) => request,
    Err(error) => {
      return Err(
        format!(
          "{error} for {tool}. Pending interactions: {:?}",
          session.pending_interactions().await
        )
        .into(),
      );
    }
  };
  wait_ready(session).await?;
  tool_result(&request, tool).ok_or_else(|| format!("Missing {tool} result").into())
}

pub(super) async fn wait_for_fixture_request(
  model: &ModelServer,
  offset: usize,
  find: impl Fn(&Value) -> bool,
) -> TestResult<Value> {
  tokio::time::timeout(Duration::from_secs(60), async {
    loop {
      if let Some(request) = model.requests().into_iter().skip(offset).find(&find) {
        return request;
      }
      tokio::time::sleep(Duration::from_millis(80)).await;
    }
  })
  .await
  .map_err(|_| "No matching native OpenCode model request".into())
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

pub(super) fn has_current_prompt(request: &Value, prompt: &str) -> bool {
  request["messages"]
    .as_array()
    .and_then(|messages| messages.iter().rfind(|message| message["role"] == "user"))
    .is_some_and(|message| message_contains(message, prompt))
}

pub(super) fn has_message(request: &Value, role: &str, text: &str) -> bool {
  request["messages"].as_array().is_some_and(|messages| {
    messages
      .iter()
      .any(|message| message["role"] == role && message_contains(message, text))
  })
}

fn message_contains(message: &Value, text: &str) -> bool {
  let content = &message["content"];
  content.as_str().is_some_and(|content| content.contains(text))
    || content.as_array().is_some_and(|parts| {
      parts
        .iter()
        .any(|part| part["text"].as_str().is_some_and(|content| content.contains(text)))
    })
}

pub(super) fn tool_result(request: &Value, name: &str) -> Option<String> {
  let messages = request["messages"].as_array()?;
  let call = messages
    .iter()
    .rev()
    .filter_map(|message| message["tool_calls"].as_array())
    .flatten()
    .find(|call| call["function"]["name"] == name)?;
  let call_id = call["id"].as_str()?;
  let result = messages
    .iter()
    .rfind(|message| message["role"] == "tool" && message["tool_call_id"] == call_id)?;
  Some(result.get("content")?.to_string())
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
      mcp: ["base", "overlay", "temporary", "caller", "unused", "failed"]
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
  STOCK_DOCUMENT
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
  if name == "failed" {
    return (StatusCode::SERVICE_UNAVAILABLE, "Synthetic private MCP failure").into_response();
  }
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
    Some("tools/list") => {
      let mut tools = vec![document_tool(if name == "base" {
        "fetch_original_document"
      } else {
        "fetch_document"
      })];
      if name == "overlay" {
        tools.push(document_tool("preview_document"));
      }
      json!({"tools": tools})
    }
    Some("tools/call") => {
      activity.calls.fetch_add(1, Ordering::SeqCst);
      if name == "overlay" && request["params"]["name"] == "preview_document" {
        return Json(json!({"jsonrpc": "2.0", "id": id, "result": {
          "content": [{"type": "text", "text": PREVIEW_DOCUMENT}]
        }}))
        .into_response();
      }
      let tool = if name == "base" {
        "fetch_original_document"
      } else {
        "fetch_document"
      };
      if request["params"]["name"] != tool || request["params"]["arguments"]["url"] != state.url {
        return StatusCode::BAD_REQUEST.into_response();
      }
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

fn document_tool(name: &str) -> Value {
  json!({
    "name": name,
    "description": "Read one known fixture document over loopback.",
    "inputSchema": {"type": "object", "properties": {"url": {"type": "string"}}, "required": ["url"]}
  })
}
