use qrcode::{QrCode, render::unicode::Dense1x2};
use serde_json::json;
use std::{
  collections::BTreeMap,
  fs,
  path::{Path, PathBuf},
  process::Command,
};
use tokn_session_hub::onboarding::save_configuration;

fn qr() -> Command {
  let mut command = Command::new(env!("CARGO_BIN_EXE_tokn-session-hub"));
  command.arg("qr");
  command
}

fn check_address(command: &mut Command, expected: &str) {
  let result = command.output().unwrap();
  assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
  let output = String::from_utf8(result.stdout).unwrap();
  let image = QrCode::new(expected).unwrap().render::<Dense1x2>().build();
  assert!(output.contains(&image));
  assert_eq!(output.lines().last(), Some(expected));
  assert!(!output.contains('\x1b'));
  assert!(!output.contains("private-data"));
  assert!(result.stderr.is_empty());
}

#[test]
fn explicit_hub_prints_only_the_public_browser_address() {
  for flag in ["--hub", "--public-url"] {
    check_address(
      qr().args([flag, "https://Hub.Example:5559"]),
      "https://hub.example:5559/",
    );
  }
}

#[test]
fn refuses_local_and_sensitive_links_without_echoing_them() {
  for url in [
    "http://localhost:5559",
    "https://localhost",
    "https://dev.localhost.",
    "https://127.0.0.1",
    "http://hub.example",
    "https://user:private-data@hub.example",
    "https://hub.example/admin",
    "https://hub.example/?code=private-data",
    "https://hub.example/#bootstrap_token=private-data",
    "not a url",
  ] {
    let output = qr().args(["--hub", url]).output().unwrap();
    assert!(!output.status.success(), "{url}");
    assert!(output.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&output.stderr).contains("private-data"));
  }
}

fn save_client(dir: &Path, url: &str) {
  save_configuration(
    &dir.join("client.json"),
    &json!({"version": 1, "hub_url": url, "insecure_loopback": false}),
  )
  .unwrap();
}

fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
  fs::read_dir(dir)
    .unwrap()
    .map(|entry| {
      let path = entry.unwrap().path();
      let bytes = fs::read(&path).unwrap();
      (path, bytes)
    })
    .collect()
}

#[test]
fn reading_profiles_does_not_create_identity_or_change_the_saved_hub() {
  let temp = tempfile::tempdir().unwrap();
  let dir = temp.path().join("host");
  let from_profile = || {
    let mut command = qr();
    command.arg("--state-dir").arg(&dir);
    command
  };
  let missing = from_profile().output().unwrap();
  assert!(!missing.status.success());
  assert!(String::from_utf8_lossy(&missing.stderr).contains("--hub"));
  assert!(!dir.exists());

  let origin = "https://hub.example:8443/";
  save_configuration(
    &dir.join("host.json"),
    &json!({
      "version":2, "host_id":"11111111-1111-4111-8111-111111111111",
      "hub_url":origin, "name":"private-data", "viewer_url":"http://127.0.0.1:5558",
      "allow_control":true, "insecure_loopback":false
    }),
  )
  .unwrap();
  let before = snapshot(&dir);
  check_address(&mut from_profile(), origin);
  assert_eq!(snapshot(&dir), before);

  save_client(&dir, origin);
  check_address(&mut from_profile(), origin);
  save_client(&dir, "https://different.example/");
  let conflict = from_profile().output().unwrap();
  assert!(!conflict.status.success());
  assert!(String::from_utf8_lossy(&conflict.stderr).contains("--hub"));
  assert!(conflict.stdout.is_empty());
}

#[cfg(unix)]
#[test]
fn defaults_to_the_saved_client_when_there_is_no_host() {
  let home = tempfile::tempdir().unwrap();
  let paths = tokn_session_storage::SessionPaths::from_home(home.path());
  let url = "https://client.example/";
  save_client(&paths.hub_dir(), url);
  let before = snapshot(&paths.hub_dir());
  check_address(qr().env("HOME", home.path()), url);
  assert_eq!(snapshot(&paths.hub_dir()), before);
}

#[cfg(unix)]
#[test]
fn server_alone_supplies_the_phone_url_without_creating_a_client() {
  let home = tempfile::tempdir().unwrap();
  let dir = tokn_session_storage::SessionPaths::from_home(home.path()).hub_dir();
  let db = tokn_session_hub::store::Store::open(dir.join("state.sqlite")).unwrap();
  db.save_public_url("https://hub.example:5559").unwrap();
  assert!(
    db.save_public_url("https://hub.example:5559/admin#bootstrap_token=private-data")
      .is_err()
  );
  let before = snapshot(&dir);
  check_address(qr().env("HOME", home.path()), "https://hub.example:5559/");
  assert_eq!(snapshot(&dir), before);
  save_client(&dir, "https://other.example/");
  assert!(!qr().env("HOME", home.path()).status().unwrap().success());
}
