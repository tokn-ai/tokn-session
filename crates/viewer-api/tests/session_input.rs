use std::path::Path;

use axum::{
  Router,
  body::{Body, to_bytes},
  http::{HeaderValue, Method, Request, StatusCode, header},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use tokn_viewer_api::{HostedEndpoint, SDK_PROTOCOL_VERSION, ViewerAccess, ViewerApi};
use tokn_viewer_core::{ViewerService, runtime::ViewerEvent};
use tower::ServiceExt;

const REQUEST_ID: &str = "9a1b2c3d-1234-4321-9876-0123456789ab";
const TOKEN: &str = "test-input-secret";

struct Fixture {
  app: Router,
  directory: tempfile::TempDir,
}

impl Fixture {
  fn new() -> Self {
    let directory = tempfile::tempdir().unwrap();
    // An isolated empty catalog deliberately cannot authorize local provider
    // sessions. These tests never initialize a real provider input transport.
    let service = ViewerService::native(directory.path().join("index.sqlite")).unwrap();
    let (events, _) = broadcast::channel(16);
    Self {
      app: ViewerApi::new(service, events, CancellationToken::new()).router(ViewerAccess::Hosted {
        token: Some(TOKEN.into()),
        origins: vec![],
        instance_id: None,
      }),
      directory,
    }
  }

  async fn post(&self, command: &str, authorization: Option<&str>, body: String) -> axum::response::Response {
    let mut request = Request::builder()
      .method(Method::POST)
      .uri(format!("/api/v1/{command}"))
      .header(header::CONTENT_TYPE, "application/json");
    if let Some(value) = authorization {
      request = request.header(header::AUTHORIZATION, value);
    }
    self
      .app
      .clone()
      .oneshot(request.body(Body::from(body)).unwrap())
      .await
      .unwrap()
  }

  async fn authorized(&self, command: &str, payload: Value) -> (StatusCode, Value) {
    let response = self
      .post(command, Some(&format!("Bearer {TOKEN}")), payload.to_string())
      .await;
    let status = response.status();
    let body = to_bytes(response.into_body(), 128 * 1024).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
  }
}

fn session_key(provider: &str, path: &Path) -> String {
  let payload = serde_json::to_vec(&json!({
    "version": 1, "provider": provider, "session_id": "unregistered-session", "source_path": path
  }))
  .unwrap();
  let encoded = payload.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
  format!("session.v1.{encoded}")
}

fn submission(key: &str, text: &str) -> Value {
  json!({ "request": { "session_key": key, "request_id": REQUEST_ID, "text": text } })
}

#[tokio::test]
async fn one_viewer_api_preserves_local_and_hosted_access_policies() {
  const LOCAL_TOKEN: &str = "local-test-token";
  const BROWSER_ORIGIN: &str = "https://viewer.example.test";
  let directory = tempfile::tempdir().unwrap();
  let service = ViewerService::native(directory.path().join("index.sqlite")).unwrap();
  let (events, _) = broadcast::channel(16);
  let shutdown = CancellationToken::new();
  let api = ViewerApi::new(service, events.clone(), shutdown.clone());
  let local = api.router(ViewerAccess::Local {
    token: LOCAL_TOKEN.into(),
    hosted: HostedEndpoint {
      port: 5678,
      token: TOKEN.into(),
    },
  });
  let hosted = api.router(ViewerAccess::Hosted {
    token: Some(TOKEN.into()),
    origins: vec![HeaderValue::from_static(BROWSER_ORIGIN)],
    instance_id: Some("fixture-instance".into()),
  });
  let post = |app: &Router, command: &str, token: &str, origin: Option<&str>, payload: Value| {
    let mut request = Request::post(format!("/api/v1/{command}"))
      .header(header::AUTHORIZATION, format!("Bearer {token}"))
      .header(header::CONTENT_TYPE, "application/json");
    if let Some(origin) = origin {
      request = request.header(header::ORIGIN, origin);
    }
    app
      .clone()
      .oneshot(request.body(Body::from(payload.to_string())).unwrap())
  };

  for (app, token, other_token) in [(&local, LOCAL_TOKEN, TOKEN), (&hosted, TOKEN, LOCAL_TOKEN)] {
    let unauthorized = post(app, "sdk_info", other_token, None, json!({})).await.unwrap();
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
    let info = post(app, "sdk_info", token, None, json!({})).await.unwrap();
    assert_eq!(info.status(), StatusCode::OK);
    let info: Value = serde_json::from_slice(&to_bytes(info.into_body(), 1024).await.unwrap()).unwrap();
    assert_eq!(info["protocol_version"], SDK_PROTOCOL_VERSION);
  }

  let blocked = post(&local, "sdk_info", LOCAL_TOKEN, Some(BROWSER_ORIGIN), json!({}))
    .await
    .unwrap();
  assert_eq!(blocked.status(), StatusCode::FORBIDDEN);
  let health = hosted
    .clone()
    .oneshot(
      Request::get("/api/v1/health")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::ORIGIN, BROWSER_ORIGIN)
        .body(Body::empty())
        .unwrap(),
    )
    .await
    .unwrap();
  assert_eq!(health.status(), StatusCode::OK);
  assert_eq!(health.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], BROWSER_ORIGIN);
  let health: Value = serde_json::from_slice(&to_bytes(health.into_body(), 1024).await.unwrap()).unwrap();
  assert_eq!(health["instance_id"], "fixture-instance");
  let preflight = hosted
    .clone()
    .oneshot(
      Request::options("/api/v1/submit_session_input")
        .header(header::ORIGIN, BROWSER_ORIGIN)
        .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
        .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "authorization, content-type")
        .body(Body::empty())
        .unwrap(),
    )
    .await
    .unwrap();
  assert!(preflight.status().is_success());
  assert_eq!(preflight.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], BROWSER_ORIGIN);

  for command in ["get_hosted_endpoint", "stop_daemon"] {
    let denied = post(&hosted, command, TOKEN, None, json!({})).await.unwrap();
    assert_eq!(denied.status(), StatusCode::NOT_FOUND);
    assert!(!shutdown.is_cancelled());
  }
  let endpoint = post(&local, "get_hosted_endpoint", LOCAL_TOKEN, None, json!({}))
    .await
    .unwrap();
  assert_eq!(endpoint.status(), StatusCode::OK);
  let endpoint: Value = serde_json::from_slice(&to_bytes(endpoint.into_body(), 1024).await.unwrap()).unwrap();
  assert_eq!(endpoint, json!({"port":5678,"token":TOKEN}));

  let key = session_key("codex", &directory.path().join("shared.jsonl"));
  let shared =
    |command, payload| json!({"session_keys":[key],"principal":"recipient","command":command,"payload":payload});
  let read = post(&hosted, "shared", TOKEN, None, shared("health", json!({})))
    .await
    .unwrap();
  assert_eq!(read.status(), StatusCode::OK);
  let prepare = shared("prepare_session_input_receipt", submission(&key, "private draft"));
  let denied = post(&hosted, "shared", TOKEN, None, prepare).await.unwrap();
  assert_eq!(denied.status(), StatusCode::FORBIDDEN);
  let absent = post(&local, "shared", LOCAL_TOKEN, None, shared("health", json!({})))
    .await
    .unwrap();
  assert_eq!(absent.status(), StatusCode::NOT_FOUND);

  let scope = json!({"subscription_prefix":"scope"});
  let denied = post(&local, "events", TOKEN, None, scope.clone()).await.unwrap();
  assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
  let invalid = post(
    &local,
    "events",
    LOCAL_TOKEN,
    None,
    json!({"subscription_prefix":"scope:other"}),
  )
  .await
  .unwrap();
  assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);

  let scoped = post(&local, "events", LOCAL_TOKEN, None, scope).await.unwrap();
  assert_eq!(scoped.status(), StatusCode::OK);
  assert_eq!(scoped.headers()[header::CONTENT_TYPE], "application/x-ndjson");
  let mut scoped_records = scoped.into_body();
  assert!(event_record(&mut scoped_records).await.contains(r#""event":"ready""#));
  for id in ["scope2:timeline", "other:timeline", "scope:timeline"] {
    events
      .send(ViewerEvent::new("session-updated", json!({"subscription_id":id})))
      .unwrap();
  }
  let delivered: Value = serde_json::from_str(&event_record(&mut scoped_records).await).unwrap();
  assert_eq!(delivered["payload"]["subscription_id"], "scope:timeline");

  let stream = |app: &Router, token: &str| {
    app.clone().oneshot(
      Request::get("/api/v1/events")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap(),
    )
  };
  let local_stream = stream(&local, LOCAL_TOKEN).await.unwrap();
  let hosted_stream = stream(&hosted, TOKEN).await.unwrap();
  assert_eq!(local_stream.headers()[header::CONTENT_TYPE], "application/x-ndjson");
  assert_eq!(hosted_stream.headers()[header::CONTENT_TYPE], "text/event-stream");
  let mut local_records = local_stream.into_body();
  let mut hosted_records = hosted_stream.into_body();
  assert!(event_record(&mut local_records).await.contains(r#""event":"ready""#));
  assert!(event_record(&mut hosted_records).await.contains("event: ready"));
  events
    .send(ViewerEvent::new("managed-session-changed", json!({})))
    .unwrap();
  events
    .send(ViewerEvent::new("session-index-progress", json!({})))
    .unwrap();
  assert!(
    event_record(&mut local_records)
      .await
      .contains("managed-session-changed")
  );
  assert!(
    event_record(&mut scoped_records)
      .await
      .contains("managed-session-changed")
  );
  assert!(
    event_record(&mut hosted_records)
      .await
      .contains("session-index-progress")
  );

  let stopped = post(&local, "stop_daemon", LOCAL_TOKEN, None, json!({})).await.unwrap();
  assert_eq!(stopped.status(), StatusCode::OK);
  assert!(shutdown.is_cancelled());
}

async fn event_record(body: &mut Body) -> String {
  let frame = tokio::time::timeout(std::time::Duration::from_secs(2), body.frame())
    .await
    .expect("the event stream should deliver the next record")
    .unwrap()
    .unwrap();
  String::from_utf8(frame.into_data().unwrap().to_vec()).unwrap()
}

#[tokio::test]
async fn input_routes_require_authentication_before_parsing_or_target_validation() {
  let fixture = Fixture::new();
  for command in [
    "get_session_input_status",
    "submit_session_input",
    "prepare_session_input_receipt",
    "lookup_session_input_receipt",
    "get_session_control",
    "list_session_interactions",
    "respond_session_interaction",
    "get_session_question_status",
    "submit_session_question_answers",
    "cancel_session_turn",
  ] {
    for authorization in [None, Some("Bearer wrong-token"), Some(TOKEN)] {
      // Even invalid JSON must first pass the same auth middleware as reads.
      let response = fixture.post(command, authorization, "{".into()).await;
      assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{command}");
      let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 1024).await.unwrap()).unwrap();
      assert_eq!(body["error"], "Invalid viewer API token");
    }
    let response = fixture
      .post(command, Some(&format!("Bearer {TOKEN}")), "{".into())
      .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{command}");

    let response = fixture
      .app
      .clone()
      .oneshot(
        Request::builder()
          .method(Method::GET)
          .uri(format!("/api/v1/{command}"))
          .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
          .body(Body::empty())
          .unwrap(),
      )
      .await
      .unwrap();
    assert_eq!(
      response.status(),
      StatusCode::METHOD_NOT_ALLOWED,
      "{command} requires POST"
    );
  }
}

#[tokio::test]
async fn clients_cannot_switch_the_hosts_session_transport() {
  let fixture = Fixture::new();
  let (status, _) = fixture
    .authorized(
      "set_session_control",
      json!({"request": {
        "session_key": "example", "request_id": REQUEST_ID, "transport": "desktop"
      }}),
    )
    .await;
  assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn input_routes_reject_malformed_request_envelopes() {
  let fixture = Fixture::new();
  for command in [
    "get_session_input_status",
    "submit_session_input",
    "prepare_session_input_receipt",
    "lookup_session_input_receipt",
    "get_session_control",
    "get_session_question_status",
    "submit_session_question_answers",
    "cancel_session_turn",
  ] {
    for payload in [
      json!({}),
      json!({"request": null}),
      json!({"request": {"session_key": 42}}),
    ] {
      let (status, body) = fixture.authorized(command, payload).await;
      assert_eq!(status, StatusCode::BAD_REQUEST, "{command}");
      assert!(body["error"].as_str().is_some_and(|message| !message.is_empty()));
    }
  }
  for payload in [
    json!({"request": {"session_key": "forged", "text": "missing id"}}),
    json!({"request": {"session_key": "forged", "request_id": REQUEST_ID, "text": ["not text"]}}),
  ] {
    let (status, body) = fixture.authorized("submit_session_input", payload).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"].is_string());
  }
}

#[tokio::test]
async fn hosted_sdk_negotiation_and_receipt_routes_use_the_host_token() {
  let fixture = Fixture::new();
  let response = fixture.post("sdk_info", None, "{}".into()).await;
  assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
  let (status, info) = fixture.authorized("sdk_info", json!({})).await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(info, json!({"protocol_version": SDK_PROTOCOL_VERSION}));

  let path = fixture.directory.path().join("private-session.jsonl");
  let key = session_key("codex", &path);
  let (status, prepared) = fixture
    .authorized("prepare_session_input_receipt", submission(&key, "private draft"))
    .await;
  assert_eq!(status, StatusCode::BAD_REQUEST);
  assert!(!prepared.to_string().contains("private-session"));
  assert!(!prepared.to_string().contains("private draft"));
  let fingerprint = [0_u8; 32];
  let (status, received) = fixture
    .authorized(
      "lookup_session_input_receipt",
      json!({"request":{
        "session_key":key, "request_id":REQUEST_ID, "fingerprint":fingerprint
      }}),
    )
    .await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(received["request_id"], REQUEST_ID);
  assert_eq!(received["status"], "unknown");
}

#[tokio::test]
async fn invalid_message_bodies_fail_before_delivery_admission() {
  let fixture = Fixture::new();
  for text in [" \n\t".to_owned(), "hello\0world".into(), "🦀".repeat(16_385)] {
    let (status, body) = fixture
      .authorized("submit_session_input", submission("forged", &text))
      .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "not_sent");
    assert_eq!(body["request_id"], REQUEST_ID);
    assert!(body["message"].is_string());
  }
  for request in [
    json!({"session_key":"forged", "request_id":"not-a-uuid", "text":"hello"}),
    json!({"session_key":"forged", "request_id":REQUEST_ID, "text":"hello", "image_ids":["invalid"]}),
  ] {
    let (status, body) = fixture
      .authorized("submit_session_input", json!({"request":request}))
      .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "not_sent");
    assert!(body["message"].is_string());
  }
}

