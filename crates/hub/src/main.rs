use clap::{Parser, Subcommand, ValueEnum};
use serde_json::json;
use std::{net::SocketAddr, path::PathBuf};
use tokio_util::sync::CancellationToken;
use tokn_session_hub::{
  client_onboarding::{self, ClientConfig},
  connector, host_setup, onboarding,
  secure::NoiseIdentity,
  server::{self, HubState},
  storage,
  store::Store,
};
use url::Url;

mod cli_onboarding;
mod qr;

#[derive(Parser)]
#[command(about = "Passwordless access to session hosts through one Hub")]
struct Args {
  #[command(subcommand)]
  command: Command,
}

#[derive(Clone, Copy, ValueEnum)]
enum KeyKind {
  /// Encryption identity for a host or recipient client.
  Device,
}

#[derive(Default, clap::Args)]
struct HostArguments {
  /// Read a single-use private Hub host enrollment code from standard input.
  #[arg(long)]
  enrollment_code_stdin: bool,
  /// Connect to a private Hub at this IP while verifying the Hub's HTTPS hostname.
  #[arg(long)]
  hub_ip: Option<std::net::IpAddr>,
  #[arg(long)]
  hub: Option<Url>,
  #[arg(long)]
  name: Option<String>,
  #[arg(long)]
  viewer_url: Option<Url>,
  /// STUN URLs for direct WebRTC (comma-separated). Omit to keep saved settings;
  /// specify the flag without URLs to clear them. No public service is enabled by default.
  #[arg(long = "stun-server", value_delimiter = ',', num_args = 0..)]
  ice_servers: Option<Vec<String>>,
  /// Override the connector directory (default ~/.tokn/sessions/hub).
  #[arg(long)]
  state_dir: Option<PathBuf>,
  #[arg(long, env = "TOKN_VIEWER_TOKEN", hide_env_values = true)]
  viewer_token: Option<String>,
  /// Allow remote agent input and previews of referenced project files. Use --allow-control=false to disable both.
  #[arg(long, num_args = 0..=1, default_missing_value = "true")]
  allow_control: Option<bool>,
  /// Allow an unencrypted Hub URL only on loopback, for local development.
  #[arg(long)]
  insecure_loopback: bool,
}

impl HostArguments {
  async fn prepare(
    self,
    machine: Option<String>,
    register_only: bool,
  ) -> Result<(connector::ConnectorConfig, connector::HostLease), String> {
    let read_code = self.enrollment_code_stdin;
    let hub_ip = self.hub_ip;
    let options = self.into_options()?;
    let lease = connector::HostLease::acquire(&options.state_dir.join("host-enrollment.key"))?;
    let config = cli_onboarding::prepare_enrollment(options, machine, read_code, hub_ip, register_only).await?;
    Ok((config, lease))
  }

  fn into_options(self) -> Result<host_setup::HostOptions, String> {
    Ok(host_setup::HostOptions {
      hub: self.hub,
      name: self.name,
      viewer_url: self.viewer_url,
      ice_servers: self.ice_servers,
      state_dir: state_dir_or_default(self.state_dir)?,
      viewer_token: self.viewer_token,
      allow_control: self.allow_control,
      insecure_loopback: self.insecure_loopback,
    })
  }
}

