//! The installed viewer obtains pins only from the authenticated roster.
use axum::{
  Json, Router,
  extract::State,
  http::{HeaderMap, StatusCode},
  response::{IntoResponse, Redirect, Response},
  routing::post,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokn_hub_client_core::{
  private::{MAX_RESPONSE, NATIVE_PATH},
  secure::NoiseIdentity,
};
use tokn_hub_remote::RemoteManager;

#[derive(Clone)]
struct Directory {
  reply: Arc<Mutex<Option<Response>>>,
  requests: Arc<Mutex<Vec<(HeaderMap, Value)>>>,
}

impl Directory {
  fn respond(&self, reply: impl IntoResponse) {
    *self.reply.lock().unwrap() = Some(reply.into_response());
  }
}

async fn respond(State(dir): State<Directory>, headers: HeaderMap, Json(request): Json<Value>) -> Response {
  dir.requests.lock().unwrap().push((headers, request));
  dir.reply.lock().unwrap().take().expect("unexpected directory request")
}

fn key() -> String {
  NoiseIdentity::generate().unwrap().public_key()
}

#[tokio::test]
async fn directory_requires_approval_and_rejects_spoofed_or_malformed_rosters() {
  let dir = Directory {
    reply: Default::default(),
    requests: Default::default(),
  };
  let router = Router::new().route(NATIVE_PATH, post(respond)).with_state(dir.clone());
  let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
  let hub = format!("http://{}", listener.local_addr().unwrap());
  let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
  let temp = tempfile::tempdir().unwrap();
  let remote = RemoteManager::new(temp.path().into());
  let refresh = || remote.private_access(&hub, None, None, false);
  assert!(refresh().await.unwrap().roster.is_none());
  assert!(dir.requests.lock().unwrap().is_empty());
  let token = key();
  let pin = key();
  let id = uuid::Uuid::new_v4().to_string();
  let mut roster = json!({
    "device_id":uuid::Uuid::new_v4().to_string(),"device_name":"Tablet",
    "machines":[{"host_id":id,"name":"Desk","host_public_key":pin,"machine_address":"private:desk"}]
  });
  dir.respond(Json(json!({"token":token,"roster":roster})));
  let result = remote
    .private_access(&hub, Some("approval-code".into()), Some("Tablet".into()), false)
    .await
    .unwrap();
  assert_eq!(result.roster.unwrap().machines[0].host_public_key, pin);
  let (headers, payload) = dir.requests.lock().unwrap().pop().unwrap();
  assert!(!headers.contains_key("authorization"));
  assert_eq!(payload["code"], "approval-code");
  for reply in [
    Redirect::temporary("/retired").into_response(),
    "not json".into_response(),
    Json(json!({"token":key(),"roster":roster})).into_response(),
    Json(json!({"data":"x".repeat(MAX_RESPONSE)})).into_response(),
  ] {
    dir.respond(reply);
    assert!(refresh().await.is_err());
    let (headers, payload) = dir.requests.lock().unwrap().pop().unwrap();
    assert_eq!(headers["authorization"], format!("Bearer {token}"));
    assert!(payload.get("code").is_none());
  }
  roster["machines"][0]["host_public_key"] = key().into();
  dir.respond(Json(json!({"roster":roster})));
  assert!(refresh().await.err().unwrap().contains("identity changed"));
  assert_eq!(remote.status(&hub).await.unwrap().hosts[0].host_public_key, pin);
  roster["machines"] = json!([]);
  dir.respond(Json(json!({"roster":roster})));
  assert!(
    remote
      .open(&hub, &id, Some(&pin), Arc::new(|_, _| {}))
      .await
      .err()
      .unwrap()
      .contains("not available")
  );
  dir.respond(StatusCode::UNAUTHORIZED);
  assert!(refresh().await.unwrap().roster.is_none());
  assert!(refresh().await.unwrap().roster.is_none());
  assert_eq!(remote.status(&hub).await.unwrap().hosts[0].host_public_key, pin);
  server.abort();
}
