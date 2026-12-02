#![cfg(unix)]

use serde_json::Value;
use std::{
  io::{BufRead, BufReader},
  net::SocketAddr,
  path::Path,
  process::{Child, Command, Stdio},
  time::Duration,
};
use tokn_session_storage::{
  SessionPaths,
  viewer_host::{self, BOOTSTRAP_VERSION, VIEWER_PROTOCOL_VERSION, ViewerHostEndpoint, ViewerHostOwner},
};

struct ApiProcess(Child);

impl Drop for ApiProcess {
  fn drop(&mut self) {
    let _ = self.0.kill();
    let _ = self.0.wait();
  }
}

fn api(home: &Path) -> Command {
  let mut command = Command::new(env!("CARGO_BIN_EXE_tokn-viewer-api"));
  command.env_clear().env("HOME", home);
  command
}

#[test]
fn ssh_info_reports_the_wire_protocol_without_creating_a_viewer() {
  let directory = tempfile::tempdir().unwrap();
  let output = api(directory.path()).arg("ssh-info").output().unwrap();
  assert!(output.status.success());
  assert_eq!(output.stdout, format!("{VIEWER_PROTOCOL_VERSION}\n").as_bytes());
  assert!(output.stderr.is_empty());
  assert!(!SessionPaths::from_home(directory.path()).viewer_dir().exists());
}

#[tokio::test]
async fn bootstrap_preserves_a_supervisor_speaking_a_different_viewer_protocol() {
  use axum::{Json, Router, http::HeaderMap, routing::get};
  use serde_json::json;

  let directory = tempfile::tempdir().unwrap();
  let paths = SessionPaths::from_home(directory.path());
  let owner = ViewerHostOwner::try_claim(&paths).unwrap().unwrap();
  let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
  let endpoint = ViewerHostEndpoint {
    version: BOOTSTRAP_VERSION,
    port: listener.local_addr().unwrap().port(),
    token: "x".repeat(43),
    instance_id: "9e7a30aa-62cc-4f6f-91d8-7bf0d66efe36".into(),
  };
  owner.publish(&endpoint).unwrap();
  let health = json!({"version": VIEWER_PROTOCOL_VERSION + 1, "instance_id": endpoint.instance_id});
  let expected_auth = format!("Bearer {}", endpoint.token);
  let router = Router::new().route(
    "/api/v1/health",
    get(move |headers: HeaderMap| async move {
      assert!(
        headers
          .get(axum::http::header::AUTHORIZATION)
          .is_some_and(|value| value == expected_auth.as_str())
      );
      Json(health)
    }),
  );
  let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
  let mut bootstrap = ApiProcess(
    api(directory.path())
      .arg("ssh-bootstrap")
      .stdout(Stdio::piped())
      .spawn()
      .unwrap(),
  );
  let status = tokio::time::timeout(Duration::from_secs(8), async {
    loop {
      if let Some(status) = bootstrap.0.try_wait().unwrap() {
        break status;
      }
      tokio::time::sleep(Duration::from_millis(20)).await;
    }
  })
  .await
  .expect("bootstrap should return the existing supervisor without waiting for a replacement");
  assert!(status.success());
  let discovered: ViewerHostEndpoint = serde_json::from_reader(bootstrap.0.stdout.take().unwrap()).unwrap();
  assert_eq!(discovered.instance_id, endpoint.instance_id);
  assert_eq!(discovered.port, endpoint.port);
  assert!(discovered.token == endpoint.token);
  assert!(viewer_host::owner_active(&paths).unwrap());
  server.abort();
}

