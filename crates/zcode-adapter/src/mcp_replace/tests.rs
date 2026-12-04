use super::*;
use std::{
  fs,
  os::unix::fs::{DirBuilderExt, PermissionsExt},
};

const SESSION_ID: &str = "sess_fixture";

struct Fixture(PathBuf);

impl Fixture {
  fn new() -> Self {
    let path = std::env::temp_dir().join(format!("tokn-zcode-mcp-{}", uuid::Uuid::new_v4()));
    fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
    Self(path.canonicalize().unwrap())
  }

  async fn adapter(&self, version: &str, scenario: &str) -> ZCodeAdapter {
    let executable = self.0.join("zcode");
    let history_path = self.0.join("history.sqlite");
    fs::write(&executable, r#"#!/bin/sh
      if [ "$1" = --version ]; then
        printf '%s\n' "$FIXTURE_VERSION"
        exit 0
      fi
      [ "$1" = app-server ] && [ "$2" = --stdio ] || exit 2
      printf '{"method":"startup/storageState","params":{"databaseKind":"session","phase":"ready","databaseId":"%s"}}\n' "$FIXTURE_DATABASE_ID"
      native_state=unloaded
      generation=0
      if [ "$FIXTURE_SCENARIO" = already_resident ]; then
        native_state=ready
        generation=1
      fi
      native_session='{"sessionId":"sess_fixture","workspace":{"workspacePath":"'"$PWD"'","workspaceKey":"'"$PWD"'"},"sessionKind":"interactive"}'
      while IFS= read -r request; do
        printf '%s\n' "$request" >> "$FIXTURE_TRACE"
        id=${request#*'"id":'}; id=${id%%,*}
        case "$request" in
          *'"method":"runtime/capabilities"'*)
            printf '{"id":%s,"result":{"sessionLifecycleWorkspace":true,"sessionWorkspaceRouting":true}}\n' "$id"
            ;;
          *'"method":"session/list"'*)
            printf '{"id":%s,"result":{"sessions":[%s]}}\n' "$id" "$native_session"
            ;;
          *'"method":"session/lifecycle/getState"'*)
            callback_session=sess_fixture
            [ "$FIXTURE_SCENARIO" != wrong_lifecycle_id ] || callback_session=sess_other
            printf '{"id":%s,"result":{"sessionId":"%s","state":"%s","generation":%s}}\n' "$id" "$callback_session" "$native_state" "$generation"
            ;;
          *'"method":"session/lifecycle/ensureReady"'*)
            native_state=ready
            generation=1
            printf '{"id":%s,"result":{"completed":true}}\n' "$id"
            ;;
          *'"method":"session/create"'*|*'"method":"session/resume"'*|*'"method":"session/read"'*)
            projection_session=sess_fixture
            case "$request" in
              *'"method":"session/resume"'*)
                [ "$FIXTURE_SCENARIO" != wrong_resume_id ] || projection_session=sess_other
                native_state=ready
                generation=1
                ;;
              *'"method":"session/create"'*)
                native_state=ready
                generation=1
                ;;
            esac
            printf '{"id":%s,"result":{"protocol":{"name":"ZCode Protocol","version":1},"session":%s,"runtime":{"stateRevision":0},"settings":{"model":{"current":null,"available":[]}},"projection":{"sessionId":"%s","status":"idle","turnCount":1}}}\n' "$id" "$native_session" "$projection_session"
            ;;
          *'"method":"session/subscribe"'*)
            [ "$FIXTURE_SCENARIO" != restarted_after_bind ] || generation=2
            printf '{"id":%s,"result":{"sessionId":"sess_fixture"}}\n' "$id"
            ;;
          *) exit 3 ;;
        esac
      done
    "#).unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    ZCodeAdapter::launch(LaunchOptions {
      runtime_id: "fixture".into(),
      executable,
      arguments: Vec::new(),
      directory: self.0.clone(),
      environment: BTreeMap::from([
        ("FIXTURE_VERSION".into(), version.into()),
        ("FIXTURE_SCENARIO".into(), scenario.into()),
        ("FIXTURE_DATABASE_ID".into(), database_hash(&history_path).unwrap()),
        (
          "FIXTURE_TRACE".into(),
          self.0.join("trace.jsonl").to_str().unwrap().into(),
        ),
      ]),
      history_path,
    })
    .await
    .unwrap()
  }

  fn frames(&self) -> Vec<Value> {
    fs::read_to_string(self.0.join("trace.jsonl"))
      .unwrap()
      .lines()
      .map(|line| serde_json::from_str(line).unwrap())
      .collect()
  }

  fn methods(&self) -> Vec<String> {
    self
      .frames()
      .into_iter()
      .map(|frame| frame["method"].as_str().unwrap().to_owned())
      .collect()
  }
}

impl Drop for Fixture {
  fn drop(&mut self) {
    let _ = fs::remove_dir_all(&self.0);
  }
}

fn servers() -> Vec<McpServer> {
  vec![McpServer {
    name: "local_fixture".into(),
    transport: McpTransport::Stdio {
      command: PathBuf::from("/fixture/catalog"),
      args: vec!["--catalog-only".into()],
      env: BTreeMap::from([("FIXTURE".into(), "catalog".into())]),
    },
  }]
}

