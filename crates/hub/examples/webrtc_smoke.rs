//! Isolated loopback fixture for real browser/native WebRTC verification.
//! Contains synthetic data only. /smoke/authorize grants an ephemeral test key;
//! this deliberately bypasses pairing in this fixture, never in the product.
use axum::{
  Json, Router,
  extract::State,
  response::{Sse, sse::Event},
  routing::{get, post},
};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::{
  convert::Infallible,
  path::{Path, PathBuf},
  time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio_util::sync::CancellationToken;
use tokn_hub_client_core::{pairing::TotpSecret, secure::NoiseIdentity};
use tokn_session_hub::{
  connector::{self, ConnectorConfig, PairedHostConfig},
  onboarding, protocol,
  server::{self, HubState},
  store::Store,
};
use tower_http::cors::CorsLayer;
use url::Url;

#[derive(Clone)]
struct Smoke {
  host_state: PathBuf,
  config: Value,
  hub: HubState,
}

const HOST_NAME: &str = "WebRTC smoke fixture";

fn seed_machine(database: &Path, key_file: &Path, host_id: &str) -> Result<(), Box<dyn std::error::Error>> {
  let key = ed25519_dalek::SigningKey::generate(&mut rand::rngs::OsRng);
  let public_key = protocol::encode(key.verifying_key().as_bytes());
  onboarding::save_configuration(
    key_file,
    &json!({"version": protocol::VERSION, "secret_key": protocol::encode(&key.to_bytes())}),
  )?;
  let mut connection = rusqlite::Connection::open(database)?;
  let transaction = connection.transaction()?;
  let user_id = uuid::Uuid::new_v4().to_string();
  transaction.execute(
    "INSERT INTO hub_accounts (user_id, username, email) VALUES (?1, 'fixture', 'fixture@example.invalid')",
    [&user_id],
  )?;
  transaction.execute(
    "INSERT INTO hosts (host_id, name, public_key, access) VALUES (?1, ?2, ?3, 'view')",
    (host_id, HOST_NAME, &public_key),
  )?;
  transaction.execute(
    "INSERT INTO encrypted_hosts (host_id, public_key) VALUES (?1, ?2)",
    (host_id, &public_key),
  )?;
  transaction.execute(
    "INSERT INTO account_machines (host_id, user_id, machine_name) VALUES (?1, ?2, 'webrtc')",
    (host_id, &user_id),
  )?;
  transaction.commit()?;
  Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
  let directory = tempfile::tempdir()?;
  let viewer = Router::new()
    .route("/api/v1/health", get(|| async { Json(json!({"version":protocol::VIEWER_API_VERSION})) }))
    .route("/api/v1/list_sessions", post(|Json(payload): Json<Value>| async move {
      Json(json!({"sessions":[{"text":"Synthetic encrypted history"}],"received_bytes":payload["large"].as_str().map(str::len).unwrap_or(0)}))
    }))
    .route("/api/v1/events", post(|| async {
      Sse::new(futures_util::stream::iter([Ok::<_, Infallible>(Event::default().event("ready").data("{}"))])
        .chain(futures_util::stream::pending())).keep_alive(axum::response::sse::KeepAlive::new().interval(Duration::from_secs(10)))
    }));
  let viewer_listener = tokio::net::TcpListener::bind("127.0.0.1:15578").await?;
  tokio::spawn(async move {
    axum::serve(viewer_listener, viewer).await.unwrap();
  });
  let hub_listener = tokio::net::TcpListener::bind("127.0.0.1:15579").await?;
  let hub_url = "http://localhost:15579";
  // Vite is only a local source-code server for the synthetic smoke page.
  let database = directory.path().join("hub.sqlite");
  let hub = HubState::new(Store::open(&database)?, "http://localhost:1447")?;
  let host_id = uuid::Uuid::new_v4().to_string();
  let key_file = directory.path().join("host-enrollment.key");
  seed_machine(&database, &key_file, &host_id)?;
  let noise_key = directory.path().join("host-noise.key");
  let host_key = NoiseIdentity::load_or_create(&noise_key)?.public_key();
  let host_state = directory.path().join("host-access.json");
  onboarding::initialize_host_access(&host_state, &TotpSecret::generate())?;
  let smoke = Smoke {
    host_state: host_state.clone(),
    config: json!({"hub_url":hub_url,"host_id":host_id,"host_public_key":host_key}),
    hub: hub.clone(),
  };
  let fixture = Router::new()
    .route(
      "/smoke/config",
      get(|State(smoke): State<Smoke>| async move { Json(smoke.config) }),
    )
    .route(
      "/smoke/authorize",
      post(|State(smoke): State<Smoke>, Json(payload): Json<Value>| async move {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        let key = payload["device_public_key"].as_str().unwrap_or_default();
        match onboarding::authorize_device(&smoke.host_state, key, now / 30, now) {
          Ok(()) => Json(json!({"ok":true})),
          Err(error) => Json(json!({"error":error})),
        }
      }),
    )
    .route(
      "/smoke/stop-hub",
      post(|State(smoke): State<Smoke>| async move {
        smoke.hub.tunnels.shutdown();
        Json(json!({"ok":true}))
      }),
    )
    .layer(
      CorsLayer::new()
        .allow_origin("http://localhost:1447".parse::<axum::http::HeaderValue>().unwrap())
        .allow_methods([axum::http::Method::GET, axum::http::Method::POST])
        .allow_headers([axum::http::header::CONTENT_TYPE]),
    )
    .with_state(smoke);
  let router = server::router(hub.clone()).merge(fixture);
  tokio::spawn(async move {
    axum::serve(hub_listener, router).await.unwrap();
  });
  let shutdown = CancellationToken::new();
  let config = ConnectorConfig {
    hub_url: Url::parse(hub_url)?,
    local_url: Url::parse("http://127.0.0.1:15578")?,
    key_file,
    name: HOST_NAME.into(),
    local_token: None,
    viewer_dispatch: None,
    allow_control: false,
    insecure_loopback: true,
    ice_servers: Vec::new(),
    paired: PairedHostConfig {
      host_id: host_id.clone(),
      noise_key_file: noise_key,
      state_file: host_state,
    },
  };
  let stop = shutdown.clone();
  tokio::spawn(async move {
    connector::run(config, stop).await.unwrap();
  });
  tokio::time::timeout(Duration::from_secs(10), async {
    while !hub.tunnels.online(&host_id) {
      tokio::time::sleep(Duration::from_millis(20)).await;
    }
  })
  .await?;
  println!("WebRTC synthetic fixture ready at {hub_url}/smoke/config");
  tokio::signal::ctrl_c().await?;
  shutdown.cancel();
  Ok(())
}
