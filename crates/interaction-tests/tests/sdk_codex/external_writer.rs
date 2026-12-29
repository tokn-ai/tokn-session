//! Two independent, real app servers share a disposable Codex home. The
//! writer holds the first turn open until the daemon has acknowledged Send.
use super::{MODEL, model_config, model_tools, profile_input};
use std::{collections::BTreeMap, env, fs, path::PathBuf, time::Duration};
use tokn_codex_adapter::{CodexAdapter, EndpointOptions, LaunchOptions, ThreadOptions};
use tokn_interaction_core::{Command, DeliveryMode, InteractionAdapter, InteractionRequest, MessageInput, Reply};
use tokn_interaction_tests::{ModelServer, ModelStep, TestResult};
use tokn_session_sdk::{
  Client, HistoryProvider, InputDeliveryStatus, Message, SessionQuery, UpdateLevel, Uuid, codex::CodexWebSearchPolicy,
};

const FIRST: &str = "Hold the original local writer turn.";
const QUEUED: &str = "Follow up through the existing writer.";

#[tokio::test]
#[ignore = "requires an isolated SDK fixture and Codex with native thread/queue/add support"]
async fn sdk_queues_once_while_an_external_codex_writer_owns_the_thread() -> TestResult {
  queue_for_other_writer(false).await
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires an isolated Codex CLI home with native daemon and thread queue support"]
async fn cli_daemon_queues_once_for_an_external_writer() -> TestResult {
  queue_for_other_writer(true).await
}

async fn queue_for_other_writer(cli_daemon: bool) -> TestResult {
  let root = PathBuf::from(env::var_os("TOKN_SDK_TEST_ROOT").ok_or("Missing fixture home")?);
  let cli = PathBuf::from(env::var_os("TOKN_SDK_TEST_CLI").ok_or("Missing fixture CLI")?);
  let codex_home = PathBuf::from(env::var_os("CODEX_HOME").ok_or("Missing isolated Codex home")?);
  let executable = env::var("TOKN_SESSION_CODEX_EXECUTABLE")?;
  let project = root.join("codex-external-writer");
  fs::create_dir(&project)?;
  fs::create_dir_all(&codex_home)?;
  let (held, gate) = ModelStep::gated_text("First local result.");
  let model = ModelServer::start(vec![held, ModelStep::text("Queued local result.")]).await?;
  let mut config = model_config(&project, &model, MODEL, "disabled");
  if cli_daemon {
    assert_eq!(codex_home, root.join("codex"));
    config.push_str("\n[features]\ndaemon_updates = false\n");
  }
  fs::write(codex_home.join("config.toml"), config)?;

  assert!(Client::connect().await?.is_none());
  let owner = CodexAdapter::spawn(
    EndpointOptions::new("external-writer"),
    LaunchOptions {
      executable: executable.clone().into(),
      working_directory: project.clone(),
      arguments: Vec::new(),
      environment: BTreeMap::from([("CODEX_HOME".into(), codex_home.clone().into_os_string())]),
    },
  )
  .await?;
  let target = owner
    .create_thread(ThreadOptions {
      cwd: Some(project.clone()),
      ephemeral: Some(false),
      ..Default::default()
    })
    .await?;
  let id = target.session_id.clone().ok_or("Writer did not start a thread")?;
  let first = owner
    .execute(InteractionRequest {
      request_id: Uuid::new_v4().to_string(),
      target,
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
  let query = SessionQuery {
    providers: vec![HistoryProvider::Codex],
    ..Default::default()
  };
  let key = tokio::time::timeout(Duration::from_secs(20), async {
    loop {
      let page = client.list_sessions(&query, None, 10).await?;
      if let Some(row) = page.sessions.into_iter().find(|row| row.session_id == id) {
        return Ok::<_, tokn_session_sdk::Error>(row.session_key);
      }
      tokio::time::sleep(Duration::from_millis(100)).await;
    }
  })
  .await??;
  let session = client.session_by_key(key);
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
  let mut feed = session.follow(UpdateLevel::Messages).await?;
  tokio::time::timeout(Duration::from_secs(20), async {
    loop {
      if feed
        .view()
        .timeline()
        .any(|row| row.summary.contains("Queued local result."))
      {
        return Ok::<_, tokn_session_sdk::Error>(());
      }
      assert!(feed.next().await?.is_some());
    }
  })
  .await??;
  assert_eq!(
    feed
      .view()
      .timeline()
      .filter(|row| row.summary.contains(QUEUED))
      .count(),
    1
  );
  feed.close().await?;
  assert_eq!(model.requests().len(), 2);
  client.shutdown().await?;
  owner.close().await?;
  Ok(())
}
