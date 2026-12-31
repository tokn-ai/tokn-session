//! Exercise the public Hub, real WebAuthn enrollment and native transports together.
mod support;
use axum::{
  Json, Router,
  http::StatusCode,
  response::{IntoResponse, Sse, sse::Event},
  routing::{get, post},
};
use futures_util::StreamExt;
use serde_json::json;
use std::{
  convert::Infallible,
  sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
  },
  time::Duration,
};
use tokio_util::sync::CancellationToken;
use tokn_hub_remote::RemoteManager;
use tokn_session_hub::{
  connector,
  host_setup::{HostOptions, prepare_host},
  private_host, protocol,
  server::{self, HubState},
  store::Store,
};
use url::Url;
use webauthn_authenticator_rs::{WebauthnAuthenticator, softpasskey::SoftPasskey};

struct Harness {
  directory: tempfile::TempDir,
  hub_url: String,
  host_id: String,
  host_key: String,
  stop: CancellationToken,
  tasks: Vec<tokio::task::JoinHandle<()>>,
  event_attempts: Arc<AtomicUsize>,

  hub_state: HubState,
  owner: String,
}

impl Drop for Harness {
  fn drop(&mut self) {
    self.stop.cancel();
    for task in &self.tasks {
      task.abort();
    }
  }
}

async fn code(app: Router, owner: &str, purpose: &str) -> String {
  let (status, reply) = support::post_json(
    app,
    "/hub/v1/private/invitations",
    None,
    Some(owner),
    json!({"purpose":purpose}),
  )
  .await;
  assert_eq!(status, StatusCode::OK);
  reply["code"].as_str().unwrap().into()
}

impl Harness {
  async fn start() -> Self {
    Self::start_with_event_failures(0).await
  }
  async fn start_with_event_failures(event_failures: usize) -> Self {
    let directory = tempfile::tempdir().unwrap();
    let event_attempts = Arc::new(AtomicUsize::new(0));
    let attempts = event_attempts.clone();
    let viewer = Router::new()
      .route(
        "/api/v1/health",
        get(|| async { Json(json!({"version":protocol::VIEWER_API_VERSION})) }),
      )
      .route(
        "/api/v1/list_sessions",
        post(|Json(payload): Json<serde_json::Value>| async move {
          Json(json!({"sessions":[{"text":"private native history"}],"received":payload}))
        }),
      )
      .route(
        "/api/v1/events",
        post(move |Json(subscription): Json<serde_json::Value>| {
          let attempts = attempts.clone();
          async move {
            assert!(uuid::Uuid::parse_str(subscription["subscription_prefix"].as_str().unwrap()).is_ok());
            if attempts.fetch_add(1, Ordering::SeqCst) < event_failures {
              return (StatusCode::SERVICE_UNAVAILABLE, "Temporary stream failure").into_response();
            }
            Sse::new(
              futures_util::stream::iter([Ok::<_, Infallible>(Event::default().event("ready").data("{}"))])
                .chain(futures_util::stream::pending()),
            )
            .into_response()
          }
        }),
      );
    let viewer_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let viewer_url = Url::parse(&format!("http://{}", viewer_listener.local_addr().unwrap())).unwrap();
    let viewer_task = tokio::spawn(async move {
      axum::serve(viewer_listener, viewer).await.unwrap();
    });
    let hub_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hub_url = format!("http://localhost:{}", hub_listener.local_addr().unwrap().port());

    let state = HubState::new(Store::open(directory.path().join("hub.sqlite")).unwrap(), &hub_url).unwrap();
    let app = server::router(state.clone());
    let owner = support::register_owner(
      app.clone(),
      &hub_url,
      state.auth.bootstrap_token().unwrap().unwrap(),
      &mut WebauthnAuthenticator::new(SoftPasskey::new(true)),
    )
    .await;
    let enrollment = code(app.clone(), &owner, "host").await;
    let hub_task = tokio::spawn(async move {
      axum::serve(hub_listener, app).await.unwrap();
    });
    let config = prepare_host(HostOptions {
      hub: Some(hub_url.parse().unwrap()),
      name: Some("Native smoke host".into()),
      viewer_url: Some(viewer_url),
      state_dir: directory.path().join("host"),
      viewer_token: None,
      allow_control: Some(false),
      insecure_loopback: true,
      ice_servers: None,
    })
    .unwrap()
    .config;
    let host_id = config.host.host_id.clone();
    let host_key = tokn_hub_client_core::secure::NoiseIdentity::load(&config.host.noise_key_file)
      .unwrap()
      .public_key();
    assert_eq!(
      private_host::enroll(&config, "workstation", &enrollment).await.unwrap(),
      "private:workstation"
    );
    let stop = CancellationToken::new();
    let connector_stop = stop.clone();
    let connector_config = config.clone();
    let connector_task = tokio::spawn(async move {
      connector::run(connector_config, connector_stop).await.unwrap();
    });
    tokio::time::timeout(Duration::from_secs(5), async {
      while !state.tunnels.online(&host_id) {
        tokio::time::sleep(Duration::from_millis(10)).await;
      }
    })
    .await
    .unwrap();
    Self {
      directory,
      hub_url,
      host_id,
      host_key,
      stop,
      tasks: vec![viewer_task, hub_task, connector_task],
      event_attempts,

      hub_state: state,
      owner,
    }
  }
  fn manager(&self, name: &str) -> RemoteManager {
    RemoteManager::new(self.directory.path().join(name))
  }