#[tokio::test]
async fn forged_and_unregistered_session_keys_never_authorize_delivery() {
  let fixture = Fixture::new();
  let private_file = fixture.directory.path().join("private-session.jsonl");
  std::fs::write(&private_file, "private-session-body-must-not-be-read").unwrap();
  let forged_keys = [
    "../../private-session.jsonl".to_owned(),
    session_key("codex", &private_file),
    session_key("pi", &private_file),
    session_key("dsh", &private_file),
  ];
  for key in forged_keys {
    let (status, body) = fixture
      .authorized("get_session_input_status", json!({"request": {"session_key": key}}))
      .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["available"], false);
    assert_eq!(body["max_length"], 16_384);
    assert!(!body.to_string().contains("private-session"));

    let (status, body) = fixture
      .authorized("submit_session_input", submission(&key, "hello"))
      .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["request_id"], REQUEST_ID);
    assert_eq!(body["status"], "not_sent");
    assert!(!body.to_string().contains("private-session"));
  }
}

#[tokio::test]
async fn workbuddy_returns_read_only_status_and_no_admission() {
  let fixture = Fixture::new();
  let key = session_key("workbuddy", &fixture.directory.path().join("provider-session"));
  let (status, body) = fixture
    .authorized("get_session_input_status", json!({"request": {"session_key": key}}))
    .await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(body["available"], false);
  assert!(
    body["message"]
      .as_str()
      .unwrap()
      .contains("no compatible live history binding")
  );
  let (status, body) = fixture
    .authorized("submit_session_input", submission(&key, "hello"))
    .await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(body["status"], "not_sent");
  assert_eq!(body["request_id"], REQUEST_ID);
  assert!(
    body["message"]
      .as_str()
      .unwrap()
      .contains("no compatible live history binding")
  );
}

