//! One real app-server owns the socket. Codex CLI, the daemon, and the
//! independent live-turn probe each open their own connection.
use super::{MODEL, fixture_host, launch, model_config, model_tools, wait_for_codex_key};
use serde_json::Value;
use std::{collections::BTreeMap, env, fs, path::PathBuf, process::Stdio, time::Duration};
use tokio::{
  io::{AsyncBufReadExt, AsyncRead, BufReader},
  process::{Child, Command},
  time::{sleep, timeout},
};
use tokn_codex_adapter::{CodexAdapter, EndpointOptions};
use tokn_interaction_core::{InteractionAdapter, Ownership};
use tokn_interaction_tests::{ModelServer, ModelStep, TestResult};
use tokn_session_sdk::{
  Client, InputDeliveryStatus, Message, Provider, RuntimeMode, RuntimeProfileInput, Session, SessionFeed, SessionView,
  UpdateLevel, Uuid,
};

const WAIT: Duration = Duration::from_secs(20);
const PROFILE: &str = "Shared Codex socket";
const FIRST: &str = "Begin the shared fixture turn.";
const QUEUED: &str = "Process this separate CLI follow-up.";
const REJOIN: &str = "Continue the shared turn after cancellation.";
const STEER: &str = "Use this additional instruction on the same turn.";
const TERMINAL: &str = "Steer the follow-up from the Tokn terminal.";

struct Fixture {
  host: PathBuf,
  codex: PathBuf,
  project: PathBuf,
  endpoint: String,
  server: Child,
  model: ModelServer,
}

impl Fixture {
  async fn start(steps: Vec<ModelStep>) -> TestResult<Self> {
    let root = PathBuf::from(env::var_os("TOKN_SDK_TEST_ROOT").ok_or("Missing fixture home")?);
    let host = fixture_host()?;
    let codex = PathBuf::from(env::var_os("TOKN_SESSION_CODEX_EXECUTABLE").ok_or("Missing Codex executable")?);
    let home = PathBuf::from(env::var_os("CODEX_HOME").ok_or("Missing isolated Codex home")?);
    assert_eq!(home, root.join("codex"));
    assert!(Client::connect().await?.is_none());
    let project = root.join("project");
    fs::create_dir(&project)?;
    fs::create_dir_all(&home)?;
    let model = ModelServer::start(steps).await?;
    fs::write(
      home.join("config.toml"),
      model_config(&project, &model, MODEL, "disabled"),
    )?;
    let socket = root.join("owner.sock");
    let endpoint = format!("unix://{}", socket.display());
    let mut server = Command::new(&codex)
      .current_dir(&project)
      .args(["app-server", "--listen", &endpoint])
      .stdin(Stdio::null())
      .kill_on_drop(true)
      .spawn()?;
    timeout(WAIT, async {
      while !socket.exists() {
        assert!(server.try_wait()?.is_none(), "Codex exited before binding its socket");
        sleep(Duration::from_millis(25)).await;
      }
      std::io::Result::Ok(())
    })
    .await??;
    Ok(Self {
      host,
      codex,
      project,
      endpoint,
      server,
      model,
    })
  }

  async fn connect(&self) -> TestResult<(Client, String)> {
    let client = Client::connect_or_start(&self.host).await?;
    let profiles = client
      .save_runtime_profile(
        client.runtime_profiles().await?.revision,
        RuntimeProfileInput {
          profile_id: None,
          name: PROFILE.into(),
          provider: Provider::Codex,
          mode: RuntimeMode::Attached,
          executable: None,
          arguments: Vec::new(),
          working_directory: None,
          endpoint: Some(self.endpoint.clone()),
          environment: None,
          credentials: None,
          is_default: true,
        },
      )
      .await?;
    let profile = profiles
      .profiles
      .into_iter()
      .find(|p| p.name == PROFILE)
      .ok_or("Missing socket profile")?;
    Ok((client, profile.profile_id))
  }

  fn command(&self, verb: &str) -> Command {
    let mut cmd = Command::new(&self.codex);
    cmd
      .current_dir(&self.project)
      .args([verb, "--remote", &self.endpoint])
      .stdin(Stdio::null())
      .stdout(Stdio::piped())
      .kill_on_drop(true);
    cmd
  }

  async fn active(&self, session: &Session, id: &str) -> TestResult<String> {
    let probe = CodexAdapter::connect(EndpointOptions::new("probe"), &self.endpoint, None).await?;
    let active = probe.inspect_active_thread(id).await?;
    assert_eq!(active.working_directory(), Some(self.project.as_path()));
    let turn = active.turn_id().to_owned();
    probe.close().await?;
    wait_view(session, UpdateLevel::All, |view| {
      view.observations().any(|row| {
        row.event["type"] == "lifecycle"
          && row.event["phase"] == "started"
          && row.event["session_id"] == id
          && row.event["turn_id"] == turn
      })
    })
    .await?
    .close()
    .await?;
    Ok(turn)
  }

