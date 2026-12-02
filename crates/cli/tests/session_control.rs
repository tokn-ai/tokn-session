use std::process::Command;

use serde_json::json;

#[test]
fn steer_without_a_native_endpoint_leaves_the_rollout_unchanged() {
  let directory = tempfile::tempdir().unwrap();
  let rollout = directory.path().join("fixture.jsonl");
  let history = json!({
    "type": "session_meta",
    "payload": { "id": "019c7fe3-52f5-7c61-aa71-c7341f8dfa10", "cwd": "/fixture" }
  });
  let history = format!("{history}\n");
  std::fs::write(&rollout, &history).unwrap();

  let output = Command::new(env!("CARGO_BIN_EXE_tokn-session"))
    .args(["steer", "--source", "codex", "--"])
    .arg(&rollout)
    .arg("-Literal\nUnicode 🌱")
    .env("HOME", directory.path())
    .env("USERPROFILE", directory.path())
    .env_remove("TOKN_SESSION_CODEX_ENDPOINT")
    .output()
    .unwrap();
  assert!(!output.status.success());
  let stderr = String::from_utf8(output.stderr).unwrap();
  assert!(
    stderr.contains("Set --endpoint or TOKN_SESSION_CODEX_ENDPOINT"),
    "{stderr}"
  );
  assert_eq!(std::fs::read_to_string(&rollout).unwrap(), history);
}
