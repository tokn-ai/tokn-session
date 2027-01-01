//! Per-user local host. The owning process holds the endpoint and runtime leases
//! across client disconnects and releases them after native shutdown completes.
mod client;
mod events;
pub mod review;
#[cfg(windows)]
mod windows;

pub use client::{
  DaemonClient, DaemonError, HostedClient, discover, discover_in, ensure, ensure_with_executable, stop,
};
pub use events::{DaemonEvent, DaemonEvents};
pub use tokn_viewer_api::SDK_PROTOCOL_VERSION;

use std::net::Ipv4Addr;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tokn_session_loopback::{random_secret, readiness_router};
use tokn_session_storage::{SessionPaths, runtime_control::RuntimeControlOwner};
use tokn_viewer_api::{HostedEndpoint, PrivateViewerHost, ViewerAccess, ViewerApi};
use tokn_viewer_core::{ViewerService, reader_settings, runtime::ViewerRuntime};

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
  let mut viewer_host = PrivateViewerHost::bind(&paths).await?;
  #[cfg(unix)]
  if viewer_host.is_none() {
    return Err("The default viewer workspace is already served by another process. Stop that supervisor before starting the daemon.".into());
  }
  let (private_listener, private_port) = listener().await?;
  let (hosted_listener, hosted_port) = listener().await?;
  let token = random_secret()?;
  let hosted_token = random_secret()?;
  let (service, settings) = tokio::task::spawn_blocking(move || {
    let service = ViewerService::native_daemon(paths.index_path(), review::reviewer(&paths, desktop_binary))?;
    let settings = reader_settings::load(&reader_settings::native_path(&paths));
    Ok::<_, String>((service, settings))
  })
  .await
  .map_err(|error| error.to_string())??;
  let registration = owner.publish(private_port, token.clone())?;
  if let Err(error) = settings.and_then(|settings| service.reader.configure(settings)) {
    service.reader.configuration_failed(error);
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
      if let Some(host) = &mut viewer_host {
        host.serve(&api).await?;
      }
      Ok(())
    },
  );
  signal.abort();
  shutdown.cancel();
  drop(workers);
  service.shutdown_managed_sessions().await;
  service.reader.shutdown().await;
  drop(viewer_host);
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
