use super::{
  INHERITED_TOOLS, MANAGED_TOOLS, McpFixture, configure, expect_catalog, foreground_count, is_foreground,
  wait_for_tools, wait_idle,
};
use crate::wait_for_acceptance;
use std::{env, fs, path::PathBuf};
use tokn_interaction_tests::{ModelServer, ModelStep, TestResult};
use tokn_session_sdk::{
  Client, DeliveryMode, Error, ErrorKind, Message, PreparedSessionMcpApply, Provider, SessionMcpApplyReceipt,
  SessionMcpApplyStatus, SessionMcpAvailability, SessionMcpCapabilities, SessionMcpRuntime, Uuid,
};

const PROFILE: &str = "Offline ZCode live MCP";
const SIBLING_BOOT: &str = "Initialize the sibling with inherited MCP.";
const TARGET_BOOT: &str = "Initialize the target with custom MCP.";
const BUSY: &str = "Hold this target model turn open for the busy refusal.";
const QUEUED: &str = "Drain this queued input without changing its MCP tools.";
const CHANGED: &str = "Check new MCP tools on the original target session.";
const SIBLING_DURING: &str = "Check the unaffected sibling during the replacement.";
const RESTORED: &str = "Check restored inherited tools on the target session.";
const SIBLING_AFTER: &str = "Check the unaffected sibling after restoration.";
const CHANGED_TOOLS: [&str; 1] = ["mcp__shared__changed"];

