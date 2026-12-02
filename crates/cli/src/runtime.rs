use reqwest::{
  Client, StatusCode,
  header::{AUTHORIZATION, HeaderMap, HeaderValue},
  redirect::Policy,
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::time::Duration;
use tokn_session_storage::runtime_control::{self, RuntimeControlEndpoint};
use tokn_viewer_connection::{SshViewer, validate_alias};
use uuid::Uuid;

const USAGE: &str = "usage:
  tokn-session runtime list [--json]
  tokn-session runtime start|connect <profile-id-or-name>
  tokn-session runtime stop|detach|restart <instance-id>
  tokn-session runtime --ssh <alias> <command> [arguments]";
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug)]
pub(crate) struct RuntimeCommand {
  alias: Option<String>,
  action: RuntimeAction,
}

#[derive(Debug)]
enum RuntimeAction {
  Help,
  List { json: bool },
  Open { mode: RuntimeMode, profile: String },
  Close { mode: RuntimeMode, instance: String },
  Restart { instance: String },
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RuntimeMode {
  Managed,
  Attached,
}

impl RuntimeMode {
  fn open_command(self) -> &'static str {
    match self {
      Self::Managed => "start",
      Self::Attached => "connect",
    }
  }

  fn close_command(self) -> &'static str {
    match self {
      Self::Managed => "stop",
      Self::Attached => "detach",
    }
  }

  fn label(self) -> &'static str {
    match self {
      Self::Managed => "Managed",
      Self::Attached => "Attached",
    }
  }
}

impl RuntimeCommand {
  pub(crate) fn parse(args: &[String]) -> Result<Self, String> {
    let (alias, args) = match args {
      [flag, alias, rest @ ..] if flag == "--ssh" => {
        validate_alias(alias)?;
        (Some(alias.clone()), rest)
      }
      _ => (None, args),
    };
    Ok(Self {
      alias,
      action: RuntimeAction::parse(args)?,
    })
  }

  pub(crate) fn run(self) -> Result<(), String> {
    if matches!(self.action, RuntimeAction::Help) {
      println!("{USAGE}");
      return Ok(());
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
      .enable_all()
      .build()
      .map_err(|error| error.to_string())?;
    runtime.block_on(async move {
      let client = match self.alias {
        Some(alias) => RuntimeClient::Ssh(SshViewer::connect_terminal(&alias).await?),
        None => {
          let endpoint = runtime_control::read()?.ok_or("Open Tokn Desktop to manage runtimes from the CLI")?;
          RuntimeClient::Local(LocalRuntimeClient::new(endpoint)?)
        }
      };
      let result = self.action.run_with(&client).await;
      if let RuntimeClient::Ssh(connection) = &client {
        connection.close();
      }
      result
    })
  }
}

impl RuntimeAction {
  fn parse(args: &[String]) -> Result<Self, String> {
    match args {
      [] => Ok(Self::List { json: false }),
      [action] if action == "list" => Ok(Self::List { json: false }),
      [flag] if matches!(flag.as_str(), "--help" | "-h" | "help") => Ok(Self::Help),
      [action, flag] if action == "list" && flag == "--json" => Ok(Self::List { json: true }),
      [action, flag]
        if matches!(
          action.as_str(),
          "list" | "start" | "connect" | "stop" | "detach" | "restart"
        ) && matches!(flag.as_str(), "--help" | "-h") =>
      {
        Ok(Self::Help)
      }
      [action, target] if !target.is_empty() && !target.starts_with('-') => Self::parse_action(action, target),
      [action, separator, target] if separator == "--" && !target.is_empty() => Self::parse_action(action, target),
      _ => Err(USAGE.into()),
    }
  }

  fn parse_action(action: &str, target: &str) -> Result<Self, String> {
    let target = target.to_owned();
    match action {
      "start" => Ok(Self::Open {
        mode: RuntimeMode::Managed,
        profile: target,
      }),
      "connect" => Ok(Self::Open {
        mode: RuntimeMode::Attached,
        profile: target,
      }),
      "stop" => Ok(Self::Close {
        mode: RuntimeMode::Managed,
        instance: target,
      }),
      "detach" => Ok(Self::Close {
        mode: RuntimeMode::Attached,
        instance: target,
      }),
      "restart" => Ok(Self::Restart { instance: target }),
      _ => Err(USAGE.into()),
    }
  }

