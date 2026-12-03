use super::{DaemonEvents, random_secret, readiness_proof};
use axum::{
  body::Body,
  http::{Method, Request, StatusCode, header},
};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use reqwest::Response;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::{
  path::Path,
  process::{Command, Stdio},
  time::Duration,
};
use tokio::time::{Instant, sleep};
use tokn_session_storage::{
  SessionPaths,
  runtime_control::{RuntimeControlEndpoint, RuntimeControlOwner, read_from},
  try_acquire_private_lock,
};

const START_TIMEOUT: Duration = Duration::from_secs(30);
const POLL_INTERVAL: Duration = Duration::from_millis(80);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone)]
pub struct DaemonClient {
  port: u16,
  token: String,
}

/// Credential scoped to the hosted Viewer API. The connector never receives
/// the private client used to obtain this independent endpoint.
#[derive(Clone)]
pub struct HostedClient(DaemonClient);

impl HostedClient {
  pub fn port(&self) -> u16 {
    self.0.port
  }

  pub async fn request(&self, method: Method, path: &str, body: Vec<u8>) -> Result<Response, String> {
    if !path.starts_with("/api/v1/") || !matches!(method, Method::GET | Method::POST) {
      return Err("Invalid hosted Viewer API route".into());
    }
    self.0.request(method, path, Body::from(body)).await
  }
}

impl DaemonClient {
  fn new(endpoint: RuntimeControlEndpoint) -> Self {
    Self {
      port: endpoint.port,
      token: endpoint.token,
    }
  }

  pub async fn hosted_client(&self) -> Result<HostedClient, String> {
    let endpoint: tokn_viewer_api::daemon::HostedEndpoint = self.call("get_hosted_endpoint", json!({})).await?;
    if endpoint.port == 0 || endpoint.port == self.port || endpoint.token.len() != 43 || endpoint.token == self.token {
      return Err("Invalid hosted Viewer endpoint from the daemon".into());
    }
    Ok(HostedClient(DaemonClient {
      port: endpoint.port,
      token: endpoint.token,
    }))
  }

  pub fn same_instance(&self, other: &Self) -> bool {
    self.port == other.port && self.token == other.token
  }