  async fn finish(mut self, client: Client) -> TestResult {
    let inventory = client.runtime_inventory().await?;
    let [runtime] = inventory.runtimes.as_slice() else {
      return Err("Expected exactly one runtime".into());
    };
    assert_eq!(runtime.ownership, Ownership::Attached);
    assert_eq!(runtime.session_count, 1);
    client.shutdown().await?;
    assert!(self.server.try_wait()?.is_none(), "Detaching killed the shared owner");
    // Codex may link this endpoint to a socket in its own runtime directory.
    // Let the owner unlink both. kill_on_drop is the fallback on a timeout.
    let socket = tokn_codex_adapter::unix_socket_path(&self.endpoint).ok_or("Missing fixture socket")?;
    let target = socket.canonicalize()?;
    let pid = libc::pid_t::try_from(self.server.id().ok_or("Missing owner process")?)?;
    // SAFETY: this is the unreaped fixture child. Its PID cannot be reused before wait.
    if unsafe { libc::kill(pid, libc::SIGTERM) } != 0 {
      return Err(std::io::Error::last_os_error().into());
    }
    assert!(timeout(WAIT, self.server.wait()).await??.success());
    assert!(!target.try_exists()?, "Codex left its listening socket behind");
    Ok(())
  }
}

async fn wait_view(
  session: &Session,
  level: UpdateLevel,
  ready: impl Fn(&SessionView) -> bool,
) -> TestResult<SessionFeed> {
  let mut feed = session.follow(level).await?;
  timeout(WAIT, async {
    while !ready(feed.view()) {
      assert!(feed.next().await?.is_some());
    }
    Ok::<_, tokn_session_sdk::Error>(())
  })
  .await
  .map_err(|_| "The expected history was not published")??;
  Ok(feed)
}

// A fresh tail can start after the first prompt even in these short threads.
// Check each logical message once across overlapping reading windows.
async fn assert_history(session: &Session, reply: &str, inputs: &[&str]) -> TestResult {
  let mut feed = wait_view(session, UpdateLevel::Messages, |view| {
    view.timeline().any(|row| row.summary.contains(reply))
  })
  .await?;
  let mut rows = BTreeMap::new();
  loop {
    for row in feed.view().timeline() {
      rows.insert(row.event_key.clone(), row.summary.clone());
    }
    if !feed.load_earlier().await? {
      break;
    }
  }
  feed.close().await?;
  for text in inputs.iter().copied().chain([reply]) {
    assert_eq!(rows.values().filter(|row| row.contains(text)).count(), 1, "{text}");
  }
  assert!(!rows.values().any(|row| row.contains("must never be committed")));
  Ok(())
}

#[tokio::test]
#[ignore = "requires a disposable SDK home and Codex CLI with exec --remote and queue --remote"]
async fn cli_queues_and_rejoins_a_daemon_created_thread() -> TestResult {
  let (first, release) = ModelStep::gated_text("First reply.");
  let (second, cancelled) = ModelStep::gated_text("This result must never be committed.");
  let fixture = Fixture::start(vec![first, second, ModelStep::text("Reply after rejoining.")]).await?;
  let (client, profile) = fixture.connect().await?;
  let project = client.register_project(&fixture.project).await?;
  let (_, session) = launch(&client, &project, &profile, FIRST).await?;
  model_tools(&fixture.model, 1, FIRST).await?;
  let id = session
    .snapshot()
    .await?
    .and_then(|s| s.session_id)
    .ok_or("Missing native thread")?;
  let session = client.session_by_key(wait_for_codex_key(&client, &id).await?);
  let turn = fixture.active(&session, &id).await?;
  let queued = timeout(
    WAIT,
    fixture
      .command("queue")
      .args(["--thread", &id, "--message", QUEUED])
      .output(),
  )
  .await??;
  assert!(queued.status.success(), "{queued:?}");
  assert_eq!(fixture.model.requests().len(), 1);
  assert_eq!(fixture.active(&session, &id).await?, turn);
  release.release();
  model_tools(&fixture.model, 2, QUEUED).await?;
  let next = fixture.active(&session, &id).await?;
  assert_ne!(turn, next);
  assert!(cancelled.stream_is_open());
  let receipt = session.cancel_turn(Uuid::new_v4()).await?;
  assert_eq!(receipt.status, InputDeliveryStatus::Accepted, "{receipt:?}");
  wait_view(&session, UpdateLevel::All, |view| {
    view.observations().any(|row| {
      row.event["type"] == "lifecycle" && row.event["turn_id"] == next && row.event["outcome"] == "interrupted"
    })
  })
  .await?
  .close()
  .await?;
  timeout(WAIT, async {
    while cancelled.stream_is_open() {
      sleep(Duration::from_millis(25)).await;
    }
  })
  .await?;
  let resumed = timeout(
    WAIT,
    fixture
      .command("exec")
      .args(["--json", "--skip-git-repo-check", "resume", &id, REJOIN])
      .output(),
  )
  .await??;
  assert!(resumed.status.success(), "{resumed:?}");
  assert_eq!(thread_id(resumed.stdout.as_slice()).await?, id);
  model_tools(&fixture.model, 3, REJOIN).await?;
  assert_history(&session, "Reply after rejoining.", &[FIRST, QUEUED, REJOIN]).await?;
  fixture.finish(client).await
}

