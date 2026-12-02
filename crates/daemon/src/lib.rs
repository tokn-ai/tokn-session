//! Per-user local host. The owning process holds the endpoint and runtime leases
//! across client disconnects and releases them after native shutdown completes.
mod client;
pub mod review;
#[cfg(windows)]
mod windows;

pub use client::{DaemonClient, HostedClient, discover, discover_in, ensure, stop};
pub use tokn_session_relay::stdio::run_if_requested as run_relay_child_if_requested;

use axum::{Router, extract::Path, http::StatusCode, routing::get};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use rand::{RngCore, rngs::OsRng};
use sha2::Sha256;
use std::net::Ipv4Addr;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tokn_session_storage::{SessionPaths, runtime_control::RuntimeControlOwner};
use tokn_viewer_core::{ViewerService, relay_settings, runtime::ViewerRuntime};

fn random_secret() -> Result<String, String> {
  let mut secret = [0; 32];
  OsRng.try_fill_bytes(&mut secret).map_err(|error| error.to_string())?;
  Ok(URL_SAFE_NO_PAD.encode(secret))
}

// The client can encounter a stale registration whose port has been reused.
// Prove server identity before sending the bearer or any request content.
fn readiness_proof(token: &str, challenge: &str) -> String {
  let mut mac = Hmac::<Sha256>::new_from_slice(token.as_bytes()).expect("HMAC accepts keys of every length");
  mac.update(b"tokn-session-daemon/ready/v1:");
  mac.update(challenge.as_bytes());
  URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
}

fn readiness_router(token: String) -> Router {
  Router::new().route(
    "/daemon/ready/{challenge}",
    get(move |Path(challenge): Path<String>| {
      let token = token.clone();
      async move {
        if challenge.len() != 43
          || !challenge
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
          return Err(StatusCode::BAD_REQUEST);
        }
        Ok(readiness_proof(&token, &challenge))
      }
    }),
  )
}

async fn listener() -> Result<(TcpListener, u16), String> {
  let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
    .await
    .map_err(|error| error.to_string())?;
  let port = listener.local_addr().map_err(|error| error.to_string())?.port();
  Ok((listener, port))
}

/// CLI daemon entry. The native reviewer resolves the installed Desktop executable.
pub async fn serve() -> Result<(), String> {
  serve_inner(false).await
}

/// Desktop binaries also serve the daemon subcommand in portable installations.
pub async fn serve_from_desktop() -> Result<(), String> {
  serve_inner(true).await
}

async fn serve_inner(desktop_binary: bool) -> Result<(), String> {
  let paths = SessionPaths::discover()?;
  let owner = RuntimeControlOwner::acquire(&paths)?;
  let (private_listener, private_port) = listener().await?;
  let (hosted_listener, hosted_port) = listener().await?;
  let token = random_secret()?;
  let hosted_token = random_secret()?;
  let (service, settings) = tokio::task::spawn_blocking(move || {
    let service = ViewerService::native_daemon(paths.index_path(), review::reviewer(&paths, desktop_binary))?;
    let settings = relay_settings::native_path(&paths).and_then(|path| relay_settings::load(&path));
    Ok::<_, String>((service, settings))
  })
  .await
  .map_err(|error| error.to_string())??;
  let registration = owner.publish(private_port, token.clone())?;
  if let Err(error) = settings.and_then(|settings| service.relay.configure(settings)) {
    service.relay.configuration_failed(error);
  }
  let shutdown = CancellationToken::new();
  let workers = ViewerRuntime::start(service.clone());
  let private_api = tokn_viewer_api::daemon::router(
    service.clone(),
    workers.events.clone(),
    token.clone(),
    shutdown.clone(),
    tokn_viewer_api::daemon::HostedEndpoint {
      port: hosted_port,
      token: hosted_token.clone(),
    },
  )
  .merge(readiness_router(token.clone()));
  let hosted_api = tokn_viewer_api::router(
    service.clone(),
    workers.events.clone(),
    Some(hosted_token.clone()),
    Vec::new(),
    shutdown.clone(),
  )
  .merge(readiness_router(hosted_token));
  let signal = tokio::spawn(shutdown_on_signal(shutdown.clone()));
  let result = tokio::try_join!(
    listen(private_listener, private_api, shutdown.clone()),
    listen(hosted_listener, hosted_api, shutdown.clone()),
  );
  signal.abort();
  shutdown.cancel();
  drop(workers);
  service.shutdown_managed_sessions().await;
  service.relay.shutdown().await;
  drop(registration);
  result.map(|_| ())
}

async fn listen(listener: TcpListener, router: Router, shutdown: CancellationToken) -> Result<(), String> {
  use std::{future::IntoFuture, time::Duration};

  let server = axum::serve(listener, router)
    .with_graceful_shutdown(shutdown.clone().cancelled_owned())
    .into_future();
  tokio::pin!(server);
  tokio::select! {
    result = &mut server => result.map_err(|error| error.to_string()),
    _ = shutdown.cancelled() => {
      // An idle TCP peer or a half-uploaded HTTP body cannot hold up native cleanup.
      match tokio::time::timeout(Duration::from_secs(5), server).await {
        Ok(result) => result.map_err(|error| error.to_string()),
        Err(_) => Ok(()),
      }
    }
  }
}

async fn shutdown_on_signal(shutdown: CancellationToken) {
  let ctrl_c = tokio::signal::ctrl_c();
  #[cfg(unix)]
  let signal = async {
    use tokio::signal::unix::{SignalKind, signal};
    match signal(SignalKind::terminate()) {
      Ok(mut term) => tokio::select! {
        result = ctrl_c => result,
        received = term.recv() => received.ok_or_else(|| std::io::Error::other("Termination signal stream closed")),
      },
      Err(_) => ctrl_c.await,
    }
  };
  #[cfg(not(unix))]
  let signal = ctrl_c;

  // A detached Windows daemon may have no console. Failed signal registration
  // leaves the authenticated stop command available for the daemon's lifetime.
  if signal.await.is_ok() {
    shutdown.cancel();
  }
}