  /// The sender belongs to exactly the connection that proved knowledge of the
  /// registered secret. Hyper cannot reconnect this sender or replay a command.
  async fn connection(&self) -> Result<http1::SendRequest<Body>, String> {
    let challenge = random_secret()?;
    let expected = readiness_proof(&self.token, &challenge);
    tokio::time::timeout(Duration::from_secs(2), async {
      let socket = tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, self.port))
        .await
        .map_err(|_| "Could not connect to the Tokn daemon")?;
      let (mut sender, connection) = http1::handshake(TokioIo::new(socket))
        .await
        .map_err(|_| "Invalid daemon connection")?;
      tokio::spawn(async move {
        let _ = connection.await;
      });
      let probe = Request::get(format!("/daemon/ready/{challenge}"))
        .header(header::HOST, "127.0.0.1")
        .body(Body::empty())
        .map_err(|error| error.to_string())?;
      let response = sender
        .send_request(probe)
        .await
        .map_err(|_| "Daemon readiness check failed")?;
      if response.status() != StatusCode::OK
        || bounded_body(response.map(reqwest::Body::wrap).into(), expected.len()).await? != expected.as_bytes()
      {
        return Err("Daemon identity changed. Reconnect to the current daemon".to_owned());
      }
      sender
        .ready()
        .await
        .map_err(|_| "Daemon connection closed during verification")?;
      Ok(sender)
    })
    .await
    .map_err(|_| "Timed out verifying the Tokn daemon")?
  }

  async fn request(&self, method: Method, path: &str, body: Body) -> Result<Response, String> {
    let mut connection = self.connection().await?;
    let mut authorization =
      header::HeaderValue::from_str(&format!("Bearer {}", self.token)).map_err(|_| "Invalid daemon credential")?;
    authorization.set_sensitive(true);
    let request = Request::builder()
      .method(method)
      .uri(path)
      .header(header::HOST, "127.0.0.1")
      .header(header::AUTHORIZATION, authorization)
      .header(header::CONTENT_TYPE, "application/json")
      .body(body)
      .map_err(|_| "Invalid daemon request")?;
    connection
      .send_request(request)
      .await
      .map(|response| response.map(reqwest::Body::wrap).into())
      .map_err(|_| "Lost the daemon response. Check the current state before retrying a change".into())
  }

  pub async fn invoke(&self, command: &str, payload: Value) -> Result<Value, String> {
    self.call(command, payload).await
  }

  pub async fn call<T: DeserializeOwned>(&self, command: &str, payload: Value) -> Result<T, String> {
    if command.is_empty() || !command.bytes().all(|byte| byte.is_ascii_lowercase() || byte == b'_') {
      return Err("Invalid daemon command".into());
    }
    let path = format!("/api/v1/{command}");
    let body = Body::from(serde_json::to_vec(&payload).map_err(|error| error.to_string())?);
    let (status, bytes) = tokio::time::timeout(REQUEST_TIMEOUT, async {
      let response = self.request(Method::POST, &path, body).await?;
      let status = response.status();
      let max_bytes = if status.is_success() {
        tokn_viewer_core::service_protocol::MAX_RETAINED_WINDOW_BYTES
      } else {
        64 * 1024
      };
      Ok::<_, String>((status, bounded_body(response, max_bytes).await?))
    })
    .await
    .map_err(|_| "Timed out waiting for the daemon response. Check state before retrying a change")??;
    if status.is_success() {
      serde_json::from_slice(&bytes).map_err(|_| "Invalid JSON response from the Tokn daemon".into())
    } else {
      Err(
        serde_json::from_slice::<Value>(&bytes)
          .ok()
          .and_then(|value| value["error"].as_str().map(str::to_owned))
          .unwrap_or_else(|| format!("The Tokn daemon rejected the request ({status})")),
      )
    }
  }

  /// The private event stream carries one bounded JSON record per line.
  pub async fn events(&self) -> Result<Response, String> {
    let response = tokio::time::timeout(
      Duration::from_secs(5),
      self.request(Method::GET, "/api/v1/events", Body::empty()),
    )
    .await
    .map_err(|_| "Timed out opening daemon events")??;
    if !response.status().is_success() {
      return Err(format!("Could not open daemon events ({})", response.status()));
    }
    Ok(response)
  }

  /// Open a stream of decoded, bounded private daemon events.
  pub async fn event_stream(&self) -> Result<DaemonEvents, String> {
    self.events().await.map(DaemonEvents::new)
  }
}

async fn bounded_body(mut response: Response, max_bytes: usize) -> Result<Vec<u8>, String> {
  let mut bytes = Vec::new();
  while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
    if chunk.len() > max_bytes - bytes.len() {
      return Err("Tokn daemon response exceeds the size limit".into());
    }
    bytes.extend_from_slice(&chunk);
  }
  Ok(bytes)
}

fn transport_error(error: reqwest::Error) -> String {
  if error.is_connect() {
    "Could not connect to the Tokn daemon".into()
  } else {
    "Lost the daemon response. Check the current state before retrying a change".into()
  }
}

pub async fn discover_in(paths: &SessionPaths) -> Result<Option<DaemonClient>, String> {
  let Some(endpoint) = read_from(paths)? else {
    return Ok(None);
  };
  let client = DaemonClient::new(endpoint);
  Ok(client.connection().await.is_ok().then_some(client))
}

/// Inspect the current registration without starting a daemon.
pub async fn discover() -> Result<Option<DaemonClient>, String> {
  discover_in(&SessionPaths::discover()?).await
}

pub async fn ensure() -> Result<DaemonClient, String> {
  ensure_with_launcher(None).await
}