#[tokio::test]
async fn ssh_bootstrap_reuses_the_running_api_and_preserves_its_configured_access() {
  let directory = tempfile::tempdir().unwrap();
  let paths = SessionPaths::from_home(directory.path());
  let mut running = ApiProcess(
    api(directory.path())
      .args([
        "--api-only",
        "--bind",
        "127.0.0.1:0",
        "--token",
        "configured-test-token",
      ])
      .stdout(Stdio::null())
      .stderr(Stdio::piped())
      .spawn()
      .unwrap(),
  );
  let public_address = tokio::time::timeout(Duration::from_secs(15), async {
    while viewer_host::read(&paths).unwrap().is_none() {
      assert!(running.0.try_wait().unwrap().is_none(), "viewer exited before startup");
      tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut startup = String::new();
    BufReader::new(running.0.stderr.take().unwrap())
      .read_line(&mut startup)
      .unwrap();
    startup
      .trim()
      .strip_prefix("Viewer listening on http://")
      .unwrap()
      .parse::<SocketAddr>()
      .unwrap()
  })
  .await
  .unwrap();
  let bootstrap = || {
    let fixture_home = directory.path().to_owned();
    tokio::task::spawn_blocking(move || {
      let result = api(&fixture_home).arg("ssh-bootstrap").output().unwrap();
      assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
      serde_json::from_slice::<ViewerHostEndpoint>(&result.stdout).unwrap()
    })
  };
  let (first, second) = tokio::join!(bootstrap(), bootstrap());
  let first = first.unwrap();
  let second = second.unwrap();
  let published = viewer_host::read(&paths).unwrap().unwrap();
  assert_eq!(first.instance_id, published.instance_id);
  assert_eq!(second.instance_id, first.instance_id);
  assert_eq!(second.port, first.port);
  assert!(second.token == first.token);
  assert_ne!(first.port, public_address.port());

  let client = reqwest::Client::builder()
    .no_proxy()
    .timeout(Duration::from_secs(3))
    .build()
    .unwrap();
  let public_health = format!("http://{public_address}/api/v1/health");
  let private_health = format!("http://127.0.0.1:{}/api/v1/health", first.port);
  let public = client
    .get(public_health.clone())
    .bearer_auth("configured-test-token")
    .send()
    .await
    .unwrap();
  assert!(public.status().is_success());
  let public = serde_json::from_slice::<Value>(&public.bytes().await.unwrap()).unwrap();
  assert!(public.get("instance_id").is_none());
  assert_eq!(
    client
      .get(&public_health)
      .bearer_auth(&first.token)
      .send()
      .await
      .unwrap()
      .status(),
    401
  );
  assert_eq!(client.get(&private_health).send().await.unwrap().status(), 401);
  let private = client
    .get(&private_health)
    .bearer_auth(first.token)
    .send()
    .await
    .unwrap();
  assert!(private.status().is_success());
  let private = serde_json::from_slice::<Value>(&private.bytes().await.unwrap()).unwrap();
  assert_eq!(private["instance_id"], first.instance_id);
  assert_eq!(private["version"], VIEWER_PROTOCOL_VERSION);
  assert_eq!(private["release"], env!("CARGO_PKG_VERSION"));
  assert_eq!(
    private["capabilities"],
    serde_json::json!(["runtime_management", "session_control"])
  );

  let duplicate = api(directory.path())
    .args(["--api-only", "--bind", "127.0.0.1:0"])
    .output()
    .unwrap();
  assert!(!duplicate.status.success());
  assert!(String::from_utf8_lossy(&duplicate.stderr).contains("already running"));

  // Signal only the fixture child that this test owns.
  assert_eq!(unsafe { libc::kill(running.0.id() as libc::pid_t, libc::SIGTERM) }, 0);
  tokio::time::timeout(Duration::from_secs(10), async {
    loop {
      if let Some(status) = running.0.try_wait().unwrap() {
        assert!(status.success());
        break;
      }
      tokio::time::sleep(Duration::from_millis(20)).await;
    }
  })
  .await
  .unwrap();
  assert!(viewer_host::read(&paths).unwrap().is_none());
  assert!(!viewer_host::owner_active(&paths).unwrap());
}
