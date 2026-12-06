//! Per-user local host. The owning process holds the endpoint and runtime leases
//! across client disconnects and releases them after native shutdown completes.
mod client;
mod events;
pub mod review;
#[cfg(windows)]
mod windows;

pub use client::{
  DaemonClient, DaemonError, HostedClient, configure_background_process, discover, discover_in, ensure,
  ensure_with_executable, stop,
};
pub use events::{DaemonEvent, DaemonEvents};
pub use tokn_session_relay::stdio::run_if_requested as run_relay_child_if_requested;
pub use tokn_viewer_api::SDK_PROTOCOL_VERSION;

use axum::{Router, extract::Path, http::StatusCode, routing::get};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use rand::{RngCore, rngs::OsRng};
use sha2::Sha256;
use std::net::Ipv4Addr;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tokn_session_storage::{SessionPaths, runtime_control::RuntimeControlOwner};
use tokn_viewer_api::{HostedEndpoint, ViewerAccess, ViewerApi, ssh_host::PrivateViewerHost};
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
  let mut ssh = PrivateViewerHost::bind(&paths).await?;
  #[cfg(unix)]
  if ssh.is_none() {
    return Err("The default viewer workspace is already served by another process. Stop that supervisor before starting the daemon.".into());
  }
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
  let api = ViewerApi::new(service.clone(), workers.events.clone(), shutdown.clone());
  let private_api = api
    .router(ViewerAccess::Local {
      token: token.clone(),
      hosted: HostedEndpoint {
        port: hosted_port,
        token: hosted_token.clone(),
      },
    })
    .merge(readiness_router(token));
  let hosted_api = api
    .router(ViewerAccess::Hosted {
      token: Some(hosted_token.clone()),
      origins: Vec::new(),
      instance_id: None,
    })
    .merge(readiness_router(hosted_token));
  let signal = tokio::spawn(shutdown_on_signal(shutdown.clone()));
  let result = tokio::try_join!(
    tokn_viewer_api::serve_loopback(private_listener, private_api, shutdown.clone()),
    tokn_viewer_api::serve_loopback(hosted_listener, hosted_api, shutdown.clone()),
    async {
      if let Some(host) = &mut ssh {
        host.serve(&api).await?;
      }
      Ok(())
    },
  );
  signal.abort();
  shutdown.cancel();
  drop(workers);
  service.shutdown_managed_sessions().await;
  service.relay.shutdown().await;
  drop(ssh);
  drop(registration);
  result.map(|_| ())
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