/// Reuse the local daemon or bootstrap it with an explicit Tokn Session CLI.
pub async fn ensure_with_executable(executable: &Path) -> Result<DaemonClient, String> {
  ensure_with_launcher(Some(executable)).await
}

async fn ensure_with_launcher(executable: Option<&Path>) -> Result<DaemonClient, String> {
  let paths = SessionPaths::discover()?;
  let deadline = Instant::now() + START_TIMEOUT;
  let mut launch: Option<(std::fs::File, tokio::sync::oneshot::Receiver<()>)> = None;
  while Instant::now() < deadline {
    if let Some(client) = discover_in(&paths).await? {
      return Ok(client);
    }
    if let Some((_, exited)) = &mut launch {
      let child_done = !matches!(exited.try_recv(), Err(tokio::sync::oneshot::error::TryRecvError::Empty));
      if child_done && RuntimeControlOwner::try_acquire(&paths)?.is_some() {
        #[cfg(unix)]
        if tokn_session_storage::viewer_host::owner_active(&paths)? {
          return Err(
            "Another viewer supervisor owns the default workspace. Stop it before starting the local daemon.".into(),
          );
        }
        return Err("Daemon startup failed. Run `tokn-session daemon` for the startup error.".into());
      }
    } else if let Some(start) = try_acquire_private_lock(&paths.viewer_dir().join("daemon-start.lock"))? {
      // A concurrent foreground launch can already own the registry during initialization.
      // Only the process holding the bootstrap lock may spawn a background owner.
      if RuntimeControlOwner::try_acquire(&paths)?.is_some() {
        launch = Some((start, spawn_daemon(&paths, executable)?));
      }
    }
    sleep(POLL_INTERVAL).await;
  }
  Err("Timed out waiting for the Tokn daemon. Run `tokn-session daemon` to inspect startup and close any older Desktop that owns the registry.".into())
}

fn spawn_daemon(paths: &SessionPaths, launcher: Option<&Path>) -> Result<tokio::sync::oneshot::Receiver<()>, String> {
  let executable = match launcher {
    None => std::env::current_exe().map_err(|error| error.to_string())?,
    Some(path) if path.components().count() == 1 => {
      tokn_session_storage::find_executable(path, std::env::var_os("PATH").as_deref())
        .ok_or("The configured Tokn Session CLI was not found on PATH")?
    }
    Some(path) => std::path::absolute(path).map_err(|error| error.to_string())?,
  };
  let mut command = Command::new(executable);
  command
    .arg("daemon")
    .current_dir(paths.root())
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
  configure_background_process(&mut command)?;
  let mut child = command
    .spawn()
    .map_err(|error| format!("Could not launch the Tokn daemon: {error}"))?;
  let (signal, exited) = tokio::sync::oneshot::channel();
  // Reap a child launched by a long-lived desktop even if this request is cancelled.
  std::thread::spawn(move || {
    let _ = child.wait();
    let _ = signal.send(());
  });
  Ok(exited)
}

/// Configure a local process to survive its launching terminal.
pub fn configure_background_process(_command: &mut Command) -> Result<(), String> {
  #[cfg(unix)]
  {
    use std::os::unix::process::CommandExt;
    // SAFETY: setsid is async-signal-safe and takes no Rust-owned arguments.
    unsafe {
      _command.pre_exec(|| {
        if libc::setsid() == -1 {
          return Err(std::io::Error::last_os_error());
        }
        Ok(())
      });
    }
  }
  #[cfg(windows)]
  {
    use std::os::windows::process::CommandExt;
    _command.creation_flags(crate::windows::background_flags()?);
  }
  Ok(())
}

pub async fn stop() -> Result<(), String> {
  stop_in(&SessionPaths::discover()?).await
}