fn expected_servers() -> Value {
  json!([{
    "name": "local_fixture", "scope": "user", "command": "/fixture/catalog", "args": ["--catalog-only"],
    "env": [{"name": "FIXTURE", "value": "catalog"}], "isolation": "session", "protocolVersion": "legacy", "alwaysLoad": true
  }])
}

#[tokio::test]
async fn managed_creation_sends_exact_wire_and_preserves_resident_configuration() {
  let fixture = Fixture::new();
  let adapter = fixture.adapter("0.18.0", "").await;
  let created = adapter
    .create_session_with_id_and_mcp(SESSION_ID, None, &servers())
    .await
    .unwrap();
  assert_eq!(created.target.session_id.as_deref(), Some(SESSION_ID));
  let frames = fixture.frames();
  assert_eq!(frames[1]["method"], "session/create");
  assert_eq!(frames[1]["params"]["mcpServers"], expected_servers());
  assert_eq!(frames[1]["params"]["persistence"], "deferred");
  assert_eq!(
    &fixture.methods()[2..],
    ["session/lifecycle/getState", "session/subscribe"]
  );
  let resumed = adapter.resume_session_with_mcp(SESSION_ID, &servers()).await.unwrap();
  assert_eq!(resumed.target, created.target);
  let different = [McpServer::stdio("different", "/fixture/catalog")];
  assert_eq!(
    adapter
      .resume_session_with_mcp(SESSION_ID, &different)
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Conflict
  );
  assert_eq!(
    adapter.resume_session(SESSION_ID).await.unwrap_err().kind,
    ErrorKind::Conflict
  );
  assert_eq!(&fixture.methods()[4..], ["session/lifecycle/getState", "session/read"]);
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn cold_resume_verifies_exact_history_lifecycle_and_resident_generation() {
  let fixture = Fixture::new();
  let adapter = fixture.adapter("0.18.0", "restarted_after_bind").await;
  let resumed = adapter.resume_session_with_mcp(SESSION_ID, &servers()).await.unwrap();
  let frames = fixture.frames();
  assert_eq!(
    &fixture.methods()[1..],
    [
      "session/list",
      "session/lifecycle/getState",
      "session/resume",
      "session/lifecycle/getState",
      "session/subscribe",
    ]
  );
  assert_eq!(frames[1]["params"]["sessionIds"], json!([SESSION_ID]));
  assert_eq!(frames[2]["params"]["sessionId"], SESSION_ID);
  assert_eq!(frames[3]["params"]["sessionId"], SESSION_ID);
  assert_eq!(frames[3]["params"]["workspace"], adapter.inner.workspace());
  assert_eq!(frames[3]["params"]["mcpServers"], expected_servers());
  let error = adapter
    .execute(InteractionRequest {
      request_id: "prompt".into(),
      target: resumed.target,
      command: Command::Message {
        input: MessageInput {
          text: "Fixture".into(),
          ..Default::default()
        },
        delivery: DeliveryMode::Queue,
      },
    })
    .await
    .unwrap_err();
  assert_eq!(error.kind, ErrorKind::Conflict);
  assert_eq!(&fixture.methods()[6..], ["session/lifecycle/getState"]);
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn incompatible_and_unverified_activations_send_no_mutation() {
  let fixture = Fixture::new();
  let adapter = fixture.adapter("0.17.1", "").await;
  assert!(!adapter.supports_session_mcp_replacement());
  assert_eq!(
    adapter
      .create_session_with_id_and_mcp(SESSION_ID, None, &servers())
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Unsupported
  );
  assert_eq!(
    adapter
      .resume_session_with_mcp(SESSION_ID, &servers())
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Unsupported
  );
  assert_eq!(fixture.methods(), ["runtime/capabilities"]);
  adapter.resume_session(SESSION_ID).await.unwrap();
  assert_eq!(
    &fixture.methods()[1..],
    [
      "session/list",
      "session/lifecycle/ensureReady",
      "session/read",
      "session/subscribe"
    ]
  );
  adapter.close().await.unwrap();

  for (scenario, kind) in [
    ("already_resident", ErrorKind::Conflict),
    ("wrong_lifecycle_id", ErrorKind::StaleTarget),
  ] {
    let fixture = Fixture::new();
    let adapter = fixture.adapter("0.18.0", scenario).await;
    assert_eq!(
      adapter
        .resume_session_with_mcp(SESSION_ID, &servers())
        .await
        .unwrap_err()
        .kind,
      kind
    );
    assert_eq!(&fixture.methods()[1..], ["session/list", "session/lifecycle/getState"]);
    adapter.close().await.unwrap();
  }
}

#[tokio::test]
async fn uncertain_resume_cannot_retry_or_fall_back_to_inherited_mcp() {
  let fixture = Fixture::new();
  let adapter = fixture.adapter("0.18.0", "wrong_resume_id").await;
  assert_eq!(
    adapter
      .resume_session_with_mcp(SESSION_ID, &servers())
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Uncertain
  );
  let frames = fixture.frames();
  assert_eq!(
    &fixture.methods()[1..],
    ["session/list", "session/lifecycle/getState", "session/resume"]
  );
  assert_eq!(
    adapter.resume_session(SESSION_ID).await.unwrap_err().kind,
    ErrorKind::Uncertain
  );
  assert_eq!(
    adapter
      .resume_session_with_mcp(SESSION_ID, &servers())
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Uncertain
  );
  assert_eq!(fixture.frames(), frames);
  adapter.close().await.unwrap();
}
