use super::*;
use axum::{
  Json,
  http::{HeaderMap, header},
  routing::{get, post},
};
use serde_json::json;
use tokn_session_loopback::{random_secret, readiness_router};
use tokn_session_storage::viewer_host::{BOOTSTRAP_VERSION, VIEWER_PROTOCOL_VERSION};

const ID: &str = "9e7a30aa-62cc-4f6f-91d8-7bf0d66efe36";

#[test]
fn decodes_both_wsl_list_encodings_and_rejects_options_or_truncated_text() {
  let text = "Ubuntu 24.04\r\n工作站\r\nUbuntu 24.04\r\n";
  let names = ["Ubuntu 24.04", "工作站"];
  assert_eq!(parse_distributions(text.as_bytes()).unwrap(), names);
  for bom in ["", "\u{feff}"] {
    let utf16: Vec<_> = format!("{bom}{text}")
      .encode_utf16()
      .flat_map(u16::to_le_bytes)
      .collect();
    assert_eq!(parse_distributions(&utf16).unwrap(), names);
    assert!(parse_distributions(&utf16[0..utf16.len() - 1]).is_err());
  }
  assert!(parse_distributions(b"").unwrap().is_empty());
  for value in [
    "",
    " Ubuntu",
    "-e",
    "--exec",
    "a\0b",
    "a\nb",
    "a/b",
    "a\\b",
    "d:",
    "x\"y",
    &"a".repeat(256),
  ] {
    assert!(validate_distribution(value).is_err());
  }
  assert!(parse_distributions(b"Ubuntu\n--exec\n").is_err());
}

#[cfg(unix)]
#[tokio::test]
async fn bootstrap_uses_one_registered_name_and_only_the_fixed_script() {
  use std::{fs, os::unix::fs::PermissionsExt};

  let home = tempfile::Builder::new().prefix("wsl test ").tempdir().unwrap();
  let launcher = home.path().join("wsl.exe");
  let executable = home.path().join(".local/bin/tokn-session");
  let distribution = "work $(exit 1)";
  let write_program = |path: &Path, contents: &str| {
    fs::write(path, contents).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
  };
  write_program(
    &launcher,
    r#"#!/bin/sh
set -eu
if [ "$1" = --list ] && [ "$2" = --quiet ]; then
  printf 'work $(exit 1)\r\n'
  exit
fi
[ "$#" = 7 ] && [ "$1" = --distribution ] && [ "$2" = 'work $(exit 1)' ] || exit 1
[ "$3 $4 $5 $6 $7" = '--cd ~ --exec /bin/sh -s' ] || exit 1
export HOME="${0%/*}" PATH=/usr/bin:/bin
exec /bin/sh -s
"#,
  );
  // A saved name must still match the current distribution list.
  assert!(
    bootstrap(&launcher, "work", &bootstrap_script())
      .await
      .err()
      .unwrap()
      .contains("no longer installed")
  );
  assert!(
    bootstrap(&launcher, distribution, &bootstrap_script())
      .await
      .err()
      .unwrap()
      .contains("Install tokn-session")
  );
  fs::create_dir_all(executable.parent().unwrap()).unwrap();
  let token = random_secret().unwrap();
  let endpoint = json!({"port": 1234, "version": BOOTSTRAP_VERSION, "instance_id": ID, "token": token});
  write_program(
    &executable,
    &format!(
      r#"#!/bin/sh
set -eu
[ "$*" = 'daemon start' ]
umask 077
mkdir -p "$HOME/.tokn/sessions/viewer"
printf '%s' '{endpoint}' > "$HOME/.tokn/sessions/viewer/viewer-host.json"
"#
    ),
  );
  let endpoint = bootstrap(&launcher, distribution, &bootstrap_script()).await.unwrap();
  assert_eq!(endpoint.instance_id, ID);
  assert!(endpoint.token == token);
  let registration = home.path().join(".tokn/sessions/viewer/viewer-host.json");
  // No credential or diagnostic output from the process can become a UI error.
  fs::write(&registration, &token).unwrap();
  assert!(
    !bootstrap(&launcher, distribution, &bootstrap_script())
      .await
      .err()
      .unwrap()
      .contains(&token)
  );
  fs::write(&registration, "x".repeat(MAX_ENDPOINT_BYTES as usize + 1)).unwrap();
  assert!(
    bootstrap(&launcher, distribution, &bootstrap_script())
      .await
      .err()
      .unwrap()
      .contains("too much data")
  );
  fs::set_permissions(&registration, fs::Permissions::from_mode(0o644)).unwrap();
  assert!(
    bootstrap(&launcher, distribution, &bootstrap_script())
      .await
      .err()
      .unwrap()
      .contains("No private")
  );
}

