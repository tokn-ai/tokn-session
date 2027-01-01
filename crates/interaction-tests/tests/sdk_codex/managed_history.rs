use super::*;
use tokn_session_core::{AgentEvent, Phase, Provider as Source};
use tokn_session_daemon::DaemonClient;
use tokn_session_sdk::{HistoryProvider, HistorySource, SessionFeed, SessionQuery, SessionView, UpdateLevel};
use tokn_session_service::local::{LocalFollow, LocalSession};

pub(super) const SECOND: &str = "Wait for the local stream gate before finishing.";
pub(super) const ANSWER: &str = "working through the stream gate.";

#[tokio::test]
#[ignore = "requires the pinned Codex CLI package in the network-disabled SDK Docker runner"]
async fn sdk_follows_native_codex_history_across_ownership_changes() -> TestResult {
  let root = PathBuf::from(env::var_os("TOKN_SDK_TEST_ROOT").ok_or("Missing fixture home")?);
  let cli = PathBuf::from(env::var_os("TOKN_SDK_TEST_CLI").ok_or("Missing fixture CLI")?);
  let home = PathBuf::from(env::var_os("CODEX_HOME").ok_or("Missing isolated Codex home")?);
  let project_dir = root.join("codex-history-project");
  fs::create_dir(&project_dir)?;
  fs::create_dir_all(&home)?;
  let (held, gate) = ModelStep::gated_text("through the stream gate.");
  let model = ModelServer::start(vec![
    ModelStep::text("First response."),
    held,
    ModelStep::text("Third response."),
    ModelStep::text("Fourth response."),
  ])
  .await?;
  fs::write(
    home.join("config.toml"),
    model_config(&project_dir, &model, MODEL, "disabled"),
  )?;

  let client = Client::connect_or_start(&cli).await?;
  let project = client.register_project(&project_dir).await?;
  let saved = client
    .save_runtime_profile(
      client.runtime_profiles().await?.revision,
      profile_input(
        "Managed history",
        env::var("TOKN_SESSION_CODEX_EXECUTABLE")?,
        &project_dir,
        &home,
        true,
      ),
    )
    .await?;
  let profile = &saved.profiles[0].profile_id;
  let (_, created) = launch(&client, &project, profile, PROMPT).await?;
  let first = wait_idle(&created).await?;
  let key = first.session_key.ok_or("Missing session key")?;
  let id = first.session_id.ok_or("Missing native ID")?;
  let session = client.session_by_key(&key);
  let mut feed = session.follow(UpdateLevel::All).await?;
  assert_eq!(feed.view().state().history_source, HistorySource::Native);
  let selection = LocalSession::resolve(Source::Codex, None, &id)?
    .with_history_resolver(DaemonClient::history_resolver(tokio::runtime::Handle::current()));
  let terminal = selection.follow().await?;
  wait_for(&mut feed, |view| contains(view, "First response.")).await?;
  assert!(
    has_deltas(feed.view()),
    "Opening the reader lost the initial native events"
  );
  assert_eq!(
    feed
      .view()
      .state()
      .current_model
      .model
      .as_ref()
      .map(|model| model.model_id.as_str()),
    Some(MODEL)
  );

  // The withheld completion cannot have reached persisted history. The
  // daemon should still publish a running turn with a partial answer.
  send_probe(&session, SECOND).await?;
  model.wait_for_requests(2).await?;
  wait_for(&mut feed, |view| {
    view.state().is_running
      && view.observations().any(|row| {
        row.event["phase"] == "delta" && row.event["text"].as_str().is_some_and(|text| text.contains("working"))
      })
  })
  .await?;
  assert!(contains(feed.view(), SECOND));
  let live = terminal_generation(&terminal, None, "working", true).await?;
  wait_for_activity(&client, &key, true).await?;
  let partial = export(&cli, &id).await?;
  assert!(
    partial
      .iter()
      .any(|event| event["phase"] == "delta" && event["text"].as_str().is_some_and(|text| text.contains("working")))
  );
  gate.release();
  wait_for(&mut feed, |view| !view.state().is_running && contains(view, ANSWER)).await?;
  wait_for_activity(&client, &key, false).await?;
  assert_eq!(
    feed
      .view()
      .timeline()
      .filter(|row| row.summary.contains("working"))
      .count(),
    1
  );
  for prompt in ["Send the third fixture reply.", "Send the fourth fixture reply."] {
    send_probe(&session, prompt).await?;
    wait_idle(&created).await?;
  }
  wait_for(&mut feed, |view| contains(view, "Fourth response.")).await?;
  let runtime = only_runtime(&client, profile, saved.revision).await?;
  assert!(client.close_runtime(Uuid::new_v4(), &runtime).await?);
  wait_for(&mut feed, |view| {
    !has_deltas(view) && contains(view, "Fourth response.")
  })
  .await?;
  assert!(export(&cli, &id).await?.iter().all(|event| event["phase"] != "delta"));
  assert_eq!(feed.view().state().history_source, HistorySource::Storage);
  let file = terminal_generation(&terminal, Some(&live), "Fourth response.", false).await?;
  assert!(client.runtime_inventory().await?.runtimes.is_empty());

  // A new instance must rebuild its own page boundaries using the native
  // thread. The same subscriber can then page back before the live window.
  let before = source_generation(feed.view())
    .ok_or("Missing rollout generation")?
    .to_owned();
  let attached = session.attach().await?;
  assert_ne!(attached.instance_id, runtime.instance_id);
  wait_for(&mut feed, |view| {
    source_generation(view).is_some_and(|id| id != before) && contains(view, "Fourth response.")
  })
  .await?;
  assert!(feed.load_earlier().await?);
  assert_eq!(feed.view().state().history_source, HistorySource::Native);
  terminal_generation(&terminal, Some(&file), "Fourth response.", false).await?;
  assert!(contains(feed.view(), PROMPT));
  assert_eq!(
    feed
      .view()
      .timeline()
      .filter(|row| row.summary.contains(ANSWER))
      .count(),
    1
  );
  let full = export(&cli, &id).await?;
  let prompts: Vec<_> = full
    .iter()
    .filter(|event| event["role"] == "user")
    .filter_map(|event| event["text"].as_str())
    .collect();
  assert_eq!(
    prompts,
    [
      PROMPT,
      SECOND,
      "Send the third fixture reply.",
      "Send the fourth fixture reply."
    ]
  );
  assert_eq!(model.requests().len(), 4);
  drop(terminal);
  feed.close().await?;
  client.shutdown().await?;
  Ok(())
}

