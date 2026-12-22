use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
  env, fs,
  path::{Path, PathBuf},
  sync::{Arc, Mutex},
  time::Duration,
};
use tokio::{net::TcpListener, task::JoinSet};
use tokio_tungstenite::tungstenite::Message as Frame;
use tokn_interaction_tests::TestResult;
use tokn_session_sdk::{
  Client, CreationPhase, Event, Events, FirstInputState, Provider, RuntimeMode, RuntimeProfileInput, SessionSnapshot,
  Uuid,
};

const PROFILE: &str = "Local Codex delayed history fixture";
const THREAD: &str = "a25252f6-64c2-4c1e-a27b-93ba03e2c950";
const TURN: &str = "fixture-turn";
const PROMPT: &str = "Record this first message exactly once.";
const TIMESTAMP: &str = "2026-11-01T12:00:00Z";
const DEADLINE: Duration = Duration::from_secs(30);

#[tokio::test]
#[ignore = "requires the isolated SDK runner and a built tokn-session CLI"]
async fn sdk_receives_delayed_codex_history_after_daemon_restart() -> TestResult {
  let root = PathBuf::from(env::var_os("TOKN_SDK_TEST_ROOT").ok_or("Missing fixture home")?);
  let cli = PathBuf::from(env::var_os("TOKN_SDK_TEST_CLI").ok_or("Missing fixture CLI")?);
  let codex_home = PathBuf::from(env::var_os("CODEX_HOME").ok_or("Missing isolated Codex home")?);
  let project_dir = root.join("codex-delayed-history");
  let history_dir = codex_home.join("sessions/2026/11/01");
  fs::create_dir(&project_dir)?;
  fs::create_dir_all(&history_dir)?;
  let project_dir = project_dir.canonicalize()?;
  let history = history_dir
    .canonicalize()?
    .join(format!("rollout-2026-11-01T12-00-00-{THREAD}.jsonl"));
  let peer = CodexPeer::start(project_dir.clone(), history.clone()).await?;

  assert!(Client::connect().await?.is_none());
  let client = Client::connect_or_start(&cli).await?;
  let project = client.register_project(&project_dir).await?;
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
        endpoint: Some(peer.endpoint.clone()),
        environment: None,
        credentials: None,
        is_default: false,
      },
    )
    .await?;
  let profile = profiles
    .profiles
    .iter()
    .find(|profile| profile.name == PROFILE)
    .ok_or("Missing delayed history profile")?;
  let request_id = Uuid::new_v4();
  let launch = client
    .prepare_session_using(&project, Provider::Codex, Some(&profile.profile_id), request_id, PROMPT)
    .await?;
  let mut events = ready_events(&client).await?;
  let session = client.create_session(&launch).await?;
  let pending = wait_for_phase(&mut events, request_id, CreationPhase::HistoryPending).await?;
  assert_eq!(pending.session_id.as_deref(), Some(THREAD));
  assert_eq!(pending.creation_input_state, Some(FirstInputState::Accepted));
  assert!(!history.exists());

  drop((events, session));
  client.shutdown().await?;
  assert!(Client::connect().await?.is_none());
  drop(client);
  let requests = peer.requests();
  assert_eq!(count(&requests, "initialize"), 1);
  assert_eq!(count(&requests, "thread/start"), 1);
  assert_eq!(count(&requests, "turn/start"), 1);
  assert_eq!(count(&requests, "thread/resume"), 0);
  assert!(requests.iter().any(|request| {
    request["method"] == "turn/start"
      && request["params"]["threadId"] == THREAD
      && request["params"]["input"] == json!([{"type":"text","text":PROMPT,"text_elements":[]}])
  }));

  let client = Client::connect_or_start(&cli).await?;
  let mut events = ready_events(&client).await?;
  assert!(!history.exists());
  // Make a complete rollout visible after the process and subscriber are ready.
  // Only the push stream can satisfy the following phase check.
  write_rollout(&history, &project_dir)?;
  let ready = wait_for_phase(&mut events, request_id, CreationPhase::Ready).await?;
  let key = ready.session_key.ok_or("The Ready event omitted its verified key")?;
  assert_eq!(ready.provider, Provider::Codex);
  assert_eq!(ready.project_id, project.project_id);
  assert_eq!(ready.session_id.as_deref(), Some(THREAD));
  assert_eq!(ready.creation_input_state, Some(FirstInputState::Accepted));
  assert!(ready.revision > pending.revision);

  let recovered = client
    .recover_session(&launch, Some(&key))
    .await?
    .ok_or("The passive receipt lookup did not find the published session")?;
  assert_eq!(recovered.mcp_capabilities().await?.session_key, key);
  let history = client
    .session_by_key(&key)
    .read_window(tokn_session_sdk::viewer::UpdateLevel::Messages, None)
    .await?;
  assert!(history.timeline().any(|event| event.summary.contains(PROMPT)));
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  assert_eq!(peer.requests(), requests, "Passive publication sent a native request");
  drop(events);
  client.shutdown().await?;
  Ok(())
}