async fn thread_id(output: impl AsyncRead + Unpin) -> TestResult<String> {
  let mut lines = BufReader::new(output).lines();
  while let Some(line) = lines.next_line().await? {
    let row: Value = serde_json::from_str(&line)?;
    if row["type"] == "thread.started" {
      return Ok(row["thread_id"].as_str().ok_or("Missing CLI thread ID")?.into());
    }
  }
  Err("Missing CLI thread.started event".into())
}

#[tokio::test]
#[ignore = "requires a disposable SDK home and Codex CLI with exec --remote and queue --remote"]
async fn daemon_rejoins_and_steers_a_cli_created_thread() -> TestResult {
  let (first, release) = ModelStep::gated_text("Consider the new input.");
  let (steered, continue_turn) = ModelStep::gated_text("Steering applied.");
  let (queued_turn, finish_queue) = ModelStep::gated_text("Starting the queued follow-up.");
  let fixture = Fixture::start(vec![first, steered, queued_turn, ModelStep::text("Queue completed.")]).await?;
  let mut cli = fixture
    .command("exec")
    .args(["--json", "--skip-git-repo-check", FIRST])
    .spawn()?;
  let id = timeout(WAIT, thread_id(cli.stdout.as_mut().ok_or("Missing CLI stdout")?)).await??;
  model_tools(&fixture.model, 1, FIRST).await?;
  let (client, _) = fixture.connect().await?;
  let key = wait_for_codex_key(&client, &id).await?;
  let session = client.session_by_key(&key);
  let turn = fixture.active(&session, &id).await?;
  let attached = session.attach().await?;
  assert_eq!(session.control_status().await?.is_running, Some(true));
  client.shutdown().await?;
  let client = Client::connect_or_start(&fixture.host).await?;
  let session = client.session_by_key(&key);
  let rejoined = session.attach().await?;
  assert_ne!(attached.instance_id, rejoined.instance_id);
  assert_eq!(fixture.active(&session, &id).await?, turn);
  let message = Message::new(Uuid::new_v4(), STEER);
  let mut queue = fixture.command("queue");
  queue.args(["--thread", &id, "--message", QUEUED]);
  let (admitted, queued) = timeout(WAIT, async { tokio::join!(session.send(&message), queue.output()) }).await?;
  let admitted = admitted?;
  assert_eq!(admitted.status, InputDeliveryStatus::Accepted, "{admitted:?}");
  let queued = queued?;
  assert!(queued.status.success(), "{queued:?}");
  // Steering can interrupt one model stream and start another inside the
  // same turn. Compare the native IDs and actual inputs on each stream.
  assert_eq!(fixture.active(&session, &id).await?, turn);
  release.release();
  model_tools(&fixture.model, 2, STEER).await?;
  assert_eq!(fixture.active(&session, &id).await?, turn);
  continue_turn.release();
  model_tools(&fixture.model, 3, QUEUED).await?;
  let next = fixture.active(&session, &id).await?;
  assert_ne!(turn, next);

  // No endpoint override. The terminal must use the daemon's live binding.
  let terminal = env::var_os("TOKN_SDK_TEST_CLI").ok_or("Missing fixture CLI")?;
  let receipt = timeout(
    WAIT,
    Command::new(terminal)
      .args(["steer", "--source", "codex", &id, TERMINAL])
      .kill_on_drop(true)
      .output(),
  )
  .await??;
  assert!(receipt.status.success(), "{receipt:?}");
  finish_queue.release();
  model_tools(&fixture.model, 4, TERMINAL).await?;
  let output = timeout(WAIT, cli.wait_with_output()).await??;
  assert!(output.status.success(), "{output:?}");
  assert_history(&session, "Queue completed.", &[FIRST, STEER, QUEUED, TERMINAL]).await?;
  fixture.finish(client).await
}
