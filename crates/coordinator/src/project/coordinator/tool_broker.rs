use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use axum::{Json, Router, routing::post};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::time::{Instant, sleep};
use tokn_interaction_core::CoordinatorToolEndpoint;
use tokn_session_storage::{acquire_private_lock, read_private_json, try_acquire_private_lock, update_private_json};
use uuid::Uuid;

use super::{Binding, WorkspaceBroker, load, remove_start_file, tool_calls};
use crate::managed::Managed;
use crate::project::local_job::LocalJobs;
use crate::project::publisher::WorkspaceObserver;
use crate::project::transport::{Client, ProjectHttpError, TlsListener};
use crate::project::{Credential, cli};

const TOOL_ROUTE: &str = "/v1/tool";
const MAX_ENDPOINT_BYTES: u64 = 12 * 1024;
const MAX_TOOL_REQUEST_BYTES: usize = 128 * 1024;
const MAX_TOOL_RESULT_BYTES: usize = 120 * 1024;
const START_TIMEOUT: Duration = Duration::from_secs(5);

pub(in crate::project) struct BrokerContext<'a> {
  pub(in crate::project) client: &'a Client,
  pub(in crate::project) credential: &'a Credential,
  pub(in crate::project) profile: &'a Path,
  pub(in crate::project) state_root: &'a Path,
  pub(in crate::project) tokn_session: &'a Path,
  pub(in crate::project) project_port: u16,
  pub(in crate::project) workspace: Option<WorkspaceBroker<'a>>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EndpointRecord {
  request_id: Uuid,
  token: String,
  port: Option<u16>,
  certificate_der: Vec<u8>,
  private_key_der: Vec<u8>,
  #[serde(default)]
  revoked: bool,
}

impl EndpointRecord {
  fn new(request_id: Uuid) -> Result<Self> {
    let identity = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()])?;
    Ok(Self {
      request_id,
      token: format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple()),
      port: None,
      certificate_der: identity.cert.der().to_vec(),
      private_key_der: identity.key_pair.serialize_der(),
      revoked: false,
    })
  }

  fn valid_for(&self, request_id: Uuid) -> bool {
    self.request_id == request_id
      && self.token.len() == 64
      && self.token.bytes().all(|byte| byte.is_ascii_hexdigit())
      && self.port != Some(0)
      && !self.certificate_der.is_empty()
      && !self.private_key_der.is_empty()
  }

  fn same_identity(&self, other: &Self) -> bool {
    self.request_id == other.request_id
      && self.token == other.token
      && self.certificate_der == other.certificate_der
      && self.private_key_der == other.private_key_der
  }

  fn endpoint(&self, port: u16) -> CoordinatorToolEndpoint {
    CoordinatorToolEndpoint {
      port,
      token: self.token.clone(),
      certificate_der: self.certificate_der.clone(),
    }
  }
}

pub(super) struct Broker {
  pub(super) client: Client,
  pub(super) credential: Credential,
  pub(super) profile: PathBuf,
  pub(super) state_root: PathBuf,
  pub(super) tokn_session: PathBuf,
  pub(super) project_port: u16,
  pub(super) conversation: PathBuf,
  pub(super) request_id: Uuid,
  pub(super) observer: Option<WorkspaceObserver>,
  endpoint: EndpointRecord,
}

impl Broker {
  pub(super) fn local_jobs(&self) -> Result<LocalJobs<'_>> {
    let root = cli::private_path(&self.state_root.join("project-workers"))?;
    LocalJobs::new(&self.client, &self.credential, &self.tokn_session, &root)
  }
}

fn config_path(path: &Path) -> PathBuf {
  path.with_file_name("tools.json")
}

fn config(path: &Path, request_id: Uuid) -> Result<Option<EndpointRecord>> {
  let record: Option<EndpointRecord> =
    read_private_json(&config_path(path), MAX_ENDPOINT_BYTES).map_err(anyhow::Error::msg)?;
  ensure!(
    record.as_ref().is_none_or(|record| record.valid_for(request_id)),
    "Invalid coordinator tool binding"
  );
  Ok(record)
}

pub(super) fn revoked(path: &Path, binding: &Binding) -> Result<bool> {
  Ok(config(path, binding.request_id)?.is_some_and(|record| record.revoked))
}

