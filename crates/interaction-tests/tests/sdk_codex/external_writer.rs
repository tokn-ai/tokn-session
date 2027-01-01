//! Exercise native writers in a disposable home, on both a separate server
//! and the shared CLI daemon. Keep the other client open across both sends.
use super::{
  MODEL,
  managed_history::{contains, wait_for, wait_for_key},
  model_config, model_tools, profile_input,
};
use std::{collections::BTreeMap, env, fs, path::PathBuf};
use tokn_codex_adapter::{CodexAdapter, EndpointOptions, LaunchOptions, ThreadOptions};
use tokn_interaction_core::{
  Command, DeliveryMode, InteractionAdapter, InteractionRequest, MessageInput, Provider, Reply,
  session_ownership::SessionOwnership,
};
use tokn_interaction_tests::{ModelServer, ModelStep, TestResult};
use tokn_session_sdk::{Client, InputDeliveryStatus, Message, UpdateLevel, Uuid, codex::CodexWebSearchPolicy};

const FIRST: &str = "Hold the original local writer turn.";
const QUEUED: &str = "Follow up through the existing writer.";
const IDLE: &str = "Send while the owner keeps the idle thread open.";

#[tokio::test]
#[ignore = "requires an isolated SDK fixture and Codex with native thread/queue/add support"]
async fn sdk_queues_once_while_an_external_codex_writer_owns_the_thread() -> TestResult {
  queue_for_other_writer(WriterSetup::PrivateServers).await
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires an isolated Codex CLI home with native daemon and thread queue support"]
async fn cli_daemon_queues_once_for_an_external_writer() -> TestResult {
  queue_for_other_writer(WriterSetup::ExternalWriter).await
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires an isolated Codex CLI home with native daemon"]
async fn cli_daemon_sends_while_another_client_keeps_the_thread_open() -> TestResult {
  queue_for_other_writer(WriterSetup::LeasedPeer).await
}

enum WriterSetup {
  PrivateServers,
  ExternalWriter,
  #[cfg(unix)]
  LeasedPeer,
}

async fn queue_for_other_writer(setup: WriterSetup) -> TestResult {
  let cli_daemon = !matches!(setup, WriterSetup::PrivateServers);
  let root = PathBuf::from(env::var_os("TOKN_SDK_TEST_ROOT").ok_or("Missing fixture home")?);
  let cli = PathBuf::from(env::var_os("TOKN_SDK_TEST_CLI").ok_or("Missing fixture CLI")?);
  let codex_home = PathBuf::from(env::var_os("CODEX_HOME").ok_or("Missing isolated Codex home")?);
  let executable = env::var("TOKN_SESSION_CODEX_EXECUTABLE")?;
  let project = root.join("codex-external-writer");
  fs::create_dir(&project)?;
  fs::create_dir_all(&codex_home)?;
  let (held, gate) = ModelStep::gated_text("First local result.");
  let model = ModelServer::start(vec![
    held,
    ModelStep::text("Queued local result."),
    ModelStep::text("Idle writer result."),
  ])
  .await?;
  let mut config = model_config(&project, &model, MODEL, "disabled");
  if cli_daemon {
    assert_eq!(codex_home, root.join("codex"));
    config.push_str("\n[features]\ndaemon_updates = false\n");
  }
  fs::write(codex_home.join("config.toml"), config)?;

  assert!(Client::connect().await?.is_none());
  let options = EndpointOptions::new("external-writer");
  let (owner, other_host): (_, Option<SessionOwnership>) = match setup {
    #[cfg(unix)]
    WriterSetup::LeasedPeer => {
      let home = PathBuf::from(env::var_os("HOME").ok_or("Missing fixture home")?);
      assert_eq!(home, root.join("home"));
      (
        CodexAdapter::connect_cli_daemon(options, &PathBuf::from(&executable), &project).await?,
        Some(SessionOwnership::new(Some(
          home.join(".tokn/sessions/viewer/session-leases"),
        ))?),
      )
    }
    _ => (
      CodexAdapter::spawn(
        options,
        LaunchOptions {
          executable: executable.clone().into(),
          working_directory: project.clone(),
          arguments: Vec::new(),
          environment: BTreeMap::from([("CODEX_HOME".into(), codex_home.clone().into_os_string())]),
        },
      )
      .await?,
      None,
    ),
  };
  let target = owner
    .create_thread(ThreadOptions {
      cwd: Some(project.clone()),
      ephemeral: Some(false),
      ..Default::default()
    })
    .await?;
  let id = target.session_id.clone().ok_or("Writer did not start a thread")?;
  let lease = other_host
    .as_ref()
    .map(|host| host.acquire(Provider::Codex, &id))
    .transpose()?;
  let first = owner
    .execute(InteractionRequest {
      request_id: Uuid::new_v4().to_string(),
      target: target.clone(),
      command: Command::Message {
        input: MessageInput {
          text: FIRST.into(),
          ..Default::default()
        },
        delivery: DeliveryMode::StartOrSteer,
      },
    })
    .await?;
  assert!(matches!(first, Reply::Admission(_)));
  model_tools(&model, 1, FIRST).await?;

  let client = Client::connect_or_start(&cli).await?;
  if !cli_daemon {
    client
      .save_codex_runtime_profile(
        client.runtime_profiles().await?.revision,
        profile_input("Second Codex server", executable, &project, &codex_home, true),
        CodexWebSearchPolicy::Inherit,
      )
      .await?;
  }
  let key = wait_for_key(&client, &id).await?;
  let session = client.session_by_key(key);
  // Start by observing a thread that Tokn has never activated. Keep the
  // original subscription through all three turns.
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  let mut feed = session.follow(UpdateLevel::Messages).await?;
  wait_for(&mut feed, |view| contains(view, FIRST)).await?;
  assert!(!contains(feed.view(), QUEUED));
  if lease.is_some() {
    wait_for(&mut feed, |view| {
      view.state().history_source == tokn_session_sdk::HistorySource::Native
    })
    .await?;
  } else {
    assert_eq!(
      feed.view().state().history_source,
      tokn_session_sdk::HistorySource::Storage
    );
  }
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  assert_eq!(model.requests().len(), 1);
  if lease.is_some() {
    let error = session.attach().await.unwrap_err();
    assert!(error.to_string().contains("already has an owner"), "{error}");
    assert!(!session.control_status().await?.connected);
  }
  let message = Message::new(Uuid::new_v4(), QUEUED);
  let lookup = session.prepare_input_receipt(&message).await?;
  for _ in 0..2 {
    let receipt = session.send(&message).await?;
    assert_eq!(receipt.status, InputDeliveryStatus::Accepted, "{receipt:?}");
    assert_eq!(receipt.message, "Message queued by the agent.");
  }
  assert_eq!(
    session.lookup_input_receipt(&lookup).await?.status,
    InputDeliveryStatus::Accepted
  );
  assert_eq!(
    model.requests().len(),
    1,
    "Queue admission ran a second turn concurrently"
  );
  gate.release();
  model_tools(&model, 2, QUEUED).await?;
  wait_for(&mut feed, |view| contains(view, "Queued local result.")).await?;
  assert!(contains(feed.view(), "First local result."));
  assert_eq!(
    feed
      .view()
      .timeline()
      .filter(|row| row.summary.contains(QUEUED))
      .count(),
    1
  );
  wait_for(&mut feed, |view| !view.state().is_running).await?;
  assert_eq!(model.requests().len(), 2);
  let idle = Message::new(Uuid::new_v4(), IDLE);
  for _ in 0..2 {
    let receipt = session.send(&idle).await?;
    assert_eq!(receipt.status, InputDeliveryStatus::Accepted, "{receipt:?}");
    assert_eq!(receipt.message, "Message queued by the agent.");
  }
  model_tools(&model, 3, IDLE).await?;
  wait_for(&mut feed, |view| {
    !view.state().is_running && contains(view, "Idle writer result.")
  })
  .await?;
  assert_eq!(model.requests().len(), 3);
  owner.verify_resident_session(&target).await?;
  assert!(!session.control_status().await?.connected);
  if let Some(host) = other_host {
    assert!(host.acquire(Provider::Codex, &id).is_err());
    drop(lease);
    session.attach().await?;
    assert!(session.control_status().await?.connected);
    assert!(host.acquire(Provider::Codex, &id).is_err());
    owner.verify_resident_session(&target).await?;
    assert_eq!(model.requests().len(), 3);
  }
  feed.close().await?;
  client.shutdown().await?;
  owner.close().await?;
  Ok(())
}
