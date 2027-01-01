use super::*;
use crate::{
  connector,
  host_setup::{HostOptions, prepare_host},
  private_host,
  secure::NoiseIdentity,
  secure_client::unix_time,
  store::{PrivateInvitation, PrivateKind},
};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tokn_hub_client_core::private::DeviceRequest;
use tokn_hub_remote::RemoteManager;

const BROWSER: &str = "/hub/v1/private/browser";
const NATIVE: &str = "/hub/v1/private/native";
const INVITES: &str = "/hub/v1/private/invitations";
const TRUST_BROWSER: &str = "/hub/v1/private/owner-browser";
const VIEWER_START: &str = "/hub/v1/private/passkey/start";
const VIEWER_FINISH: &str = "/hub/v1/private/passkey/finish";
const HTTPS: &str = "https://hub.example";

fn key() -> String {
  NoiseIdentity::generate().unwrap().public_key()
}

async fn invite(app: &Router, owner: &str, purpose: &str) -> String {
  let (status, reply) = post_json(app.clone(), INVITES, None, Some(owner), json!({"purpose":purpose})).await;
  assert_eq!(status, StatusCode::OK);
  assert!(reply["expires_at"].as_u64().unwrap() > unix_time().unwrap());
  reply["code"].as_str().unwrap().to_owned()
}

#[test]
fn a_fresh_database_uses_owner_enrollment_and_rejects_a_retired_installation() {
  let dir = tempfile::tempdir().unwrap();
  let path = dir.path().join("hub.sqlite");
  let initial = Store::open(&path).unwrap();
  let owner_id = initial.owner_id().unwrap();
  drop(initial);
  let store = Store::open(&path).unwrap();
  assert_eq!(store.owner_id().unwrap(), owner_id);
  assert!(store.host_catalog().unwrap().is_empty());
  let shared_path = dir.path().join("shared.sqlite");
  let old = rusqlite::Connection::open(&shared_path).unwrap();
  old
    .execute_batch(
      "CREATE TABLE metadata(key TEXT PRIMARY KEY, value TEXT NOT NULL);
    CREATE TABLE hub_accounts(username TEXT); INSERT INTO hub_accounts VALUES('old-user');",
    )
    .unwrap();
  assert!(Store::open(&shared_path).err().unwrap().contains("retired shared Hub"));
  assert_eq!(
    old
      .query_row("SELECT COUNT(*) FROM metadata", [], |row| row.get::<_, u32>(0))
      .unwrap(),
    0
  );
  assert_eq!(
    old
      .query_row("SELECT username FROM hub_accounts", [], |row| row.get::<_, String>(0))
      .unwrap(),
    "old-user"
  );
  assert!(old.prepare("SELECT * FROM private_machines").is_err());
}

#[test]
fn stale_pairing_forms_preserve_the_existing_device_and_its_replacement_code() {
  let dir = tempfile::tempdir().unwrap();
  let store = Store::open(dir.path().join("hub.sqlite")).unwrap();
  let now = 100;
  let mut request = DeviceRequest {
    public_key: key(),
    code: Some(store.create_invitation(PrivateInvitation::Viewer, now).unwrap().0),
    name: Some("First browser".into()),
  };
  let first = store.private_access(PrivateKind::Browser, None, &request, now).unwrap();
  let token = first.token.unwrap();
  request.name = Some("Second browser".into());
  request.code = Some(store.create_invitation(PrivateInvitation::Viewer, now).unwrap().0);
  request.public_key = key();
  let stale = store.private_access(PrivateKind::Browser, Some(&token), &request, now);
  assert!(matches!(stale, Err(e) if e == crate::store::ALREADY_PAIRED));
  let second = store.private_access(PrivateKind::Browser, None, &request, now).unwrap();
  assert_eq!(store.private_devices(now).unwrap().len(), 2);
  store.revoke_device(&second.roster.device_id).unwrap();

  // A revoked key no longer occupies a grant. Another browser can still
  // authorize its own new tab, and its cookie expires at the original cutoff.
  request.code = None;
  request.name = None;
  let tab = store
    .private_access(PrivateKind::Browser, Some(&token), &request, now + 1)
    .unwrap();
  assert_eq!(tab.roster.device_id, first.roster.device_id);
  let expires = now + crate::store::BROWSER_SECONDS;
  assert!(
    store
      .private_access(PrivateKind::Browser, Some(&token), &request, expires - 1)
      .is_ok()
  );
  assert!(
    store
      .private_access(PrivateKind::Browser, Some(&token), &request, expires)
      .is_err()
  );
  assert!(store.private_devices(expires).unwrap().is_empty());
}