#[tokio::test]
async fn sqlite_unreadable_and_unregistered_keys_never_authorize_delivery() {
  let fixture = Fixture::new();
  let private_file = fixture.directory.path().join("private-sqlite.db");
  std::fs::write(&private_file, "private-sqlite-content-must-not-be-read").unwrap();
  let missing_file = fixture.directory.path().join("missing-sqlite.db");
  for provider in ["opencode", "zcode"] {
    for path in [&private_file, &missing_file] {
      let key = session_key(provider, path);
      let (status, body) = fixture
        .authorized("get_session_input_status", json!({"request":{"session_key":key}}))
        .await;
      assert_eq!(status, StatusCode::OK);
      assert_eq!(body["available"], false);
      assert!(!body.to_string().contains("private-sqlite"));
      assert!(!body.to_string().contains("missing-sqlite"));
      let (status, body) = fixture
        .authorized("submit_session_input", submission(&key, "hello"))
        .await;
      assert_eq!(status, StatusCode::OK);
      assert_eq!(body["status"], "not_sent");
      assert_eq!(body["request_id"], REQUEST_ID);
      assert!(!body.to_string().contains("private-sqlite"));
      assert!(!body.to_string().contains("missing-sqlite"));
    }
  }
}

#[tokio::test]
async fn live_interactions_require_a_verified_session_before_reading_or_responding() {
  let fixture = Fixture::new();
  let path = fixture.directory.path().join("private-zcode.db");
  std::fs::write(&path, "private-content-must-not-be-read").unwrap();
  let key = session_key("zcode", &path);
  let (status, body) = fixture
    .authorized("list_session_interactions", json!({"request":{"session_key":key}}))
    .await;
  assert_eq!(status, StatusCode::BAD_REQUEST);
  assert!(!body.to_string().contains("private-zcode"));
  let (status, body) = fixture
    .authorized(
      "respond_session_interaction",
      json!({"request":{
        "session_key":key, "request_id":REQUEST_ID,
        "runtime_id":"untrusted", "instance_id":"untrusted", "interaction_id":"perm_one",
        "response":{"type":"permission","decision":"allow_once"}
      }}),
    )
    .await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(body["status"], "not_sent");
  assert!(!body.to_string().contains("private-zcode"));
  assert_eq!(
    std::fs::read_to_string(path).unwrap(),
    "private-content-must-not-be-read"
  );
}