  async fn approve(&self, manager: &RemoteManager) -> String {
    let token = code(server::router(self.hub_state.clone()), &self.owner, "viewer").await;
    let roster = manager
      .private_access(&self.hub_url, Some(token), Some("Test app".into()), false)
      .await
      .unwrap()
      .roster
      .unwrap();
    assert_eq!(roster.machines[0].host_id, self.host_id);
    assert_eq!(roster.machines[0].host_public_key, self.host_key);
    roster.device_id
  }
}

#[tokio::test]
async fn trusted_native_viewer_reconnects_reads_streams_and_obeys_revocation() {
  let harness = Harness::start().await;
  let manager = harness.manager("app");
  assert!(manager.status(&harness.hub_url).await.unwrap().hosts.is_empty());

  assert!(
    manager
      .open(&harness.hub_url, &harness.host_id, None, Arc::new(|_, _| {}))
      .await
      .is_err()
  );
  harness.approve(&manager).await;
  assert!(
    manager
      .open(
        &harness.hub_url,
        &harness.host_id,
        Some("wrong-key"),
        Arc::new(|_, _| {})
      )
      .await
      .is_err()
  );
  assert_eq!(manager.status(&harness.hub_url).await.unwrap().selected_host_id, None);
  let sink = Arc::new(|_: &str, _: serde_json::Value| {});
  let first = manager
    .open(&harness.hub_url, &harness.host_id, None, sink.clone())
    .await
    .unwrap();
  assert_eq!(
    manager
      .request(&first.connection_id, "list_sessions", json!({}))
      .await
      .unwrap()["sessions"][0]["text"],
    "private native history"
  );
  manager.listen(&first.connection_id).await.unwrap();
  assert!(
    manager
      .request(
        &first.connection_id,
        "submit_session_input",
        json!({"request":{"text":"deny"}})
      )
      .await
      .unwrap_err()
      .contains("control")
  );
  manager.close(&first.connection_id).await;
  assert!(
    manager
      .request(&first.connection_id, "list_sessions", json!({}))
      .await
      .is_err()
  );
  // A fresh app instance reconnects solely by its remembered key and host pin.
  let remembered = harness.manager("app");
  let next = remembered
    .open(&harness.hub_url, &harness.host_id, None, sink)
    .await
    .unwrap();

  let forgotten = remembered
    .private_access(&harness.hub_url, None, None, true)
    .await
    .unwrap();
  assert!(forgotten.roster.is_none());
  assert!(remembered.list_connections().await.is_empty());
  assert!(
    remembered
      .request(&next.connection_id, "list_sessions", json!({}))
      .await
      .is_err()
  );
  let restarted = harness.manager("app");
  assert!(
    restarted
      .open(&harness.hub_url, &harness.host_id, None, Arc::new(|_, _| {}))
      .await
      .is_err()
  );
  let saved = restarted.status(&harness.hub_url).await.unwrap();
  assert_eq!(saved.selected_host_id, None);
  assert_eq!(saved.hosts[0].host_public_key, harness.host_key);
}

