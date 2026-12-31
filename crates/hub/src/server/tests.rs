use super::*;
use crate::auth::test_support::{login_for_test, post_json};
use axum::body::{Body, to_bytes};
use std::time::Duration;
use tokio::task::JoinHandle;
use tower::ServiceExt;

const ORIGIN: &str = "http://localhost:5559";

mod presence;
mod private;
fn state(directory: &std::path::Path) -> HubState {
  HubState::new(Store::open(directory.join("hub.sqlite")).unwrap(), ORIGIN).unwrap()
}

async fn get(app: Router, path: &str, token: Option<&str>) -> Response {
  let mut request = Request::builder().uri(path);
  if let Some(token) = token {
    request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
  }
  app.oneshot(request.body(Body::empty()).unwrap()).await.unwrap()
}

async fn json_body(response: Response) -> Value {
  serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await.unwrap()).unwrap()
}

async fn listen(app: Router) -> (String, JoinHandle<()>) {
  let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
  let origin = format!("http://{}", listener.local_addr().unwrap());
  let task = tokio::spawn(async move {
    axum::serve(listener, app).await.unwrap();
  });
  (origin, task)
}

async fn wait_until(mut ready: impl FnMut() -> bool) {
  tokio::time::timeout(Duration::from_secs(5), async {
    while !ready() {
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
  })
  .await
  .expect("condition did not become ready");
}

#[tokio::test]
async fn unauthenticated_routes_and_unknown_api_paths_never_serve_the_spa() {
  let directory = tempfile::tempdir().unwrap();
  let state = state(directory.path());
  let web = directory.path().join("web");
  std::fs::create_dir(&web).unwrap();
  std::fs::write(web.join("index.html"), "<main>Hub</main>").unwrap();
  let app = with_web_ui(router(state), web).unwrap();
  for path in ["/hub/v1/hosts", "/hub/v1/private/devices"] {
    assert_eq!(
      get(app.clone(), path, None).await.status(),
      StatusCode::UNAUTHORIZED,
      "{path}"
    );
  }
  for path in [
    "/hub/v1/typo",
    "/passkey",
    "/account",
    "/hub/v1/account/capabilities",
    "/hub/v1/discovery/namespace/digest",
    "/hub/v1/enrollments",
    "/hub/v1/namespaces",
    "/hosts/example/api/v1/health",
    "/hosts/example/typo",
    "/api/v1/health",
    "/hub/",
    "/hosts/",
    "/hosts//bad",
    "/api/",
  ] {
    assert_eq!(
      get(app.clone(), path, None).await.status(),
      StatusCode::NOT_FOUND,
      "{path}"
    );
  }
  let page = get(app.clone(), "/", None).await;
  assert_eq!(page.status(), StatusCode::OK);
  assert_eq!(page.headers()[header::X_FRAME_OPTIONS], "DENY");
  assert_eq!(page.headers()[header::REFERRER_POLICY], "no-referrer");
  let status = get(app, "/hub/v1/auth/status", None).await;
  assert_eq!(status.headers()[header::CACHE_CONTROL], "no-store");
  assert_eq!(
    json_body(status).await,
    json!({"configured": false, "authenticated": false})
  );
}

#[tokio::test]
async fn hub_pages_never_expose_the_referrer() {
  let directory = tempfile::tempdir().unwrap();
  let web = directory.path().join("web");
  std::fs::create_dir(&web).unwrap();
  std::fs::write(web.join("index.html"), "<main>Hub</main>").unwrap();
  let app = with_web_ui(router(state(directory.path())), web).unwrap();
  for (path, policy) in [
    ("/", "no-referrer"),
    ("/admin", "no-referrer"),
    ("/connect", "no-referrer"),
    ("/hub/v1/auth/status", "no-referrer"),
  ] {
    let response = get(app.clone(), path, None).await;
    assert_eq!(response.status(), StatusCode::OK, "{path}");
    assert_eq!(response.headers()[header::REFERRER_POLICY], policy, "{path}");
  }
}

#[tokio::test]
async fn browser_secure_channels_require_the_exact_ui_origin_and_connectors_remain_native_only() {
  use tokio_tungstenite::{
    connect_async,
    tungstenite::{Error, client::IntoClientRequest},
  };
  let directory = tempfile::tempdir().unwrap();
  let (hub_url, task) = listen(router(state(directory.path()))).await;
  let websocket_origin = hub_url.replacen("http://", "ws://", 1);
  let cases = [
    ("/hub/v1/secure/offline", None, StatusCode::BAD_GATEWAY),
    ("/hub/v1/secure/offline", Some(ORIGIN), StatusCode::BAD_GATEWAY),
    (
      "/hub/v1/secure/offline",
      Some("http://localhost:5560"),
      StatusCode::FORBIDDEN,
    ),
    (
      "/hub/v1/secure/offline",
      Some("https://untrusted.example"),
      StatusCode::FORBIDDEN,
    ),
    ("/hub/v1/secure/offline", Some("null"), StatusCode::FORBIDDEN),
    ("/hub/v1/tunnel", Some(ORIGIN), StatusCode::FORBIDDEN),
  ];
  for (path, origin, status) in cases {
    let mut request = format!("{websocket_origin}{path}").into_client_request().unwrap();
    if let Some(origin) = origin {
      request.headers_mut().insert(header::ORIGIN, origin.parse().unwrap());
    }
    let Err(Error::Http(response)) = connect_async(request).await else {
      panic!("Expected boundary rejection for {path} from {origin:?}");
    };
    assert_eq!(response.status(), status, "{path}, {origin:?}");
  }
  task.abort();
}
