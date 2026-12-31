//! A real CLI daemon owns the fixture ACP process while independent Viewer and
//! CLI clients come and go. No graphical session or provider credentials needed.
#![cfg(unix)]

use serde_json::{Value, json};
use std::{
  fs,
  os::unix::fs::PermissionsExt,
  path::PathBuf,
  process::{Command, Output},
  time::Duration,
};
use tokn_session_daemon::{DaemonClient, discover_in};
use tokn_session_storage::{SessionPaths, runtime_control, viewer_host};
use uuid::Uuid;

struct Fixture {
  home: tempfile::TempDir,
  project: PathBuf,
  peer: PathBuf,
}

impl Fixture {
  fn new() -> Self {
    let home = tempfile::tempdir().unwrap();
    let project = fs::canonicalize(home.path()).unwrap().join("project");
    fs::create_dir(&project).unwrap();
    let peer = home.path().join("qoder-peer");
    fs::write(
      &peer,
      include_str!("fixtures/qoder/peer.sh").replace("@SESSION@", "fixture-session"),
    )
    .unwrap();
    fs::set_permissions(&peer, fs::Permissions::from_mode(0o700)).unwrap();
    let histories = home
      .path()
      .join(".qoder/projects")
      .join(tokn_session_qoder::project_identifier(project.to_str().unwrap()));
    fs::create_dir_all(&histories).unwrap();
    let row = json!({"type":"user","uuid":"saved-message","sessionId":"fixture-session","cwd":project,
      "timestamp":"2026-11-01T00:00:00Z","message":{"role":"user","content":"saved prompt"}});
    fs::write(histories.join("fixture-session.jsonl"), format!("{row}\n")).unwrap();
    Self { home, project, peer }
  }

  fn run(&self, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tokn-session"))
      .env_clear()
      .env("HOME", self.home.path())
      .env("PATH", std::env::var_os("PATH").unwrap_or_default())
      .env("TOKN_SESSION_QODER_EXECUTABLE", &self.peer)
      .args(args)
      .output()
      .unwrap()
  }

