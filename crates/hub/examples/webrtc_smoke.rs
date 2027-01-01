//! Isolated loopback fixture for real browser/native WebRTC verification.
//! Contains synthetic data only. The fixture owner grants a temporary viewer
//! access through the same one-use invitations as a real installation.
#[path = "../tests/support/mod.rs"]
mod support;
use axum::{
  Json, Router,
  extract::State,
  response::{Sse, sse::Event},
  routing::{get, post},
};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::{convert::Infallible, time::Duration};
use tokio_util::sync::CancellationToken;
use tokn_hub_client_core::secure::NoiseIdentity;
use tokn_session_hub::{
  connector,
  host_setup::{HostOptions, prepare_host},
  private_host, protocol,
  server::{self, HubState},
  store::Store,
};
use tower_http::cors::CorsLayer;
use url::Url;
use webauthn_authenticator_rs::{WebauthnAuthenticator, softpasskey::SoftPasskey};

#[derive(Clone)]
struct Smoke {
  owner: String,
  config: Value,
  hub: HubState,
}

const HOST_NAME: &str = "WebRTC smoke fixture";

async fn invite(hub: &HubState, owner: &str, purpose: &str) -> String {
  let (status, response) = support::post_json(
    server::router(hub.clone()),
    "/hub/v1/private/invitations",
    None,
    Some(owner),
    json!({"purpose":purpose}),
  )
  .await;
  assert!(status.is_success());
  response["code"].as_str().unwrap().to_owned()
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
  let mut hub = HubState::new(Store::open(&database)?, hub_url)?;
  let ui_origin = "http://localhost:1447";
  // The synthetic browser runs on Vite, while connector enrollment is signed
  // for the fixture's own HTTP endpoint on 15579.
  hub.auth = tokn_session_hub::auth::AuthState::new(hub.store.clone(), ui_origin)?;
  let owner = support::register_owner(
    server::router(hub.clone()),
    ui_origin,
    hub.auth.bootstrap_token()?.unwrap(),
    &mut WebauthnAuthenticator::new(SoftPasskey::new(true)),
  )
  .await;
  let code = invite(&hub, &owner, "host").await;
  let config = prepare_host(HostOptions {
    hub: Some(Url::parse(hub_url)?),
    name: Some(HOST_NAME.into()),
    viewer_url: Some(Url::parse("http://127.0.0.1:15578")?),
    state_dir: directory.path().to_owned(),
    viewer_token: None,
    allow_control: Some(false),
    insecure_loopback: true,
    ice_servers: None,
  })?
  .config;
  let host_id = config.host.host_id.clone();
  let host_key = NoiseIdentity::load(&config.host.noise_key_file)?.public_key();
  let smoke = Smoke {
    owner,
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
        let code = invite(&smoke.hub, &smoke.owner, "viewer").await;
        let (status, _) = support::post_json(
          server::router(smoke.hub.clone()),
          "/hub/v1/private/native",
          None,
          None,
          json!({"code":code,"public_key":payload["device_public_key"],"name":"Test browser"}),
        )
        .await;
        (status, Json(json!({"ok":status.is_success()})))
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
  private_host::enroll(&config, "webrtc", &code).await?;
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
