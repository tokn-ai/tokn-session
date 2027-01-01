//! Interrupt only the control connection. The real CLI daemon, a native
//! writer, the observation connection and the SDK subscription stay open.
use super::managed_history::{contains, wait_for, wait_for_key};
use super::*;
use std::os::unix::fs::PermissionsExt;
use tokio::net::{UnixListener, UnixStream};
use tokn_codex_adapter::{CodexAdapter, EndpointOptions, ThreadOptions};
use tokn_interaction_core::{Command, DeliveryMode, InteractionAdapter, InteractionRequest, MessageInput};
use tokn_session_sdk::UpdateLevel;

#[tokio::test]
#[ignore = "requires a disposable home and stock Codex CLI daemon"]
async fn fresh_send_rejoins_the_same_daemon_after_losing_only_tokns_socket() -> TestResult {
  let root = PathBuf::from(env::var("TOKN_SDK_TEST_ROOT")?);
  let cli = PathBuf::from(env::var("TOKN_SDK_TEST_CLI")?);
  let codex = PathBuf::from(env::var("TOKN_SESSION_CODEX_EXECUTABLE")?);
  let home = PathBuf::from(env::var("CODEX_HOME")?);
  assert_eq!(home, root.join("codex"));
  let cwd = root.join("reconnect");
  fs::create_dir(&cwd)?;
  let (answer, gate) = ModelStep::gated_text("First Viewer answer.");
  let model = ModelServer::start(vec![
    ModelStep::text("Original answer."),
    answer,
    ModelStep::text("Still connected."),
    ModelStep::text("Reconnected answer."),
  ])
  .await?;
  fs::write(
    home.join("config.toml"),
    model_config(&cwd, &model, MODEL, "disabled") + "\n[features]\ndaemon_updates = false\n",
  )?;
  let writer = CodexAdapter::connect_cli_daemon(EndpointOptions::new("peer"), &codex, &cwd).await?;
  let target = writer
    .create_thread(ThreadOptions {
      cwd: Some(cwd.clone()),
      ephemeral: Some(false),
      ..Default::default()
    })
    .await?;
  let id = target.session_id.clone().ok_or("Missing thread")?;
  let message = |text: &str| InteractionRequest {
    request_id: Uuid::new_v4().to_string(),
    target: target.clone(),
    command: Command::Message {
      input: MessageInput {
        text: text.into(),
        ..Default::default()
      },
      delivery: DeliveryMode::StartOrSteer,
    },
  };
  writer.execute(message("From the peer")).await?;
  model_tools(&model, 1, "From the peer").await?;

  // Only Tokn's control profile uses this socket. Forward the native protocol
  // unchanged so teardown and reattachment exercise real daemon behavior.
  let launcher = cwd.join("codex");
  fs::write(
    &launcher,
    r#"#!/bin/sh
[ "$*" = "app-server daemon start" ] || exit 1
printf '{"status":"alreadyRunning","socketPath":"%s/link.sock"}\n' "$PWD"
"#,
  )?;
  fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700))?;
  let listener = UnixListener::bind(cwd.join("link.sock"))?;
  let upstream = home.join("app-server-control/app-server-control.sock");
  let (cut, lost) = tokio::sync::oneshot::channel::<()>();
  let link = tokio::spawn(async move {
    let forward = || async {
      let (mut client, _) = listener.accept().await?;
      let mut server = UnixStream::connect(&upstream).await?;
      tokio::io::copy_bidirectional(&mut client, &mut server).await
    };
    tokio::select! {
      _ = lost => {},
      result = forward() => panic!("first client ended before disconnect: {result:?}"),
    }
    forward().await
  });
  let client = Client::connect_or_start(&cli).await?;
  let mut profile = profile_input(
    "Shared daemon",
    launcher.to_string_lossy().into_owned(),
    &cwd,
    &home,
    true,
  );
  profile.mode = RuntimeMode::CodexDaemon;
  profile.environment = None;
  client
    .save_runtime_profile(client.runtime_profiles().await?.revision, profile)
    .await?;
  let session = client.session_by_key(wait_for_key(&client, &id).await?);
  let mut feed = session.follow(UpdateLevel::Messages).await?;
  wait_for(&mut feed, |v| contains(v, "Original answer.") && !v.state().is_running).await?;
  let original = Message::new(Uuid::new_v4(), "First Viewer send");
  let receipt = session.send(&original).await?;
  assert_eq!(receipt.status, InputDeliveryStatus::Accepted, "{receipt:?}");
  model_tools(&model, 2, "First Viewer send").await?;
  let before = session
    .control_status()
    .await?
    .instance_id
    .ok_or("Missing first binding")?;
  // The peer and the accepted turn must outlive this client.
  cut.send(()).unwrap();
  tokio::time::timeout(Duration::from_secs(10), async {
    while !client.runtime_inventory().await?.runtimes.is_empty() {
      tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok::<_, Error>(())
  })
  .await??;
  writer.verify_resident_session(&target).await?;
  assert_eq!(session.send(&original).await?.status, InputDeliveryStatus::Accepted);
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  assert_eq!(model.requests().len(), 2);
  gate.release();
  wait_for(&mut feed, |v| {
    contains(v, "First Viewer answer.") && !v.state().is_running
  })
  .await?;
  writer.execute(message("After losing the Viewer connection")).await?;
  model_tools(&model, 3, "After losing the Viewer connection").await?;
  wait_for(&mut feed, |v| contains(v, "Still connected.") && !v.state().is_running).await?;
  assert!(!session.control_status().await?.connected);
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  send_probe(&session, "New Viewer send").await?;
  model_tools(&model, 4, "New Viewer send").await?;
  wait_for(&mut feed, |v| {
    contains(v, "Reconnected answer.") && !v.state().is_running
  })
  .await?;
  let after = session
    .control_status()
    .await?
    .instance_id
    .ok_or("Missing replacement binding")?;
  assert_ne!(before, after);
  assert_eq!(model.requests().len(), 4);
  writer.verify_resident_session(&target).await?;
  feed.close().await?;
  client.shutdown().await?;
  tokio::time::timeout(Duration::from_secs(5), link).await???;
  writer.close().await?;
  Ok(())
}