  fn cli(&self, args: &[&str]) -> String {
    let output = self.run(args);
    assert!(
      output.status.success(),
      "{args:?}: {}",
      String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
  }

  async fn viewer(&self) -> DaemonClient {
    discover_in(&SessionPaths::from_home(self.home.path()))
      .await
      .unwrap()
      .expect("daemon is running")
  }

  fn status(&self, instance: &str) -> Value {
    serde_json::from_str(&self.cli(&["runtime", "status", instance])).unwrap()
  }
}

impl Drop for Fixture {
  fn drop(&mut self) {
    let _ = self.run(&["daemon", "stop"]);
  }
}

async fn until<T>(mut probe: impl AsyncFnMut() -> Option<T>) -> T {
  tokio::time::timeout(Duration::from_secs(25), async {
    loop {
      if let Some(result) = probe().await {
        return result;
      }
      tokio::time::sleep(Duration::from_millis(80)).await;
    }
  })
  .await
  .expect("fixture did not reach expected state")
}

#[tokio::test]
async fn background_start_reuses_the_registered_viewer_without_printing_credentials() {
  let fixture = Fixture::new();
  let paths = SessionPaths::from_home(fixture.home.path());
  assert!(fixture.cli(&["daemon", "start"]).is_empty());
  let first = until(async || viewer_host::read(&paths).unwrap()).await;
  let daemon = fixture.viewer().await;
  assert!(fixture.cli(&["daemon", "start"]).is_empty());
  let second = viewer_host::read(&paths).unwrap().unwrap();
  assert_eq!(first.instance_id, second.instance_id);
  assert!(daemon.same_instance(&fixture.viewer().await));
}

async fn assert_ssh_viewer_shares_runtime(paths: &SessionPaths, instance: &str) {
  let ssh = until(async || viewer_host::read(paths).unwrap()).await;
  let native = runtime_control::read_from(paths).unwrap().unwrap();
  assert_ne!(ssh.port, native.port);
  assert!(ssh.token != native.token);
  let client = reqwest::Client::builder()
    .no_proxy()
    .timeout(Duration::from_secs(5))
    .build()
    .unwrap();
  let command = |port: u16, path: &str, token: &str| {
    client
      .post(format!("http://127.0.0.1:{port}/api/v1/{path}"))
      .bearer_auth(token)
      .json(&json!({}))
  };

  let health = client
    .get(format!("http://127.0.0.1:{}/api/v1/health", ssh.port))
    .bearer_auth(&ssh.token)
    .send()
    .await
    .unwrap()
    .error_for_status()
    .unwrap()
    .json::<viewer_host::ViewerHostHealth>()
    .await
    .unwrap();
  assert_eq!(health.version, viewer_host::VIEWER_PROTOCOL_VERSION);
  assert_eq!(health.instance_id, ssh.instance_id);
  let inventory = command(ssh.port, "list_rpc_runtimes", &ssh.token)
    .send()
    .await
    .unwrap()
    .error_for_status()
    .unwrap()
    .json::<Value>()
    .await
    .unwrap();
  assert!(
    inventory["runtimes"]
      .as_array()
      .unwrap()
      .iter()
      .any(|runtime| runtime["instance_id"] == instance)
  );

  for (port, token) in [(ssh.port, &native.token), (native.port, &ssh.token)] {
    let response = command(port, "list_rpc_runtimes", token).send().await.unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
  }
  for path in ["get_hosted_endpoint", "stop_daemon"] {
    let response = command(ssh.port, path, &ssh.token).send().await.unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);
  }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runtime_and_pending_permission_survive_disconnecting_the_viewer() {
  let fixture = Fixture::new();
  fixture.cli(&["runtime", "list"]);
  let viewer = fixture.viewer().await;
  // Desktop's Tools view describes the daemon process that resolves launchers.
  let tools = viewer.invoke("get_tool_inventory", json!({})).await.unwrap();
  let qoder = tools["tools"]
    .as_array()
    .unwrap()
    .iter()
    .find(|tool| tool["id"] == "qoder")
    .unwrap();
  let selected = qoder["copies"]
    .as_array()
    .unwrap()
    .iter()
    .find(|copy| copy["selected"] == true)
    .unwrap();
  assert_eq!(selected["path"], json!(fixture.peer));
  let saved = viewer
    .invoke(
      "save_rpc_runtime_profile",
      json!({"request":{
        "expected_revision":0,"profile":{"name":"ACP fixture","provider":"qoder","mode":"managed",
        "executable":fixture.peer,"working_directory":fixture.project,"environment":{
          "TOKN_QODER_CASE":"permission","TOKN_QODER_CAPTURE":fixture.home.path().join("calls"),
          "TOKN_QODER_ARGS":fixture.home.path().join("args"),"TOKN_QODER_STORAGE":fixture.home.path().join("storage")
        }}
      }}),
    )
    .await
    .unwrap();
  let profile = saved["profiles"][0]["profile_id"].as_str().unwrap();
  drop(viewer);

  fixture.cli(&["runtime", "start", profile]);
  let inventory: Value = serde_json::from_str(&fixture.cli(&["runtime", "list", "--json"])).unwrap();
  let instance = inventory["inventory"]["runtimes"][0]["instance_id"].as_str().unwrap();
  let paths = SessionPaths::from_home(fixture.home.path());
  assert_ssh_viewer_shares_runtime(&paths, instance).await;
  let viewer = fixture.viewer().await;
  let key = until(async || {
    let page = viewer
      .invoke("list_sessions", json!({"request":{"query":{"providers":["qoder"]}}}))
      .await
      .unwrap();
    page["sessions"]
      .as_array()?
      .iter()
      .find(|s| s["session_id"] == "fixture-session")?["session_key"]
      .as_str()
      .map(str::to_owned)
  })
  .await;
  let mut events = viewer.events().await.unwrap();
  let input =
    json!({"request":{"session_key":key,"request_id":Uuid::new_v4().to_string(),"text":"exercise native permission"}});
  let sending = tokio::spawn({
    let viewer = viewer.clone();
    async move { viewer.invoke("submit_session_input", input).await }
  });
  let pending = until(async || {
    let value = viewer
      .invoke("list_session_interactions", json!({"request":{"session_key":key}}))
      .await
      .unwrap();
    value["interactions"]
      .as_array()?
      .first()?
      .get("interaction_id")?
      .as_str()
      .map(str::to_owned)
  })
  .await;
  // The authenticated connection continues streaming after the request sender is dropped.
  tokio::time::timeout(Duration::from_secs(10), async {
    let mut buffered = Vec::new();
    let mut ready = false;
    loop {
      let chunk = events.chunk().await.unwrap().expect("daemon event stream closed");
      buffered.extend_from_slice(&chunk);
      while let Some(end) = buffered.iter().position(|byte| *byte == b'\n') {
        let event: Value = serde_json::from_slice(&buffered[..end]).unwrap();
        buffered.drain(..=end);
        if !ready {
          assert_eq!(event["event"], "ready");
          ready = true;
        } else if event["event"] == "rpc-runtimes-changed" {
          return;
        }
      }
    }
  })
  .await
  .expect("daemon did not publish the runtime change to the Viewer");
  sending.abort();
  let _ = sending.await;
  drop(events);
  drop(viewer);

  let status = fixture.status(instance);
  assert_eq!(status["runtime"]["instance_id"], instance);
  assert_eq!(status["sessions"][0]["state"]["status"], "running");
  assert_eq!(
    status["sessions"][0]["pending_interactions"][0]["interaction_id"],
    pending
  );
  let viewer = fixture.viewer().await;
  let response = viewer.invoke("respond_session_interaction",json!({"request":{
    "session_key":key,"request_id":Uuid::new_v4().to_string(),"instance_id":instance,"runtime_id":status["runtime"]["runtime_id"],
    "interaction_id":pending,"response":{"type":"permission","decision":"allow_once"}
  }})).await.unwrap();
  assert_eq!(response["status"], "accepted", "{response}");
  until(async || {
    let status = fixture.status(instance);
    (status["sessions"][0]["state"]["status"] == "idle" && status["sessions"][0]["pending_interactions"] == json!([]))
      .then_some(())
  })
  .await;
  fixture.cli(&["runtime", "stop", instance]);
  assert!(!fixture.run(&["runtime", "status", instance]).status.success());
  let trace = fs::read_to_string(fixture.home.path().join("calls")).unwrap();
  for method in ["initialize", "session/load", "session/prompt"] {
    assert_eq!(
      trace
        .lines()
        .filter(|s| serde_json::from_str::<Value>(s).unwrap()["method"] == method)
        .count(),
      1,
      "{method}"
    );
  }
  assert!(trace.contains("allow-fixture"));
  fixture.cli(&["daemon", "stop"]);
  assert!(viewer_host::read(&paths).unwrap().is_none());
}
