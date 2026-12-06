mod ssh_bootstrap;

use axum::Router;
use clap::{Parser, Subcommand};
use std::{net::SocketAddr, path::PathBuf};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tokn_session_storage::SessionPaths;
use tokn_viewer_api::{ViewerAccess, ViewerApi, ssh_host::PrivateViewerHost};
use tokn_viewer_core::{
  ViewerService,
  relay::{RelayMode, RelaySettings},
  runtime::{ViewerRuntime, session_index_path},
};

#[derive(Parser)]
#[command(version, about = "Viewer web server and HTTP API")]
struct Args {
  #[command(subcommand)]
  command: Option<Command>,
  #[arg(long, default_value = "127.0.0.1:5558")]
  bind: SocketAddr,
  /// Required for non-loopback binding. Sent by clients as a Bearer token.
  #[arg(long, env = "TOKN_VIEWER_TOKEN", hide_env_values = true)]
  token: Option<String>,
  /// Exact browser origins allowed to read this API (repeatable).
  #[arg(long)]
  allow_origin: Vec<String>,
  /// Directory containing the compiled viewer index.html and assets.
  #[arg(long, env = "TOKN_VIEWER_WEB_ROOT", default_value = "apps/viewer/dist")]
  web_root: PathBuf,
  /// Serve only the API while Vite handles the UI and hot module replacement.
  #[arg(long)]
  api_only: bool,
  #[arg(long)]
  index_path: Option<PathBuf>,
  #[arg(long)]
  native: bool,
  /// Read provider history directly without a managed Relay child.
  #[arg(long)]
  local: bool,
}
#[derive(Subcommand)]
enum Command {
  /// Legacy desktop snapshot/follow transport, now owned by viewer-core.
  Snapshot {
    #[arg(long, default_value = "tcp://127.0.0.1:5557")]
    bind: String,
    #[arg(long)]
    native: bool,
  },
  /// Start or discover the private native viewer for an SSH client.
  SshBootstrap,
  /// Print the supported viewer protocol without starting the supervisor.
  SshInfo,
  #[command(hide = true)]
  SshServe,
}
fn main() {
  tokn_session_relay::stdio::run_if_requested();
  let args = Args::parse();
  if let Err(error) = tokio::runtime::Runtime::new().unwrap().block_on(run(args)) {
    eprintln!("{error}");
    std::process::exit(1);
  }
}
async fn run(mut args: Args) -> Result<(), String> {
  match args.command.take() {
    Some(Command::Snapshot { bind, native }) => {
      let mut config = tokn_session_relay::stdio::default_config(native)?;
      config.poll_interval = std::time::Duration::from_millis(500);
      return tokn_viewer_core::service_server::serve(&bind, config).await;
    }
    Some(Command::SshBootstrap) => return ssh_bootstrap::run().await,
    Some(Command::SshInfo) => {
      println!("{}", tokn_viewer_api::VIEWER_PROTOCOL_VERSION);
      return Ok(());
    }
    Some(Command::SshServe) => return run_ssh_host().await,
    None => {}
  }
  let token = args.token.filter(|token| !token.is_empty());
  if !args.bind.ip().is_loopback() && token.is_none() {
    return Err("Non-loopback binding requires TOKN_VIEWER_TOKEN or --token".into());
  }
  let origins = args
    .allow_origin
    .iter()
    .map(|origin| {
      if origin == "*" || origin == "null" {
        return Err("Use an exact browser origin".to_string());
      }
      origin.parse().map_err(|_| "Invalid browser origin".to_string())
    })
    .collect::<Result<Vec<_>, _>>()?;
  let default_path = session_index_path();
  let path = match args.index_path {
    Some(path) => path,
    None => default_path.clone()?,
  };
  let private = if cfg!(unix) && default_path.is_ok_and(|default| same_index(&path, &default)) {
    let paths = SessionPaths::discover()?;
    Some(
      PrivateViewerHost::bind(&paths)
        .await?
        .ok_or("The default Tokn viewer supervisor is already running. Use that service or a separate --index-path.")?,
    )
  } else {
    None
  };
  let (service, runtime) = start_supervisor(path, args.local, args.native)?;
  let shutdown = CancellationToken::new();
  let api = ViewerApi::new(service.clone(), runtime.events.clone(), shutdown.clone());
  let app = api.router(ViewerAccess::Hosted {
    token,
    origins,
    instance_id: None,
  });
  let app = if args.api_only {
    app
  } else {
    tokn_viewer_api::with_web_ui(app, args.web_root)?
  };
  let listener = TcpListener::bind(args.bind).await.map_err(|error| error.to_string())?;
  eprintln!(
    "Viewer listening on http://{}",
    listener.local_addr().map_err(|error| error.to_string())?
  );
  serve(service, runtime, &api, Some((listener, app)), private, shutdown).await
}

fn same_index(candidate: &std::path::Path, default: &std::path::Path) -> bool {
  candidate == default
    || candidate
      .canonicalize()
      .is_ok_and(|candidate| default.canonicalize().is_ok_and(|default| candidate == default))
}

async fn run_ssh_host() -> Result<(), String> {
  if !cfg!(unix) {
    return Err("Tokn SSH hosting requires a Unix machine".into());
  }
  let paths = SessionPaths::discover()?;
  let Some(private) = PrivateViewerHost::bind(&paths).await? else {
    // A Desktop or ordinary API owner may have won the race after bootstrap.
    return Ok(());
  };
  let (service, runtime) = start_supervisor(paths.index_path(), false, false)?;
  let shutdown = CancellationToken::new();
  let api = ViewerApi::new(service.clone(), runtime.events.clone(), shutdown.clone());
  serve(service, runtime, &api, None, Some(private), shutdown).await
}

fn start_supervisor(path: PathBuf, local: bool, native: bool) -> Result<(ViewerService, ViewerRuntime), String> {
  if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
  }
  let service = ViewerService::native(path)?;
  service.relay.configure(RelaySettings {
    mode: if local { RelayMode::Local } else { RelayMode::Automatic },
    include_native: native,
    ..Default::default()
  })?;
  let runtime = ViewerRuntime::start(service.clone());
  Ok((service, runtime))
}

async fn serve(
  service: ViewerService,
  runtime: ViewerRuntime,
  api: &ViewerApi,
  public: Option<(TcpListener, Router)>,
  mut private: Option<PrivateViewerHost>,
  shutdown: CancellationToken,
) -> Result<(), String> {
  let stop = shutdown.clone();
  let signals = tokio::spawn(async move {
    shutdown_signal().await;
    stop.cancel();
  });
  let public = async {
    if let Some((listener, app)) = public {
      let result = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown.clone().cancelled_owned())
        .await
        .map_err(|error| format!("Viewer server stopped ({error})"));
      shutdown.cancel();
      result
    } else {
      Ok(())
    }
  };
  let private_serve = async {
    if let Some(host) = &mut private {
      let result = host.serve(api).await;
      shutdown.cancel();
      result
    } else {
      Ok(())
    }
  };
  let (public_result, private_result) = tokio::join!(public, private_serve);
  signals.abort();
  service.shutdown_managed_sessions().await;
  service.relay.shutdown().await;
  drop(runtime);
  public_result.and(private_result)
}

async fn shutdown_signal() {
  #[cfg(unix)]
  if let Ok(mut terminate) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
    tokio::select! {
      _ = tokio::signal::ctrl_c() => {}
      _ = terminate.recv() => {}
    }
    return;
  }
  let _ = tokio::signal::ctrl_c().await;
}