#[derive(Subcommand)]
enum Command {
  /// Serve the Hub API and viewer. Use HTTPS termination for remote access.
  Serve {
    #[arg(long, default_value = "127.0.0.1:5559")]
    bind: SocketAddr,
    /// Stable browser origin used by passkeys (HTTPS, or http://localhost for development).
    #[arg(long, default_value = "http://localhost:5559")]
    public_url: String,
    /// Override the database (default ~/.tokn/sessions/hub/state.sqlite).
    #[arg(long)]
    state_path: Option<PathBuf>,
    #[arg(long, default_value = "apps/viewer/dist")]
    web_root: PathBuf,
    #[arg(long)]
    api_only: bool,
  },
  /// Show a QR code to open the Hub in a phone browser. Sign in on the phone.
  Qr {
    /// Public HTTPS origin. Defaults to the saved Hub.
    #[arg(long, visible_alias = "public-url", value_name = "URL", conflicts_with = "state_dir")]
    hub: Option<String>,
    /// Read Hub state from this directory (default ~/.tokn/sessions/hub).
    #[arg(long)]
    state_dir: Option<PathBuf>,
  },
  /// Register this computer with a Hub, save its configuration, and exit.
  Register {
    /// Register this host under this machine name.
    #[arg(long, value_parser = machine_name)]
    machine: String,
    #[command(flatten)]
    host: HostArguments,
  },
  /// As the private Hub's OS owner, issue a single-use host code for a headless connector.
  HostCode {
    /// Existing database (default ~/.tokn/sessions/hub/state.sqlite).
    #[arg(long)]
    state_path: Option<PathBuf>,
  },
  /// Start hosting, enrolling this computer when needed.
  Connect {
    /// Follow the per-user Tokn daemon's authenticated hosted API. Wait if the daemon is offline.
    #[arg(long, conflicts_with_all = ["viewer_url", "viewer_token"])]
    daemon: bool,
    /// Initial machine name. Existing machines keep their registered name.
    #[arg(long, value_parser = machine_name)]
    machine: Option<String>,
    #[command(flatten)]
    host: HostArguments,
  },
  /// Open an E2EE host through a locally installed viewer on loopback.
  Client {
    #[arg(long)]
    hub: Option<Url>,
    #[arg(long)]
    state_dir: Option<PathBuf>,
    /// Select an enrolled host or reopen the last selection.
    #[arg(long)]
    host: Option<String>,
    #[arg(long, default_value = "127.0.0.1:0")]
    bind: SocketAddr,
    #[arg(long, default_value = "apps/viewer/dist")]
    web_root: PathBuf,
    #[arg(long)]
    insecure_loopback: bool,
  },
  /// Inspect or change remote runtime administration on this host. Existing
  /// trusted clients still require host agent-control permission.
  RuntimeManagement {
    #[arg(long)]
    state_dir: Option<PathBuf>,
    #[arg(long, conflicts_with = "disable")]
    enable: bool,
    #[arg(long, conflicts_with = "enable")]
    disable: bool,
  },
  /// Generate or display a local identity. Only the public key is printed.
  Keygen {
    #[arg(long, value_enum)]
    kind: KeyKind,
    #[arg(long)]
    key_file: PathBuf,
  },
}

#[tokio::main]
async fn main() {
  if let Err(error) = run(Args::parse()).await {
    eprintln!("{error}");
    std::process::exit(1);
  }
}

fn database_path(path: Option<PathBuf>) -> Result<PathBuf, String> {
  match path {
    Some(path) => Ok(path),
    None => Ok(storage::default_state_dir()?.join("state.sqlite")),
  }
}

fn state_dir_or_default(state_dir: Option<PathBuf>) -> Result<PathBuf, String> {
  match state_dir {
    Some(path) => Ok(path),
    None => storage::default_state_dir(),
  }
}

fn machine_name(value: &str) -> Result<String, String> {
  tokn_hub_client_core::address::parse_machine_address(&format!("private:{value}"))?;
  Ok(value.into())
}