#[tokio::test]
async fn verified_wsl_host_serves_commands_and_scoped_events_and_closes_locally() {
  let token = random_secret().unwrap();
  let expected = format!("Bearer {token}");
  let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
  let port = listener.local_addr().unwrap().port();
  let router = readiness_router(token.clone())
    .route(
      "/api/v1/health",
      get(|| async { Json(json!({"version": VIEWER_PROTOCOL_VERSION, "instance_id": ID})) }),
    )
    .route(
      "/api/v1/list_sessions",
      post(move |headers: HeaderMap, Json(args): Json<Value>| async move {
        assert!(headers[header::AUTHORIZATION] == expected);
        Json(args)
      }),
    )
    .route(
      "/api/v1/events",
      post(|Json(args): Json<Value>| async move {
        assert_eq!(args["subscription_prefix"], ID);
        (
          [(header::CONTENT_TYPE, "text/event-stream")],
          "event: ready\ndata: {}\n\n",
        )
      }),
    );
  let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
  let viewer = WslViewer::open(ViewerHostEndpoint {
    version: BOOTSTRAP_VERSION,
    token,
    port,
    instance_id: ID.into(),
  })
  .await
  .unwrap();
  let payload = json!({"limit":1});
  assert_eq!(viewer.request("list_sessions", payload.clone()).await.unwrap(), payload);
  assert!(viewer.request("../outside", json!({})).await.is_err());
  let mut events = Vec::new();
  let _ = viewer
    .subscribe(
      ID,
      |event| {
        events.push(event.event);
        Ok(())
      },
      CancellationToken::new(),
    )
    .await;
  assert_eq!(events, ["ready"]);
  viewer.close();
  assert!(viewer.request("list_sessions", json!({})).await.is_err());
  assert!(!server.is_finished());
  server.abort();
}

#[cfg(windows)]
#[tokio::test]
#[ignore = "run scripts/test-wsl-viewer.sh inside WSL"]
async fn windows_reads_wsl_history_receives_ready_and_reuses_the_host() {
  let distribution = std::env::var("TOKN_TEST_WSL_DISTRIBUTION").unwrap();
  let executable = wsl_executable().unwrap();
  let home = std::env::var("TOKN_TEST_WSL_HOME").unwrap();
  // Explicitly isolate the Linux supervisor. WSL may replace HOME at logon.
  let suffix = home.strip_prefix("/tmp/tokn-wsl-test-").unwrap();
  assert!(!suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'));
  let prefix =
    format!("set -eu\nexport HOME={home} PATH=/usr/bin:/bin\ncd \"$HOME\"\nexport CODEX_HOME=\"$HOME/.codex\"\n");
  let script = format!("{prefix}{}", bootstrap_script());
  let endpoint = bootstrap(&executable, &distribution, &script).await.unwrap();
  let instance = endpoint.instance_id.clone();
  let viewer = WslViewer::open(endpoint).await.unwrap();
  let key = timeout(Duration::from_secs(15), async {
    loop {
      let page = viewer
        .request("list_sessions", json!({"request":{"query":{"providers":["codex"]}}}))
        .await
        .unwrap();
      if let Some(session) = page["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["session_id"] == "session-fixture")
      {
        break session["session_key"].as_str().unwrap().to_owned();
      }
      sleep(Duration::from_millis(150)).await;
    }
  })
  .await
  .expect("the WSL host should index its local Codex fixture");
  let request = json!({"request":{"session_key":key,"subscription_id":ID}});
  let snapshot = viewer.request("open_session", request.clone()).await.unwrap();
  let items = snapshot["items"].to_string();
  assert!(items.contains("build a tiny test"));
  assert!(items.contains("done"));
  let control = viewer
    .request("get_session_control", json!({"request":{"session_key":key}}))
    .await
    .unwrap();
  assert_eq!(control["session_key"], key);
  assert_eq!(control["provider"], "codex");
  assert_eq!(control["read_only"], false);
  assert_eq!(control["connected"], false);
  assert!(control["cancel_target"].is_null());
  assert!(control.get("transport").is_none() && control.get("can_select").is_none());
  viewer.request("release_session", request).await.unwrap();
  let inventory = viewer.request("list_rpc_runtimes", json!({})).await.unwrap();
  assert_eq!(inventory["runtimes"], json!([]));
  let mut ready = false;
  let cancel = CancellationToken::new();
  viewer
    .subscribe(
      ID,
      |event| {
        if event.event == "ready" {
          ready = true;
          cancel.cancel();
        }
        Ok(())
      },
      cancel.clone(),
    )
    .await
    .unwrap();
  assert!(ready);
  viewer.close();
  let reopened = bootstrap(&executable, &distribution, &script).await.unwrap();
  assert_eq!(reopened.instance_id, instance);
  WslViewer::open(reopened).await.unwrap().close();
}