async fn stop_in(paths: &SessionPaths) -> Result<(), String> {
  if !paths.viewer_dir().try_exists().map_err(|error| error.to_string())? {
    return Ok(());
  }
  let deadline = Instant::now() + START_TIMEOUT;
  let _start = loop {
    if let Some(lock) = try_acquire_private_lock(&paths.viewer_dir().join("daemon-start.lock"))? {
      break lock;
    }
    if Instant::now() >= deadline {
      return Err("Timed out waiting for the pending daemon launch before shutdown".into());
    }
    sleep(POLL_INTERVAL).await;
  };
  let client = loop {
    if let Some(client) = discover_in(paths).await? {
      break client;
    }
    if RuntimeControlOwner::try_acquire(paths)?.is_some() {
      return Ok(());
    }
    if Instant::now() >= deadline {
      return Err("The runtime registry is owned but its daemon is unreachable. Check the owning process before retrying shutdown".into());
    }
    sleep(POLL_INTERVAL).await;
  };
  client.invoke("stop_daemon", json!({})).await?;
  let deadline = Instant::now() + REQUEST_TIMEOUT;
  while read_from(paths)?.is_some_and(|endpoint| endpoint.token == client.token) {
    if Instant::now() >= deadline {
      return Err("Daemon shutdown is still in progress".into());
    }
    sleep(POLL_INTERVAL).await;
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[tokio::test]
  async fn proof_on_a_closed_connection_cannot_authorize_another_socket() {
    use axum::{
      Router,
      extract::Path,
      http::HeaderMap,
      routing::{get, post},
    };
    use std::sync::{
      Arc,
      atomic::{AtomicUsize, Ordering},
    };

    let token = super::super::random_secret().unwrap();
    let client_secret = token.clone();
    let commands = Arc::new(AtomicUsize::new(0));
    let received = commands.clone();
    let stale = Router::new()
      .route(
        "/daemon/ready/{challenge}",
        get(move |headers: HeaderMap, Path(challenge): Path<String>| {
          let token = token.clone();
          async move {
            assert!(!headers.contains_key(header::AUTHORIZATION));
            ([(header::CONNECTION, "close")], readiness_proof(&token, &challenge))
          }
        }),
      )
      .route(
        "/api/v1/{command}",
        post(move || {
          let received = received.clone();
          async move {
            received.fetch_add(1, Ordering::SeqCst);
          }
        }),
      );
    let (listener, port) = crate::listener().await.unwrap();
    let server = tokio::spawn(async move {
      axum::serve(listener, stale).await.unwrap();
    });
    let client = DaemonClient {
      port,
      token: client_secret,
    };
    assert!(
      client
        .invoke("submit_session_input", json!({"text": "private"}))
        .await
        .is_err()
    );
    assert!(client.events().await.is_err());
    assert!(
      HostedClient(client)
        .request(Method::POST, "/api/v1/submit_session_input", b"hosted".to_vec())
        .await
        .is_err()
    );
    assert_eq!(commands.load(Ordering::SeqCst), 0);
    server.abort();
  }

  #[tokio::test]
  async fn stop_waits_through_bootstrap_and_initialization_before_deciding_the_registry_is_free() {
    let home = tempfile::tempdir().unwrap();
    let paths = SessionPaths::from_home(home.path());
    stop_in(&paths).await.unwrap();
    assert!(!paths.viewer_dir().exists());
    let start = try_acquire_private_lock(&paths.viewer_dir().join("daemon-start.lock"))
      .unwrap()
      .unwrap();
    let stop = stop_in(&paths);
    tokio::pin!(stop);
    assert!(tokio::time::timeout(POLL_INTERVAL * 2, &mut stop).await.is_err());
    let owner = RuntimeControlOwner::acquire(&paths).unwrap();
    drop(start);
    assert!(tokio::time::timeout(POLL_INTERVAL * 2, &mut stop).await.is_err());
    drop(owner);
    tokio::time::timeout(Duration::from_secs(2), stop)
      .await
      .unwrap()
      .unwrap();
  }
}
