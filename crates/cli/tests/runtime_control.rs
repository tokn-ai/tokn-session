#![cfg(unix)]

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use std::{
  io::{BufRead, BufReader, Read, Write},
  net::{Ipv4Addr, TcpListener, TcpStream},
  path::Path,
  process::{Command, Output},
  thread,
  time::{Duration, Instant},
};
use tokn_session_storage::{
  SessionPaths,
  runtime_control::{RuntimeControlOwner, read_from},
};

#[test]
fn daemon_respects_an_existing_default_ssh_supervisor() {
  let home = tempfile::tempdir().unwrap();
  let paths = SessionPaths::from_home(home.path());
  let owner = tokn_session_storage::viewer_host::ViewerHostOwner::try_claim(&paths)
    .unwrap()
    .unwrap();
  assert!(stderr(run(home.path(), &["list"])).contains("Another viewer supervisor owns the default workspace"));
  assert!(read_from(&paths).unwrap().is_none());
  drop(owner);
}

#[test]
fn runtime_commands_use_the_daemon_inventory_and_fence_actions() {
  let home = tempfile::tempdir().unwrap();
  let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
  listener.set_nonblocking(true).unwrap();
  let token = "d".repeat(43);
  let _registration = RuntimeControlOwner::acquire(&SessionPaths::from_home(home.path()))
    .unwrap()
    .publish(listener.local_addr().unwrap().port(), token.clone())
    .unwrap();

  let host = thread::spawn(move || {
    let mut mutations = Vec::new();
    let mut handled = 0;
    while handled < 17 {
      let mut stream = accept(&listener);
      let Some((command, payload)) = read_request(&mut stream, &token) else {
        continue;
      };
      handled += 1;
      let response = match command.as_str() {
        "get_rpc_runtime_profiles" => profiles(),
        "list_rpc_runtimes" => inventory(),
        "start_rpc_runtime" => {
          let request = &payload["request"];
          let attached = request["profile_id"] == "attached-profile";
          assert_eq!(request["expected_revision"], 7);
          mutations.push((command, request.clone()));
          let inventory = inventory();
          inventory["runtimes"][usize::from(attached)].clone()
        }
        "close_rpc_runtime" => {
          mutations.push((command, payload["request"].clone()));
          json!({ "closed": true })
        }
        "restart_rpc_session_worker" => {
          mutations.push((command, payload["request"].clone()));
          json!({ "message": "Pi worker restarted" })
        }
        _ => panic!("Unexpected runtime command {command}"),
      };
      let body = response.to_string();
      write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len(),
      )
      .unwrap();
    }
    mutations
  });

  let text = stdout(run(home.path(), &["list"]));
  for identifier in ["managed-profile", "attached-instance", "pi-instance"] {
    assert!(text.contains(identifier));
  }
  let output: Value = serde_json::from_str(&stdout(run(home.path(), &["list", "--json"]))).unwrap();
  assert_eq!(output, json!({ "profiles": profiles(), "inventory": inventory() }));

  assert!(stdout(run(home.path(), &["start", "Project agent"])).contains("Started Project agent"));
  assert!(stdout(run(home.path(), &["connect", "attached-profile"])).contains("Connected Test server"));
  assert!(stdout(run(home.path(), &["stop", "managed-instance"])).contains("Stopped Project agent"));
  assert!(stdout(run(home.path(), &["detach", "attached-instance"])).contains("Detached Test server"));
  assert!(stdout(run(home.path(), &["restart", "pi-instance"])).contains("Pi worker restarted"));
  assert!(stderr(run(home.path(), &["start", "attached-profile"])).contains("runtime connect"));
  assert!(stderr(run(home.path(), &["stop", "attached-instance"])).contains("runtime detach"));
  assert!(stderr(run(home.path(), &["stop", "managed-runtime"])).contains("No connected runtime has that instance ID"));

  let mut mutations = host.join().unwrap();
  let mut ids = std::collections::HashSet::new();
  for (_, request) in &mut mutations {
    let id = request.as_object_mut().unwrap().remove("request_id").unwrap();
    assert!(ids.insert(uuid::Uuid::parse_str(id.as_str().unwrap()).unwrap()));
  }
  assert_eq!(
    mutations,
    [
      (
        "start_rpc_runtime".into(),
        json!({ "profile_id": "managed-profile", "expected_revision": 7 })
      ),
      (
        "start_rpc_runtime".into(),
        json!({ "profile_id": "attached-profile", "expected_revision": 7 })
      ),
      (
        "close_rpc_runtime".into(),
        json!({ "runtime_id": "managed-runtime", "expected_instance_id": "managed-instance" })
      ),
      (
        "close_rpc_runtime".into(),
        json!({ "runtime_id": "attached-runtime", "expected_instance_id": "attached-instance" })
      ),
      (
        "restart_rpc_session_worker".into(),
        json!({ "runtime_id": "pi-runtime", "expected_instance_id": "pi-instance" })
      ),
    ]
  );
}