// Keep one terminal follower open through the ownership transitions. Its
// reader runs in the client process and looks up the private daemon endpoint.
pub(super) async fn terminal_generation(
  follow: &LocalFollow,
  previous: Option<&str>,
  text: &str,
  delta: bool,
) -> TestResult<String> {
  tokio::time::timeout(Duration::from_secs(12), async {
    loop {
      let window = follow.current()?;
      let generation = window.info.generation;
      if previous != Some(&generation) && window.display.events.iter().any(|event| {
        matches!(event, AgentEvent::Message(message) if (message.phase == Phase::Delta) == delta && message.text.contains(text))
      }) {
        return Ok(generation);
      }
      tokio::time::sleep(Duration::from_millis(50)).await;
    }
  }).await.map_err(|_| format!("Terminal reader missed Codex history containing {text:?}"))?
}

async fn export(cli: &Path, id: &str) -> TestResult<Vec<Value>> {
  let output = tokio::process::Command::new(cli)
    .args(["show", "--source", "codex", "--format", "jsonl", id])
    .output()
    .await?;
  assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
  Ok(
    String::from_utf8(output.stdout)?
      .lines()
      .map(serde_json::from_str)
      .collect::<Result<_, _>>()?,
  )
}

pub(super) async fn wait_for_key(client: &Client, id: &str) -> TestResult<String> {
  let query = SessionQuery {
    providers: vec![HistoryProvider::Codex],
    ..Default::default()
  };
  let key = tokio::time::timeout(Duration::from_secs(20), async {
    loop {
      let page = client.list_sessions(&query, None, 10).await?;
      if let Some(row) = page
        .sessions
        .into_iter()
        .find(|row| row.session_id == id && !row.discovery_pending)
      {
        return Ok::<_, Error>(row.session_key);
      }
      tokio::time::sleep(Duration::from_millis(100)).await;
    }
  })
  .await
  .map_err(|_| "The daemon did not verify the native Codex thread")??;
  Ok(key)
}

pub(super) async fn wait_for_activity(client: &Client, key: &str, running: bool) -> TestResult {
  let query = SessionQuery {
    providers: vec![HistoryProvider::Codex],
    ..Default::default()
  };
  tokio::time::timeout(Duration::from_secs(12), async {
    loop {
      if client
        .list_sessions(&query, None, 8)
        .await?
        .sessions
        .iter()
        .any(|entry| entry.session_key == key && entry.is_running == running)
      {
        return Ok(());
      }
      tokio::time::sleep(Duration::from_millis(100)).await;
    }
  })
  .await
  .map_err(|_| format!("Codex list did not reach running={running}"))?
}

pub(super) fn source_generation(view: &SessionView) -> Option<&str> {
  view
    .state()
    .source_revision
    .as_deref()?
    .rsplit_once(':')
    .map(|(id, _)| id)
}

pub(super) fn has_deltas(view: &SessionView) -> bool {
  view
    .observations()
    .any(|row| row.event["type"] == "message" && row.event["phase"] == "delta")
}

pub(super) fn contains(view: &SessionView, text: &str) -> bool {
  view.timeline().any(|row| row.summary.contains(text))
}

pub(super) async fn wait_for(feed: &mut SessionFeed, ready: impl Fn(&SessionView) -> bool) -> TestResult {
  tokio::time::timeout(Duration::from_secs(15), async {
    while !ready(feed.view()) {
      if let Some(error) = &feed.view().state().follow_error {
        return Err(error.clone().into());
      }
      feed.next().await?.ok_or("Unexpected end of the session feed")?;
    }
    Ok(())
  })
  .await
  .map_err(|_| {
    format!(
      "No matching Codex revision: {:?} {:?}",
      feed.view().state(),
      feed.view().timeline().map(|row| &row.summary).collect::<Vec<_>>()
    )
  })?
}