#[test]
fn codes_are_single_use_scoped_and_expire_and_native_tokens_cannot_add_keys() {
  let dir = tempfile::tempdir().unwrap();
  let store = Store::open(dir.path().join("hub.sqlite")).unwrap();
  let (code, expires) = store.create_invitation(PrivateInvitation::Host, 17).unwrap();
  let mut req = DeviceRequest {
    public_key: key(),
    code: Some(code),
    name: Some("Laptop".into()),
  };
  assert!(store.private_access(PrivateKind::Native, None, &req, 18).is_err());
  req.code = Some(store.create_invitation(PrivateInvitation::Viewer, 17).unwrap().0);
  assert!(store.private_access(PrivateKind::Native, None, &req, expires).is_err());
  req.code = Some(store.create_invitation(PrivateInvitation::Viewer, expires).unwrap().0);
  let approved = store.private_access(PrivateKind::Native, None, &req, expires).unwrap();
  let token = approved.token.unwrap();
  assert!(store.private_access(PrivateKind::Browser, None, &req, expires).is_err());
  req.code = None;
  assert!(
    store
      .private_access(PrivateKind::Native, Some(&token), &req, expires)
      .is_ok()
  );
  assert!(
    store
      .private_access(PrivateKind::Browser, Some(&token), &req, expires)
      .is_err()
  );
  req.public_key = key();
  assert!(
    store
      .private_access(PrivateKind::Native, Some(&token), &req, expires)
      .is_err()
  );
  store.revoke_device(&approved.roster.device_id).unwrap();
  assert!(store.private_devices(expires).unwrap().is_empty());
}

async fn browser(app: &Router, path: &str, cookie: Option<&str>, body: Value) -> Response {
  browser_request(app, path, cookie, None, body).await
}

async fn browser_request(app: &Router, path: &str, cookie: Option<&str>, owner: Option<&str>, body: Value) -> Response {
  let mut request = Request::builder()
    .method("POST")
    .uri(path)
    .header(header::ORIGIN, HTTPS)
    .header(header::CONTENT_TYPE, "application/json");
  if let Some(owner) = owner {
    request = request.header(header::AUTHORIZATION, format!("Bearer {owner}"));
  }
  if let Some(value) = cookie {
    request = request.header(header::COOKIE, value);
  }
  app
    .clone()
    .oneshot(request.body(Body::from(body.to_string())).unwrap())
    .await
    .unwrap()
}

#[tokio::test]
async fn administrator_trusts_the_current_browser_without_invites_or_duplicate_devices() {
  let dir = tempfile::tempdir().unwrap();
  let state = HubState::new(Store::open(dir.path().join("hub.sqlite")).unwrap(), HTTPS).unwrap();
  let app = router(state.clone());
  assert_eq!(
    browser(&app, TRUST_BROWSER, None, json!({})).await.status(),
    StatusCode::UNAUTHORIZED
  );
  let owner = login_for_test(app.clone(), &state.auth).await;
  for origin in [None, Some("https://other.example")] {
    assert_eq!(
      post_json(app.clone(), TRUST_BROWSER, origin, Some(&owner), json!({}))
        .await
        .0,
      StatusCode::FORBIDDEN
    );
  }
  let response = browser_request(&app, TRUST_BROWSER, None, Some(&owner), json!({})).await;
  assert_eq!(response.status(), StatusCode::OK);
  let header = response.headers()[header::SET_COOKIE].to_str().unwrap();
  assert!(header.starts_with("__Host-tokn-device=") && header.contains("HttpOnly") && header.contains("Secure"));
  let cookie = header.split(';').next().unwrap().to_owned();
  let body = json_body(response).await;
  assert_eq!(body.as_object().unwrap().len(), 1);
  let id = body["device_id"].as_str().unwrap();
  let second = browser_request(&app, TRUST_BROWSER, Some(&cookie), Some(&owner), json!({})).await;
  assert!(second.headers().get(header::SET_COOKIE).is_none());
  assert_eq!(json_body(second).await, body);
  assert_eq!(
    state
      .store
      .private_devices(crate::private::now().unwrap())
      .unwrap()
      .len(),
    1
  );
  let access = browser(&app, BROWSER, Some(&cookie), json!({"public_key":key()})).await;
  assert_eq!(json_body(access).await["device_id"], id);
  state.store.revoke_device(id).unwrap();
  assert_eq!(
    browser(&app, BROWSER, Some(&cookie), json!({"public_key":key()}))
      .await
      .status(),
    StatusCode::UNAUTHORIZED
  );
}