/// Remove the matching unadmitted broker configuration under its private JSON write lock.
pub(super) fn retire(path: &Path, binding: &Binding) -> Result<()> {
  if config(path, binding.request_id)?.is_none() {
    return Ok(());
  }
  let file = config_path(path);
  let lock = acquire_private_lock(&file.with_extension("json.lock")).map_err(anyhow::Error::msg)?;
  let result = match config(path, binding.request_id) {
    // A detached broker immediately loses authority when its record disappears.
    Ok(Some(_)) => remove_start_file(&file),
    Ok(None) => Ok(()),
    Err(error) => Err(error),
  };
  let _ = lock.unlock();
  result
}

pub(super) fn revoke(path: &Path, binding: &Binding) -> Result<()> {
  ensure!(binding.tools, "This conversation has no tool access");
  update_private_json(
    &config_path(path),
    MAX_ENDPOINT_BYTES,
    |record: Option<EndpointRecord>| {
      let mut record = record
        .filter(|record| record.valid_for(binding.request_id))
        .ok_or("Coordinator tool binding is missing")?;
      record.revoked = true;
      Ok(record)
    },
  )
  .map_err(anyhow::Error::msg)?;
  Ok(())
}

pub(super) async fn ensure(
  path: &Path,
  binding: &Binding,
  context: &BrokerContext<'_>,
) -> Result<Option<CoordinatorToolEndpoint>> {
  if !binding.tools {
    return Ok(None);
  }
  if config(path, binding.request_id)?.is_none() {
    ensure!(
      binding.observed.is_none(),
      "The saved native coordinator is missing its original tool binding"
    );
    if let Some(daemon) = Managed::existing().await? {
      ensure!(
        daemon.status(binding.request_id).await?.is_none(),
        "The daemon already has a coordinator with a missing tool binding"
      );
    }
  }
  let record = update_private_json(
    &config_path(path),
    MAX_ENDPOINT_BYTES,
    |record: Option<EndpointRecord>| match record {
      Some(record) if record.valid_for(binding.request_id) => Ok(record),
      Some(_) => Err("Invalid coordinator tool binding".into()),
      None => {
        EndpointRecord::new(binding.request_id).map_err(|_| "Could not create the coordinator tool TLS identity".into())
      }
    },
  )
  .map_err(anyhow::Error::msg)?;
  if record.revoked {
    return Ok(None);
  }
  let ping = reqwest::Client::builder()
    .use_rustls_tls()
    .tls_built_in_root_certs(false)
    .add_root_certificate(reqwest::Certificate::from_der(&record.certificate_der)?)
    .https_only(true)
    .http1_only()
    .no_proxy()
    .redirect(reqwest::redirect::Policy::none())
    .retry(reqwest::retry::never())
    .timeout(Duration::from_millis(300))
    .build()?;
  if let Some(port) = ready(&ping, &record).await {
    return Ok(Some(record.endpoint(port)));
  }
  spawn(context, binding.request_id)?;
  let deadline = Instant::now() + START_TIMEOUT;
  loop {
    let current = config(path, binding.request_id)?.context("Coordinator tool binding disappeared")?;
    ensure!(
      current.same_identity(&record) && !current.revoked,
      "Coordinator tool binding changed while starting"
    );
    if let Some(port) = ready(&ping, &current).await {
      return Ok(Some(current.endpoint(port)));
    }
    ensure!(
      Instant::now() < deadline,
      "The private coordinator tool service did not start"
    );
    sleep(Duration::from_millis(100)).await;
  }
}

async fn ready(client: &reqwest::Client, record: &EndpointRecord) -> Option<u16> {
  let port = record.port?;
  let response: Value = client
    .post(format!("https://127.0.0.1:{port}{TOOL_ROUTE}"))
    .bearer_auth(&record.token)
    .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
    .send()
    .await
    .ok()?
    .error_for_status()
    .ok()?
    .json()
    .await
    .ok()?;
  (response == json!({"jsonrpc": "2.0", "id": 1, "result": {}})).then_some(port)
}

