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
  viewer_host::{self, ViewerHostEndpoint},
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
