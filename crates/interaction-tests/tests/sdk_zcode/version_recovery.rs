use super::{configure, foreground_count, is_foreground, wait_for_tools, wait_idle};
use std::{env, fs, os::unix::fs::PermissionsExt, path::PathBuf};
use tokn_interaction_tests::{ModelServer, ModelStep, TestResult};
use tokn_session_sdk::{
  Client, DeliveryMode, InputDeliveryStatus, Message, Provider, SessionMcpApplyStatus, SessionMcpAvailability,
  SessionMcpRuntime, Uuid,
};

const PROFILE: &str = "Offline ZCode delayed version probe";
const INITIAL: &str = "Inspect the original tool catalog after version recovery.";
const MASKED: &str = "Inspect the recovered runtime with two tools hidden for this input.";
const RESTORED: &str = "Inspect the default catalog again on the recovered runtime.";

#[tokio::test]
#[ignore = "requires pinned ZCode CLI 0.18.0 in the network-disabled Linux SDK Docker runner"]
async fn sdk_recovers_zcode_capabilities_after_version_probe_timeout() -> TestResult {
  let root = PathBuf::from(env::var("TOKN_SDK_TEST_ROOT")?);
  let cli = PathBuf::from(env::var("TOKN_SDK_TEST_CLI")?);
  let project_dir = root.join("zcode-version-recovery");
  fs::create_dir(&project_dir)?;
  let launcher = root.join("node");
  fs::write(&launcher, include_str!("version_probe_launcher.sh"))?;
  fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700))?;
  let trace = root.join("version-probe.txt");
  let model = ModelServer::start_with_request_override(
    (0..3)
      .map(|_| ModelStep::text("Offline ZCode version recovery fixture result."))
      .collect(),
    |request| (!is_foreground(request)).then(|| ModelStep::text("ZCode version recovery fixture")),
  )
  .await?;
  let mut profile = configure(&root, &project_dir, &model)?;
  profile.name = PROFILE.into();
  let pinned_node = profile
    .executable
    .replace(launcher.to_string_lossy().into_owned())
    .ok_or("Missing pinned ZCode Node executable")?;
  profile
    .environment
    .as_mut()
    .ok_or("Missing ZCode fixture environment")?
    .extend([
      ("TOKN_SDK_ZCODE_PINNED_NODE".into(), pinned_node),
      (
        "TOKN_SDK_ZCODE_VERSION_TRACE".into(),
        trace.to_string_lossy().into_owned(),
      ),
    ]);

  assert!(Client::connect().await?.is_none());
  let client = Client::connect_or_start(&cli).await?;
  let project = client.register_project(&project_dir).await?;
  let saved = client
    .save_runtime_profile(client.runtime_profiles().await?.revision, profile)
    .await?;
  let profile = saved
    .profiles
    .iter()
    .find(|profile| profile.name == PROFILE)
    .ok_or("Missing delayed ZCode profile")?;
  let other = Client::connect().await?.ok_or("Missing same fixture daemon")?;
  let (runtime, concurrent) = tokio::join!(
    client.start_runtime(Uuid::new_v4(), &profile.profile_id, saved.revision),
    other.start_runtime(Uuid::new_v4(), &profile.profile_id, saved.revision),
  );
  let runtime = runtime?;
  let concurrent = concurrent?;
  assert_eq!(concurrent.runtime_id, runtime.runtime_id);
  assert_eq!(concurrent.instance_id, runtime.instance_id);
  assert!(model.requests().is_empty());
  let startup_trace = fs::read_to_string(&trace)?;
  let events: Vec<_> = startup_trace
    .lines()
    .map(|line| line.split_once(' ').ok_or("Malformed version probe trace"))
    .collect::<Result<_, _>>()?;
  let [(first, first_time), (launch, launch_time), (retry, retry_time)] = events.as_slice() else {
    return Err(format!("Unexpected ZCode version and launch events: {startup_trace:?}").into());
  };
  assert_eq!(
    [*first, *launch, *retry],
    ["first_probe_started", "app_server_started", "retry_probe_started"]
  );
  let launch_time = launch_time.parse::<f64>()?;
  let cutoff = launch_time - first_time.parse::<f64>()?;
  assert!(cutoff >= 0.0 && retry_time.parse::<f64>()? >= launch_time);

  let draft = client
    .prepare_session_using(
      &project,
      Provider::ZCode,
      Some(&profile.profile_id),
      Uuid::new_v4(),
      INITIAL,
    )
    .await?;
  let session = client.create_session(&draft).await?;
  let mut expected_masked = wait_for_tools(&session, &model, 1, INITIAL).await?;
  let baseline = expected_masked.clone();
  assert!(expected_masked.remove("Read"));
  assert!(expected_masked.remove("WebFetch"));
  assert!(expected_masked.contains("Write"));
  let original = wait_idle(&session).await?;
  let key = original
    .session_key
    .as_deref()
    .ok_or("Missing verified ZCode session key")?;
  let control = session.control_status().await?;
  assert_eq!(control.runtime_id.as_deref(), Some(runtime.runtime_id.as_str()));
  assert_eq!(control.instance_id.as_deref(), Some(runtime.instance_id.as_str()));
  let input = session.input_status().await?;
  assert!(
    input.per_input_tool_visibility,
    "The retried runtime did not advertise hidden tools: {input:?}"
  );
  assert!(
    input
      .delivery_modes
      .is_some_and(|modes| modes.contains(&DeliveryMode::Queue))
  );
  let mcp = session.mcp_capabilities().await?;
  assert_eq!(mcp.session_key, key);
  assert_eq!(
    mcp.runtime,
    Some(SessionMcpRuntime {
      runtime_id: runtime.runtime_id.clone(),
      instance_id: runtime.instance_id.clone()
    })
  );
  assert_eq!(mcp.saved_configuration, SessionMcpAvailability::Available);
  assert_eq!(mcp.apply_saved_configuration, SessionMcpAvailability::Available);

  let message = Message::new(Uuid::new_v4(), MASKED)
    .with_delivery(DeliveryMode::Queue)
    .with_hidden_tools(["Read", "WebFetch"])?;
  let receipt = session.send(&message).await?;
  assert_eq!(receipt.status, InputDeliveryStatus::Accepted, "{receipt:?}");
  assert_eq!(wait_for_tools(&session, &model, 2, MASKED).await?, expected_masked);
  wait_idle(&session).await?;
  let ordinary = Message::new(Uuid::new_v4(), RESTORED).with_delivery(DeliveryMode::Queue);
  let receipt = session.send(&ordinary).await?;
  assert_eq!(receipt.status, InputDeliveryStatus::Accepted, "{receipt:?}");
  assert_eq!(wait_for_tools(&session, &model, 3, RESTORED).await?, baseline);
  wait_idle(&session).await?;

  let saved = session.mcp_configuration().await?;
  let inherited = session.set_mcp_configuration(&saved, Vec::new()).await?;
  assert_eq!((inherited.revision, inherited.server_count), (saved.revision + 1, 0));
  let apply = session
    .prepare_mcp_configuration_apply(&inherited, Uuid::new_v4())
    .await?;
  assert_eq!(apply.instance_id, runtime.instance_id);
  let request_count = model.requests().len();
  let applied = session.apply_mcp_configuration(&apply).await?;
  assert_eq!(
    applied.status,
    SessionMcpApplyStatus::Applied {
      generation: apply.expected_generation + 1
    }
  );
  let final_snapshot = wait_idle(&session).await?;
  assert_eq!(final_snapshot.session_id, original.session_id);
  assert_eq!(final_snapshot.session_key, original.session_key);
  assert_eq!(model.requests().len(), request_count, "MCP apply sent a model prompt");
  let inventory = client.runtime_inventory().await?;
  let [live] = inventory.runtimes.as_slice() else {
    return Err("Expected one live ZCode runtime".into());
  };
  assert_eq!(live.instance_id, runtime.instance_id);
  assert_eq!(foreground_count(&model), 3);
  client.shutdown().await?;
  assert!(Client::connect().await?.is_none());
  assert_eq!(
    fs::read_to_string(trace)?,
    startup_trace,
    "Unexpected extra version probe or native launch"
  );
  println!("Recovered ZCode capability after {cutoff:.2}s initial probe, one app-server launch, and one retry");
  Ok(())
}