async fn run(args: Args) -> Result<(), String> {
  let shutdown = CancellationToken::new();
  match args.command {
    Command::Qr { hub, state_dir } => qr::show(hub.as_deref(), state_dir.as_deref()),
    Command::HostCode { state_path } => {
      let path = database_path(state_path)?;
      println!("{}", Store::local_host_code(&path)?.as_str());
      Ok(())
    }
    Command::Serve {
      bind,
      public_url,
      state_path,
      web_root,
      api_only,
    } => {
      let origin = Url::parse(&public_url).map_err(|e| e.to_string())?;
      if !bind.ip().is_loopback() && origin.scheme() != "https" {
        return Err("Non-loopback Hub binding requires an HTTPS --public-url and HTTPS termination".into());
      }
      let state = HubState::new(Store::open(database_path(state_path)?)?, &public_url)?;
      let app = server::router(state.clone());
      let app = if api_only {
        app
      } else {
        server::with_web_ui(app, web_root)?
      };
      let listener = tokio::net::TcpListener::bind(bind).await.map_err(|e| e.to_string())?;
      state.store.save_public_url(&public_url)?;
      eprintln!(
        "Hub listening on {} (public origin: {public_url})",
        listener.local_addr().map_err(|e| e.to_string())?
      );
      if let Some(token) = state.auth.bootstrap_token()? {
        let mut setup = origin;
        setup.set_path("/admin");
        setup.set_fragment(Some(&format!("bootstrap_token={token}")));
        eprintln!("Hub administration: create the first passkey at {setup}");
      }
      let cancellation = shutdown.clone();
      axum::serve(listener, app)
        .with_graceful_shutdown(async move {
          let _ = tokio::signal::ctrl_c().await;
          cancellation.cancel();
          state.auth.shutdown();
          state.tunnels.shutdown();
        })
        .await
        .map_err(|e| e.to_string())
    }
    Command::Register { machine, host } => {
      let (_config, _lease) = host.prepare(Some(machine), true).await?;
      Ok(())
    }
    Command::Connect { daemon, machine, host } => {
      let (config, lease) = host.prepare(machine, false).await?;
      let signal = shutdown_signal(shutdown.clone());
      let result = if daemon {
        tokn_session_hub::daemon_host::run(config, shutdown, lease).await
      } else {
        connector::run_owned(config, shutdown, lease, None).await
      };
      signal.abort();
      result
    }
    Command::Client {
      hub,
      state_dir,
      host,
      bind,
      web_root,
      insecure_loopback,
    } => {
      let state_dir = state_dir_or_default(state_dir)?;
      let (hub_url, insecure_loopback) = cli_onboarding::prepare_client(&state_dir, hub, insecure_loopback)?;
      let signal = shutdown_signal(shutdown.clone());
      let result = client_onboarding::run(
        ClientConfig {
          hub_url,
          state_dir,
          bind,
          web_root,
          insecure_loopback,
          host_id: host,
        },
        shutdown,
      )
      .await;
      signal.abort();
      result
    }
    Command::RuntimeManagement {
      state_dir,
      enable,
      disable,
    } => {
      let state_dir = state_dir_or_default(state_dir)?;
      let path = state_dir.join("host-access.json");
      if enable || disable {
        onboarding::set_runtime_management_enabled(&path, enable)?;
      }
      println!("{}", json!({"enabled":onboarding::runtime_management_enabled(&path)?}));
      Ok(())
    }
    Command::Keygen { kind, key_file } => {
      let (kind, public_key) = match kind {
        KeyKind::Device => ("device", NoiseIdentity::load_or_create(&key_file)?.public_key()),
      };
      println!("{}", json!({ "kind": kind, "public_key": public_key }));
      Ok(())
    }
  }
}