  async fn run_with(self, client: &RuntimeClient) -> Result<(), String> {
    match self {
      Self::Help => unreachable!(),
      Self::List { json: as_json } => {
        let (profiles, inventory) = tokio::try_join!(
          client.call::<Value>("get_rpc_runtime_profiles", json!({})),
          client.call::<Value>("list_rpc_runtimes", json!({})),
        )?;
        if as_json {
          println!(
            "{}",
            serde_json::to_string_pretty(&json!({ "profiles": profiles, "inventory": inventory }))
              .map_err(|_| "Could not render runtime inventory")?
          );
        } else {
          let profiles = serde_json::from_value(profiles).map_err(|_| "Invalid profiles from the Tokn host")?;
          let inventory = serde_json::from_value(inventory).map_err(|_| "Invalid inventory from the Tokn host")?;
          print_inventory(profiles, inventory);
        }
      }
      Self::Open { mode, profile } => {
        let profiles: Profiles = client.call("get_rpc_runtime_profiles", json!({})).await?;
        let profile = select_profile(&profiles.profiles, &profile, client)?;
        if profile.mode != mode {
          return Err(format!(
            "The {} profile uses {} mode. Use `{} {} <profile-id>`.",
            profile.name,
            profile.mode.label().to_lowercase(),
            client.command_prefix(),
            profile.mode.open_command()
          ));
        }
        let runtime: ConnectedRuntime = client
          .call(
            "start_rpc_runtime",
            json!({ "request": {
              "request_id": Uuid::new_v4().to_string(),
              "profile_id": profile.profile_id,
              "expected_revision": profiles.revision,
            } }),
          )
          .await?;
        let result = if mode == RuntimeMode::Managed {
          "Started"
        } else {
          "Connected"
        };
        println!("{result} {} ({})", runtime.name, runtime.instance_id);
      }
      Self::Close { mode, instance } => {
        let inventory: Inventory = client.call("list_rpc_runtimes", json!({})).await?;
        let runtime = inventory
          .runtimes
          .iter()
          .find(|runtime| runtime.instance_id == instance)
          .ok_or_else(|| client.refresh_error("No connected runtime has that instance ID"))?;
        if runtime.ownership != mode {
          return Err(format!(
            "{} has {} ownership. Use `{} {} <instance-id>`.",
            runtime.name,
            runtime.ownership.label().to_lowercase(),
            client.command_prefix(),
            runtime.ownership.close_command()
          ));
        }
        let response: CloseResponse = client
          .call(
            "close_rpc_runtime",
            json!({ "request": {
              "request_id": Uuid::new_v4().to_string(),
              "runtime_id": runtime.runtime_id,
              "expected_instance_id": runtime.instance_id,
            } }),
          )
          .await?;
        if !response.closed {
          return Err("The Tokn host did not close the runtime".into());
        }
        let result = if mode == RuntimeMode::Managed {
          "Stopped"
        } else {
          "Detached"
        };
        println!("{result} {} ({instance})", runtime.name);
      }
      Self::Restart { instance } => {
        let inventory: Inventory = client.call("list_rpc_runtimes", json!({})).await?;
        let worker = inventory
          .session_workers
          .iter()
          .find(|worker| worker.instance_id == instance)
          .ok_or_else(|| client.refresh_error("No live Pi worker has that instance ID"))?;
        if !worker.can_restart {
          return Err(
            worker
              .restart_disabled_reason
              .clone()
              .unwrap_or_else(|| "This Pi worker cannot be restarted".into()),
          );
        }
        let response: RestartResponse = client
          .call(
            "restart_rpc_session_worker",
            json!({ "request": {
              "request_id": Uuid::new_v4().to_string(),
              "runtime_id": worker.runtime_id,
              "expected_instance_id": worker.instance_id,
            } }),
          )
          .await?;
        println!("{}", response.message);
      }
    }
    Ok(())
  }
}

enum RuntimeClient {
  Local(LocalRuntimeClient),
  Ssh(SshViewer),
}

impl RuntimeClient {
  fn command_prefix(&self) -> String {
    match self {
      Self::Local(_) => "tokn-session runtime".into(),
      Self::Ssh(connection) => format!("tokn-session runtime --ssh {}", connection.alias()),
    }
  }

  fn refresh_error(&self, message: &str) -> String {
    format!("{message}. Run `{} list` for current IDs.", self.command_prefix())
  }

  async fn call<T: DeserializeOwned>(&self, command: &str, payload: Value) -> Result<T, String> {
    match self {
      Self::Local(client) => client.call(command, payload).await,
      Self::Ssh(connection) => serde_json::from_value(connection.request(command, payload).await?)
        .map_err(|_| "Invalid runtime response from the remote Tokn host".into()),
    }
  }
}

struct LocalRuntimeClient {
  client: Client,
  port: u16,
}

impl LocalRuntimeClient {
  fn new(endpoint: RuntimeControlEndpoint) -> Result<Self, String> {
    let mut authorization = HeaderValue::from_str(&format!("Bearer {}", endpoint.token))
      .map_err(|_| "Invalid token in Tokn Desktop's local runtime record")?;
    authorization.set_sensitive(true);
    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, authorization);
    let client = Client::builder()
      .no_proxy()
      .redirect(Policy::none())
      .connect_timeout(Duration::from_secs(2))
      .timeout(Duration::from_secs(60))
      .default_headers(headers)
      .build()
      .map_err(|_| "Could not initialize the Tokn Desktop runtime client")?;
    Ok(Self {
      client,
      port: endpoint.port,
    })
  }