fn spawn(context: &BrokerContext<'_>, request_id: Uuid) -> Result<()> {
  let mut command = if let Some(workspace) = &context.workspace {
    workspace.command(context, request_id)
  } else {
    let mut command = Process::new(std::env::current_exe()?);
    command
      .arg("--state-dir")
      .arg(context.state_root)
      .arg("--tokn-session")
      .arg(context.tokn_session)
      .args(["project", "--port", &context.project_port.to_string(), "--profile"])
      .arg(context.profile)
      .args(["coordinator", "serve-tools", &request_id.to_string()]);
    command
  };
  command
    .current_dir(context.state_root)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
  tokn_session_daemon::configure_background_process(&mut command).map_err(anyhow::Error::msg)?;
  let mut child = command
    .spawn()
    .context("Could not start the private coordinator tool service")?;
  std::thread::spawn(move || {
    let _ = child.wait();
  });
  Ok(())
}

pub(in crate::project) async fn serve(
  conversation: PathBuf,
  request_id: Uuid,
  client: Client,
  credential: Credential,
  profile: PathBuf,
  state_root: PathBuf,
  tokn_session: PathBuf,
  project_port: u16,
  observer: Option<WorkspaceObserver>,
) -> Result<()> {
  let binding = load(&conversation)?;
  ensure!(
    binding.request_id == request_id && binding.tools,
    "This conversation has no matching tool service"
  );
  let Some(_lease) =
    try_acquire_private_lock(&conversation.with_file_name("tools-service.lock")).map_err(anyhow::Error::msg)?
  else {
    return Ok(());
  };
  let record = config(&conversation, request_id)?.context("Coordinator tool binding is missing")?;
  ensure!(!record.revoked, "Coordinator tool access was revoked");
  let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, record.port.unwrap_or(0))))
    .await
    .context("Could not bind the private coordinator tool service")?;
  let port = listener.local_addr()?.port();
  let listener = TlsListener::new(listener, record.certificate_der.clone(), record.private_key_der.clone())?;
  let endpoint = update_private_json(
    &config_path(&conversation),
    MAX_ENDPOINT_BYTES,
    |current: Option<EndpointRecord>| {
      let mut current = current
        .filter(|current| current.same_identity(&record) && current.port == record.port && !current.revoked)
        .ok_or("Coordinator tool binding changed")?;
      current.port = Some(port);
      Ok(current)
    },
  )
  .map_err(anyhow::Error::msg)?;
  let broker = Arc::new(Broker {
    client,
    credential,
    profile,
    state_root,
    tokn_session,
    project_port,
    conversation,
    request_id,
    observer,
    endpoint,
  });
  let service = Router::new()
    .route(TOOL_ROUTE, post(handle))
    .layer(DefaultBodyLimit::max(MAX_TOOL_REQUEST_BYTES))
    .with_state(broker.clone());
  axum::serve(listener, service)
    .with_graceful_shutdown(async move {
      loop {
        sleep(Duration::from_secs(2)).await;
        if !broker.authorized_record() {
          return;
        }
      }
    })
    .await
    .context("The coordinator tool service stopped unexpectedly")
}

impl Broker {
  fn authorized_record(&self) -> bool {
    config(&self.conversation, self.request_id).is_ok_and(|current| {
      current.is_some_and(|current| {
        !current.revoked && current.port == self.endpoint.port && current.same_identity(&self.endpoint)
      })
    })
  }

  fn authorized(&self, headers: &HeaderMap) -> bool {
    if headers.contains_key(header::ORIGIN) {
      return false;
    }
    let expected_host = format!("127.0.0.1:{}", self.endpoint.port.expect("listener has a port"));
    if !single_header(headers, header::HOST).is_some_and(|host| host == expected_host) {
      return false;
    }
    single_header(headers, header::AUTHORIZATION)
      .and_then(|value| value.strip_prefix("Bearer "))
      .is_some_and(|token| blake3::hash(token.as_bytes()) == blake3::hash(self.endpoint.token.as_bytes()))
      && self.authorized_record()
  }
}

fn single_header(headers: &HeaderMap, name: header::HeaderName) -> Option<&str> {
  let values = headers.get_all(name);
  let mut values = values.iter();
  let value = values.next()?.to_str().ok()?;
  values.next().is_none().then_some(value)
}

async fn handle(
  State(broker): State<Arc<Broker>>,
  headers: HeaderMap,
  Json(message): Json<Value>,
) -> impl IntoResponse {
  if !broker.authorized(&headers) {
    return StatusCode::FORBIDDEN.into_response();
  }
  ([(header::CACHE_CONTROL, "no-store")], Json(mcp(&broker, message).await)).into_response()
}