#[tokio::test]
#[ignore = "requires pinned ZCode CLI 0.18.0 in the network-disabled SDK Docker runner"]
async fn sdk_applies_saved_mcp_to_one_idle_zcode_session() -> TestResult {
  let root = PathBuf::from(env::var("TOKN_SDK_TEST_ROOT")?);
  let cli = PathBuf::from(env::var("TOKN_SDK_TEST_CLI")?);
  let project_dir = root.join("zcode-mcp-live-apply");
  fs::create_dir(&project_dir)?;
  let (held_response, gate) = ModelStep::gated_text("The active fixture input completed.");
  let reply = || ModelStep::text("Local ZCode catalog fixture result.");
  let model = ModelServer::start_with_request_override(
    vec![
      reply(),
      reply(),
      held_response,
      reply(),
      reply(),
      reply(),
      reply(),
      reply(),
    ],
    |request| (!is_foreground(request)).then(|| ModelStep::text("ZCode live MCP fixture")),
  )
  .await?;
  let mut profile = configure(&root, &project_dir, &model)?;
  profile.name = PROFILE.into();
  let fixture = McpFixture::new(&root)?;
  let native_configs = fixture.configure_inherited_mcp(&project_dir)?;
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
    .ok_or("Missing ZCode live MCP profile")?;

  let sibling_launch = client
    .prepare_session_using(
      &project,
      Provider::ZCode,
      Some(&profile.profile_id),
      Uuid::new_v4(),
      SIBLING_BOOT,
    )
    .await?;
  let sibling = client.create_session(&sibling_launch).await?;
  wait_for_tools(&sibling, &model, 1, SIBLING_BOOT).await?;
  fixture.wait_for_catalog(0, &["baseline", "additional"]).await?;
  let sibling_snapshot = wait_idle(&sibling).await?;
  let sibling_instance = sibling.attach().await?;
  let sibling_config = sibling.mcp_configuration().await?;
  let sibling_fence = sibling
    .prepare_mcp_configuration_apply(&sibling_config, Uuid::new_v4())
    .await?;

  let target_launch = client
    .prepare_session_using(
      &project,
      Provider::ZCode,
      Some(&profile.profile_id),
      Uuid::new_v4(),
      TARGET_BOOT,
    )
    .await?
    .with_initial_mcp_servers(vec![fixture.managed_stdio("custom")])?;
  let initial_offset = fixture.trace()?.len();
  let target = client.create_session(&target_launch).await?;
  wait_for_tools(&target, &model, 2, TARGET_BOOT).await?;
  fixture.wait_for_catalog(initial_offset, &["custom"]).await?;
  let initial = wait_idle(&target).await?;
  let native_id = initial.session_id.as_deref().ok_or("Missing ZCode native ID")?;
  let attached = target.attach().await?;
  assert_eq!(attached.instance_id, sibling_instance.instance_id);
  assert_ne!(attached.session_key, sibling_instance.session_key);
  let original = target.mcp_configuration().await?;
  let stale_revision = target
    .prepare_mcp_configuration_apply(&original, Uuid::new_v4())
    .await?;
  let before_capabilities = (model.requests().len(), fixture.trace()?.len());
  let bound = SessionMcpCapabilities {
    session_key: attached.session_key.clone(),
    runtime: Some(SessionMcpRuntime {
      runtime_id: stale_revision.runtime_id.clone(),
      instance_id: attached.instance_id.clone(),
    }),
    saved_configuration: SessionMcpAvailability::Available,
    live_catalog: SessionMcpAvailability::Unsupported,
    live_replacement: SessionMcpAvailability::Unsupported,
    apply_saved_configuration: SessionMcpAvailability::Available,
    named_server_status: SessionMcpAvailability::Unsupported,
  };
  assert_eq!(target.mcp_capabilities().await?, bound);
  assert_eq!(
    sibling.mcp_capabilities().await?,
    SessionMcpCapabilities {
      session_key: sibling_instance.session_key.clone(),
      ..bound.clone()
    }
  );
  assert_eq!((model.requests().len(), fixture.trace()?.len()), before_capabilities);
  let replacement = vec![fixture.managed_stdio("changed")];
  let saved = target.set_mcp_configuration(&original, replacement.clone()).await?;
  assert_eq!(saved.revision, original.revision + 1);
  assert!(target.compare_mcp_configuration(&replacement).await?.matches_current);
  let before_warm_attach = (model.requests().len(), fixture.trace()?.len());
  let warm = target.attach().await?;
  assert_eq!(warm.session_key, attached.session_key);
  assert_eq!(warm.instance_id, attached.instance_id);
  assert_eq!(
    target
      .snapshot()
      .await?
      .and_then(|snapshot| snapshot.session_id)
      .as_deref(),
    Some(native_id)
  );
  assert_eq!((model.requests().len(), fixture.trace()?.len()), before_warm_attach);
  let unchanged_before_refusal = fixture.trace()?.len();
  assert_refused(
    target.apply_mcp_configuration(&stale_revision).await,
    ErrorKind::Conflict,
  );
  assert_eq!(fixture.trace()?.len(), unchanged_before_refusal);
  assert_eq!(foreground_count(&model), 2);
  let busy_apply = target.prepare_mcp_configuration_apply(&saved, Uuid::new_v4()).await?;

  let busy = Message::new(Uuid::new_v4(), BUSY).with_delivery(DeliveryMode::Queue);
  target.begin_send(&busy).await?;
  let tools = wait_for_tools(&target, &model, 3, BUSY).await?;
  assert_eq!(
    tools
      .iter()
      .filter(|name| name.starts_with("mcp__"))
      .map(String::as_str)
      .collect::<Vec<_>>(),
    MANAGED_TOOLS
  );
  assert_eq!(target.control_status().await?.is_running, Some(true));
  let queued = Message::new(Uuid::new_v4(), QUEUED).with_delivery(DeliveryMode::Queue);
  let queued_receipt = target.prepare_input_receipt(&queued).await?;
  target.begin_send(&queued).await?;
  wait_for_acceptance(&target, &queued_receipt).await?;
  let before_busy = fixture.trace()?.len();
  assert_refused(target.apply_mcp_configuration(&busy_apply).await, ErrorKind::Conflict);
  assert_eq!(target.control_status().await?.is_running, Some(true));
  assert_eq!(foreground_count(&model), 3);
  assert_eq!(fixture.trace()?.len(), before_busy);
  gate.release();
  let drained = wait_for_tools(&target, &model, 4, QUEUED).await?;
  assert_eq!(drained, tools, "The admitted queue input lost its pre-apply catalog");
  wait_idle(&target).await?;

  let apply = target.prepare_mcp_configuration_apply(&saved, Uuid::new_v4()).await?;
  let original_generation = apply.expected_generation;
  assert_eq!(original_generation, stale_revision.expected_generation);
  assert_eq!(apply.expected_revision, saved.revision);
  assert_eq!(apply.instance_id, attached.instance_id);
  let serialized = serde_json::to_vec(&apply)?;
  assert!(matches!(
    target.mcp_configuration_apply_receipt(&apply).await?.status,
    SessionMcpApplyStatus::Unknown
  ));
  let start_replacement = fixture.trace()?.len();
  let calls_before_apply = model.requests().len();
  let applied = target.apply_mcp_configuration(&apply).await?;
  let after_replacement = original_generation + 1;
  assert_applied(&applied, &apply, after_replacement);
  fixture.wait_for_catalog(start_replacement, &["changed"]).await?;
  assert_eq!(
    model.requests().len(),
    calls_before_apply,
    "Applying MCP sent a model prompt"
  );
  let after_handshake = fixture.trace()?.len();

  let recovered = Client::connect()
    .await?
    .ok_or("Missing same ZCode daemon")?
    .session_by_key(attached.session_key.clone());
  let recovered_apply: PreparedSessionMcpApply = serde_json::from_slice(&serialized)?;
  assert_applied(
    &recovered.mcp_configuration_apply_receipt(&recovered_apply).await?,
    &recovered_apply,
    after_replacement,
  );
  assert_applied(
    &recovered.apply_mcp_configuration(&recovered_apply).await?,
    &recovered_apply,
    after_replacement,
  );
  let stale_generation = PreparedSessionMcpApply {
    request_id: Uuid::new_v4(),
    ..recovered_apply.clone()
  };
  assert_refused(
    recovered.apply_mcp_configuration(&stale_generation).await,
    ErrorKind::Conflict,
  );
  assert_eq!(
    fixture.trace()?.len(),
    after_handshake,
    "An exact retry started another MCP catalog session"
  );
  assert_eq!(model.requests().len(), calls_before_apply);
  assert_eq!(target.attach().await?, attached);
  assert_eq!(sibling.attach().await?, sibling_instance);
  let second_sibling_fence = sibling
    .prepare_mcp_configuration_apply(&sibling_config, Uuid::new_v4())
    .await?;
  assert_eq!(
    second_sibling_fence.expected_generation,
    sibling_fence.expected_generation
  );
  expect_catalog(&target, &model, 5, CHANGED, &CHANGED_TOOLS).await?;
  expect_catalog(&sibling, &model, 6, SIBLING_DURING, &INHERITED_TOOLS).await?;

  let cleared = target.set_mcp_configuration(&saved, Vec::new()).await?;
  assert!(target.compare_mcp_configuration(&[]).await?.matches_current);
  let restore = recovered
    .prepare_mcp_configuration_apply(&cleared, Uuid::new_v4())
    .await?;
  assert_eq!(restore.expected_generation, after_replacement);
  let start_restore = fixture.trace()?.len();
  let calls_before_restore = model.requests().len();
  let restored = recovered.apply_mcp_configuration(&restore).await?;
  assert_applied(&restored, &restore, after_replacement + 1);
  fixture
    .wait_for_catalog(start_restore, &["baseline", "additional"])
    .await?;
  assert_eq!(
    model.requests().len(),
    calls_before_restore,
    "Restoring MCP sent a model prompt"
  );
  expect_catalog(&target, &model, 7, RESTORED, &INHERITED_TOOLS).await?;
  expect_catalog(&sibling, &model, 8, SIBLING_AFTER, &INHERITED_TOOLS).await?;
  let target_final = wait_idle(&target).await?;
  let sibling_final = wait_idle(&sibling).await?;
  assert_eq!(target_final.session_id.as_deref(), Some(native_id));
  assert_eq!(target_final.session_key, initial.session_key);
  assert_eq!(sibling_final.session_id, sibling_snapshot.session_id);
  assert_eq!(sibling_final.session_key, sibling_snapshot.session_key);
  assert_eq!(target.attach().await?, attached);
  assert_eq!(sibling.attach().await?, sibling_instance);
  let last_sibling_fence = sibling
    .prepare_mcp_configuration_apply(&sibling_config, Uuid::new_v4())
    .await?;
  assert_eq!(
    last_sibling_fence.expected_generation,
    sibling_fence.expected_generation
  );

  let stale_instance = recovered
    .prepare_mcp_configuration_apply(&cleared, Uuid::new_v4())
    .await?;
  let inventory = client.runtime_inventory().await?;
  assert_eq!(inventory.runtimes.len(), 1);
  let runtime = &inventory.runtimes[0];
  assert_eq!(runtime.instance_id, attached.instance_id);
  assert!(client.close_runtime(Uuid::new_v4(), runtime).await?);
  let before_capabilities = (model.requests().len(), fixture.trace()?.len());
  assert_eq!(
    recovered.mcp_capabilities().await?,
    SessionMcpCapabilities {
      runtime: None,
      apply_saved_configuration: SessionMcpAvailability::NeedsAttachment,
      ..bound
    }
  );
  assert_eq!((model.requests().len(), fixture.trace()?.len()), before_capabilities);
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  let before_stale = fixture.trace()?.len();
  assert_refused(
    recovered.apply_mcp_configuration(&stale_instance).await,
    ErrorKind::StaleTarget,
  );
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  assert_eq!(fixture.trace()?.len(), before_stale);
  assert_eq!(foreground_count(&model), 8);
  client.shutdown().await?;
  assert!(Client::connect().await?.is_none());
  fixture.verify_unchanged(&native_configs)
}

fn assert_refused(result: Result<SessionMcpApplyReceipt, Error>, expected: ErrorKind) {
  let kind = match &result {
    Err(Error::Interaction(error)) => Some(error.kind),
    Ok(SessionMcpApplyReceipt {
      status: SessionMcpApplyStatus::NotApplied { error },
      ..
    }) => Some(error.kind),
    _ => None,
  };
  assert_eq!(kind, Some(expected), "Unexpected result for the apply: {result:?}");
}

fn assert_applied(receipt: &SessionMcpApplyReceipt, prepared: &PreparedSessionMcpApply, expected: u64) {
  assert_eq!(&receipt.prepared, prepared);
  assert!(
    matches!(receipt.status, SessionMcpApplyStatus::Applied { generation } if generation == expected),
    "{receipt:?}"
  );
}
