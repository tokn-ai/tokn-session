use super::*;
use crate::{
  images::{ImageTarget, UploadImageChunkRequest},
  model::{InputDeliveryStatus, SubmitSessionInputRequest},
  repository::ViewerRepository,
  rpc_profiles::{RpcCredentials, RpcRuntimeProfileInput, RpcSaveProfileRequest},
  session_supervisor::{CancelSessionTurnRequest, SessionControlRequest, SessionControlStatus},
  workspace::{
    CreateProjectSessionRequest, CreateSessionWithExtensionsRequest, CreateSessionWithMcpRequest,
    ManagedSessionRequest, RegisterProjectRequest,
  },
};
use futures_util::{SinkExt, StreamExt};
use std::time::Duration;
use tokn_grok_protocol::subagents::GrokSubagent;
use tokn_interaction_core::creation::FirstInputState;
use tokn_interaction_core::runtime::NativeSessionDescriptor;
use tokn_interaction_core::{Capabilities, SessionTarget};

#[tokio::test]
async fn codex_app_tool_launch_refuses_an_attached_profile_before_native_startup() {
  use crate::workspace::CodexDynamicTool;

  let directory = tempfile::tempdir().unwrap();
  let service = service(ViewerProvider::Codex, directory.path().to_path_buf());
  let project = project(&service, &directory.path().join("project"));
  let peer = CodexPeer::start(
    directory.path().join("thread.jsonl"),
    project.folder_path.clone().into(),
    false,
  )
  .await;
  let profile = save_profile(&service, LiveProvider::Codex, peer.endpoint.clone(), None, true).await;
  let mut creation = request(&project);
  creation.runtime_profile_id = Some(profile);
  creation.runtime_revision = Some(service.get_rpc_runtime_profiles().await.unwrap().revision);
  let error = service
    .create_session_with_extensions(CreateSessionWithExtensionsRequest {
      creation,
      initial_mcp_servers: Vec::new(),
      initial_grok_subagents: Vec::new(),
      initial_opencode_tool_denials: Default::default(),
      initial_zcode_subagent_configuration: None,
      initial_hidden_tools: Default::default(),
      initial_codex_dynamic_tools: vec![CodexDynamicTool {
        namespace: "fixture_app".into(),
        name: "inspect_item".into(),
        description: "Read a fixture item".into(),
        input_schema: json!({"type":"object", "properties": {}}),
      }],
    })
    .await
    .unwrap_err();
  assert!(error.message.contains("require a managed Codex runtime"));
  assert_eq!(peer.count("initialize"), 0);
  assert!(service.sessions.runtimes.inventory().runtimes.is_empty());
  service.sessions.shutdown().await;
}

struct Repository {
  provider: ViewerProvider,
  location: PathBuf,
}

impl ViewerRepository for Repository {
  fn list_session_headers(&self, provider: ViewerProvider) -> Result<Vec<SessionHeader>, String> {
    if provider != self.provider {
      return Ok(Vec::new());
    }
    tokn_session_source::catalog::SessionCatalog::list_session_headers(provider, Some(self.location.clone()))
  }

  fn file_session_roots(&self, provider: ViewerProvider) -> Result<Vec<PathBuf>, String> {
    if provider != self.provider {
      return Ok(Vec::new());
    }
    Ok(vec![self.location.clone()])
  }

  fn session_header_at_path(&self, provider: ViewerProvider, path: &Path) -> Result<SessionHeader, String> {
    tokn_session_source::catalog::SessionCatalog::session_header_at_path(provider, Some(self.location.clone()), path)
  }

  fn session_header_exact(
    &self,
    provider: ViewerProvider,
    path: &Path,
    session_id: &str,
  ) -> Result<SessionHeader, String> {
    if provider == ViewerProvider::Codex {
      let header = self.session_header_at_path(provider, path)?;
      if header.id != session_id {
        return Err("Exact native identity changed".into());
      }
      return Ok(header);
    }
    if provider == ViewerProvider::OpenCode {
      return tokn_session_opencode::OpenCodeSessionSource::new(Some(path.to_path_buf()))
        .session_header_exact(session_id);
    }
    self
      .list_session_headers(provider)?
      .into_iter()
      .find(|header| header.path == path && header.id == session_id)
      .ok_or_else(|| "Exact native header is unavailable".to_owned())
  }

  fn load_fixture(&self, locator: &SessionLocator) -> Result<Fixture, String> {
    Fixture::read(locator.provider, Some(self.location.clone()), &locator.session_id)
  }
}

fn service(provider: ViewerProvider, location: PathBuf) -> ViewerService {
  let service = ViewerService::new(Arc::new(Repository { provider, location }));
  service
    .sessions
    .runtimes
    .set_discovery_environment(crate::rpc_runtime::discovery::DiscoveryEnvironment::default());
  service
}

fn project(service: &ViewerService, folder: &Path) -> crate::workspace::RegisteredProject {
  std::fs::create_dir_all(folder).unwrap();
  service
    .register_project(RegisterProjectRequest {
      folder_path: folder.to_string_lossy().into_owned(),
      name: None,
    })
    .unwrap()
}

async fn save_profile(
  service: &ViewerService,
  provider: LiveProvider,
  endpoint: String,
  cwd: Option<String>,
  is_default: bool,
) -> String {
  let current = service.get_rpc_runtime_profiles().await.unwrap();
  let snapshot = service
    .save_rpc_runtime_profile(RpcSaveProfileRequest {
      expected_revision: current.revision,
      profile: RpcRuntimeProfileInput {
        profile_id: None,
        name: format!("{provider:?} test"),
        provider,
        mode: RpcRuntimeMode::Attached,
        executable: None,
        arguments: Vec::new(),
        working_directory: cwd,
        endpoint: Some(endpoint),
        environment: None,
        credentials: Some(RpcCredentials::None),
        is_default,
      },
    })
    .await
    .unwrap();
  snapshot.profiles.last().unwrap().profile_id.clone()
}

#[cfg(unix)]
async fn save_zcode_fixture(
  service: &ViewerService,
  project: &crate::workspace::RegisteredProject,
  requests: &Path,
  capabilities: Value,
  snapshot: Option<Value>,
  lifecycle_file: Option<&Path>,
) {
  use sha2::{Digest, Sha256};
  use std::os::unix::fs::PermissionsExt;
  let history = tokn_session_zcode::ZCodeSessionSource::new(None)
    .database_path()
    .unwrap();
  let database_id = format!("{:x}", Sha256::digest(history.to_str().unwrap().as_bytes()));
  let script = r#"#!/bin/sh
    if [ "$1" = --version ]; then
      printf 'version\n' >> "$FIXTURE_VERSION_PROBES"
      printf '0.18.0\n'
      exit 0
    fi
    # Without a lifecycle fixture, intentionally invalidate the launch witness.
    if [ -z "$FIXTURE_LIFECYCLE" ]; then printf '\n# started fixture\n' >> "$0"; fi
    printf '{"method":"startup/storageState","params":{"databaseKind":"session","phase":"ready","databaseId":"%s"}}\n' "$FIXTURE_DATABASE_ID"
    while IFS= read -r request; do
      printf '%s\n' "$request" >> "$FIXTURE_REQUESTS"
      request_id=$(printf '%s' "$request" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
      session_id=$(printf '%s' "$request" | sed -n 's/.*"sessionId":"\([^"]*\)".*/\1/p')
      case "$request" in
        *'"method":"runtime/capabilities"'*) result=$FIXTURE_CAPABILITIES ;;
        *'"method":"session/create"'*|*'"method":"session/read"'*)
          [ -n "$FIXTURE_SNAPSHOT" ] || exit 2
          result=$(printf '%s' "$FIXTURE_SNAPSHOT" | sed "s/\"sessionId\":\"sess_fixture\"/\"sessionId\":\"$session_id\"/g") ;;
        *'"method":"session/subscribe"'*) result=$(printf '{"sessionId":"%s"}' "$session_id") ;;
        *'"method":"session/lifecycle/getState"'*)
          native_state=$(cat "$FIXTURE_LIFECYCLE") || exit 2
          result=$(printf '{"sessionId":"%s","state":"%s","generation":1,"revision":1}' "$session_id" "$native_state") ;;
        *'"method":"v4/command"'*)
          command_id=$(printf '%s' "$request" | sed -n 's/.*"commandId":"\([^"]*\)".*/\1/p')
          result=$(printf '{"commandId":"%s","status":"accepted","revisionAtDecision":1,"result":{"type":"inputAccepted","delivery":"startNow","inputId":"%s"}}' "$command_id" "$command_id") ;;
        *) exit 2 ;;
      esac
      printf '{"id":%s,"result":%s}\n' "$request_id" "$result"
    done
  "#;
  let executable = requests.with_file_name("zcode-fixture");
  std::fs::write(&executable, script).unwrap();
  std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
  let current = service.get_rpc_runtime_profiles().await.unwrap();
  service
    .save_rpc_runtime_profile(RpcSaveProfileRequest {
      expected_revision: current.revision,
      profile: RpcRuntimeProfileInput {
        profile_id: None,
        name: "ZCode creation fixture".into(),
        provider: LiveProvider::ZCode,
        mode: RpcRuntimeMode::Managed,
        executable: Some(executable.to_string_lossy().into_owned()),
        arguments: Vec::new(),
        working_directory: Some(project.folder_path.clone()),
        endpoint: None,
        environment: Some(BTreeMap::from([
          ("FIXTURE_DATABASE_ID".into(), database_id),
          ("FIXTURE_REQUESTS".into(), requests.to_string_lossy().into_owned()),
          (
            "FIXTURE_VERSION_PROBES".into(),
            requests.with_extension("version.txt").to_string_lossy().into_owned(),
          ),
          ("FIXTURE_CAPABILITIES".into(), capabilities.to_string()),
          (
            "FIXTURE_LIFECYCLE".into(),
            lifecycle_file
              .map(|path| path.to_string_lossy().into_owned())
              .unwrap_or_default(),
          ),
          (
            "FIXTURE_SNAPSHOT".into(),
            snapshot.map(|value| value.to_string()).unwrap_or_default(),
          ),
        ])),
        credentials: Some(RpcCredentials::None),
        is_default: true,
      },
    })
    .await
    .unwrap();
}

#[cfg(unix)]
fn zcode_fixture_snapshot(
  project: &crate::workspace::RegisteredProject,
  selection: &Value,
  supports_images: bool,
) -> Value {
  json!({
    "protocol":{"name":"ZCode Protocol","version":1},
    "session":{
      "sessionId":"sess_fixture", "sessionKind":"interactive", "model":selection,
      "workspace":{"workspaceKey":project.folder_path,"workspacePath":project.folder_path}
    },
    "projection":{"sessionId":"unknown","status":"idle","turnCount":0},
    "runtime":{"stateRevision":0,"pendingRequestIds":[]},
    "settings":{"model":{"current":selection,"available":[{
      "ref":{"providerId":"fixture","modelId":"vision"}, "label":"Vision",
      "properties":{"inputFormat":{"supportsImage":supports_images}},
      "reasoning":{"levels":[{"value":"low"},{"value":"high"}],"defaultLevel":"high"}
    }]}}
  })
}

struct CodexPeer {
  endpoint: String,
  requests: Arc<Mutex<Vec<Value>>>,
  notifications: tokio::sync::broadcast::Sender<Value>,
  task: tokio::task::JoinHandle<()>,
}

impl CodexPeer {
  async fn start(history: PathBuf, cwd: PathBuf, supports_images: bool) -> Self {
    Self::start_with_model(history, cwd, supports_images, "test-model").await
  }

  async fn start_with_model(history: PathBuf, cwd: PathBuf, supports_images: bool, actual_model: &'static str) -> Self {
    Self::start_with_rollout(history, cwd, supports_images, actual_model, true).await
  }