async fn mcp(broker: &Broker, message: Value) -> Value {
  let id = message.get("id").cloned().unwrap_or(Value::Null);
  if message["jsonrpc"] != "2.0" || (!id.is_string() && !id.is_number() && !id.is_null()) {
    return error(Value::Null, -32600, "Invalid MCP request");
  }
  let Some(method) = message["method"].as_str() else {
    return error(id, -32600, "Invalid MCP method");
  };
  if id.is_null() {
    return Value::Null;
  }
  let result = match method {
    "ping" => json!({}),
    "initialize" => {
      let Some(protocol) = message["params"]["protocolVersion"].as_str() else {
        return error(id, -32602, "MCP protocol version is required");
      };
      json!({"protocolVersion": protocol, "capabilities": {"tools": {}}, "serverInfo": {"name": "swarm", "version": env!("CARGO_PKG_VERSION")}})
    }
    "tools/list" => json!({"tools": tool_calls::catalog()}),
    "tools/call" => {
      let Some(name) = message["params"]["name"].as_str() else {
        return error(id, -32602, "Project tool name is required");
      };
      let arguments = message["params"].get("arguments").cloned().unwrap_or_else(|| json!({}));
      match tool_calls::run(broker, name, arguments).await {
        Ok(value) => {
          let text = value.to_string();
          let result = json!({"content": [{"type": "text", "text": text}]});
          if result.to_string().len() > MAX_TOOL_RESULT_BYTES {
            tool_error("Shared result is too large. Read one task or fewer peer results.")
          } else {
            result
          }
        }
        Err(failure) => {
          let safe = failure
            .downcast_ref::<ProjectHttpError>()
            .map(|error| error.to_string())
            .unwrap_or_else(|| {
              "Tokn Coordinator could not complete this action. Check the tool schema and current shared status before retrying."
                .into()
            });
          tool_error(&safe)
        }
      }
    }
    _ => return error(id, -32601, "MCP method is unavailable"),
  };
  json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn tool_error(message: &str) -> Value {
  json!({"isError": true, "content": [{"type": "text", "text": message}]})
}

fn error(id: Value, code: i32, message: &str) -> Value {
  json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn broker_checks_one_host_one_bearer_and_the_current_revocation() -> Result<()> {
    let root = tempfile::tempdir()?;
    let conversation = root.path().join("conversation.json");
    let request_id = Uuid::new_v4();
    let mut endpoint = EndpointRecord::new(request_id)?;
    endpoint.port = Some(7669);
    update_private_json(
      &config_path(&conversation),
      MAX_ENDPOINT_BYTES,
      |_: Option<EndpointRecord>| Ok(endpoint.clone()),
    )
    .map_err(anyhow::Error::msg)?;
    let certificate = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()])?;
    let broker = Broker {
      client: Client::new(7668, certificate.cert.der().as_ref())?,
      credential: Credential::generate(Uuid::new_v4(), Uuid::new_v4()),
      profile: root.path().to_path_buf(),
      state_root: root.path().to_path_buf(),
      tokn_session: PathBuf::from("tokn-session"),
      project_port: 7668,
      conversation,
      request_id,
      observer: None,
      endpoint,
    };
    let mut headers = HeaderMap::new();
    headers.insert(header::HOST, "127.0.0.1:7669".parse()?);
    headers.insert(
      header::AUTHORIZATION,
      format!("Bearer {}", broker.endpoint.token).parse()?,
    );
    assert!(broker.authorized(&headers));
    headers.append(header::AUTHORIZATION, "Bearer other".parse()?);
    assert!(!broker.authorized(&headers));
    headers.insert(
      header::AUTHORIZATION,
      format!("Bearer {}", broker.endpoint.token).parse()?,
    );
    headers.insert(header::ORIGIN, "http://127.0.0.1:7669".parse()?);
    assert!(!broker.authorized(&headers));
    headers.remove(header::ORIGIN);
    headers.insert(header::HOST, "other.example.invalid".parse()?);
    assert!(!broker.authorized(&headers));
    headers.insert(header::HOST, "127.0.0.1:7669".parse()?);
    update_private_json(
      &config_path(&broker.conversation),
      MAX_ENDPOINT_BYTES,
      |record: Option<EndpointRecord>| {
        let mut record = record.expect("configured broker");
        record.revoked = true;
        Ok(record)
      },
    )
    .map_err(anyhow::Error::msg)?;
    assert!(!broker.authorized(&headers));
    Ok(())
  }
}