#[tokio::test]
async fn owner_passkey_can_open_machines_without_an_admin_session_and_challenges_are_scoped() {
  use webauthn_authenticator_rs::{WebauthnAuthenticator, softpasskey::SoftPasskey};
  let dir = tempfile::tempdir().unwrap();
  let state = HubState::new(Store::open(dir.path().join("hub.sqlite")).unwrap(), HTTPS).unwrap();
  let app = router(state.clone());
  let mut auth = WebauthnAuthenticator::new(SoftPasskey::new(true));
  let owner = crate::auth::test_support::register_for_test(app.clone(), &state.auth, &mut auth).await;
  let logout = browser_request(&app, "/hub/v1/auth/logout", None, Some(&owner), json!({})).await;
  assert_eq!(logout.status(), StatusCode::NO_CONTENT);
  for (start_path, finish_path, expected) in [
    (VIEWER_START, "/hub/v1/auth/login/finish", StatusCode::UNAUTHORIZED),
    ("/hub/v1/auth/login/start", VIEWER_FINISH, StatusCode::UNAUTHORIZED),
    (VIEWER_START, VIEWER_FINISH, StatusCode::OK),
  ] {
    let start = json_body(browser(&app, start_path, None, json!({})).await).await;
    let proof = auth
      .do_authentication(
        url::Url::parse(HTTPS).unwrap(),
        serde_json::from_value(start["options"].clone()).unwrap(),
      )
      .unwrap();
    let body = json!({"ceremony_id":start["ceremony_id"],"credential":proof});
    let finish = browser(&app, finish_path, None, body.clone()).await;
    assert_eq!(finish.status(), expected);
    if expected != StatusCode::OK {
      assert!(finish.headers().get(header::SET_COOKIE).is_none());
      continue;
    }
    let cookie = finish.headers()[header::SET_COOKIE]
      .to_str()
      .unwrap()
      .split(';')
      .next()
      .unwrap()
      .to_owned();
    assert_eq!(finish.headers()[header::CACHE_CONTROL], "no-store");
    let trusted = json_body(finish).await;
    assert!(trusted.get("access_token").is_none());
    let roster = json_body(browser(&app, BROWSER, Some(&cookie), json!({"public_key":key()})).await).await;
    assert_eq!(roster["device_id"], trusted["device_id"]);
    assert_eq!(roster["device_name"], "Owner’s browser");
    assert_eq!(
      browser(&app, VIEWER_FINISH, None, body).await.status(),
      StatusCode::BAD_REQUEST
    );
  }
}

#[tokio::test]
async fn operator_code_requires_the_existing_private_database_and_cannot_authorize_a_viewer() {
  let dir = tempfile::tempdir().unwrap();
  let path = dir.path().join("hub.sqlite");
  assert!(Store::local_host_code(&path).is_err());
  assert!(!path.exists());
  let store = Store::open(&path).unwrap();
  assert!(Store::local_host_code(&path).is_err());
  let state = HubState::new(store, HTTPS).unwrap();
  assert!(Store::local_host_code(&path).is_err());
  let app = router(state.clone());
  login_for_test(app.clone(), &state.auth).await;
  let code = Store::local_host_code(&path).unwrap();
  let request = json!({"name":"Viewer","public_key":key(),"code":code.as_str()});
  assert_eq!(
    browser(&app, BROWSER, None, request).await.status(),
    StatusCode::FORBIDDEN
  );
  #[cfg(unix)]
  {
    let link = dir.path().join("link.sqlite");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    assert!(Store::local_host_code(&link).is_err());
  }
}