#[test]
fn concurrent_clients_bootstrap_one_daemon_and_explicit_shutdown_retires_it() {
  let home = tempfile::tempdir().unwrap();
  let paths = SessionPaths::from_home(home.path());
  assert!(stdout(run(home.path(), &["--help"])).contains("runtime stop|detach|restart <instance-id>"));
  assert!(!paths.viewer_dir().exists());

  // Simulate a crash leaving a valid registration with an unreachable port.
  let stale = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
  let stale_token = "s".repeat(43);
  let stale_path = paths.viewer_dir().join("daemon-control.json");
  tokn_session_storage::update_private_json(&stale_path, 1024, |_: Option<Value>| {
    Ok(json!({
      "version": 2, "port": stale.local_addr().unwrap().port(), "token": stale_token, "pid": std::process::id(),
    }))
  })
  .unwrap();
  drop(stale);
  struct Cleanup<'a>(&'a Path);
  impl Drop for Cleanup<'_> {
    fn drop(&mut self) {
      let _ = daemon_stop(self.0);
    }
  }
  let _cleanup = Cleanup(home.path());
  thread::scope(|scope| {
    let first = scope.spawn(|| stdout(run(home.path(), &["list", "--json"])));
    let second = scope.spawn(|| stdout(run(home.path(), &["list", "--json"])));
    assert_eq!(first.join().unwrap(), second.join().unwrap());
  });
  let endpoint = read_from(&paths).unwrap().unwrap();
  assert_ne!(endpoint.token, stale_token);
  assert!(RuntimeControlOwner::acquire(&paths).is_err());
  assert!(
    !Command::new(env!("CARGO_BIN_EXE_tokn-session"))
      .arg("daemon")
      .env("HOME", home.path())
      .output()
      .unwrap()
      .status
      .success()
  );
  assert!(daemon_stop(home.path()).status.success());
  assert!(read_from(&paths).unwrap().is_none());
  assert!(RuntimeControlOwner::acquire(&paths).is_ok());
}

fn daemon_stop(home: &Path) -> Output {
  Command::new(env!("CARGO_BIN_EXE_tokn-session"))
    .args(["daemon", "stop"])
    .env("HOME", home)
    .output()
    .unwrap()
}

fn run(home: &Path, args: &[&str]) -> Output {
  Command::new(env!("CARGO_BIN_EXE_tokn-session"))
    .arg("runtime")
    .args(args)
    .env("HOME", home)
    .env("http_proxy", "http://127.0.0.1:1")
    .env("NO_PROXY", "")
    .output()
    .unwrap()
}

fn stdout(output: Output) -> String {
  assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
  String::from_utf8(output.stdout).unwrap()
}

fn stderr(output: Output) -> String {
  assert!(!output.status.success());
  String::from_utf8(output.stderr).unwrap()
}

fn accept(listener: &TcpListener) -> TcpStream {
  let deadline = Instant::now() + Duration::from_secs(10);
  loop {
    match listener.accept() {
      Ok((stream, _)) => {
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        return stream;
      }
      Err(error) if error.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
        thread::sleep(Duration::from_millis(5));
      }
      Err(error) => panic!("Fixture did not receive a CLI connection: {error}"),
    }
  }
}

fn read_request(stream: &mut TcpStream, token: &str) -> Option<(String, Value)> {
  let mut request = BufReader::new(&*stream);
  let mut line = String::new();
  if request.read_line(&mut line).unwrap() == 0 {
    return None;
  }
  if let Some(challenge) = line
    .trim()
    .strip_prefix("GET /daemon/ready/")
    .and_then(|path| path.strip_suffix(" HTTP/1.1"))
  {
    let mut mac = Hmac::<Sha256>::new_from_slice(token.as_bytes()).unwrap();
    mac.update(b"tokn-session-daemon/ready/v1:");
    mac.update(challenge.as_bytes());
    let proof = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
    loop {
      line.clear();
      assert_ne!(request.read_line(&mut line).unwrap(), 0);
      if line.trim().is_empty() {
        break;
      }
      assert!(!line.to_ascii_lowercase().starts_with("authorization:"));
    }
    write!(
      stream,
      "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{proof}",
      proof.len()
    )
    .unwrap();
    return read_request(stream, token);
  }
  let command = line
    .trim()
    .strip_prefix("POST /api/v1/")
    .unwrap()
    .strip_suffix(" HTTP/1.1")
    .unwrap()
    .to_owned();
  let mut authorized = false;
  let mut length = None;
  loop {
    line.clear();
    assert_ne!(request.read_line(&mut line).unwrap(), 0);
    let line = line.trim();
    if line.is_empty() {
      break;
    }
    let (name, value) = line.split_once(':').unwrap();
    if name.eq_ignore_ascii_case("authorization") {
      authorized = value.trim().strip_prefix("Bearer ") == Some(token);
    } else if name.eq_ignore_ascii_case("content-length") {
      length = Some(value.trim().parse::<usize>().unwrap());
    }
  }
  assert!(authorized);
  let mut bytes = vec![0; length.unwrap()];
  request.read_exact(&mut bytes).unwrap();
  Some((command, serde_json::from_slice(&bytes).unwrap()))
}

fn profiles() -> Value {
  json!({
    "version": 1,
    "revision": 7,
    "profiles": [
      { "profile_id": "managed-profile", "name": "Project agent", "provider": "pi", "mode": "managed" },
      { "profile_id": "attached-profile", "name": "Test server", "provider": "codex", "mode": "attached" }
    ]
  })
}

fn inventory() -> Value {
  json!({
    "version": 1,
    "runtimes": [
      { "runtime_id": "managed-runtime", "instance_id": "managed-instance", "name": "Project agent", "provider": "pi", "ownership": "managed", "status": "idle" },
      { "runtime_id": "attached-runtime", "instance_id": "attached-instance", "name": "Test server", "provider": "codex", "ownership": "attached", "status": "live" }
    ],
    "session_workers": [
      { "runtime_id": "pi-runtime", "instance_id": "pi-instance", "name": "Pi session fixture", "status": "idle", "can_restart": true }
    ]
  })
}