  async fn start_with_rollout(
    history: PathBuf,
    cwd: PathBuf,
    supports_images: bool,
    actual_model: &'static str,
    write_rollout_on_turn_start: bool,
  ) -> Self {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = requests.clone();
    let (notifications, _) = tokio::sync::broadcast::channel::<Value>(8);
    let peer_notifications = notifications.clone();
    let task = tokio::spawn(async move {
      let mut peers = tokio::task::JoinSet::new();
      loop {
        let Ok((stream, _)) = listener.accept().await else {
          return;
        };
        let requests = recorded.clone();
        let history = history.clone();
        let cwd = cwd.clone();
        let mut notifications = peer_notifications.subscribe();
        peers.spawn(async move {
          let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
          let mut active = false;
          loop {
            let frame = tokio::select! {
              Ok(notification) = notifications.recv() => {
                if socket.send(tokio_tungstenite::tungstenite::Message::Text(notification.to_string().into())).await.is_err() {
                  break;
                }
                continue;
              }
              frame = socket.next() => frame,
            };
            let Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text))) = frame else { break };
            let request: Value = serde_json::from_str(&text).unwrap();
            requests.lock().unwrap().push(request.clone());
            let (Some(id), Some(method)) = (request.get("id"), request["method"].as_str()) else { continue };
            let thread = |active: bool| json!({
              "id":"created-codex", "cwd":cwd, "path":history, "ephemeral":false,
              "status":{"type":if active {"active"} else {"idle"}},
              "model":actual_model, "modelProvider":"test", "turns":[],
            });
            let result = match method {
              "initialize" => json!({"userAgent":"creation-test"}),
              "thread/start" => {
                assert!(!history.exists(), "native history must remain deferred until first input");
                assert_eq!(request["params"]["cwd"], json!(cwd));
                assert_eq!(request["params"]["ephemeral"], false);
                json!({"thread":thread(false),"cwd":cwd,"model":actual_model,"modelProvider":"test"})
              },
              "thread/read" => json!({"thread":thread(active)}),
              "thread/turns/list" => json!({"data":if active {vec![json!({"id":"test-turn","status":"inProgress","items":[]})]}else{Vec::new()},"nextCursor":null}),
              "model/list" => json!({"data":[{"id":"test-model","model":"test-model","displayName":"Test","inputModalities":if supports_images {vec!["text","image"]}else{vec!["text"]}}],"nextCursor":null}),
              "turn/start" => {
                if write_rollout_on_turn_start && !history.exists() {
                  write_codex_fixture_rollout(&history, &cwd);
                }
                active = true;
                json!({"turn":{"id":"test-turn","status":"inProgress","items":[]}})
              },
              "turn/interrupt" => { active = false; json!({}) },
              other => panic!("unexpected creation RPC {other}"),
            };
            if socket.send(tokio_tungstenite::tungstenite::Message::Text(json!({"id":id,"result":result}).to_string().into())).await.is_err() { break; }
          }
        });
      }
    });
    Self {
      endpoint,
      requests,
      notifications,
      task,
    }
  }

  fn count(&self, method: &str) -> usize {
    self
      .requests
      .lock()
      .unwrap()
      .iter()
      .filter(|request| request["method"] == method)
      .count()
  }

  fn notify_turn(&self, method: &str, status: &str, id: &str) {
    self
      .notifications
      .send(json!({
        "method":method,
        "params":{
          "threadId":"created-codex",
          "turn":{"id":id,"status":status,"items":[]}
        }
      }))
      .unwrap();
  }
}

impl Drop for CodexPeer {
  fn drop(&mut self) {
    self.task.abort();
  }
}

fn write_codex_fixture_rollout(path: &Path, cwd: &Path) {
  let row = json!({
    "type": "session_meta",
    "payload": {"id": "created-codex", "cwd": cwd, "timestamp": "2026-10-25T00:00:00Z", "model_provider": "test"},
  });
  let staged = path.with_extension("pending");
  std::fs::write(&staged, format!("{row}\n")).unwrap();
  std::fs::rename(staged, path).unwrap();
}

fn request(project: &crate::workspace::RegisteredProject) -> CreateProjectSessionRequest {
  CreateProjectSessionRequest {
    request_id: uuid::Uuid::new_v4().to_string(),
    project_id: project.project_id.clone(),
    prompt: "first prompt exactly once".into(),
    image_ids: Vec::new(),
    provider: LiveProvider::Codex,
    runtime_profile_id: None,
    runtime_revision: None,
    runtime_plan_id: None,
    model: None,
  }
}

#[cfg(unix)]
#[test]
fn created_histories_use_the_discovery_root_without_accepting_symlink_escapes() {
  let directory = tempfile::tempdir().unwrap();
  let actual = directory.path().join("source");
  let root = directory.path().join("configured");
  std::fs::create_dir(&actual).unwrap();
  std::os::unix::fs::symlink(&actual, &root).unwrap();
  let roots = [root.clone()];
  let history = actual.join("history.jsonl");
  assert_eq!(created_history_path(&root.join("history.jsonl"), &roots).unwrap(), None);
  std::fs::write(&history, []).unwrap();
  assert_eq!(
    created_history_path(&history, &roots).unwrap(),
    Some(root.join("history.jsonl"))
  );
  let outside = directory.path().join("outside.jsonl");
  std::fs::write(&outside, []).unwrap();
  let escape = root.join("escape.jsonl");
  std::os::unix::fs::symlink(outside, &escape).unwrap();
  assert!(created_history_path(&escape, &roots).is_err());
}

#[tokio::test]
async fn codex_delayed_history_reaches_a_passive_viewer_subscription() {
  assert_delayed_codex_history_publication(false).await;
}

#[tokio::test]
async fn codex_delayed_history_reaches_a_passive_viewer_subscription_after_restart() {
  assert_delayed_codex_history_publication(true).await;
}

