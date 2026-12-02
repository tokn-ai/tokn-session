#![cfg(unix)]

use serde_json::{Value, json};
use std::{
  io::{BufRead, BufReader, Read, Write},
  net::{Ipv4Addr, TcpListener, TcpStream},
  path::Path,
  process::{Command, Output},
  thread,
  time::{Duration, Instant},
};
use tokn_session_storage::{SessionPaths, runtime_control::RuntimeControlRegistration};

#[test]
fn runtime_commands_use_the_desktop_inventory_and_fence_actions() {
  let home = tempfile::tempdir().unwrap();
  let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
  listener.set_nonblocking(true).unwrap();
  let token = "d".repeat(43);
  let _registration = RuntimeControlRegistration::publish(
    &SessionPaths::from_home(home.path()),
    listener.local_addr().unwrap().port(),
    token.clone(),
  )
  .unwrap();

  let host = thread::spawn(move || {
    let mut mutations = Vec::new();
    for _ in 0..17 {
      let mut stream = accept(&listener);
      let (command, payload) = read_request(&stream, &token);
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
fn help_works_without_desktop_and_commands_do_not_create_runtime_storage() {
  let home = tempfile::tempdir().unwrap();
  assert!(stdout(run(home.path(), &["--help"])).contains("runtime stop|detach|restart <instance-id>"));
  let failure = run(home.path(), &["list"]);
  assert!(!failure.status.success());
  assert!(String::from_utf8(failure.stderr).unwrap().contains("Open Tokn Desktop"));
  assert!(!SessionPaths::from_home(home.path()).viewer_dir().exists());
}

#[test]
fn steer_sends_one_fenced_command_to_desktop_with_the_exact_saved_session() {
  let home = tempfile::tempdir().unwrap();
  let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
  listener.set_nonblocking(true).unwrap();
  let token = "d".repeat(43);
  let _registration = RuntimeControlRegistration::publish(
    &SessionPaths::from_home(home.path()),
    listener.local_addr().unwrap().port(),
    token.clone(),
  )
  .unwrap();
  let rollout = home.path().join("fixture.jsonl");
  let session_id = "019c7fe3-52f5-7c61-aa71-c7341f8dfa10";
  let history = json!({"type": "session_meta", "payload": {"id": session_id, "cwd": "/fixture"}});
  std::fs::write(&rollout, format!("{history}\n")).unwrap();

  let host = thread::spawn(move || {
    let mut stream = accept(&listener);
    let request = read_request(&stream, &token);
    let body = r#"{"message":"Active turn steered"}"#;
    write!(
      stream,
      "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
      body.len()
    )
    .unwrap();
    request
  });
  let output = Command::new(env!("CARGO_BIN_EXE_tokn-session"))
    .args(["steer", "--source", "codex", "--"])
    .arg(&rollout)
    .arg("-Literal\nUnicode 🌱")
    .env("HOME", home.path())
    .output()
    .unwrap();
  assert_eq!(stdout(output).trim(), "Active turn steered");
  let (command, mut payload) = host.join().unwrap();
  assert_eq!(command, "control_cli_session");
  let request_id = payload["request"]
    .as_object_mut()
    .unwrap()
    .remove("request_id")
    .unwrap();
  assert!(uuid::Uuid::parse_str(request_id.as_str().unwrap()).is_ok());
  assert_eq!(
    payload,
    json!({ "request": {
    "provider": "codex",
    "session_id": session_id,
    "source_path": std::path::absolute(&rollout).unwrap(),
    "action": { "kind": "steer", "text": "-Literal\nUnicode 🌱" },
  } })
  );
  assert_eq!(std::fs::read_to_string(&rollout).unwrap(), format!("{history}\n"));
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

fn read_request(stream: &TcpStream, token: &str) -> (String, Value) {
  let mut request = BufReader::new(stream);
  let mut line = String::new();
  request.read_line(&mut line).unwrap();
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
  (command, serde_json::from_slice(&bytes).unwrap())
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