  async fn call<T: DeserializeOwned>(&self, command: &str, payload: Value) -> Result<T, String> {
    let mut response = self
      .client
      .post(format!("http://127.0.0.1:{}/api/v1/{command}", self.port))
      .json(&payload)
      .send()
      .await
      .map_err(transport_error)?;
    let status = response.status();
    if status == StatusCode::UNAUTHORIZED {
      return Err("Tokn Desktop's runtime connection changed. Run the command again".into());
    }
    if status.is_redirection() {
      return Err("Unexpected redirect from Tokn Desktop's runtime connection".into());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
      if chunk.len() > MAX_RESPONSE_BYTES - bytes.len() {
        return Err("Tokn Desktop returned an oversized runtime response".into());
      }
      bytes.extend_from_slice(&chunk);
    }
    if status.is_success() {
      serde_json::from_slice(&bytes).map_err(|_| "Invalid runtime response from Tokn Desktop".into())
    } else {
      Err(
        serde_json::from_slice::<ErrorResponse>(&bytes)
          .map(|response| response.error)
          .unwrap_or_else(|_| format!("Tokn Desktop rejected the runtime request ({status})")),
      )
    }
  }
}

fn transport_error(error: reqwest::Error) -> String {
  if error.is_connect() {
    "Could not reach Tokn Desktop's runtime connection. Open Tokn Desktop and try again".into()
  } else {
    "Could not read the runtime response. Check `tokn-session runtime list` before retrying a change".into()
  }
}

// Parse only the metadata needed by terminal rendering and command selection.
// The JSON view preserves the complete versioned snapshots from the host.
#[derive(Deserialize)]
struct Profiles {
  revision: u64,
  profiles: Vec<Profile>,
}

#[derive(Deserialize)]
struct Profile {
  profile_id: String,
  name: String,
  provider: String,
  mode: RuntimeMode,
}

#[derive(Deserialize)]
struct Inventory {
  runtimes: Vec<ConnectedRuntime>,
  #[serde(default)]
  session_workers: Vec<SessionWorker>,
}

#[derive(Deserialize)]
struct ConnectedRuntime {
  runtime_id: String,
  instance_id: String,
  name: String,
  provider: String,
  ownership: RuntimeMode,
  status: String,
}

#[derive(Deserialize)]
struct SessionWorker {
  runtime_id: String,
  instance_id: String,
  name: String,
  status: String,
  pid: Option<u32>,
  can_restart: bool,
  restart_disabled_reason: Option<String>,
}

#[derive(Deserialize)]
struct CloseResponse {
  closed: bool,
}

#[derive(Deserialize)]
struct RestartResponse {
  message: String,
}

#[derive(Deserialize)]
struct ErrorResponse {
  error: String,
}

fn select_profile<'a>(profiles: &'a [Profile], selector: &str, client: &RuntimeClient) -> Result<&'a Profile, String> {
  if let Some(profile) = profiles.iter().find(|profile| profile.profile_id == selector) {
    return Ok(profile);
  }
  let mut matches = profiles.iter().filter(|profile| profile.name == selector);
  let profile = matches.next().ok_or_else(|| {
    format!(
      "No runtime profile matches. Run `{} list` for profile IDs.",
      client.command_prefix()
    )
  })?;
  if matches.next().is_some() {
    return Err(format!(
      "Multiple runtime profiles share that name. Use a profile ID from `{} list`.",
      client.command_prefix()
    ));
  }
  Ok(profile)
}

fn print_inventory(profiles: Profiles, inventory: Inventory) {
  println!("Profiles");
  for profile in &profiles.profiles {
    println!(
      "  {}  {} · {}  {}",
      profile.name,
      profile.provider,
      profile.mode.label(),
      profile.profile_id
    );
  }
  if profiles.profiles.is_empty() {
    println!("  No saved profiles");
  }

  println!("\nConnected agent runtimes");
  for runtime in &inventory.runtimes {
    println!(
      "  {}  {} · {} · {}  {}",
      runtime.name,
      runtime.provider,
      runtime.ownership.label(),
      runtime.status,
      runtime.instance_id,
    );
  }
  if inventory.runtimes.is_empty() {
    println!("  No connected agent runtimes");
  }

  println!("\nPi session workers");
  for worker in &inventory.session_workers {
    let pid = worker.pid.map(|pid| format!(" · PID {pid}")).unwrap_or_default();
    println!("  {}  {}{pid}  {}", worker.name, worker.status, worker.instance_id);
  }
  if inventory.session_workers.is_empty() {
    println!("  No live Pi workers");
  }
}