async fn assert_delayed_codex_history_publication(restart_before_publication: bool) {
  let directory = tempfile::tempdir().unwrap();
  let history_root = directory.path().join("codex");
  let state_dir = directory.path().join("viewer");
  std::fs::create_dir(&history_root).unwrap();
  let history = history_root.join("delayed.jsonl");
  let service = persistent_codex_fixture(&history_root, &state_dir);
  let project = project(&service, &directory.path().join("project"));
  let cwd = PathBuf::from(&project.folder_path);
  let peer = CodexPeer::start_with_rollout(history.clone(), cwd.clone(), true, "test-model", false).await;
  save_profile(&service, LiveProvider::Codex, peer.endpoint.clone(), None, true).await;
  let runtime = crate::runtime::ViewerRuntime::start(service.clone());
  let mut events = runtime.events.subscribe();
  let creation = request(&project);
  let request_id = creation.request_id.clone();
  service.create_project_session(creation).await.unwrap();

  let pending = wait_for_creation_event(&service, &mut events, &request_id, CreationPhase::HistoryPending).await;
  assert_eq!(pending["creation_input_state"], "accepted");
  assert_eq!(pending["session_id"], "created-codex");
  assert!(pending["session_key"].is_null());
  assert_eq!(peer.count("thread/start"), 1);
  assert_eq!(peer.count("turn/start"), 1);
  assert!(!history.exists());

  // The pending event is emitted before the workflow's final publication
  // attempt. Its durable lease is released only after that attempt returns.
  // Keep history absent until then, so that attempt cannot satisfy this test.
  let lease_path = state_dir.join(format!("session-create-{request_id}.lease"));
  let lease = tokio::time::timeout(Duration::from_secs(5), async {
    loop {
      if let Some(lease) = tokn_session_storage::try_acquire_private_lock(&lease_path).unwrap() {
        return lease;
      }
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
  })
  .await
  .expect("the original creation worker still holds its request lease");
  let receipt_request = ManagedSessionRequest {
    request_id: Some(request_id.clone()),
    session_key: None,
  };
  let retained = service
    .get_managed_session_receipt(receipt_request.clone())
    .await
    .unwrap()
    .unwrap();
  assert_eq!(retained.creation_phase, Some(CreationPhase::HistoryPending));
  assert!(retained.session_key.is_none());
  drop(lease);

  let (service, runtime, mut events) = if restart_before_publication {
    drop(events);
    drop(runtime);
    service.sessions.shutdown().await;
    drop(service);

    let service = persistent_codex_fixture(&history_root, &state_dir);
    let pending = service
      .get_managed_session_receipt(receipt_request.clone())
      .await
      .unwrap()
      .unwrap();
    assert_eq!(pending.creation_phase, Some(CreationPhase::HistoryPending));
    assert_eq!(pending.creation_input_state, Some(FirstInputState::Accepted));
    assert_eq!(pending.session_id.as_deref(), Some("created-codex"));
    assert!(pending.session_key.is_none());
    assert!(service.list_rpc_runtimes().await.unwrap().runtimes.is_empty());
    let retained_project = service
      .session_index
      .get_registered_project(&project.project_id)
      .unwrap()
      .expect("the restarted Viewer lost the registered project");
    assert_eq!(retained_project.folder_path, project.folder_path);
    let runtime = crate::runtime::ViewerRuntime::start(service.clone());
    let events = runtime.events.subscribe();
    (service, runtime, events)
  } else {
    (service, runtime, events)
  };

  assert!(!history.exists());
  write_codex_fixture_rollout(&history, &cwd);
  let published = wait_for_creation_event(&service, &mut events, &request_id, CreationPhase::Ready).await;
  assert_eq!(published["creation_input_state"], "accepted");
  assert_eq!(published["session_id"], "created-codex");
  let key = published["session_key"].as_str().expect("missing verified session key");
  let locator = decode_session_key(key).unwrap();
  assert_eq!(locator.provider, ViewerProvider::Codex);
  assert_eq!(locator.session_id, "created-codex");
  assert_eq!(locator.source_path, history);
  assert_eq!(peer.count("thread/start"), 1);
  assert_eq!(peer.count("turn/start"), 1);
  assert_eq!(peer.count("thread/resume"), 0);
  if restart_before_publication {
    assert_eq!(peer.count("initialize"), 1);
    assert!(service.list_rpc_runtimes().await.unwrap().runtimes.is_empty());
  }

  drop(events);
  drop(runtime);
  service.sessions.shutdown().await;
  let reopened = persistent_codex_fixture(&history_root, &state_dir);
  let persisted = reopened
    .get_managed_session_receipt(receipt_request)
    .await
    .unwrap()
    .unwrap();
  assert_eq!(persisted.session_key.as_deref(), Some(key));
  assert_eq!(persisted.creation_phase, Some(CreationPhase::Ready));
  assert_eq!(persisted.creation_input_state, Some(FirstInputState::Accepted));
  assert!(reopened.list_rpc_runtimes().await.unwrap().runtimes.is_empty());
  reopened.sessions.shutdown().await;
}

fn persistent_codex_fixture(history_root: &Path, state_dir: &Path) -> ViewerService {
  std::fs::create_dir_all(state_dir).unwrap();
  let index = SessionIndex::open(&state_dir.join("session-index.sqlite")).unwrap();
  let repository = Arc::new(Repository {
    provider: ViewerProvider::Codex,
    location: history_root.to_path_buf(),
  });
  let mut viewer = ViewerService::new_with_index(repository, Arc::new(index));
  viewer.sessions =
    crate::session_supervisor::SessionSupervisor::new(Some(state_dir.to_path_buf()), viewer.interactions.clone())
      .unwrap();
  viewer
    .sessions
    .runtimes
    .set_discovery_environment(crate::rpc_runtime::discovery::DiscoveryEnvironment::default());
  viewer
}

async fn wait_for_creation_event(
  service: &ViewerService,
  events: &mut tokio::sync::broadcast::Receiver<crate::runtime::ViewerEvent>,
  request_id: &str,
  phase: CreationPhase,
) -> Value {
  let phase = json!(phase);
  let observed = tokio::time::timeout(Duration::from_secs(8), async {
    loop {
      let event = events.recv().await.unwrap();
      for event in event.for_local_viewer() {
        if event.event == "managed-session-changed"
          && event.payload["request_id"] == request_id
          && event.payload["creation_phase"] == phase
        {
          return std::sync::Arc::unwrap_or_clone(event.payload);
        }
      }
    }
  })
  .await;
  match observed {
    Ok(event) => event,
    Err(_) => {
      let retained = service
        .get_managed_session_receipt(ManagedSessionRequest {
          request_id: Some(request_id.into()),
          session_key: None,
        })
        .await;
      panic!("the passive Viewer subscription did not observe creation phase {phase}. Retained receipt {retained:?}");
    }
  }
}

async fn settled(service: &ViewerService, request_id: &str) -> CreationSnapshot {
  tokio::time::timeout(Duration::from_secs(8), async {
    loop {
      let receipt = service.creation_manager().unwrap().get(request_id).unwrap().unwrap();
      if matches!(receipt.phase, CreationPhase::Ready | CreationPhase::Failed)
        || receipt.first_input == FirstInputState::Rejected
      {
        return receipt;
      }
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
  })
  .await
  .unwrap_or_else(|_| {
    panic!(
      "creation did not settle: {:?}",
      service.creation_manager().unwrap().get(request_id)
    )
  })
}

async fn control_running(service: &ViewerService, session_key: &str, running: bool) -> SessionControlStatus {
  tokio::time::timeout(Duration::from_secs(2), async {
    loop {
      let status = service
        .get_session_control(SessionControlRequest {
          session_key: session_key.into(),
        })
        .await
        .unwrap();
      // A thread/read can observe active status before turn/started supplies
      // the native turn ID. Only the second observation authorizes Stop.
      if status.is_running == Some(running) && (!running || status.cancel_target.is_some()) {
        return status;
      }
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
  })
  .await
  .expect("verified native activity must reach session control")
}

#[tokio::test]
async fn codex_creation_indexes_real_history_and_reuses_one_runtime_for_followup_and_stop() {
  let directory = tempfile::tempdir().unwrap();
  let history_root = directory.path().join("codex");
  std::fs::create_dir(&history_root).unwrap();
  let history_root = history_root.canonicalize().unwrap();
  let service = service(ViewerProvider::Codex, history_root.clone());
  let project = project(&service, &directory.path().join("project"));
  let history = history_root.join("created.jsonl");
  let peer = CodexPeer::start(history.clone(), project.folder_path.clone().into(), true).await;
  save_profile(&service, LiveProvider::Codex, peer.endpoint.clone(), None, true).await;
  let options = service
    .get_session_creation_options(SessionCreationOptionsRequest {
      project_id: project.project_id.clone(),
    })
    .await
    .unwrap();
  assert!(
    options
      .providers
      .iter()
      .find(|provider| provider.provider == LiveProvider::Codex)
      .unwrap()
      .available
  );
  assert_eq!(peer.count("initialize"), 0, "options must not activate runtimes");
  let request = request(&project);
  let (first, second) = tokio::join!(
    service.create_project_session(request.clone()),
    service.create_project_session(request.clone())
  );
  first.unwrap();
  second.unwrap();
  let receipt = settled(&service, &request.request_id).await;
  assert_eq!(receipt.phase, CreationPhase::Ready);
  assert_eq!(receipt.first_input, FirstInputState::Accepted);
  assert!(history.is_file());
  let snapshot = service
    .get_managed_session(ManagedSessionRequest {
      request_id: Some(request.request_id.clone()),
      session_key: None,
    })
    .await
    .unwrap()
    .unwrap();
  let summary = snapshot.session.expect("navigation requires an indexed real session");
  assert_eq!(summary.session_id, "created-codex");
  let key = receipt.session_key.unwrap();
  assert!(service.sessions.runtimes.binding(&key).is_some());
  assert_eq!(peer.count("thread/start"), 1);
  assert_eq!(peer.count("turn/start"), 1);
  let previous_requests = peer.requests.lock().unwrap().len();
  let attachment = service
    .attach_session(SessionControlRequest {
      session_key: key.clone(),
    })
    .await
    .unwrap();
  assert_eq!(attachment.session_key, key);
  assert_eq!(attachment.instance_id, receipt.created.unwrap().target.instance_id);
  assert_eq!(peer.requests.lock().unwrap().len(), previous_requests);
  let input = SubmitSessionInputRequest {
    delivery: None,
    request_id: uuid::Uuid::new_v4().to_string(),
    session_key: key.clone(),
    text: "follow up".into(),
    image_ids: Vec::new(),
    model_selection: None,
    hidden_tools: Default::default(),
  };
  let first = service.submit_session_input(input.clone()).await.unwrap();
  let duplicate = service.submit_session_input(input).await.unwrap();
  assert_eq!(first.status, InputDeliveryStatus::Accepted);
  assert_eq!(duplicate.status, first.status);
  assert_eq!(peer.count("turn/start"), 2);
  let thread_reads = peer.count("thread/read");
  let model_reads = peer.count("model/list");
  peer.notify_turn("turn/started", "inProgress", "test-turn");
  let running = control_running(&service, &key, true).await;
  assert!(running.available, "{running:?}");
  assert_eq!(std::fs::read_to_string(history).unwrap().lines().count(), 1);
  assert_eq!(
    peer.count("thread/read"),
    thread_reads,
    "Stop readiness uses the bound local snapshot"
  );
  assert_eq!(
    peer.count("model/list"),
    model_reads,
    "Stop readiness does not load a model catalog"
  );
  let stop = |status: &SessionControlStatus| CancelSessionTurnRequest {
    target: status.cancel_target.clone().unwrap(),
    request_id: uuid::Uuid::new_v4().to_string(),
    session_key: key.clone(),
  };
  // A second client can start a turn on the same runtime and thread while
  // the Viewer still displays the previous turn's Stop button.
  peer.notify_turn("turn/completed", "completed", "test-turn");
  assert!(control_running(&service, &key, false).await.cancel_target.is_none());
  peer.notify_turn("turn/started", "inProgress", "other-client");
  let next = control_running(&service, &key, true).await;
  assert_eq!(next.instance_id, running.instance_id);
  assert_ne!(next.cancel_target, running.cancel_target);
  let stale = service.cancel_session_turn(stop(&running)).await.unwrap();
  assert_eq!(stale.status, InputDeliveryStatus::NotSent);
  assert_eq!(peer.count("turn/interrupt"), 0);
  let request = stop(&next);
  let cancellation = service.cancel_session_turn(request.clone()).await.unwrap();
  assert_eq!(cancellation.status, InputDeliveryStatus::Accepted);
  peer.notify_turn("turn/completed", "interrupted", "other-client");
  let idle = control_running(&service, &key, false).await;
  let replay = service.cancel_session_turn(request).await.unwrap();
  assert_eq!(replay.status, cancellation.status);
  assert_eq!(peer.count("turn/interrupt"), 1);
  assert!(
    peer
      .requests
      .lock()
      .unwrap()
      .iter()
      .any(|rpc| { rpc["method"] == "turn/interrupt" && rpc["params"]["turnId"] == "other-client" })
  );
  assert_eq!(idle.instance_id, running.instance_id);
  assert_eq!(
    peer.count("thread/resume"),
    0,
    "created bindings must be adopted without resume"
  );
  assert_eq!(
    service.list_rpc_runtimes().await.unwrap().runtimes[0].status,
    "connected"
  );
  service.sessions.shutdown().await;
}

#[tokio::test]
async fn cold_rpc_session_with_removed_profile_does_not_activate_the_default() {
  use crate::rpc_profiles::RpcRemoveProfileRequest;
  use crate::rpc_runtime::RpcCloseRuntimeRequest;

  let directory = tempfile::tempdir().unwrap();
  let history_root = directory.path().canonicalize().unwrap().join("codex");
  std::fs::create_dir(&history_root).unwrap();
  let service = service(ViewerProvider::Codex, history_root.clone());
  let project = project(&service, &directory.path().join("project"));
  let cwd = PathBuf::from(&project.folder_path);
  let default = CodexPeer::start(history_root.join("default.jsonl"), cwd.clone(), true).await;
  let selected = CodexPeer::start(history_root.join("selected.jsonl"), cwd, true).await;
  save_profile(&service, LiveProvider::Codex, default.endpoint.clone(), None, true).await;
  let profile_id = save_profile(&service, LiveProvider::Codex, selected.endpoint.clone(), None, false).await;
  let revision = service.get_rpc_runtime_profiles().await.unwrap().revision;
  let mut creation = request(&project);
  creation.runtime_profile_id = Some(profile_id.clone());
  creation.runtime_revision = Some(revision);
  service.create_project_session(creation.clone()).await.unwrap();
  let receipt = settled(&service, &creation.request_id).await;
  let key = receipt.session_key.unwrap();
  let target = receipt.created.unwrap().target;
  assert!(
    service
      .close_rpc_runtime(RpcCloseRuntimeRequest {
        request_id: uuid::Uuid::new_v4().to_string(),
        runtime_id: target.runtime_id,
        expected_instance_id: target.instance_id,
      })
      .await
      .unwrap()
      .closed
  );
  service
    .delete_rpc_runtime_profile(RpcRemoveProfileRequest {
      expected_revision: revision,
      profile_id,
    })
    .await
    .unwrap();

  let control = || SessionControlRequest {
    session_key: key.clone(),
  };
  let status = service.get_session_control(control()).await.unwrap();
  assert!(!status.available);
  assert!(status.message.contains("runtime profile"), "{}", status.message);
  let attach = service.attach_session(control()).await.unwrap_err();
  assert_eq!(attach.kind, ErrorKind::Unavailable);
  assert_eq!(attach.message, status.message);
  let send = service
    .submit_session_input(SubmitSessionInputRequest {
      delivery: None,
      request_id: uuid::Uuid::new_v4().to_string(),
      session_key: key,
      text: "follow up".into(),
      image_ids: Vec::new(),
      model_selection: None,
      hidden_tools: Default::default(),
    })
    .await
    .unwrap();
  assert_eq!(send.status, InputDeliveryStatus::NotSent);
  assert_eq!(send.message, status.message);
  assert_eq!(default.count("initialize"), 0);
  assert_eq!(selected.count("turn/start"), 1);
  assert!(service.list_rpc_runtimes().await.unwrap().runtimes.is_empty());
  service.sessions.shutdown().await;
}

#[tokio::test]
async fn rpc_creation_uuid_cannot_admit_pi_while_a_duplicate_rpc_call_observes_it() {
  let directory = tempfile::tempdir().unwrap();
  let history_root = directory.path().join("codex");
  std::fs::create_dir(&history_root).unwrap();
  let history_root = history_root.canonicalize().unwrap();
  let mut service = service(ViewerProvider::Codex, history_root.clone());
  // A regression must never launch an installed Pi or reach a provider account.
  service.sessions.managed =
    crate::managed_sessions::ManagedSessions::with_test_executable(None, directory.path().join("must-not-start-pi"))
      .unwrap();
  let project = project(&service, &directory.path().join("project"));
  let peer = CodexPeer::start(
    history_root.join("created.jsonl"),
    project.folder_path.clone().into(),
    true,
  )
  .await;
  save_profile(&service, LiveProvider::Codex, peer.endpoint.clone(), None, true).await;
  let request = request(&project);
  service.create_project_session(request.clone()).await.unwrap();
  let mut pi = request.clone();
  pi.provider = LiveProvider::Pi;
  let (observed, rejected) = tokio::join!(
    service.create_project_session(request.clone()),
    service.create_project_session(pi.clone()),
  );
  assert_eq!(observed.unwrap().request_id, request.request_id);
  let rejected = rejected.unwrap_err();
  assert!(!rejected.may_have_started);
  assert!(rejected.message.contains("another agent"));
  let identity = ManagedSessionRequest {
    request_id: Some(request.request_id.clone()),
    session_key: None,
  };
  assert!(service.sessions.managed.get(&identity).unwrap().is_none());
  let receipt = settled(&service, &request.request_id).await;
  assert_eq!(receipt.phase, CreationPhase::Ready);
  let rejected = service.create_project_session(pi).await.unwrap_err();
  assert!(!rejected.may_have_started);
  assert!(service.sessions.managed.get(&identity).unwrap().is_none());
  assert_eq!(peer.count("thread/start"), 1);
  assert_eq!(peer.count("turn/start"), 1);
  service.sessions.shutdown().await;
}

#[tokio::test]
async fn prepared_rpc_recovery_requires_the_original_prompt_runtime_and_initial_mcp() {
  check_prepared_rpc_mcp_receipt(
    ViewerProvider::Grok,
    LiveProvider::Grok,
    McpServer::http("fixture", "https://fixture.example/mcp"),
  )
  .await;
  check_prepared_rpc_mcp_receipt(
    ViewerProvider::ZCode,
    LiveProvider::ZCode,
    McpServer::stdio("fixture", std::env::current_exe().unwrap()),
  )
  .await;
}

async fn check_prepared_rpc_mcp_receipt(provider: ViewerProvider, live_provider: LiveProvider, server: McpServer) {
  let directory = tempfile::tempdir().unwrap();
  let service = service(provider, directory.path().join("history"));
  let project = project(&service, &directory.path().join("project"));
  let mut creation = request(&project);
  creation.provider = live_provider;
  // An unconfigured profile keeps this test independent of installed agents.
  creation.runtime_profile_id = Some(uuid::Uuid::new_v4().to_string());
  creation.runtime_revision = Some(1);
  let exact = || CreateSessionWithMcpRequest {
    creation: creation.clone(),
    initial_mcp_servers: vec![server.clone()],
  };
  let manager = service.creation_manager().unwrap();
  assert!(service.get_prepared_session_receipt(exact()).await.unwrap().is_none());
  assert!(manager.get(&creation.request_id).unwrap().is_none());
  manager
    .create(CreationRequest {
      request_id: creation.request_id.clone(),
      provider: creation.provider,
      project_id: creation.project_id.clone(),
      working_directory: project.folder_path.into(),
      input: MessageInput {
        text: creation.prompt.clone(),
        ..Default::default()
      },
      image_ids: Vec::new(),
      runtime: creation_runtime(&creation).unwrap(),
      runtime_plan: None,
      runtime_plan_id: None,
      model: None,
      initial_mcp_servers: vec![server.clone()],
      provider_options: None,
    })
    .await
    .unwrap();
  let retained = settled(&service, &creation.request_id).await;
  let recovered = service.get_prepared_session_receipt(exact()).await.unwrap().unwrap();
  assert_eq!(recovered.request_id, retained.request_id);
  assert_eq!(recovered.revision, retained.revision);

  let mut different_prompt = exact();
  different_prompt.creation.prompt = "different prompt".into();
  let mut different_revision = exact();
  different_revision.creation.runtime_revision = Some(2);
  let mut different_servers = exact();
  different_servers.initial_mcp_servers.clear();
  for mismatch in [different_prompt, different_revision, different_servers] {
    let error = service.get_prepared_session_receipt(mismatch).await.unwrap_err();
    assert!(error.contains("different content"), "{error}");
  }
  assert_eq!(
    manager.get(&creation.request_id).unwrap().unwrap().revision,
    retained.revision
  );
  assert!(service.list_rpc_runtimes().await.unwrap().runtimes.is_empty());
  service.sessions.shutdown().await;
}

#[tokio::test]
async fn prepared_grok_recovery_matches_canonical_definitions_without_launching() {
  let directory = tempfile::tempdir().unwrap();
  let service = service(ViewerProvider::Grok, directory.path().join("history"));
  let project = project(&service, &directory.path().join("project"));
  let mut creation = request(&project);
  creation.provider = LiveProvider::Grok;
  creation.runtime_profile_id = Some(uuid::Uuid::new_v4().to_string());
  creation.runtime_revision = Some(1);
  let alpha = GrokSubagent::new("alpha", "Review", "First fixture definition").unwrap();
  let beta = GrokSubagent::new("beta", "Inspect", "Second fixture definition").unwrap();
  let extensions = |initial_grok_subagents| CreateSessionWithExtensionsRequest {
    creation: creation.clone(),
    initial_mcp_servers: Vec::new(),
    initial_grok_subagents,
    initial_opencode_tool_denials: Default::default(),
    initial_codex_dynamic_tools: Vec::new(),
    initial_zcode_subagent_configuration: None,
    initial_hidden_tools: Default::default(),
  };
  let manager = service.creation_manager().unwrap();
  manager
    .create(CreationRequest {
      request_id: creation.request_id.clone(),
      provider: creation.provider,
      project_id: creation.project_id.clone(),
      working_directory: project.folder_path.into(),
      input: MessageInput {
        text: creation.prompt.clone(),
        ..Default::default()
      },
      image_ids: Vec::new(),
      runtime: creation_runtime(&creation).unwrap(),
      runtime_plan: None,
      runtime_plan_id: None,
      model: None,
      initial_mcp_servers: Vec::new(),
      provider_options: Some(ProviderCreationOptions::encode(&[&alpha, &beta]).unwrap()),
    })
    .await
    .unwrap();
  let retained = settled(&service, &creation.request_id).await;
  let recovered = service
    .get_prepared_session_with_extensions_receipt(extensions(vec![beta.clone(), alpha.clone()]))
    .await
    .unwrap()
    .unwrap();
  assert_eq!(recovered.revision, retained.revision);
  let mut changed = alpha;
  changed.prompt = "Changed fixture definition".into();
  for definitions in [Vec::new(), vec![changed, beta]] {
    let error = service
      .get_prepared_session_with_extensions_receipt(extensions(definitions))
      .await
      .unwrap_err();
    assert!(error.contains("different content"), "{error}");
  }
  assert!(service.list_rpc_runtimes().await.unwrap().runtimes.is_empty());
  service.sessions.shutdown().await;
}

#[tokio::test]
async fn sdk_codex_interactions_use_the_bound_thread_without_exposing_human_commands() {
  use tokn_interaction_core::{InteractionKind, InteractionResponse, PermissionDecision, QuestionAnswer};
  use tokn_session_service::interaction::{RespondSessionInteractionRequest, SessionInteractionsRequest};

  let directory = tempfile::tempdir().unwrap();
  let history = directory.path().canonicalize().unwrap();
  let service = service(ViewerProvider::Codex, history.clone());
  let project = project(&service, &directory.path().join("project"));
  let peer = CodexPeer::start(history.join("created.jsonl"), project.folder_path.clone().into(), true).await;
  save_profile(&service, LiveProvider::Codex, peer.endpoint.clone(), None, true).await;
  let creation = request(&project);
  service.create_project_session(creation.clone()).await.unwrap();
  let key = settled(&service, &creation.request_id).await.session_key.unwrap();
  for frame in [
    json!({"id":"ordinary-approval","method":"item/commandExecution/requestApproval","params":{
      "threadId":"created-codex","turnId":"test-turn","itemId":"ordinary-item","kind":"command",
      "command":"printf fixture","reason":"Run the fixture command?","availableDecisions":["decline","accept","acceptForSession"]
    }}),
    json!({"id":"ordinary-question","method":"item/tool/requestUserInput","params":{
      "threadId":"created-codex","turnId":"test-turn","itemId":"question-item","isBlocking":true,
      "questions":[{"id":"pick","header":"Fixture color","question":"Pick one","options":[{"label":"Blue","description":"Second option"}]}]
    }}),
    json!({"id":"desktop-checkpoint","method":"item/commandExecution/requestApproval","params":{
      "threadId":"created-codex","turnId":"test-turn","itemId":"human-item","kind":"humanCommand",
      "approvalId":"human-approval","cwd":project.folder_path,"command":"printf checkpoint",
      "availableDecisions":["accept","decline","cancel"]
    }}),
  ] {
    peer.notifications.send(frame).unwrap();
  }
  let list_request = || SessionInteractionsRequest {
    session_key: key.clone(),
  };
  let pending = tokio::time::timeout(Duration::from_secs(2), async {
    loop {
      let result = service.list_sdk_session_interactions(list_request()).await.unwrap();
      if result.interactions.len() >= 2 {
        break result;
      }
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
  })
  .await
  .unwrap();
  assert_eq!(pending.interactions.len(), 2);
  assert!(
    service
      .list_session_interactions(list_request())
      .await
      .unwrap()
      .interactions
      .is_empty()
  );
  let approval = pending
    .interactions
    .iter()
    .find(|item| item.kind == InteractionKind::Permission)
    .unwrap();
  assert_eq!(approval.details.as_deref(), Some("printf fixture"));
  assert_eq!(
    approval.permission_decisions,
    [PermissionDecision::Deny, PermissionDecision::AllowOnce]
  );
  let question = pending
    .interactions
    .iter()
    .find(|item| item.kind == InteractionKind::Question)
    .unwrap();
  assert_eq!(question.questions[0].options[0].label, "Blue");
  let respond = |interaction_id: String, response| RespondSessionInteractionRequest {
    session_key: key.clone(),
    request_id: uuid::Uuid::new_v4().to_string(),
    runtime_id: pending.runtime_id.clone().unwrap(),
    instance_id: pending.instance_id.clone().unwrap(),
    interaction_id,
    child_session_id: None,
    response,
  };
  let allow = InteractionResponse::Permission {
    decision: PermissionDecision::AllowOnce,
  };
  let forged = respond("request:\"desktop-checkpoint\"".into(), allow.clone());
  assert_eq!(
    service.respond_sdk_session_interaction(forged).await.unwrap().status,
    InputDeliveryStatus::NotSent
  );
  let approve = respond(approval.interaction_id.clone(), allow);
  assert_eq!(
    service
      .respond_session_interaction(approve.clone())
      .await
      .unwrap()
      .status,
    InputDeliveryStatus::NotSent
  );
  for request in [
    approve.clone(),
    approve,
    respond(
      question.interaction_id.clone(),
      InteractionResponse::Answers {
        answers: vec![QuestionAnswer {
          question_id: "pick".into(),
          answers: vec!["Blue".into()],
          custom: None,
        }],
      },
    ),
  ] {
    assert_eq!(
      service.respond_sdk_session_interaction(request).await.unwrap().status,
      InputDeliveryStatus::Accepted
    );
  }
  tokio::time::timeout(Duration::from_secs(2), async {
    loop {
      let replies: Vec<_> = peer
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|frame| frame.get("result").is_some())
        .cloned()
        .collect();
      if replies.len() >= 3 {
        assert_eq!(replies.len(), 3);
        assert!(replies.contains(&json!({"id":"desktop-checkpoint","result":{"decision":"decline"}})));
        assert!(replies.contains(&json!({"id":"ordinary-approval","result":{"decision":"accept"}})));
        assert!(
          replies.contains(&json!({"id":"ordinary-question","result":{"answers":{"pick":{"answers":["Blue"]}}}}))
        );
        break;
      }
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
  })
  .await
  .unwrap();
  service.sessions.shutdown().await;
}

#[tokio::test]
async fn unsupported_initial_images_never_send_a_first_prompt() {
  use base64::Engine;
  let directory = tempfile::tempdir().unwrap();
  let history_root = directory.path().join("codex");
  std::fs::create_dir(&history_root).unwrap();
  let history_root = history_root.canonicalize().unwrap();
  let service = service(ViewerProvider::Codex, history_root.clone());
  let project = project(&service, &directory.path().join("project"));
  let history = history_root.join("created.jsonl");
  let peer = CodexPeer::start(history.clone(), project.folder_path.clone().into(), false).await;
  save_profile(&service, LiveProvider::Codex, peer.endpoint.clone(), None, true).await;
  let mut bytes = std::io::Cursor::new(Vec::new());
  image::DynamicImage::new_rgb8(1, 1)
    .write_to(&mut bytes, image::ImageFormat::Png)
    .unwrap();
  let bytes = bytes.into_inner();
  let uploaded = service
    .upload_image_chunk(UploadImageChunkRequest {
      target: ImageTarget::Project {
        project_id: project.project_id.clone(),
      },
      upload_id: uuid::Uuid::new_v4().to_string(),
      offset: 0,
      total_bytes: bytes.len(),
      mime_type: "image/png".into(),
      name: None,
      data_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
    })
    .await
    .unwrap();
  let mut request = request(&project);
  request.prompt.clear();
  request.image_ids.push(uploaded.image_id.unwrap());
  service.create_project_session(request.clone()).await.unwrap();
  settled(&service, &request.request_id).await;
  // Inspect the final reason after deferred history publication has drained.
  service.sessions.shutdown().await;
  let receipt = service
    .creation_manager()
    .unwrap()
    .get(&request.request_id)
    .unwrap()
    .unwrap();
  assert_eq!(receipt.first_input, FirstInputState::Rejected);
  assert!(
    receipt
      .message
      .as_ref()
      .is_some_and(|message| message.contains("image support")),
    "{:?}",
    receipt.message
  );
  assert_eq!(peer.count("thread/start"), 1);
  assert_eq!(peer.count("turn/start"), 0);
  assert!(!history.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn creation_options_accept_a_local_codex_socket_without_connecting() {
  let directory = tempfile::tempdir().unwrap();
  let service = service(ViewerProvider::Codex, directory.path().to_path_buf());
  let project = project(&service, &directory.path().join("project"));
  let endpoint = format!("unix://{}", directory.path().join("app server.sock").display());
  let profile = save_profile(&service, LiveProvider::Codex, endpoint, None, true).await;
  let options = service
    .get_session_creation_options(SessionCreationOptionsRequest {
      project_id: project.project_id,
    })
    .await
    .unwrap();
  let choice = options
    .providers
    .iter()
    .find(|choice| choice.provider == LiveProvider::Codex)
    .unwrap();
  assert!(choice.available, "{:?}", choice.reason);
  let selected = choice.runtimes.iter().find(|item| item.profile_id == profile).unwrap();
  assert!(selected.available, "{:?}", selected.reason);
  assert_eq!(choice.default_profile_id, Some(profile));
  assert!(service.list_rpc_runtimes().await.unwrap().runtimes.is_empty());
  service.sessions.shutdown().await;
}

#[tokio::test]
async fn creation_options_reject_remote_endpoints_and_other_opencode_folders_without_activation() {
  let directory = tempfile::tempdir().unwrap();
  let service = service(ViewerProvider::Codex, directory.path().to_path_buf());
  let project = project(&service, &directory.path().join("project"));
  save_profile(
    &service,
    LiveProvider::Codex,
    "wss://example.invalid/rpc".into(),
    None,
    true,
  )
  .await;
  save_profile(
    &service,
    LiveProvider::Dsh,
    "https://example.invalid".into(),
    None,
    true,
  )
  .await;
  save_profile(
    &service,
    LiveProvider::OpenCode,
    "http://127.0.0.1:1".into(),
    Some(directory.path().to_string_lossy().into_owned()),
    true,
  )
  .await;
  let options = service
    .get_session_creation_options(SessionCreationOptionsRequest {
      project_id: project.project_id,
    })
    .await
    .unwrap();
  for provider in [LiveProvider::Codex, LiveProvider::Dsh, LiveProvider::OpenCode] {
    let choice = options
      .providers
      .iter()
      .find(|choice| choice.provider == provider)
      .unwrap();
    assert!(!choice.available);
    assert!(choice.reason.is_some());
  }
  assert!(service.list_rpc_runtimes().await.unwrap().runtimes.is_empty());
  service.sessions.shutdown().await;
}

fn receipt(project: &crate::workspace::RegisteredProject, provider: LiveProvider, id: &str) -> CreationSnapshot {
  CreationSnapshot {
    request_id: uuid::Uuid::new_v4().to_string(),
    provider,
    project_id: project.project_id.clone(),
    working_directory: project.folder_path.clone().into(),
    runtime: None,
    runtime_plan: None,
    runtime_plan_id: None,
    model: None,
    fingerprint: "a".repeat(64),
    native_input_guard: None,
    revision: 1,
    phase: CreationPhase::HistoryPending,
    planned_native_id: Some(id.into()),
    created: Some(CreatedNativeSession {
      provider,
      profile_id: uuid::Uuid::new_v4().to_string(),
      target: SessionTarget {
        runtime_id: "test".into(),
        instance_id: "instance".into(),
        session_id: Some(id.into()),
      },
      native: NativeSessionDescriptor {
        native_id: id.into(),
        working_directory: project.folder_path.clone().into(),
        history_path: None,
      },
      capabilities: Capabilities::default(),
    }),
    first_input: FirstInputState::Accepted,
    session_key: None,
    message: None,
    cancel_requested: false,
  }
}

#[cfg(unix)]
#[tokio::test]
async fn opencode_creation_accepts_the_same_project_through_a_symlink_without_activation() {
  let directory = tempfile::tempdir().unwrap();
  let service = service(ViewerProvider::Codex, directory.path().join("history"));
  let project = project(&service, &directory.path().join("project"));
  let alias = directory.path().join("project-alias");
  std::os::unix::fs::symlink(&project.folder_path, &alias).unwrap();
  save_profile(
    &service,
    LiveProvider::OpenCode,
    "http://127.0.0.1:1".into(),
    Some(alias.to_string_lossy().into_owned()),
    true,
  )
  .await;
  let options = service
    .get_session_creation_options(SessionCreationOptionsRequest {
      project_id: project.project_id,
    })
    .await
    .unwrap();
  let choice = options
    .providers
    .iter()
    .find(|choice| choice.provider == LiveProvider::OpenCode)
    .unwrap();
  assert!(choice.available, "{:?}", choice.reason);
  assert!(choice.runtimes[0].available);
  assert_eq!(choice.runtime_plan_id, choice.runtimes[0].runtime_plan_id);
  assert!(service.list_rpc_runtimes().await.unwrap().runtimes.is_empty());
  service.sessions.shutdown().await;
}

#[tokio::test]
async fn draft_catalog_does_not_create_history_and_model_is_applied_once_at_creation() {
  use crate::workspace::{ListSessionCreationModelsRequest, SessionCreationModelSelection};
  let directory = tempfile::tempdir().unwrap();
  let history_root = directory.path().join("codex");
  std::fs::create_dir(&history_root).unwrap();
  let history_root = history_root.canonicalize().unwrap();
  let service = service(ViewerProvider::Codex, history_root.clone());
  let project = project(&service, &directory.path().join("project"));
  let history = history_root.join("created.jsonl");
  let peer = CodexPeer::start(history.clone(), project.folder_path.clone().into(), true).await;
  let profile = save_profile(&service, LiveProvider::Codex, peer.endpoint.clone(), None, true).await;
  let catalog = service
    .list_session_creation_models(ListSessionCreationModelsRequest {
      project_id: project.project_id.clone(),
      provider: LiveProvider::Codex,
      runtime_profile_id: None,
      runtime_revision: None,
      runtime_plan_id: None,
    })
    .await
    .unwrap();
  assert!(!history.exists());
  assert_eq!(peer.count("thread/start"), 0);
  assert_eq!(peer.count("turn/start"), 0);
  assert!(service.list_rpc_runtimes().await.unwrap().runtimes.is_empty());
  assert_eq!(catalog.runtime_profile_id.as_deref(), Some(profile.as_str()));
  let mut request = request(&project);
  request.runtime_plan_id = catalog.runtime_plan_id.clone();
  request.model = Some(SessionCreationModelSelection {
    model_provider: catalog.models[0].model.model_provider.clone(),
    model_id: catalog.models[0].model.model_id.clone(),
    catalog_revision: catalog.catalog_revision.unwrap(),
    runtime_profile_id: catalog.runtime_profile_id,
    runtime_revision: catalog.runtime_revision,
    runtime_plan_id: catalog.runtime_plan_id,
  });
  let (first, duplicate) = tokio::join!(
    service.create_project_session(request.clone()),
    service.create_project_session(request.clone()),
  );
  first.unwrap();
  duplicate.unwrap();
  let receipt = settled(&service, &request.request_id).await;
  assert_eq!(receipt.phase, CreationPhase::Ready);
  assert_eq!(receipt.model.unwrap().model_id, "test-model");
  assert_eq!(peer.count("thread/start"), 1);
  assert_eq!(peer.count("turn/start"), 1);
  let start = peer
    .requests
    .lock()
    .unwrap()
    .iter()
    .find(|value| value["method"] == "thread/start")
    .cloned()
    .unwrap();
  assert_eq!(start["params"]["model"], "test-model");
  // Retry checks only the immutable receipt, even if its catalog proof expired.
  request.model.as_mut().unwrap().catalog_revision = "0".repeat(64);
  service.create_project_session(request.clone()).await.unwrap();
  request.model.as_mut().unwrap().model_id = "different-model".into();
  assert!(service.create_project_session(request).await.is_err());
  assert_eq!(peer.count("turn/start"), 1);
  service.sessions.shutdown().await;
}

#[tokio::test]
async fn stale_draft_model_is_rejected_before_creation_admission() {
  use crate::workspace::{ListSessionCreationModelsRequest, SessionCreationModelSelection};
  let directory = tempfile::tempdir().unwrap();
  let service = service(ViewerProvider::Codex, directory.path().join("codex"));
  let project = project(&service, &directory.path().join("project"));
  let peer = CodexPeer::start(
    directory.path().join("history.jsonl"),
    project.folder_path.clone().into(),
    true,
  )
  .await;
  save_profile(&service, LiveProvider::Codex, peer.endpoint.clone(), None, true).await;
  let catalog = service
    .list_session_creation_models(ListSessionCreationModelsRequest {
      project_id: project.project_id.clone(),
      provider: LiveProvider::Codex,
      runtime_profile_id: None,
      runtime_revision: None,
      runtime_plan_id: None,
    })
    .await
    .unwrap();
  let mut request = request(&project);
  request.model = Some(SessionCreationModelSelection {
    model_provider: None,
    model_id: "test-model".into(),
    catalog_revision: catalog.catalog_revision.unwrap(),
    runtime_profile_id: catalog.runtime_profile_id,
    runtime_revision: catalog.runtime_revision,
    runtime_plan_id: None,
  });
  // Replacing the Automatic default invalidates the model's pinned revision.
  save_profile(&service, LiveProvider::Codex, peer.endpoint.clone(), None, true).await;
  let error = service.create_project_session(request.clone()).await.unwrap_err();
  assert!(!error.may_have_started);
  assert!(
    service
      .creation_manager()
      .unwrap()
      .get(&request.request_id)
      .unwrap()
      .is_none()
  );
  assert_eq!(peer.count("thread/start"), 0);
  assert_eq!(peer.count("turn/start"), 0);
  service.sessions.shutdown().await;
}

#[tokio::test]
async fn runtime_default_is_pinned_from_availability_and_stale_plan_never_activates() {
  let directory = tempfile::tempdir().unwrap();
  let service = service(ViewerProvider::Codex, directory.path().join("codex"));
  let project = project(&service, &directory.path().join("project"));
  let peer = CodexPeer::start(
    directory.path().join("history.jsonl"),
    project.folder_path.clone().into(),
    true,
  )
  .await;
  save_profile(&service, LiveProvider::Codex, peer.endpoint.clone(), None, true).await;
  let options = service
    .get_session_creation_options(SessionCreationOptionsRequest {
      project_id: project.project_id.clone(),
    })
    .await
    .unwrap();
  let mut request = request(&project);
  request.runtime_plan_id = options
    .providers
    .iter()
    .find(|entry| entry.provider == LiveProvider::Codex)
    .unwrap()
    .runtime_plan_id
    .clone();
  assert!(request.runtime_plan_id.is_some());
  assert_eq!(peer.count("initialize"), 0);
  save_profile(&service, LiveProvider::Codex, peer.endpoint.clone(), None, true).await;
  let error = service.create_project_session(request.clone()).await.unwrap_err();
  assert!(!error.may_have_started);
  assert!(error.message.contains("configuration changed"));
  assert!(
    service
      .creation_manager()
      .unwrap()
      .get(&request.request_id)
      .unwrap()
      .is_none()
  );
  assert_eq!(peer.count("initialize"), 0);
  service.sessions.shutdown().await;
}

#[tokio::test]
async fn model_preflight_keeps_the_server_plan_even_when_the_client_omits_its_proof() {
  use crate::workspace::{ListSessionCreationModelsRequest, SessionCreationModelSelection};
  let directory = tempfile::tempdir().unwrap();
  let service = service(ViewerProvider::Codex, directory.path().join("codex"));
  let project = project(&service, &directory.path().join("project"));
  let peer = CodexPeer::start(
    directory.path().join("history.jsonl"),
    project.folder_path.clone().into(),
    true,
  )
  .await;
  save_profile(&service, LiveProvider::Codex, peer.endpoint.clone(), None, true).await;
  let plan = service
    .sessions
    .resolve_creation_plan(LiveProvider::Codex, Path::new(&project.folder_path), None)
    .unwrap();
  save_profile(&service, LiveProvider::Codex, peer.endpoint.clone(), None, true).await;
  let catalog = service
    .list_session_creation_models(ListSessionCreationModelsRequest {
      project_id: project.project_id.clone(),
      provider: LiveProvider::Codex,
      runtime_profile_id: None,
      runtime_revision: None,
      runtime_plan_id: None,
    })
    .await
    .unwrap();
  let mut request = request(&project);
  request.model = Some(SessionCreationModelSelection {
    model_provider: None,
    model_id: "test-model".into(),
    catalog_revision: catalog.catalog_revision.unwrap(),
    runtime_profile_id: catalog.runtime_profile_id,
    runtime_revision: catalog.runtime_revision,
    runtime_plan_id: None,
  });
  let queries = peer.count("model/list");
  assert!(
    service
      .preflight_creation_model(&request, &plan)
      .await
      .unwrap_err()
      .contains("configuration changed")
  );
  assert_eq!(peer.count("model/list"), queries);
  assert_eq!(peer.count("thread/start"), 0);
  service.sessions.shutdown().await;
}

#[tokio::test]
async fn all_provider_options_share_typed_plans_without_launching_agents() {
  use crate::rpc_runtime::discovery::DiscoveryEnvironment;
  let directory = tempfile::tempdir().unwrap();
  let mut service = service(ViewerProvider::Codex, directory.path().join("history"));
  let project = project(&service, &directory.path().join("project"));
  // Resolution reads metadata only. These test executables must never be run.
  let executable = std::env::current_exe().unwrap();
  service.sessions.managed =
    crate::managed_sessions::ManagedSessions::with_test_executable(None, executable.clone()).unwrap();
  service
    .sessions
    .runtimes
    .set_discovery_environment(DiscoveryEnvironment {
      path: None,
      executables: [
        "TOKN_SESSION_CODEX_EXECUTABLE",
        "TOKN_SESSION_OPENCODE_EXECUTABLE",
        "TOKN_SESSION_ZCODE_EXECUTABLE",
        "TOKN_SESSION_QODER_EXECUTABLE",
        "TOKN_SESSION_GROK_EXECUTABLE",
        "TOKN_SESSION_DSH_EXECUTABLE",
      ]
      .into_iter()
      .map(|key| (key.to_owned(), executable.clone().into_os_string()))
      .collect(),
      ..Default::default()
    });
  let options = service
    .get_session_creation_options(SessionCreationOptionsRequest {
      project_id: project.project_id.clone(),
    })
    .await
    .unwrap();
  for entry in options.providers {
    assert!(entry.available, "{:?}: {:?}", entry.provider, entry.reason);
    if matches!(
      entry.provider,
      LiveProvider::ZCode | LiveProvider::Qoder | LiveProvider::Grok
    ) {
      assert!(entry.supports_images);
    }
    let plan = service
      .sessions
      .resolve_creation_plan(entry.provider, Path::new(&project.folder_path), None)
      .unwrap();
    assert_eq!(
      entry.runtime_plan_id.as_deref(),
      Some(plan.fingerprint().unwrap().as_str())
    );
    assert!(entry.default_profile_id.is_none());
    assert!(entry.runtimes.is_empty());
  }
  assert!(service.list_rpc_runtimes().await.unwrap().runtimes.is_empty());
  assert!(service.session_workers().is_empty());
  service.sessions.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn zcode_draft_catalog_requires_a_resident_session_and_preserves_native_failures() {
  use crate::workspace::ListSessionCreationModelsRequest;
  for supported in [true, false] {
    let directory = tempfile::tempdir().unwrap();
    let service = service(ViewerProvider::ZCode, directory.path().join("history.db"));
    let project = project(&service, &directory.path().join("project"));
    let requests = directory.path().join("requests.jsonl");
    save_zcode_fixture(
      &service,
      &project,
      &requests,
      json!({"sessionLifecycleWorkspace":supported,"sessionWorkspaceRouting":supported}),
      None,
      None,
    )
    .await;
    let plan = service
      .sessions
      .resolve_creation_plan(LiveProvider::ZCode, Path::new(&project.folder_path), None)
      .unwrap();
    let result = service
      .list_session_creation_models(ListSessionCreationModelsRequest {
        project_id: project.project_id.clone(),
        provider: LiveProvider::ZCode,
        runtime_profile_id: None,
        runtime_revision: None,
        runtime_plan_id: Some(plan.fingerprint().unwrap()),
      })
      .await;
    if supported {
      let catalog = result.unwrap();
      assert!(catalog.models.is_empty());
      assert!(catalog.catalog_revision.is_none());
      assert_eq!(
        catalog.reason.as_deref(),
        Some("Connect a ZCode session with this runtime to discover its models")
      );
      assert_eq!(catalog.runtime_plan_id, Some(plan.fingerprint().unwrap()));
      assert_eq!(
        catalog.runtime_profile_id.as_deref(),
        Some(plan.configuration.id.as_str())
      );
    } else {
      let error = result.unwrap_err();
      assert!(
        error.contains("Could not start or connect ZCode"),
        "expected a sanitized native startup failure, got: {error}"
      );
    }
    assert!(
      !requests.with_extension("version.txt").exists(),
      "cold model discovery must skip the optional CLI version probe"
    );
    let native: Vec<Value> = std::fs::read_to_string(&requests)
      .unwrap()
      .lines()
      .map(|line| serde_json::from_str(line).unwrap())
      .collect();
    assert_eq!(
      native.len(),
      1,
      "catalog inspection must not create or resume a session"
    );
    assert_eq!(native[0]["method"], "runtime/capabilities");
    if supported {
      assert!(service.sessions.runtimes.inventory().runtimes.is_empty());
    }
    service.sessions.shutdown().await;
  }
}

#[cfg(unix)]
#[tokio::test]
async fn zcode_creation_rejects_unqualified_model_identity_before_starting_native_runtime() {
  let directory = tempfile::tempdir().unwrap();
  let service = service(ViewerProvider::ZCode, directory.path().join("history.db"));
  let project = project(&service, &directory.path().join("project"));
  let requests = directory.path().join("requests.jsonl");
  save_zcode_fixture(&service, &project, &requests, json!({}), None, None).await;
  let error = service
    .sessions
    .runtimes
    .create_native_session(
      LiveProvider::ZCode,
      project.folder_path.into(),
      None,
      Some("sess_fixture".into()),
      Some(tokn_interaction_core::ModelIdentity {
        model_provider: None,
        model_id: "vision".into(),
        display_name: None,
      }),
    )
    .await
    .unwrap_err();
  assert_eq!(error.kind, ErrorKind::InvalidRequest);
  assert!(error.message.contains("provider identity"));
  assert!(!requests.exists());
  assert!(service.sessions.runtimes.inventory().runtimes.is_empty());
  service.sessions.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn zcode_resident_catalog_verifies_creation_images_and_pins_initial_model_intent() {
  use crate::workspace::{ListSessionCreationModelsRequest, SessionCreationModelSelection};
  for supports_images in [false, true] {
    let directory = tempfile::tempdir().unwrap();
    let service = service(ViewerProvider::ZCode, directory.path().join("history.db"));
    let project = project(&service, &directory.path().join("project"));
    let requests = directory.path().join("requests.jsonl");
    let selection = json!({"providerId":"fixture","modelId":"vision","options":{"reasoningLevel":"low"}});
    let snapshot = zcode_fixture_snapshot(&project, &selection, supports_images);
    save_zcode_fixture(
      &service,
      &project,
      &requests,
      json!({"sessionLifecycleWorkspace":true,"sessionWorkspaceRouting":true}),
      Some(snapshot),
      None,
    )
    .await;
    // Explicit setup supplies an existing resident; discovery must reuse it.
    let _resident = service
      .sessions
      .runtimes
      .create_native_session(
        LiveProvider::ZCode,
        project.folder_path.clone().into(),
        None,
        Some("sess_fixture".into()),
        None,
      )
      .await
      .unwrap();
    let catalog = service
      .list_session_creation_models(ListSessionCreationModelsRequest {
        project_id: project.project_id.clone(),
        provider: LiveProvider::ZCode,
        runtime_profile_id: None,
        runtime_revision: None,
        runtime_plan_id: None,
      })
      .await
      .unwrap();
    assert_eq!(catalog.models.len(), 1);
    assert_eq!(catalog.models[0].supports_images, supports_images);
    let mut request = request(&project);
    request.provider = LiveProvider::ZCode;
    request.image_ids.push(uuid::Uuid::new_v4().to_string());
    request.model = Some(SessionCreationModelSelection {
      model_provider: Some("fixture".into()),
      model_id: "vision".into(),
      catalog_revision: catalog.catalog_revision.unwrap(),
      runtime_profile_id: catalog.runtime_profile_id,
      runtime_revision: catalog.runtime_revision,
      runtime_plan_id: catalog.runtime_plan_id,
    });
    let plan = service
      .sessions
      .resolve_creation_plan(LiveProvider::ZCode, Path::new(&project.folder_path), None)
      .unwrap();
    let preflight = service.preflight_creation_model(&request, &plan).await;
    if supports_images {
      preflight.unwrap();
    } else {
      assert!(preflight.unwrap_err().contains("images"));
    }
    let model = request.model.unwrap().identity();
    let created = service
      .sessions
      .runtimes
      .create_native_session(
        LiveProvider::ZCode,
        project.folder_path.clone().into(),
        None,
        Some("sess_selected".into()),
        Some(model.clone()),
      )
      .await
      .unwrap();
    let host = Host {
      runtimes: service.sessions.runtimes.clone(),
      history: publisher(&service),
    };
    host
      .send_initial(
        &created,
        &uuid::Uuid::new_v4().to_string(),
        &MessageInput {
          text: "first input".into(),
          ..Default::default()
        },
        Some(&model),
      )
      .await
      .unwrap();
    let native: Vec<Value> = std::fs::read_to_string(&requests)
      .unwrap()
      .lines()
      .map(|line| serde_json::from_str(line).unwrap())
      .collect();
    let creates = native
      .iter()
      .filter(|request| request["method"] == "session/create")
      .collect::<Vec<_>>();
    assert_eq!(creates.len(), 2);
    assert_eq!(creates[1]["params"]["sessionId"], "sess_selected");
    assert_eq!(creates[1]["params"]["model"], selection);
    assert_eq!(creates[1]["params"]["thoughtLevel"], "low");
    assert_eq!(
      std::fs::read_to_string(requests.with_extension("version.txt")).unwrap(),
      "version\n"
    );
    assert_eq!(
      native
        .iter()
        .filter(|request| request["method"] == "runtime/capabilities")
        .count(),
      1
    );
    assert!(
      !native
        .iter()
        .any(|request| request["method"] == "session/lifecycle/ensureReady")
    );
    let send = native.iter().find(|request| request["method"] == "v4/command").unwrap();
    assert_eq!(send["params"]["payload"]["modelSelection"], selection);
    service.sessions.shutdown().await;
  }
}

#[cfg(unix)]
#[tokio::test]
async fn unverified_zcode_rejects_masked_first_prompt_before_creating_a_native_session() {
  use crate::workspace::ManagedSessionStatus;

  let directory = tempfile::tempdir().unwrap();
  let service = service(ViewerProvider::ZCode, directory.path().join("history.db"));
  let project = project(&service, &directory.path().join("project"));
  let requests = directory.path().join("requests.jsonl");
  save_zcode_fixture(
    &service,
    &project,
    &requests,
    json!({"sessionLifecycleWorkspace":true,"sessionWorkspaceRouting":true}),
    None,
    None,
  )
  .await;
  let mut creation = request(&project);
  creation.provider = LiveProvider::ZCode;
  let attempt = || {
    let mut request = CreateSessionWithExtensionsRequest::from(CreateSessionWithMcpRequest {
      creation: creation.clone(),
      initial_mcp_servers: Vec::new(),
    });
    request.initial_hidden_tools = HiddenTools::new(["WebFetch"]).unwrap();
    request
  };

  service.create_session_with_extensions(attempt()).await.unwrap();
  let recovered = tokio::time::timeout(Duration::from_secs(5), async {
    loop {
      let receipt = service
        .get_prepared_session_with_extensions_receipt(attempt())
        .await
        .unwrap()
        .unwrap();
      if receipt.status == ManagedSessionStatus::Failed {
        break receipt;
      }
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
  })
  .await
  .expect("The unsupported launch should settle without starting a session");
  assert_eq!(recovered.request_id, creation.request_id);
  assert_eq!(recovered.creation_input_state, Some(FirstInputState::NotAttempted));
  let reason = recovered.message.unwrap();
  assert!(reason.contains("no verified per-input tool visibility"), "{reason}");
  assert!(recovered.session_key.is_none());
  let native = std::fs::read_to_string(requests).unwrap();
  assert!(!native.contains("session/create"));
  assert!(!native.contains("v4/command"));
  service.sessions.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn unconfirmed_zcode_version_allows_plain_attachment_and_refuses_initial_mcp_before_storage() {
  use tokn_interaction_core::{McpServer, McpTransport, session_ownership::SessionOwnership};

  const BLOCKED: &str = "sess_blocked";
  let directory = tempfile::tempdir().unwrap();
  let history = directory.path().join("history.db");
  let index_path = directory.path().join("session-index.sqlite");
  let index = Arc::new(SessionIndex::open(&index_path).unwrap());
  let repository = Arc::new(Repository {
    provider: ViewerProvider::ZCode,
    location: history.clone(),
  });
  let mut service = ViewerService::new_with_index(repository, index);
  let lease_directory = index_path.with_file_name("session-leases");
  let ownership = SessionOwnership::new(Some(lease_directory.clone())).unwrap();
  service.sessions.runtimes = RpcRuntimeManager::new(None, service.interactions.clone())
    .with_session_ownership(SessionOwnership::new(Some(lease_directory)).unwrap())
    .unwrap();
  service
    .sessions
    .runtimes
    .set_discovery_environment(crate::rpc_runtime::discovery::DiscoveryEnvironment::default());
  let project = project(&service, &directory.path().join("project"));
  let requests = directory.path().join("requests.jsonl");
  let cwd = PathBuf::from(&project.folder_path);
  let snapshot = zcode_fixture_snapshot(&project, &json!({"providerId":"fixture","modelId":"vision"}), false);
  save_zcode_fixture(
    &service,
    &project,
    &requests,
    json!({"sessionLifecycleWorkspace":true,"sessionWorkspaceRouting":true}),
    Some(snapshot),
    None,
  )
  .await;

  let launch = CreateNativeSessionRequest {
    working_directory: cwd.clone(),
    native_id: Some(BLOCKED.into()),
    model: None,
    initial_mcp_servers: vec![McpServer {
      name: "fixture".into(),
      transport: McpTransport::Stdio {
        command: "/bin/false".into(),
        args: Vec::new(),
        env: Default::default(),
      },
    }],
    provider_options: None,
    requires_per_input_tool_visibility: false,
  };
  let runtimes = &service.sessions.runtimes;
  let held = ownership.acquire(LiveProvider::ZCode, BLOCKED).unwrap();
  let occupied = runtimes
    .create_native_session_with_options(LiveProvider::ZCode, None, launch.clone())
    .await
    .err()
    .expect("the planned session must require its exact lease before checking native MCP support");
  assert!(occupied.message.contains("already has an owner"), "{occupied:?}");
  drop(held);

  let error = runtimes
    .create_native_session_with_options(LiveProvider::ZCode, None, launch)
    .await
    .err()
    .expect("a replacement requires verified version support");
  assert_eq!(error.kind, ErrorKind::Unavailable);
  // The fixture Viewer has no private MCP directory. Its version error
  // must take precedence over the storage error and any native creation.
  assert!(error.message.contains("Could not verify the ZCode CLI version"));
  assert!(!std::fs::read_to_string(&requests).unwrap().contains("session/create"));
  let _released = ownership
    .acquire(LiveProvider::ZCode, BLOCKED)
    .expect("the native MCP refusal must release the exact planned lease while its runtime is live");

  let created = service
    .sessions
    .runtimes
    .create_native_session(LiveProvider::ZCode, cwd, None, Some("sess_zcode".into()), None)
    .await
    .unwrap();
  assert!(!created.capabilities.session_mcp_apply);
  let key = register_zcode_fixture_history(&service, &project, &history);
  service
    .sessions
    .runtimes
    .adopt_created(&created, key.clone())
    .await
    .unwrap();
  let before = std::fs::read(&requests).unwrap();
  let attachment = service
    .attach_session(SessionControlRequest {
      session_key: key.clone(),
    })
    .await
    .unwrap();
  assert_eq!(attachment.session_key, key);
  assert_eq!(attachment.instance_id, created.target.instance_id);
  assert_eq!(std::fs::read(&requests).unwrap(), before);
  service.sessions.shutdown().await;
}

#[cfg(unix)]
fn register_zcode_fixture_history(
  service: &ViewerService,
  project: &crate::workspace::RegisteredProject,
  history: &Path,
) -> String {
  let connection = rusqlite::Connection::open(history).unwrap();
  connection
    .execute_batch(include_str!("../../../tests/fixtures/zcode/root_session.sql"))
    .unwrap();
  connection
    .execute("update session set directory = ?1", [&project.folder_path])
    .unwrap();
  drop(connection);
  service.refresh_provider_catalog(ViewerProvider::ZCode).unwrap();
  let header = tokn_session_zcode::ZCodeSessionSource::new(Some(history.to_path_buf()))
    .session_header_exact("sess_zcode")
    .unwrap();
  encode_session_key(&locator_for_header(ViewerProvider::ZCode, &header)).unwrap()
}

#[cfg(unix)]
#[tokio::test]
async fn ordinary_zcode_attach_checks_native_mcp_activation_without_reopening_the_session() {
  let directory = tempfile::tempdir().unwrap();
  let history = directory.path().join("history.db");
  let service = service(ViewerProvider::ZCode, history.clone());
  let project = project(&service, &directory.path().join("project"));
  let requests = directory.path().join("requests.jsonl");
  let lifecycle = directory.path().join("lifecycle");
  std::fs::write(&lifecycle, "ready").unwrap();
  save_zcode_fixture(
    &service,
    &project,
    &requests,
    json!({"sessionLifecycleWorkspace":true,"sessionWorkspaceRouting":true}),
    Some(zcode_fixture_snapshot(
      &project,
      &json!({"providerId":"fixture","modelId":"vision"}),
      false,
    )),
    Some(&lifecycle),
  )
  .await;
  let created = service
    .sessions
    .runtimes
    .create_native_session(
      LiveProvider::ZCode,
      project.folder_path.clone().into(),
      None,
      Some("sess_zcode".into()),
      None,
    )
    .await
    .unwrap();
  assert!(created.capabilities.session_mcp_apply);
  let key = register_zcode_fixture_history(&service, &project, &history);
  service
    .sessions
    .runtimes
    .adopt_created(&created, key.clone())
    .await
    .unwrap();
  let before = std::fs::read_to_string(&requests).unwrap().len();
  let request = || SessionControlRequest {
    session_key: key.clone(),
  };
  let attachment = service.attach_session(request()).await.unwrap();
  assert_eq!(attachment.instance_id, created.target.instance_id);
  std::fs::write(&lifecycle, "unloaded").unwrap();
  assert_eq!(
    service.attach_session(request()).await.unwrap_err().kind,
    ErrorKind::Conflict
  );
  let recorded = std::fs::read_to_string(&requests).unwrap();
  let checked = recorded[before..]
    .lines()
    .map(|line| serde_json::from_str::<Value>(line).unwrap())
    .collect::<Vec<_>>();
  assert_eq!(checked.len(), 2);
  assert!(
    checked
      .iter()
      .all(|call| call["method"] == "session/lifecycle/getState" && call["params"]["sessionId"] == "sess_zcode")
  );
  service.sessions.shutdown().await;
}

#[tokio::test]
async fn ignored_native_model_retains_created_identity_without_sending_first_prompt() {
  use crate::workspace::{ListSessionCreationModelsRequest, SessionCreationModelSelection};
  let directory = tempfile::tempdir().unwrap();
  let history_root = directory.path().join("codex");
  std::fs::create_dir(&history_root).unwrap();
  let history_root = history_root.canonicalize().unwrap();
  let service = service(ViewerProvider::Codex, history_root.clone());
  let project = project(&service, &directory.path().join("project"));
  let peer = CodexPeer::start_with_model(
    history_root.join("history.jsonl"),
    project.folder_path.clone().into(),
    true,
    "fallback-model",
  )
  .await;
  save_profile(&service, LiveProvider::Codex, peer.endpoint.clone(), None, true).await;
  let catalog = service
    .list_session_creation_models(ListSessionCreationModelsRequest {
      project_id: project.project_id.clone(),
      provider: LiveProvider::Codex,
      runtime_profile_id: None,
      runtime_revision: None,
      runtime_plan_id: None,
    })
    .await
    .unwrap();
  let mut request = request(&project);
  request.model = Some(SessionCreationModelSelection {
    model_provider: None,
    model_id: "test-model".into(),
    catalog_revision: catalog.catalog_revision.unwrap(),
    runtime_profile_id: catalog.runtime_profile_id,
    runtime_revision: catalog.runtime_revision,
    runtime_plan_id: None,
  });
  service.create_project_session(request.clone()).await.unwrap();
  settled(&service, &request.request_id).await;
  service.create_project_session(request.clone()).await.unwrap();
  // Inspect the final reason after deferred history publication has drained.
  service.sessions.shutdown().await;
  let receipt = service
    .creation_manager()
    .unwrap()
    .get(&request.request_id)
    .unwrap()
    .unwrap();
  assert_eq!(receipt.created.unwrap().native.native_id, "created-codex");
  assert_eq!(receipt.first_input, FirstInputState::Rejected);
  assert!(
    receipt
      .message
      .as_ref()
      .is_some_and(|message| message.contains("did not confirm")),
    "{:?}",
    receipt.message
  );
  assert_eq!(peer.count("thread/start"), 1);
  assert_eq!(peer.count("turn/start"), 0);
}

fn publisher(service: &ViewerService) -> HistoryPublisher {
  HistoryPublisher {
    repository: service.repository.clone(),
    index: service.session_index.clone(),
    gate: service.index_refresh_gate.clone(),
    retry: service.index_retry_sender.clone(),
  }
}

#[tokio::test]
async fn dsh_publication_requires_matching_native_header_before_indexing() {
  let directory = tempfile::tempdir().unwrap();
  let root = directory.path().join("dsh");
  std::fs::create_dir(&root).unwrap();
  let service = service(ViewerProvider::Dsh, root.clone());
  let project = project(&service, &directory.path().join("project"));
  let mut receipt = receipt(&project, LiveProvider::Dsh, "created-dsh");
  receipt.created = None;
  receipt.phase = CreationPhase::NativeCreateUncertain;
  receipt.first_input = FirstInputState::NotAttempted;
  assert!(publisher(&service).publish(&receipt).unwrap().is_none());
  let folder = root.join("created-dsh");
  std::fs::create_dir(&folder).unwrap();
  let history = folder.join("session.jsonl");
  std::fs::write(&history, format!("{}\n", json!({"type":"session","version":0,"id":"created-dsh","createdAt":1792886400000_u64,"cwd":"/another/project","delegationDepth":0}))).unwrap();
  assert!(publisher(&service).publish(&receipt).is_err());
  assert!(service.session_index.list_present_sessions().unwrap().is_empty());
  std::fs::write(&history, format!("{}\n", json!({"type":"session","version":0,"id":"created-dsh","createdAt":1792886400000_u64,"cwd":project.folder_path,"delegationDepth":0}))).unwrap();
  let host = Host {
    runtimes: service.sessions.runtimes.clone(),
    history: publisher(&service),
  };
  let key = host.publish_history(&receipt).await.unwrap().unwrap();
  assert_eq!(receipt.phase, CreationPhase::NativeCreateUncertain);
  assert_eq!(receipt.first_input, FirstInputState::NotAttempted);
  assert!(
    service.sessions.runtimes.inventory().runtimes.is_empty(),
    "history reconciliation must not activate a runtime or send input"
  );
  assert_eq!(decode_session_key(&key).unwrap().source_path, history);
  assert!(
    service
      .session_index
      .session(&index_session_key(&decode_session_key(&key).unwrap()).unwrap())
      .unwrap()
      .unwrap()
      .present
  );
}

#[tokio::test]
async fn dsh_shared_sqlite_publication_preserves_existing_trace_and_cursor_without_activation() {
  let directory = tempfile::tempdir().unwrap();
  let root = directory.path().join("dsh");
  std::fs::create_dir_all(root.join(".segments")).unwrap();
  let database = root.join(".segments/sessions.sqlite");
  let connection = rusqlite::Connection::open(&database).unwrap();
  connection.execute_batch("PRAGMA application_id=1146310723; PRAGMA user_version=1;
    CREATE TABLE traces(trace_uuid TEXT PRIMARY KEY,header TEXT,tail_segment_uuid TEXT,inherited_count INTEGER);
    CREATE TABLE segments(segment_uuid TEXT PRIMARY KEY,parent_segment_uuid TEXT,parent_end_seq INTEGER,base_seq INTEGER);
    CREATE TABLE frames(segment_uuid TEXT,start_seq INTEGER,end_seq INTEGER,codec INTEGER,payload BLOB,PRIMARY KEY(segment_uuid,start_seq));").unwrap();
  let service = service(ViewerProvider::Dsh, root);
  let project = project(&service, &directory.path().join("project"));
  let header = |id: &str, cwd: &str| {
    json!({"version":4,"id":id,"createdAt":1,"isSeeded":false,"cwd":cwd,"delegationDepth":0}).to_string()
  };
  connection
    .execute("INSERT INTO segments VALUES('existing',NULL,NULL,0)", [])
    .unwrap();
  connection
    .execute(
      "INSERT INTO traces VALUES('existing',?1,'existing',0)",
      [header("existing", &project.folder_path)],
    )
    .unwrap();
  let old_key = publisher(&service)
    .publish(&receipt(&project, LiveProvider::Dsh, "existing"))
    .unwrap()
    .unwrap();
  let source = index_source_key_for_path(ViewerProvider::Dsh, &database).unwrap();
  let original_cursor = service.session_index.source_state(&source).unwrap().unwrap().cursor;
  connection
    .execute("INSERT INTO segments VALUES('created',NULL,NULL,0)", [])
    .unwrap();
  connection
    .execute(
      "INSERT INTO traces VALUES('created',?1,'created',0)",
      [header("created", "/another/project")],
    )
    .unwrap();
  let mut created = receipt(&project, LiveProvider::Dsh, "created");
  created.created = None;
  created.phase = CreationPhase::NativeCreateUncertain;
  created.first_input = FirstInputState::NotAttempted;
  let host = Host {
    runtimes: service.sessions.runtimes.clone(),
    history: publisher(&service),
  };
  assert!(host.publish_history(&created).await.is_err());
  assert_eq!(service.session_index.list_present_sessions().unwrap().len(), 1);
  assert_eq!(
    service.session_index.source_state(&source).unwrap().unwrap().cursor,
    original_cursor
  );
  connection
    .execute(
      "UPDATE traces SET header=?1 WHERE trace_uuid='created'",
      [header("created", &project.folder_path)],
    )
    .unwrap();
  let key = host.publish_history(&created).await.unwrap().unwrap();
  assert_ne!(old_key, key);
  assert_eq!(decode_session_key(&key).unwrap().source_path, database);
  let published_cursor = service.session_index.source_state(&source).unwrap().unwrap().cursor;
  assert_eq!(
    host.publish_history(&created).await.unwrap().as_deref(),
    Some(key.as_str())
  );
  assert_eq!(
    service.session_index.source_state(&source).unwrap().unwrap().cursor,
    published_cursor
  );
  let rows = service.session_index.list_present_sessions().unwrap();
  assert_eq!(
    rows.len(),
    2,
    "one shared-database publication must not retire another trace"
  );
  assert!(rows.iter().any(|row| row.key.session_id == "existing"));
  assert!(rows.iter().any(|row| row.key.session_id == "created"));
  assert!(
    service.sessions.runtimes.inventory().runtimes.is_empty(),
    "history publication must not activate a runtime or replay input"
  );
  assert_eq!(created.phase, CreationPhase::NativeCreateUncertain);
  assert_eq!(created.first_input, FirstInputState::NotAttempted);
}

#[tokio::test]
async fn publication_preserves_other_sessions_in_shared_sqlite_sources() {
  for (provider, session_tables) in [
    (LiveProvider::OpenCode,
     "create table session_message (id text primary key, session_id text not null, type text not null, seq integer not null, time_created integer not null, data text not null);"),
    (LiveProvider::ZCode,
     "create table message (id text primary key, session_id text not null, time_created integer not null, data text not null);
      create table part (id text primary key, session_id text not null, message_id text not null, time_created integer not null, data text not null);"),
  ] {
    verify_shared_database_publication(provider, session_tables).await;
  }
}

async fn verify_shared_database_publication(provider: LiveProvider, session_tables: &str) {
  let directory = tempfile::tempdir().unwrap();
  let database = directory.path().join("sessions.db");
  let connection = rusqlite::Connection::open(&database).unwrap();
  connection.execute_batch(&format!(
    "create table session (id text primary key, parent_id text, directory text not null, time_created integer not null, time_updated integer not null);
     {session_tables}"
  )).unwrap();
  let service = service(viewer_provider(provider), database);
  let project = project(&service, &directory.path().join("project"));
  connection
    .execute(
      "insert into session values ('ses_existing', null, ?1, 1, 1)",
      [&project.folder_path],
    )
    .unwrap();
  let first = receipt(&project, provider, "ses_existing");
  let old_key = publisher(&service).publish(&first).unwrap().unwrap();
  connection
    .execute(
      "insert into session values ('ses_created', null, ?1, 2, 2)",
      [&project.folder_path],
    )
    .unwrap();
  let mut created = receipt(&project, provider, "ses_created");
  created.created = None;
  created.phase = CreationPhase::NativeCreateUncertain;
  created.first_input = FirstInputState::NotAttempted;
  let host = Host {
    runtimes: service.sessions.runtimes.clone(),
    history: publisher(&service),
  };
  connection
    .execute(
      "update session set directory = '/another/project' where id = 'ses_created'",
      [],
    )
    .unwrap();
  assert!(host.publish_history(&created).await.is_err());
  assert_eq!(service.session_index.list_present_sessions().unwrap().len(), 1);
  connection
    .execute(
      "update session set directory = ?1 where id = 'ses_created'",
      [&project.folder_path],
    )
    .unwrap();
  let key = host.publish_history(&created).await.unwrap().unwrap();
  assert_eq!(created.phase, CreationPhase::NativeCreateUncertain);
  assert_eq!(created.first_input, FirstInputState::NotAttempted);
  assert!(
    service.sessions.runtimes.inventory().runtimes.is_empty(),
    "history reconciliation must not activate a runtime or send input"
  );
  assert_ne!(old_key, key);
  let rows = service.session_index.list_present_sessions().unwrap();
  assert_eq!(
    rows.len(),
    2,
    "publishing one new session must preserve the shared source catalog"
  );
  assert!(rows.iter().any(|row| row.key.session_id == "ses_existing"));
  assert!(rows.iter().any(|row| row.key.session_id == "ses_created"));
}

#[test]
fn competing_index_commit_during_creation_header_read_keeps_its_checkpoint() {
  struct CompetingRepository {
    header: SessionHeader,
    index: Arc<SessionIndex>,
  }
  impl ViewerRepository for CompetingRepository {
    fn list_session_headers(&self, _: ViewerProvider) -> Result<Vec<SessionHeader>, String> {
      Ok(vec![self.header.clone()])
    }
    fn session_header_exact(&self, _: ViewerProvider, _: &Path, _: &str) -> Result<SessionHeader, String> {
      let source = index_source_key_for_path(ViewerProvider::Dsh, &self.header.path)?;
      let mut winner = session_metadata_from_header(&source, self.header.clone(), None, false)?;
      winner.title = Some("Concurrent winner".into());
      self
        .index
        .replace_sources(&[SourceReplacement::new(
          SourceState::new(source, "concurrent-index-winner", 1),
          vec![winner],
        )])
        .map_err(|error| error.to_string())?;
      Ok(self.header.clone())
    }
    fn load_fixture(&self, _: &SessionLocator) -> Result<Fixture, String> {
      panic!("creation indexing must not read conversation bodies")
    }
  }
  let directory = tempfile::tempdir().unwrap();
  let root = directory.path().join("dsh");
  let folder = root.join("created-dsh");
  std::fs::create_dir_all(&folder).unwrap();
  let mut service = service(ViewerProvider::Dsh, root);
  let project = project(&service, &directory.path().join("project"));
  let history = folder.join("session.jsonl");
  std::fs::write(&history, format!("{}\n", json!({"type":"session","version":0,"id":"created-dsh","createdAt":1792886400000_u64,"cwd":project.folder_path,"delegationDepth":0}))).unwrap();
  let header = service
    .repository
    .list_session_headers(ViewerProvider::Dsh)
    .unwrap()
    .remove(0);
  service.repository = Arc::new(CompetingRepository {
    header,
    index: service.session_index.clone(),
  });
  let receipt = receipt(&project, LiveProvider::Dsh, "created-dsh");
  assert!(
    publisher(&service).publish(&receipt).unwrap().is_none(),
    "a competing header-time commit must invalidate creation's earlier checkpoint"
  );
  let source = index_source_key_for_path(ViewerProvider::Dsh, &history).unwrap();
  assert_eq!(
    service.session_index.source_state(&source).unwrap().unwrap().cursor,
    "concurrent-index-winner"
  );
}