#[tokio::test]
async fn browser_pairing_is_origin_checked_and_never_exposes_the_credential() {
  let dir = tempfile::tempdir().unwrap();
  let state = HubState::new(
    Store::open(dir.path().join("hub.sqlite")).unwrap(),
    "https://hub.example",
  )
  .unwrap();
  let app = router(state.clone());
  for path in [
    "/hub/v1/account/machines",
    "/hub/v1/account/me",
    "/hub/v1/resolve/private/desktop",
  ] {
    assert_eq!(get(app.clone(), path, None).await.status(), StatusCode::NOT_FOUND);
  }
  assert_eq!(
    post_json(app.clone(), INVITES, None, None, json!({"purpose":"viewer"}))
      .await
      .0,
    StatusCode::UNAUTHORIZED
  );
  let owner = login_for_test(app.clone(), &state.auth).await;
  let code = invite(&app, &owner, "viewer").await;
  let request = json!({"code":code,"public_key":key(),"name":"Browser"});
  for origin in [None, Some("https://other.example")] {
    assert_eq!(
      post_json(app.clone(), BROWSER, origin, None, request.clone()).await.0,
      StatusCode::FORBIDDEN
    );
  }
  assert_eq!(
    browser(&app, NATIVE, None, request.clone()).await.status(),
    StatusCode::FORBIDDEN
  );
  let response = browser(&app, BROWSER, None, request.clone()).await;
  assert_eq!(response.status(), StatusCode::OK);
  assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
  let header = response.headers()[header::SET_COOKIE].to_str().unwrap();
  for part in ["__Host-", "Secure", "HttpOnly", "Path=/", "SameSite=Strict"] {
    assert!(header.contains(part));
  }
  let cookie = header.split(';').next().unwrap().to_owned();
  let roster = json_body(response).await;
  assert!(roster.get("token").is_none());
  assert_eq!(roster["device_name"], "Browser");
  assert_eq!(
    browser(&app, BROWSER, None, request).await.status(),
    StatusCode::FORBIDDEN
  );
  let next = browser(&app, BROWSER, Some(&cookie), json!({"public_key":key()})).await;
  assert_eq!(json_body(next).await["device_id"], roster["device_id"]);
  let token = cookie.split_once('=').unwrap().1;
  assert_eq!(
    get(app.clone(), "/hub/v1/private/devices", Some(token)).await.status(),
    StatusCode::UNAUTHORIZED
  );
  assert_eq!(
    post_json(app.clone(), NATIVE, None, Some(token), json!({"public_key":key()}))
      .await
      .0,
    StatusCode::UNAUTHORIZED
  );
  let forget = browser(&app, "/hub/v1/private/browser/forget", Some(&cookie), json!({})).await;
  assert_eq!(forget.status(), StatusCode::NO_CONTENT);
  assert!(
    forget.headers()[header::SET_COOKIE]
      .to_str()
      .unwrap()
      .contains("Max-Age=0")
  );
  assert_eq!(
    browser(&app, BROWSER, Some(&cookie), json!({"public_key":key()}))
      .await
      .status(),
    StatusCode::UNAUTHORIZED
  );
  assert!(
    state
      .store
      .private_devices(crate::private::now().unwrap())
      .unwrap()
      .is_empty()
  );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn one_approval_works_for_current_and_future_hosts_and_revokes_open_streams() {
  use axum::response::sse::{Event, Sse};
  use futures_util::StreamExt;
  use tokn_hub_remote::PinnedRelay;

  let dir = tempfile::tempdir().unwrap();
  let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
  let origin = format!("http://localhost:{}", listener.local_addr().unwrap().port());
  let state = HubState::new(Store::open(dir.path().join("hub.sqlite")).unwrap(), &origin).unwrap();
  let app = router(state.clone());
  let owner = login_for_test(app.clone(), &state.auth).await;
  let server = app.clone();
  let hub = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });

  let response = || async { Json(json!({"ok":true})) };
  let viewer = Router::new()
    .route(
      "/api/v1/health",
      axum::routing::get(|| async { Json(json!({"version":protocol::VIEWER_API_VERSION})) }),
    )
    .route("/api/v1/list_sessions", post(response))
    .route("/api/v1/submit_session_input", post(response))
    .route("/api/v1/list_rpc_runtimes", post(response))
    .route(
      "/api/v1/events",
      axum::routing::get(|| async {
        Sse::new(
          futures_util::stream::iter([Ok::<_, std::convert::Infallible>(
            Event::default().event("ready").data("{}"),
          )])
          .chain(futures_util::stream::pending()),
        )
      }),
    );
  let (local, viewer) = listen(viewer).await;
  let stop = CancellationToken::new();
  let client_dir = dir.path().join("client");
  let client = RemoteManager::new(client_dir.clone());
  let access = client.private_access(&origin, None, None, false).await.unwrap();
  assert!(access.roster.is_none());
  let mut tasks = Vec::new();
  let mut connections = Vec::new();
  let mut hosts = Vec::new();
  let mut device = None;

  for (index, name) in ["studio", "laptop"].into_iter().enumerate() {
    let path = dir.path().join(name);
    let config = prepare_host(HostOptions {
      hub: Some(origin.parse().unwrap()),
      name: Some(name.into()),
      viewer_url: Some(local.parse().unwrap()),
      state_dir: path.clone(),
      viewer_token: None,
      allow_control: Some(index == 1),
      insecure_loopback: true,
      ice_servers: None,
    })
    .unwrap()
    .config;
    let id = config.host.host_id.clone();
    let code = if index == 0 {
      invite(&app, &owner, "host").await
    } else {
      Store::local_host_code(&dir.path().join("hub.sqlite"))
        .unwrap()
        .to_string()
    };
    let address = private_host::enroll(&config, name, &code).await.unwrap();
    assert_eq!(address, format!("private:{name}"));
    assert!(private_host::enroll(&config, name, &code).await.is_err());
    assert_eq!(
      private_host::saved_address(&path, &origin, &id).unwrap().as_deref(),
      Some(address.as_str())
    );
    tasks.push(tokio::spawn(connector::run(config.clone(), stop.child_token())));
    wait_until(|| state.tunnels.online(&id)).await;
    let access = if index == 0 {
      let code = invite(&app, &owner, "viewer").await;
      client
        .private_access(&origin, Some(code), Some("My Viewer".into()), false)
        .await
    } else {
      // Reopen the persisted bundle. No code or account is needed on a new host.
      RemoteManager::new(client_dir.clone())
        .private_access(&origin, None, None, false)
        .await
    }
    .unwrap();
    let roster = access.roster.unwrap();
    assert_eq!(roster.machines.len(), index + 1);
    assert_eq!(device.get_or_insert(roster.device_id.clone()), &roster.device_id);
    let machine = roster.machines.iter().find(|m| m.host_id == id).unwrap();
    let info = client
      .open(&origin, &id, Some(&machine.host_public_key), Arc::new(|_, _| {}))
      .await
      .unwrap();
    let connection = &info.connection_id;
    assert_eq!(
      client.request(connection, "list_sessions", json!({})).await.unwrap()["ok"],
      true
    );
    let input = client.request(connection, "submit_session_input", json!({})).await;
    assert_eq!(input.is_ok(), index == 1);
    assert!(
      client
        .request(connection, "list_rpc_runtimes", json!({}))
        .await
        .is_err()
    );
    crate::onboarding::set_runtime_management_enabled(&config.host.state_file, true).unwrap();
    assert_eq!(
      client.request(connection, "list_rpc_runtimes", json!({})).await.is_ok(),
      index == 1
    );
    connections.push(info);
    hosts.push(config);
  }

  let endpoint = format!(
    "{}/hub/v1/secure/{}",
    origin.replacen("http:", "ws:", 1),
    connections[0].host_id
  );
  let relay = |identity| {
    PinnedRelay::new(
      endpoint.parse().unwrap(),
      Arc::new(identity),
      connections[0].host_public_key.clone(),
      stop.child_token(),
    )
  };
  let unpaired = relay(NoiseIdentity::generate().unwrap());
  assert!(unpaired.request("GET", "/api/v1/health", &[]).await.is_err());
  let trusted = relay(NoiseIdentity::load(&client_dir.join("client-noise.key")).unwrap());
  let mut stream = trusted.request("GET", "/api/v1/events", &[]).await.unwrap();
  assert!(stream.next().await.unwrap().is_some());
  stream.acknowledge().await.unwrap();
  let request = Request::builder()
    .method("DELETE")
    .uri(format!("/hub/v1/private/devices/{}", device.unwrap()))
    .header(header::AUTHORIZATION, format!("Bearer {owner}"))
    .body(Body::empty())
    .unwrap();
  assert_eq!(
    app.clone().oneshot(request).await.unwrap().status(),
    StatusCode::NO_CONTENT
  );
  let terminal = tokio::time::timeout(Duration::from_secs(5), stream.next())
    .await
    .expect("revocation left the stream open");
  assert!(!matches!(terminal, Ok(Some(_))));
  for connection in &connections {
    assert!(
      client
        .request(&connection.connection_id, "list_sessions", json!({}))
        .await
        .is_err()
    );
  }
  assert!(
    client
      .private_access(&origin, None, None, false)
      .await
      .unwrap()
      .roster
      .is_none()
  );
  assert!(
    state
      .store
      .private_devices(crate::private::now().unwrap())
      .unwrap()
      .is_empty()
  );
  state.tunnels.revoke(&hosts[0].host.host_id).unwrap();
  assert!(!state.tunnels.online(&hosts[0].host.host_id));
  let code = invite(&app, &owner, "viewer").await;
  let again = client
    .private_access(&origin, Some(code), Some("Viewer".into()), false)
    .await
    .unwrap()
    .roster
    .unwrap();
  assert_eq!(again.machines.len(), 1);
  assert_eq!(again.machines[0].host_id, hosts[1].host.host_id);
  assert!(
    client
      .private_access(&origin, None, None, true)
      .await
      .unwrap()
      .roster
      .is_none()
  );
  assert!(
    state
      .store
      .private_devices(crate::private::now().unwrap())
      .unwrap()
      .is_empty()
  );
  stop.cancel();
  client.close_all().await;
  for task in tasks {
    task.await.unwrap().unwrap();
  }
  hub.abort();
  viewer.abort();
}