async fn ready_events(client: &Client) -> TestResult<Events> {
  let mut events = client.events().await?;
  assert!(matches!(
    tokio::time::timeout(DEADLINE, events.next()).await??,
    Some(Event::Ready)
  ));
  Ok(events)
}

async fn wait_for_phase(events: &mut Events, request_id: Uuid, phase: CreationPhase) -> TestResult<SessionSnapshot> {
  tokio::time::timeout(DEADLINE, async {
    while let Some(event) = events.next().await? {
      let Event::ManagedSessionChanged(snapshot) = event else {
        continue;
      };
      if snapshot.request_id != request_id {
        continue;
      }
      assert_ne!(snapshot.creation_phase, Some(CreationPhase::Failed), "{snapshot:?}");
      if phase == CreationPhase::HistoryPending {
        assert!(snapshot.session_key.is_none(), "Published before the rollout existed");
      }
      if snapshot.creation_phase == Some(phase) {
        return Ok(snapshot);
      }
    }
    Err(format!("The SDK event stream ended before {phase:?}").into())
  })
  .await
  .map_err(|_| format!("The SDK event stream never reported {phase:?}"))?
}

fn write_rollout(history: &Path, project: &Path) -> TestResult {
  let staged = history.with_extension("staged");
  let header = json!({
    "timestamp":TIMESTAMP, "type":"session_meta",
    "payload":{"id":THREAD,"cwd":project,"timestamp":TIMESTAMP,"model_provider":"fixture"}
  });
  let user = json!({
    "timestamp":TIMESTAMP, "type":"event_msg", "payload":{"type":"user_message","message":PROMPT}
  });
  fs::write(&staged, format!("{header}\n{user}\n"))?;
  fs::rename(staged, history)?;
  Ok(())
}

fn count(requests: &[Value], method: &str) -> usize {
  requests.iter().filter(|request| request["method"] == method).count()
}

struct CodexPeer {
  endpoint: String,
  requests: Arc<Mutex<Vec<Value>>>,
  listener: tokio::task::JoinHandle<()>,
}

impl CodexPeer {
  async fn start(cwd: PathBuf, history: PathBuf) -> TestResult<Self> {
    let socket = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("ws://{}", socket.local_addr()?);
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = requests.clone();
    let thread = json!({
      "id":THREAD, "cwd":cwd, "path":history, "ephemeral":false,
      "status":{"type":"idle"}, "model":"fixture-model", "modelProvider":"fixture", "turns":[]
    });
    let listener = tokio::spawn(async move {
      let mut peers = JoinSet::new();
      loop {
        tokio::select! {
          incoming = socket.accept() => {
            let Ok((stream, _)) = incoming else { break };
            let recorded = recorded.clone();
            let thread = thread.clone();
            peers.spawn(async move {
              let Ok(mut peer) = tokio_tungstenite::accept_async(stream).await else { return };
              while let Some(Ok(Frame::Text(line))) = peer.next().await {
                let request: Value = serde_json::from_str(&line).expect("JSON-RPC request");
                recorded.lock().unwrap().push(request.clone());
                let (Some(id), Some(method)) = (request.get("id"), request["method"].as_str()) else { continue };
                let response = match method {
                  "initialize" => json!({"id":id,"result":{"userAgent":"delayed-history-test"}}),
                  "thread/start" => json!({"id":id,"result":{
                    "thread":thread,"cwd":thread["cwd"],"model":"fixture-model","modelProvider":"fixture"
                  }}),
                  "thread/read" => json!({"id":id,"result":{"thread":thread}}),
                  "turn/start" => json!({"id":id,"result":{"turn":{"id":TURN,"status":"inProgress","items":[]}}}),
                  _ => json!({"id":id,"error":{"code":-32601,"message":"Unexpected fixture method"}}),
                };
                if peer.send(Frame::Text(response.to_string().into())).await.is_err() {
                  break;
                }
                if method == "turn/start" {
                  let completed = json!({"method":"turn/completed","params":{
                    "threadId":THREAD,"turn":{"id":TURN,"status":"completed","items":[]}
                  }});
                  if peer.send(Frame::Text(completed.to_string().into())).await.is_err() {
                    break;
                  }
                }
              }
            });
          }
          _ = peers.join_next(), if !peers.is_empty() => {}
        }
      }
    });
    Ok(Self {
      endpoint,
      requests,
      listener,
    })
  }

  fn requests(&self) -> Vec<Value> {
    self.requests.lock().unwrap().clone()
  }
}

impl Drop for CodexPeer {
  fn drop(&mut self) {
    self.listener.abort();
  }
}
