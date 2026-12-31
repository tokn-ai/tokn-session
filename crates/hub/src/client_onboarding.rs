//! Loopback viewer using the installed client's Hub identity and fresh machine roster.
use crate::{
  onboarding::{ClientStore, SavedHost},
  protocol,
  secure::{MAX_REQUEST_BODY, NoiseIdentity},
  secure_client::{self, ConnectionRequest, LocalBoundary, error},
  server,
};
use axum::{
  Json, Router,
  extract::{DefaultBodyLimit, Path, Request, State},
  http::{StatusCode, Uri},
  middleware,
  response::{IntoResponse, Response},
  routing::{any, get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
  net::SocketAddr,
  path::PathBuf,
  sync::{Arc, Mutex},
};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use url::Url;

pub struct ClientConfig {
  pub hub_url: Url,
  pub state_dir: PathBuf,
  pub bind: SocketAddr,
  pub web_root: PathBuf,
  pub insecure_loopback: bool,
  pub host_id: Option<String>,
}

#[derive(Clone)]
struct ClientState {
  remote: tokn_hub_remote::RemoteManager,
  hub_url: Url,
  insecure_loopback: bool,
  store: Arc<ClientStore>,
  identity: Arc<NoiseIdentity>,
  boundary: LocalBoundary,
  active: Arc<Mutex<Option<ActiveHost>>>,
  requests: Arc<Semaphore>,
  changes: Arc<Semaphore>,
  shutdown: CancellationToken,
}

#[derive(Clone)]
struct ActiveHost {
  host: SavedHost,
  connection_id: String,
  relay: Arc<tokn_hub_remote::PinnedRelay>,
  cancelled: CancellationToken,
}

#[derive(Clone, Serialize)]
struct Selection {
  host_id: String,
  connection_id: String,
}

impl ActiveHost {
  fn selection(&self) -> Selection {
    Selection {
      host_id: self.host.host_id.clone(),
      connection_id: self.connection_id.clone(),
    }
  }
}

impl ClientState {
  async fn private_access(&self, request: PrivateRequest) -> Result<tokn_hub_remote::PrivateAccess, String> {
    let access = self
      .remote
      .private_access(
        &crate::onboarding::canonical_hub(&self.hub_url)?,
        request.code,
        request.name,
        request.forget,
      )
      .await?;
    let mut active = self.active.lock().map_err(|_| "Host selection is unavailable")?;
    if let Some(selected) = active.as_ref()
      && !access.roster.as_ref().is_some_and(|r| {
        r.machines
          .iter()
          .any(|m| m.host_id == selected.host.host_id && m.host_public_key == selected.host.host_public_key)
      })
      && let Some(old) = active.take()
    {
      old.cancelled.cancel();
    }
    Ok(access)
  }

  fn select(&self, host_id: &str) -> Result<Selection, String> {
    let host = self
      .store
      .hosts()?
      .into_iter()
      .find(|host| host.host_id == host_id)
      .ok_or("This machine is unavailable to this device")?;
    let endpoint = secure_client::secure_endpoint(&self.hub_url, host_id, self.insecure_loopback)?;
    let mut active = self.active.lock().map_err(|_| "Host selection is unavailable")?;
    self.store.select_host(host_id)?;
    let cancelled = self.shutdown.child_token();
    let relay = Arc::new(tokn_hub_remote::PinnedRelay::new(
      endpoint,
      self.identity.clone(),
      host.host_public_key.clone(),
      cancelled.clone(),
    ));
    let next = ActiveHost {
      host,
      connection_id: protocol::encode(&rand::random::<[u8; 24]>()),
      relay,
      cancelled,
    };
    let selection = next.selection();
    if let Some(previous) = active.replace(next) {
      previous.cancelled.cancel();
    }
    Ok(selection)
  }

  fn disconnect(&self) -> Result<(), String> {
    if let Some(previous) = self.active.lock().map_err(|_| "Host selection is unavailable")?.take() {
      previous.cancelled.cancel();
    }
    Ok(())
  }
}

pub async fn run(config: ClientConfig, shutdown: CancellationToken) -> Result<(), String> {
  if !config.bind.ip().is_loopback() {
    return Err("The secure viewer client must bind to a numeric loopback address".into());
  }
  // Validate the Hub before creating any local state; routing IDs are public.
  secure_client::relay_origin(&config.hub_url, config.insecure_loopback)?;
  let store = Arc::new(ClientStore::load_or_create(&config.state_dir, &config.hub_url)?);
  let identity = Arc::new(NoiseIdentity::load(&store.identity_file())?);
  let listener = tokio::net::TcpListener::bind(config.bind)
    .await
    .map_err(|e| e.to_string())?;
  let boundary = LocalBoundary::new(listener.local_addr().map_err(|e| e.to_string())?);
  let state = ClientState {
    remote: tokn_hub_remote::RemoteManager::new(config.state_dir),
    hub_url: config.hub_url,
    insecure_loopback: config.insecure_loopback,
    store,
    identity,
    boundary,
    active: Arc::new(Mutex::new(None)),
    requests: Arc::new(Semaphore::new(protocol::MAX_REQUESTS)),
    changes: Arc::new(Semaphore::new(1)),
    shutdown: shutdown.clone(),
  };
  if let Some(host_id) = config.host_id.or(state.store.selected_host()?)
    && state
      .private_access(Default::default())
      .await?
      .roster
      .is_some_and(|r| r.machines.iter().any(|m| m.host_id == host_id))
  {
    state.select(&host_id)?;
  }
  let app = router(state.clone(), config.web_root)?;
  eprintln!(
    "Open your hosts: {}/connect#token={}",
    state.boundary.origin, state.boundary.token
  );
  axum::serve(listener, app)
    .with_graceful_shutdown(shutdown.cancelled_owned())
    .await
    .map_err(|e| e.to_string())
}

fn router(state: ClientState, web_root: PathBuf) -> Result<Router, String> {
  let app = Router::new()
    .route("/api/local/status", get(status))
    .route(
      "/api/local/private",
      post(update_private).layer(DefaultBodyLimit::max(1024)),
    )
    .route("/api/local/select", post(select))
    .route("/api/local/disconnect", post(disconnect))
    .route("/connections/{connection_id}/api/v1/{command}", any(proxy))
    .route("/api/{*path}", any(not_found))
    .with_state(state.clone())
    .layer(DefaultBodyLimit::max(MAX_REQUEST_BODY));
  Ok(
    server::with_web_ui(app, web_root)?.layer(middleware::from_fn_with_state(
      state.boundary,
      secure_client::protect_origin,
    )),
  )
}

async fn not_found() -> Response {
  error(StatusCode::NOT_FOUND, "Unknown local client route")
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PrivateRequest {
  code: Option<String>,
  name: Option<String>,
  #[serde(default)]
  forget: bool,
}

async fn update_private(State(state): State<ClientState>, Json(request): Json<PrivateRequest>) -> Response {
  let Ok(_permit) = state.changes.try_acquire() else {
    return error(StatusCode::CONFLICT, "Another device change is in progress");
  };
  match state.private_access(request).await {
    Ok(access) => Json(access).into_response(),
    Err(message) => error(StatusCode::BAD_REQUEST, message),
  }
}

async fn status(State(state): State<ClientState>) -> Response {
  let access = match state.private_access(Default::default()).await {
    Ok(access) => access,
    Err(message) => return error(StatusCode::BAD_GATEWAY, message),
  };
  let active = match state.active.lock() {
    Ok(active) => active.as_ref().map(ActiveHost::selection),
    Err(_) => return error(StatusCode::INTERNAL_SERVER_ERROR, "Host selection is unavailable"),
  };
  Json(json!({"roster":access.roster,"selected":active,"hub_url":state.hub_url.as_str()})).into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SelectRequest {
  host_id: String,
}

async fn select(State(state): State<ClientState>, Json(request): Json<SelectRequest>) -> Response {
  let Ok(_permit) = state.changes.try_acquire() else {
    return error(StatusCode::CONFLICT, "Another device or host change is in progress");
  };
  match state.private_access(Default::default()).await {
    Ok(access)
      if access
        .roster
        .as_ref()
        .is_some_and(|r| r.machines.iter().any(|m| m.host_id == request.host_id)) => {}
    Ok(_) => return error(StatusCode::FORBIDDEN, "This machine is not available to this device"),
    Err(message) => return error(StatusCode::BAD_GATEWAY, message),
  }
  match state.select(&request.host_id) {
    Ok(selected) => Json(json!({ "selected": selected })).into_response(),
    Err(message) => error(StatusCode::BAD_REQUEST, message),
  }
}

async fn disconnect(State(state): State<ClientState>) -> Response {
  let Ok(_permit) = state.changes.try_acquire() else {
    return error(StatusCode::CONFLICT, "Another device or host change is in progress");
  };
  match state.disconnect() {
    Ok(()) => StatusCode::NO_CONTENT.into_response(),
    Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
  }
}

async fn proxy(
  State(state): State<ClientState>,
  Path((connection_id, command)): Path<(String, String)>,
  mut request: Request,
) -> Response {
  let target = match state.active.lock() {
    Ok(active) => match active.as_ref() {
      Some(active) if active.connection_id == connection_id => active.clone(),
      _ => {
        return error(
          StatusCode::CONFLICT,
          "This host connection changed. Open it again from your saved hosts",
        );
      }
    },
    Err(_) => return error(StatusCode::INTERNAL_SERVER_ERROR, "Host selection is unavailable"),
  };
  // Every browser connection addresses one immutable selection. Requests from
  // old tabs never silently follow a new host, even if they arrive after switch.
  let path = match request.uri().query() {
    Some(query) => format!("/api/v1/{command}?{query}"),
    None => format!("/api/v1/{command}"),
  };
  let Ok(uri) = path.parse::<Uri>() else {
    return error(StatusCode::BAD_REQUEST, "Invalid viewer route");
  };
  *request.uri_mut() = uri;
  secure_client::proxy_connection(
    ConnectionRequest {
      relay: target.relay,
      requests: state.requests,
      shutdown: target.cancelled,
    },
    request,
  )
  .await
}

#[cfg(test)]
mod tests {
  use super::*;
  use axum::{body::Body, http::header};
  use tower::ServiceExt;

  const HOST_A: &str = "11111111-1111-4111-8111-111111111111";
  const HOST_B: &str = "22222222-2222-4222-8222-222222222222";

  fn state(directory: &std::path::Path, hub_url: Url) -> ClientState {
    let store = Arc::new(ClientStore::load_or_create(directory, &hub_url).unwrap());
    let identity = Arc::new(NoiseIdentity::load(&store.identity_file()).unwrap());
    ClientState {
      remote: tokn_hub_remote::RemoteManager::new(directory.to_owned()),
      hub_url,
      insecure_loopback: true,
      store,
      identity,
      boundary: LocalBoundary {
        authority: "127.0.0.1:5555".into(),
        origin: "http://127.0.0.1:5555".into(),
        token: "local-token".into(),
      },
      active: Arc::new(Mutex::new(None)),
      requests: Arc::new(Semaphore::new(4)),
      changes: Arc::new(Semaphore::new(1)),
      shutdown: CancellationToken::new(),
    }
  }

  fn local_request(path: &str, host: &str, origin: Option<&str>, token: Option<&str>) -> Request {
    let mut request = Request::builder()
      .method("POST")
      .uri(path)
      .header(header::HOST, host)
      .header(header::CONTENT_TYPE, "application/json");
    if let Some(origin) = origin {
      request = request.header(header::ORIGIN, origin);
    }
    if let Some(token) = token {
      request = request.header(header::AUTHORIZATION, token);
    }
    request
      .body(Body::from(
        r#"{"host_id":"11111111-1111-4111-8111-111111111111","code":"123456"}"#,
      ))
      .unwrap()
  }

  #[tokio::test]
  async fn device_mutations_require_exact_local_origin_host_and_bearer() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("index.html"), "local viewer").unwrap();
    let state = state(directory.path(), Url::parse("http://127.0.0.1:9").unwrap());
    let app = router(state, directory.path().into()).unwrap();
    for (host, origin, token, expected) in [
      (
        "attacker.example",
        None,
        Some("Bearer local-token"),
        StatusCode::FORBIDDEN,
      ),
      (
        "127.0.0.1:5555",
        Some("https://attacker.example"),
        Some("Bearer local-token"),
        StatusCode::FORBIDDEN,
      ),
      (
        "127.0.0.1:5555",
        Some("null"),
        Some("Bearer local-token"),
        StatusCode::FORBIDDEN,
      ),
      ("127.0.0.1:5555", None, None, StatusCode::UNAUTHORIZED),
      ("127.0.0.1:5555", None, Some("Bearer wrong"), StatusCode::UNAUTHORIZED),
    ] {
      let response = app
        .clone()
        .oneshot(local_request("/api/local/private", host, origin, token))
        .await
        .unwrap();
      assert_eq!(response.status(), expected);
    }
    let response = app
      .oneshot(local_request(
        "/connections/stale/api/v1/health",
        "127.0.0.1:5555",
        None,
        None,
      ))
      .await
      .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
  }

  #[tokio::test]
  async fn switching_cancels_previous_streams_and_old_routes_cannot_follow_the_new_host() {
    let directory = tempfile::tempdir().unwrap();
    let state = state(directory.path(), Url::parse("http://127.0.0.1:9").unwrap());
    let hosts = [HOST_A, HOST_B].map(|id| SavedHost {
      host_id: id.into(),
      host_public_key: NoiseIdentity::generate().unwrap().public_key(),
    });
    let origin = crate::onboarding::canonical_hub(&state.hub_url).unwrap();
    crate::onboarding::save_configuration(
      &directory.path().join("client-hosts.json"),
      &json!({"version":1,"client_id":uuid::Uuid::new_v4(),"hubs": {origin: {
        "hosts":hosts,"private_token":NoiseIdentity::generate().unwrap().public_key(),"selected_host":null,
      }}}),
    )
    .unwrap();
    let first = state.select(HOST_A).unwrap();
    let cancellation = state.active.lock().unwrap().as_ref().unwrap().cancelled.clone();
    let second = state.select(HOST_B).unwrap();
    assert!(cancellation.is_cancelled());
    assert_ne!(first.connection_id, second.connection_id);
    let response = proxy(
      State(state.clone()),
      Path((first.connection_id, "health".into())),
      Request::new(Body::empty()),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(state.store.selected_host().unwrap().as_deref(), Some(HOST_B));
    let cancellation = state.active.lock().unwrap().as_ref().unwrap().cancelled.clone();
    state.disconnect().unwrap();
    assert!(cancellation.is_cancelled());
  }
}