fn shutdown_signal(shutdown: CancellationToken) -> tokio::task::JoinHandle<()> {
  tokio::spawn(async move {
    let _ = tokio::signal::ctrl_c().await;
    shutdown.cancel();
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn explicit_state_paths_are_resolved_without_consulting_defaults() {
    let path = PathBuf::from("explicit/private/state");
    assert_eq!(state_dir_or_default(Some(path.clone())).unwrap(), path);
  }

  #[test]
  fn daemon_connect_uses_a_single_source_and_has_no_viewer_secret() {
    let args = Args::try_parse_from([
      "hub",
      "connect",
      "--daemon",
      "--allow-control",
      "--hub",
      "https://hub.example",
      "--hub-ip",
      "192.0.2.1",
      "--enrollment-code-stdin",
    ])
    .unwrap();
    let Command::Connect { daemon, host, .. } = args.command else {
      panic!("Expected connect");
    };
    assert!(daemon && host.enrollment_code_stdin);
    assert_eq!(host.allow_control, Some(true));
    assert_eq!(host.hub_ip, Some("192.0.2.1".parse().unwrap()));
    for (flag, value) in [("--viewer-token", "unused"), ("--viewer-url", "http://127.0.0.1:5558")] {
      assert!(Args::try_parse_from(["hub", "connect", "--daemon", flag, value]).is_err());
    }
    assert!(Args::try_parse_from(["hub", "host-code"]).is_ok());
    assert!(Args::try_parse_from(["hub", "host-code", "--state-path", "private.sqlite"]).is_ok());
  }

  #[test]
  fn registration_and_hosting_are_distinct_commands() {
    let connect = ["hub", "connect", "--hub", "https://hub.example", "--name", "host"];
    assert!(Args::try_parse_from(connect).is_ok());
    assert!(Args::try_parse_from(["hub", "connect"]).is_ok());
    assert!(Args::try_parse_from(["hub", "client", "--hub", "https://hub.example"]).is_ok());
    let register = ["hub", "register", "--hub", "https://hub.example"];
    assert!(Args::try_parse_from(register).is_err());
    let registered = Args::try_parse_from(
      register
        .into_iter()
        .chain(["--machine", "workstation", "--allow-control"]),
    )
    .unwrap();
    let Command::Register { machine, host, .. } = registered.command else {
      panic!("Expected the registration command");
    };
    assert_eq!(machine, "workstation");
    assert_eq!(host.allow_control, Some(true));
    assert!(Args::try_parse_from(register.into_iter().chain(["--machine", "invalid:name"])).is_err());
    assert!(Args::try_parse_from(connect.into_iter().chain(["--machine", "workstation"])).is_ok());
    assert!(Args::try_parse_from(connect.into_iter().chain(["--register-only"])).is_err());
    assert!(Args::try_parse_from(connect.into_iter().chain(["--totp-secret-file", "seed.txt"])).is_err());
    assert!(Args::try_parse_from(connect.into_iter().chain(["--trusted-hub"])).is_err());
    assert!(Args::try_parse_from(connect.into_iter().chain(["--namespace", "personal"])).is_err());
    assert!(Args::try_parse_from(connect.into_iter().chain(["--owner-public-key", "owner"])).is_err());
  }

  #[tokio::test]
  async fn connect_without_a_hub_does_not_create_identity_or_start_sign_in() {
    let directory = tempfile::tempdir().unwrap();
    let args = Args::try_parse_from(["hub", "connect", "--state-dir", directory.path().to_str().unwrap()]).unwrap();
    assert!(run(args).await.unwrap_err().contains("First setup requires --hub"));
    for name in [
      "host.json",
      "host-enrollment.json",
      "host-enrollment.key",
      "host-noise.key",
      "host-access.json",
    ] {
      assert!(!directory.path().join(name).exists());
    }
  }

  #[test]
  fn only_owner_hub_commands_are_available() {
    assert!(Args::try_parse_from(["hub", "client", "--host", "saved-host"]).is_ok());
    assert!(Args::try_parse_from(["hub", "keygen", "--kind", "device", "--key-file", "device.key"]).is_ok());
    for cmd in [
      "auth",
      "rename",
      "devices",
      "forget-device",
      "authenticator",
      "migrate-storage",
    ] {
      assert!(Args::try_parse_from(["hub", cmd]).is_err());
    }
    assert!(Args::try_parse_from(["hub", "serve"]).is_ok());
    assert!(Args::try_parse_from(["hub", "serve", "--private"]).is_err());
    assert!(Args::try_parse_from(["hub", "register", "--machine", "desk", "--totp-secret-file", "seed"]).is_err());
  }
}