#[tokio::test]
async fn native_stream_retries_transient_failures_before_its_first_ready_event() {
  let harness = Harness::start_with_event_failures(2).await;
  let manager = harness.manager("stream-retry");

  harness.approve(&manager).await;
  let info = manager
    .open(&harness.hub_url, &harness.host_id, None, Arc::new(|_, _| {}))
    .await
    .unwrap();
  tokio::time::timeout(Duration::from_secs(6), manager.listen(&info.connection_id))
    .await
    .unwrap()
    .unwrap();
  assert_eq!(harness.event_attempts.load(Ordering::SeqCst), 3);
  manager.close_all().await;
}

#[test]
fn remote_origins_require_tls_and_reject_credentials_paths_and_queries() {
  for invalid in [
    "http://host.example",
    "http://[2001:db8::1]:8080",
    "http://[::]:8080",
    "http://[::1:8080",
    "https://user:secret@hub.example",
    "https://hub.example/path",
    "https://hub.example?token=x",
    "https://hub.example#x",
  ] {
    assert!(tokn_hub_remote::canonical_hub(invalid).is_err());
  }
  assert!(tokn_hub_remote::canonical_hub("https://hub.example").is_ok());
  assert!(tokn_hub_remote::canonical_hub("http://127.0.0.1:8080").is_ok());
  assert!(tokn_hub_remote::canonical_hub("http://[::1]:8080").is_ok());
  assert!(tokn_hub_remote::canonical_hub("http://[0:0:0:0:0:0:0:1]:8080").is_ok());
}

#[tokio::test]
async fn native_direct_records_require_a_live_hub_grant() {
  let harness = Harness::start().await;
  let manager = harness.manager("direct");
  harness.approve(&manager).await;
  let (sender, mut received) = tokio::sync::mpsc::unbounded_channel();
  let sink = Arc::new(move |event: &str, value: serde_json::Value| {
    let _ = sender.send((event.to_owned(), value));
  });
  let info = manager
    .open(&harness.hub_url, &harness.host_id, None, sink)
    .await
    .unwrap();
  tokio::time::timeout(Duration::from_secs(25), async {
    loop {
      let (event, payload) = received.recv().await.unwrap();
      if event == "hub-client-transport" && payload["transport"]["kind"] == "direct" {
        break;
      }
      if event == "hub-client-transport" && payload["transport"]["reason"].is_string() {
        panic!("Direct upgrade failed: {payload}");
      }
    }
  })
  .await
  .unwrap();
  manager.listen(&info.connection_id).await.unwrap();
  // A complete request larger than a single RTC message exercises bounded
  // chunking and independent channel ordering, not just ICE connectivity.
  let payload = json!({"large":"x".repeat(900_000)});
  let response = manager
    .request(&info.connection_id, "list_sessions", payload.clone())
    .await
    .unwrap();
  assert_eq!(response["received"], payload);
  for command in [
    "submit_session_input",
    "prepare_session_input_receipt",
    "lookup_session_input_receipt",
  ] {
    assert!(
      manager
        .request(&info.connection_id, command, json!({"text":"deny"}))
        .await
        .unwrap_err()
        .contains("control"),
      "{command} must require control"
    );
  }

  harness.hub_state.tunnels.shutdown();
  harness.tasks[1].abort();
  tokio::time::timeout(Duration::from_secs(5), async {
    while manager
      .request(&info.connection_id, "list_sessions", json!({}))
      .await
      .is_ok()
    {
      tokio::time::sleep(Duration::from_millis(25)).await;
    }
  })
  .await
  .expect("Hub loss must invalidate cached grants on direct channels");
  manager.close_all().await;
}
