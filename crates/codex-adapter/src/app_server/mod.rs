//! Codex app-server interaction through its public bidirectional RPC boundary.
mod child_interactions;
#[cfg(unix)]
mod daemon;
mod dynamic_tools;
mod external_queue;
mod framing;
mod history;
mod human;
mod mapping;
mod mcp;
#[cfg(unix)]
mod observer;
mod rollout_path;
mod roster;
mod state;
mod subagents;
mod transport;
mod view_image;

pub use history::{ThreadEvents, ThreadHistory};
pub use human::{HumanCommandApproval, HumanCommandCancellation, HumanCommandDecision, HumanCommandReviewer};
#[cfg(unix)]
pub use observer::{CliHistoryObserver, CliHistorySocket, ObservedThread};

use semver::Version;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
  collections::{BTreeMap, BTreeSet},
  ffi::OsString,
  path::{Path, PathBuf},
  sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
  },
  time::Duration,
};
use tokio::{
  io::{AsyncRead, AsyncWrite},
  sync::{broadcast, mpsc},
  task::JoinHandle,
};
use tokn_codex_protocol::rpc as wire;
use tokn_interaction_core::app_tools::{AppToolCall, AppToolReceiptStatus, AppToolResult};
use tokn_interaction_core::*;
use transport::{Incoming, OwnedChild, Transport};

const MAX_SESSIONS: usize = 1024;
const MAX_INTERACTIONS: usize = 128;

/// Only the CLI's own local daemon and a private child can supply history
/// for this machine. An arbitrary attached endpoint may serve another home.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Connection {
  Private,
  CliDaemon,
  External,
}

#[cfg(test)]
impl From<Ownership> for Connection {
  fn from(ownership: Ownership) -> Self {
    match ownership {
      Ownership::Managed => Self::Private,
      Ownership::Attached => Self::External,
    }
  }
}

#[derive(Clone, Debug)]
pub struct EndpointOptions {
  pub runtime_id: String,
  pub instance_id: String,
  pub request_timeout: Duration,
}

impl EndpointOptions {
  pub fn new(runtime_id: impl Into<String>) -> Self {
    Self {
      runtime_id: runtime_id.into(),
      instance_id: uuid::Uuid::new_v4().to_string(),
      request_timeout: Duration::from_secs(20),
    }
  }
}

/// Explicit native path for a Codex WebSocket-over-Unix endpoint on this host.
pub fn unix_socket_path(endpoint: &str) -> Option<&Path> {
  let path = endpoint.strip_prefix("unix://")?;
  (cfg!(unix)
    && path.starts_with('/')
    && !path.starts_with("//")
    && !path.ends_with('/')
    && path.trim_end() == path
    && !path.chars().any(char::is_control)
    && !path.contains(['?', '#']))
  .then(|| Path::new(path))
}

/// Native launch settings and credentials remain host-owned.
#[derive(Clone, Debug)]
pub struct LaunchOptions {
  pub executable: PathBuf,
  pub working_directory: PathBuf,
  pub arguments: Vec<OsString>,
  pub environment: BTreeMap<OsString, OsString>,
}

#[derive(Debug)]
pub struct CodexLaunchError {
  pub error: InteractionError,
  pub cleanup_confirmed: bool,
}

impl CodexLaunchError {
  fn not_started(error: InteractionError) -> Self {
    Self {
      error,
      cleanup_confirmed: true,
    }
  }
}

/// Starting/resuming a thread is explicit; inspection never activates history.
#[derive(Clone, Debug, Default)]
pub struct ThreadOptions {
  pub cwd: Option<PathBuf>,
  pub model: Option<String>,
  pub model_provider: Option<String>,
  pub approval_policy: Option<String>,
  pub sandbox: Option<String>,
  pub config: BTreeMap<String, Value>,
  pub ephemeral: Option<bool>,
}

/// Thread overrides owned by one local, managed app-server profile.
#[derive(Clone, Copy, Default)]
pub struct ManagedThreadConfig<'a> {
  pub web_search_policy: wire::CodexWebSearchPolicy,
  pub view_image_policy: wire::CodexViewImagePolicy,
  pub mcp_servers: Option<&'a BTreeMap<String, Value>>,
  pub dynamic_tools: Option<&'a [wire::CodexDynamicTool]>,
  /// Exact history source independently verified by the caller for cold recovery.
  pub dynamic_tools_history: Option<&'a Path>,
}

impl From<wire::CodexWebSearchPolicy> for ManagedThreadConfig<'_> {
  fn from(web_search_policy: wire::CodexWebSearchPolicy) -> Self {
    Self {
      web_search_policy,
      ..Default::default()
    }
  }
}

#[derive(Debug)]
pub enum ManagedThreadResumeError {
  NotActivated(InteractionError),
  Native(InteractionError),
}

impl ManagedThreadResumeError {
  fn into_interaction_error(self) -> InteractionError {
    match self {
      Self::NotActivated(error) | Self::Native(error) => error,
    }
  }
}

/// Native creation facts for host-side history verification. A returned path
/// may not exist until Codex persists the first user input.
#[derive(Clone, Debug)]
pub struct CreatedThread {
  pub target: SessionTarget,
  pub working_directory: PathBuf,
  pub history_path: Option<PathBuf>,
  pub ephemeral: bool,
}

/// An already running thread and turn observed on this connection. It can
/// authorize only an active-turn steer, with the native turn ID as a fence.
pub struct ActiveThread {
  target: SessionTarget,
  turn_id: String,
  working_directory: Option<PathBuf>,
  history_path: Option<PathBuf>,
}

impl ActiveThread {
  /// The native turn observed by this connection, for correlating live state with history.
  pub fn turn_id(&self) -> &str {
    &self.turn_id
  }

  pub fn working_directory(&self) -> Option<&Path> {
    self.working_directory.as_deref()
  }

  pub fn history_path(&self) -> Option<&Path> {
    self.history_path.as_deref()
  }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ControlScope {
  BoundThread,
  ObservedActiveTurn,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ThreadResumeFailure {
  Archived,
  RolloutNotFound,
  ActiveWriter,
  Other,
}

/// Classify the known native rejections for this exact thread without exposing
/// diagnostics that can include local paths or configuration.
pub fn classify_thread_resume_failure(session_id: &str, error: &InteractionError) -> ThreadResumeFailure {
  if error.kind != ErrorKind::Rejected || !mapping::valid_id(session_id) {
    return ThreadResumeFailure::Other;
  }
  let Some(native) = error.message.strip_prefix("Codex RPC -32600: ") else {
    return ThreadResumeFailure::Other;
  };
  if native == format!("no rollout found for thread id {session_id}") {
    ThreadResumeFailure::RolloutNotFound
  } else if native == format!("thread {session_id} already has an active writer") {
    ThreadResumeFailure::ActiveWriter
  } else if native
    == format!("session {session_id} is archived. Run `codex unarchive {session_id}` to unarchive it first.")
  {
    ThreadResumeFailure::Archived
  } else {
    ThreadResumeFailure::Other
  }
}

#[derive(Clone)]
pub struct CodexAdapter {
  inner: Arc<Inner>,
}

struct Inner {
  connection: Connection,
  descriptor: RuntimeDescriptor,
  transport: Arc<Transport>,
  events: broadcast::Sender<RuntimeEvent>,
  snapshot: Mutex<Snapshot>,
  sequence: Mutex<u64>,
  pump: Mutex<Option<JoinHandle<()>>>,
  disconnected: AtomicBool,
  initialize: Mutex<Value>,
  human_commands: human::HumanCommands,
}
struct Snapshot {
  epoch: u64,
  history: history::Streams,
  bound: BTreeSet<String>,
  staged_threads: BTreeSet<String>,
  unverified_policy_opens: usize,
  sessions: BTreeMap<String, SessionRecord>,
  interactions: BTreeMap<String, PendingRecord>,
  dynamic_tools: dynamic_tools::DynamicTools,
  receipts: ReceiptLedger<Result<Reply, InteractionError>>,
}
impl Default for Snapshot {
  fn default() -> Self {
    Self {
      epoch: 0,
      history: history::Streams::default(),
      bound: BTreeSet::new(),
      staged_threads: BTreeSet::new(),
      unverified_policy_opens: 0,
      sessions: BTreeMap::new(),
      interactions: BTreeMap::new(),
      dynamic_tools: dynamic_tools::DynamicTools::default(),
      receipts: ReceiptLedger::new(1024),
    }
  }
}
#[derive(Clone)]
struct SessionRecord {
  first_seen: u64,
  generation: u64,
  state: SessionState,
  name: Option<String>,
  turn_id: Option<String>,
}
#[derive(Clone)]
struct PendingRecord {
  responding: bool,
  id: wire::RpcId,
  method: String,
  params: Value,
  interaction: PendingInteraction,
}

impl CodexAdapter {
  /// Accept pipes intentionally supplied by their owner; never steal process IO.
  pub async fn attach<R, W>(options: EndpointOptions, reader: R, writer: W) -> Result<Self, InteractionError>
  where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
  {
    validate_options(&options)?;
    let (transport, incoming) = Transport::stdio(reader, writer, None, options.request_timeout);
    Self::initialize(options, Connection::External, transport, incoming, None).await
  }

  /// Attach to an app-server over WS(S) with optional bearer auth, or an explicit Unix socket.
  pub async fn connect(
    options: EndpointOptions,
    endpoint: &str,
    bearer: Option<&str>,
  ) -> Result<Self, InteractionError> {
    validate_options(&options)?;
    let (transport, incoming) = Transport::websocket(endpoint, bearer, options.request_timeout).await?;
    Self::initialize(options, Connection::External, transport, incoming, None).await
  }

  pub async fn spawn(options: EndpointOptions, launch: LaunchOptions) -> Result<Self, InteractionError> {
    Self::spawn_with_subagents(options, launch, None, &[]).await
  }

  /// Opt into native human checkpoints only when a trusted host-owned reviewer
  /// presents every request. Metadata probes and automation use plain `spawn`.
  pub async fn spawn_with_human_command_reviewer(
    options: EndpointOptions,
    launch: LaunchOptions,
    reviewer: HumanCommandReviewer,
  ) -> Result<Self, InteractionError> {
    Self::spawn_with_subagents(options, launch, Some(reviewer), &[]).await
  }

  /// Launch with private role files scoped to this managed app-server.
  pub async fn spawn_with_subagents(
    options: EndpointOptions,
    launch: LaunchOptions,
    reviewer: Option<HumanCommandReviewer>,
    definitions: &[wire::CodexSubagent],
  ) -> Result<Self, InteractionError> {
    Self::spawn_with_subagents_and_cleanup(options, launch, reviewer, definitions)
      .await
      .map_err(|error| error.error)
  }

  /// Preserve whether launch failed before spawn or the resulting child was reaped.
  pub async fn spawn_with_subagents_and_cleanup(
    options: EndpointOptions,
    launch: LaunchOptions,
    reviewer: Option<HumanCommandReviewer>,
    definitions: &[wire::CodexSubagent],
  ) -> Result<Self, CodexLaunchError> {
    validate_options(&options).map_err(CodexLaunchError::not_started)?;
    if launch.executable.as_os_str().is_empty() || !launch.working_directory.is_absolute() {
      return Err(CodexLaunchError::not_started(InteractionError::invalid(
        "Codex needs an executable and an absolute working directory",
      )));
    }
    let mut role_files =
      subagents::RoleFiles::install(&launch.working_directory, definitions).map_err(CodexLaunchError::not_started)?;
    let mut command = tokio::process::Command::new(launch.executable);
    command
      .args(launch.arguments)
      .args(["app-server", "--listen", "stdio://"])
      .current_dir(launch.working_directory)
      .envs(launch.environment)
      .stdin(std::process::Stdio::piped())
      .stdout(std::process::Stdio::piped())
      .stderr(std::process::Stdio::piped())
      .kill_on_drop(true);
    // A failed spawn may leave cleanup outside the returned child handle.
    if let Some(files) = &mut role_files {
      files.retain_until_reaped();
    }
    let child = command.spawn().map_err(|error| CodexLaunchError {
      error: InteractionError::unavailable(format!("Could not start Codex app-server: {error}")),
      cleanup_confirmed: false,
    })?;
    let mut child = OwnedChild::new(child, role_files);
    let Some((reader, writer)) = child.take_pipes() else {
      let cleanup_confirmed = child.reap(false).await.is_ok();
      return Err(CodexLaunchError {
        error: InteractionError::unavailable("Codex app-server pipes are unavailable"),
        cleanup_confirmed,
      });
    };
    let (transport, incoming) = Transport::stdio(reader, writer, Some(child), options.request_timeout);
    Self::initialize_with_cleanup(options, Connection::Private, transport, incoming, reviewer).await
  }

  async fn initialize(
    options: EndpointOptions,
    connection: Connection,
    transport: Arc<Transport>,
    incoming: mpsc::Receiver<Incoming>,
    reviewer: Option<HumanCommandReviewer>,
  ) -> Result<Self, InteractionError> {
    Self::initialize_with_cleanup(options, connection, transport, incoming, reviewer)
      .await
      .map_err(|error| error.error)
  }

  async fn initialize_with_cleanup(
    options: EndpointOptions,
    connection: Connection,
    transport: Arc<Transport>,
    mut incoming: mpsc::Receiver<Incoming>,
    reviewer: Option<HumanCommandReviewer>,
  ) -> Result<Self, CodexLaunchError> {
    let ownership = if connection == Connection::Private {
      Ownership::Managed
    } else {
      Ownership::Attached
    };
    let inner = Arc::new(Inner {
      connection,
      descriptor: RuntimeDescriptor {
        runtime_id: options.runtime_id,
        instance_id: options.instance_id,
        provider: Provider::Codex,
        ownership,
        capabilities: Capabilities {
          native_session_history: connection != Connection::External,
          turn_scoped_cancel: true,
          ..capabilities()
        },
      },
      transport,
      events: broadcast::channel(256).0,
      snapshot: Mutex::new(Snapshot::default()),
      sequence: Mutex::new(0),
      pump: Mutex::new(None),
      disconnected: AtomicBool::new(false),
      initialize: Mutex::new(Value::Null),
      human_commands: human::HumanCommands::new(if ownership == Ownership::Managed {
        reviewer
      } else {
        None
      }),
    });
    let weak = Arc::downgrade(&inner);
    let pump = tokio::spawn(async move {
      while let Some(message) = incoming.recv().await {
        let Some(inner) = weak.upgrade() else {
          return;
        };
        inner.receive(message).await;
      }
      if let Some(inner) = weak.upgrade() {
        inner.disconnect("Codex RPC event stream closed".into());
      }
    });
    *inner.pump.lock().unwrap_or_else(|error| error.into_inner()) = Some(pump);
    let adapter = Self { inner };
    let result = adapter
      .inner
      .transport
      .rpc(
        "initialize",
        json!({
          "clientInfo":{"name":"tokn_session","title":"Tokn Session","version":env!("CARGO_PKG_VERSION")},
          "capabilities":wire::InitializeCapabilities {
            experimental_api: true,
            required_human_approval: adapter.inner.human_commands.enabled(),
            ..Default::default()
          }
        }),
        false,
      )
      .await;
    match result {
      Ok(value) if serde_json::from_value::<wire::InitializeResponse>(value.clone()).is_ok() => {
        *adapter
          .inner
          .initialize
          .lock()
          .unwrap_or_else(|error| error.into_inner()) = value;
        if let Err(error) = adapter.inner.transport.notify("initialized", json!({})).await {
          let cleanup_confirmed = adapter.inner.transport.close().await.is_ok();
          return Err(CodexLaunchError {
            error,
            cleanup_confirmed,
          });
        }
        Ok(adapter)
      }
      result => {
        let cleanup_confirmed = adapter.inner.transport.close().await.is_ok();
        Err(CodexLaunchError {
          error: result
            .err()
            .unwrap_or_else(|| InteractionError::unavailable("Malformed Codex initialization response")),
          cleanup_confirmed,
        })
      }
    }
  }

  pub fn stderr_tail(&self) -> String {
    self.inner.transport.stderr_tail()
  }

  /// The private child and the CLI's own daemon use a local Codex home.
  /// An arbitrary endpoint cannot establish that by reporting a local path.
  pub fn is_local_app_server(&self) -> bool {
    self.inner.connection != Connection::External
  }

  pub async fn create_thread(&self, options: ThreadOptions) -> Result<SessionTarget, InteractionError> {
    let result = self.start_thread(options, ManagedThreadConfig::default(), None).await?;
    self.bind_thread(result, None)
  }

  /// Create once and retain the native history location. This does not send a
  /// prompt or claim that the returned history path is already durable.
  pub async fn create_thread_with_descriptor(&self, options: ThreadOptions) -> Result<CreatedThread, InteractionError> {
    self
      .create_thread_with_descriptor_and_web_search_policy(options, wire::CodexWebSearchPolicy::Inherit)
      .await
  }

  /// Create a thread with a stock web-search policy on a managed app-server.
  pub async fn create_thread_with_descriptor_and_web_search_policy(
    &self,
    options: ThreadOptions,
    policy: wire::CodexWebSearchPolicy,
  ) -> Result<CreatedThread, InteractionError> {
    self.create_thread_with_managed_config(options, policy.into()).await
  }

  /// Register managed MCP servers before creating the thread.
  pub async fn create_thread_with_managed_config(
    &self,
    options: ThreadOptions,
    managed: ManagedThreadConfig<'_>,
  ) -> Result<CreatedThread, InteractionError> {
    let expected_cwd = options.cwd.clone();
    let expected_ephemeral = options.ephemeral;
    let dynamic = self.managed_dynamic_tools(managed.dynamic_tools)?;
    let result = self
      .start_thread(options, managed, dynamic.as_ref().map(|tools| &tools.native))
      .await?;
    let parsed: wire::ThreadStartResponse = serde_json::from_value(result.clone()).map_err(|_| {
      InteractionError::uncertain("Codex may have created a thread, but returned incompatible creation metadata")
    })?;
    let cwd = parsed
      .thread
      .cwd
      .as_deref()
      .or_else(|| result.get("cwd").and_then(Value::as_str))
      .map(PathBuf::from)
      .filter(|path| path.is_absolute())
      .ok_or_else(|| {
        InteractionError::uncertain("Codex may have created a thread, but returned no absolute working directory")
      })?;
    if expected_cwd.as_ref().is_some_and(|expected| expected != &cwd)
      || result
        .get("cwd")
        .and_then(Value::as_str)
        .is_some_and(|value| PathBuf::from(value) != cwd)
    {
      return Err(InteractionError::uncertain(
        "Codex may have created a thread in an unexpected working directory",
      ));
    }
    let ephemeral = result["thread"]["ephemeral"].as_bool().ok_or_else(|| {
      InteractionError::uncertain("Codex may have created a thread, but returned no persistence identity")
    })?;
    if expected_ephemeral.is_some_and(|expected| expected != ephemeral) {
      return Err(InteractionError::uncertain(
        "Codex may have created a thread with unexpected persistence settings",
      ));
    }
    let history_path = parsed.thread.path.map(PathBuf::from);
    if history_path.as_ref().is_some_and(|path| !path.is_absolute()) || !ephemeral && history_path.is_none() {
      return Err(InteractionError::uncertain(
        "Codex may have created a thread, but returned no absolute history location",
      ));
    }
    let target = self.bind_thread(result, None)?;
    if !managed.view_image_policy.is_inherited() {
      self.verify_disabled_view_image(&target).await?;
    }
    if let Some(dynamic) = dynamic {
      self
        .enroll_dynamic_tools(&target, dynamic)
        .map_err(|_| InteractionError::uncertain("Could not confirm dynamic tools on the new Codex thread"))?;
    }
    Ok(CreatedThread {
      target,
      working_directory: cwd,
      history_path,
      ephemeral,
    })
  }

  async fn start_thread(
    &self,
    mut options: ThreadOptions,
    managed: ManagedThreadConfig<'_>,
    native_dynamic_tools: Option<&Value>,
  ) -> Result<Value, InteractionError> {
    self.inner.ensure_open()?;
    if options.cwd.as_ref().is_some_and(|path| !path.is_absolute()) {
      return Err(InteractionError::invalid("Codex thread cwd must be absolute"));
    }
    if self.inner.connection == Connection::CliDaemon
      && (!options.config.is_empty() || options.approval_policy.is_some() || options.sandbox.is_some())
    {
      return Err(InteractionError::unsupported(
        "The shared daemon inherits thread settings and policies from the Codex CLI",
      ));
    }
    self.apply_web_search_policy(&mut options.config, managed.web_search_policy)?;
    self.apply_view_image_policy(&mut options.config, managed.view_image_policy)?;
    let roles = self.managed_roles()?;
    if let Some(roles) = &roles {
      let cwd = managed_thread_cwd(options.cwd.as_deref())?;
      roles.apply(Path::new(cwd), &mut options.config)?;
    }
    if let Some(servers) = managed.mcp_servers.filter(|servers| !servers.is_empty()) {
      if options
        .config
        .keys()
        .any(|key| key == "mcp_servers" || key.starts_with("mcp_servers."))
      {
        return Err(InteractionError::invalid(
          "Codex managed MCP conflicts with a thread config override",
        ));
      }
      self.validate_managed_mcp(servers)?;
      let cwd = managed_thread_cwd(options.cwd.as_deref())?;
      self.preflight_managed_mcp(cwd, servers).await?;
      options.config.insert("mcp_servers".into(), json!(servers));
    }
    let mut params = json!({});
    for (key, value) in [
      ("cwd", options.cwd.map(|path| json!(path))),
      ("model", options.model.map(Value::String)),
      ("modelProvider", options.model_provider.map(Value::String)),
      ("approvalPolicy", options.approval_policy.map(Value::String)),
      ("sandbox", options.sandbox.map(Value::String)),
      ("ephemeral", options.ephemeral.map(Value::Bool)),
    ] {
      if let Some(value) = value {
        params[key] = value;
      }
    }
    if !options.config.is_empty() {
      params["config"] = json!(options.config);
    }
    if let Some(tools) = native_dynamic_tools {
      params["dynamicTools"] = tools.clone();
    }
    self.prepare_view_image_open(managed.view_image_policy).await?;
    self
      .open_thread_rpc(
        "thread/start",
        params,
        roles.is_some(),
        native_dynamic_tools.is_some(),
        managed.view_image_policy,
        None,
      )
      .await
  }

  pub async fn resume_thread(&self, session_id: &str) -> Result<SessionTarget, InteractionError> {
    self
      .resume_thread_with_web_search_policy(session_id, wire::CodexWebSearchPolicy::Inherit)
      .await
  }

  /// Apply the managed policy when opening a thread from its native history.
  pub async fn resume_thread_with_web_search_policy(
    &self,
    session_id: &str,
    policy: wire::CodexWebSearchPolicy,
  ) -> Result<SessionTarget, InteractionError> {
    self
      .resume_thread_with_managed_config(session_id, None, None, policy.into())
      .await
      .map_err(ManagedThreadResumeError::into_interaction_error)
  }

  /// Resume a plain legacy rollout already verified and canonicalized by the host.
  /// Only a managed local server may receive the host path.
  pub async fn resume_thread_from_rollout(
    &self,
    session_id: &str,
    path: &Path,
  ) -> Result<SessionTarget, InteractionError> {
    self
      .resume_thread_from_rollout_with_web_search_policy(session_id, path, wire::CodexWebSearchPolicy::Inherit)
      .await
  }

  /// Apply the managed policy when opening a host-verified plain rollout.
  pub async fn resume_thread_from_rollout_with_web_search_policy(
    &self,
    session_id: &str,
    path: &Path,
    policy: wire::CodexWebSearchPolicy,
  ) -> Result<SessionTarget, InteractionError> {
    self
      .resume_thread_with_managed_config(session_id, None, Some(path), policy.into())
      .await
      .map_err(ManagedThreadResumeError::into_interaction_error)
  }

  /// The host may supply a verified cwd from exact native history. Otherwise
  /// read the existing thread metadata before checking the workspace config.
  pub async fn resume_thread_with_managed_config(
    &self,
    session_id: &str,
    verified_cwd: Option<&Path>,
    rollout_path: Option<&Path>,
    managed: ManagedThreadConfig<'_>,
  ) -> Result<SessionTarget, ManagedThreadResumeError> {
    use ManagedThreadResumeError::{Native, NotActivated};

    let path = rollout_path
      .map(|path| {
        if self.inner.descriptor.ownership != Ownership::Managed {
          return Err(InteractionError::unsupported(
            "A host rollout path requires a locally managed Codex runtime",
          ));
        }
        path
          .to_str()
          .filter(|_| path.is_absolute() && path.extension().and_then(|extension| extension.to_str()) == Some("jsonl"))
          .ok_or_else(|| InteractionError::invalid("A Codex rollout path must be an absolute Unicode .jsonl path"))
      })
      .transpose()
      .map_err(NotActivated)?;
    self.inner.ensure_open().map_err(NotActivated)?;
    if !mapping::valid_id(session_id) {
      return Err(NotActivated(InteractionError::invalid("Invalid Codex thread ID")));
    }
    let dynamic = self
      .managed_dynamic_tools(managed.dynamic_tools)
      .map_err(NotActivated)?;
    let dynamic_history = if dynamic.is_some() {
      managed_thread_cwd(verified_cwd).map_err(NotActivated)?;
      self
        .require_compatible_dynamic_thread(session_id, dynamic.as_ref())
        .map_err(NotActivated)?;
      Some(
        managed
          .dynamic_tools_history
          .and_then(rollout_path::logical_rollout_path)
          .ok_or_else(|| {
            NotActivated(InteractionError::invalid(
              "Managed Codex dynamic tools require an exact verified rollout source",
            ))
          })?,
      )
    } else {
      None
    };
    let mut config = BTreeMap::new();
    self
      .apply_web_search_policy(&mut config, managed.web_search_policy)
      .map_err(NotActivated)?;
    self
      .apply_view_image_policy(&mut config, managed.view_image_policy)
      .map_err(NotActivated)?;
    self
      .require_view_image_resume_scope(session_id, managed.view_image_policy)
      .map_err(NotActivated)?;
    let servers = managed.mcp_servers.filter(|servers| !servers.is_empty());
    if let Some(servers) = servers {
      self.validate_managed_mcp(servers).map_err(NotActivated)?;
    }
    let roles = self.managed_roles().map_err(NotActivated)?;
    let cwd = if servers.is_some() || roles.is_some() {
      let read_cwd = if verified_cwd.is_none() {
        Some(self.read_managed_thread_cwd(session_id).await.map_err(NotActivated)?)
      } else {
        None
      };
      let cwd = managed_thread_cwd(verified_cwd.or(read_cwd.as_deref())).map_err(NotActivated)?;
      if let Some(roles) = &roles {
        roles.apply(Path::new(cwd), &mut config).map_err(NotActivated)?;
      }
      if let Some(servers) = servers {
        self.preflight_managed_mcp(cwd, servers).await.map_err(NotActivated)?;
        config.insert("mcp_servers".into(), json!(servers));
      }
      Some(cwd.to_owned())
    } else if !managed.view_image_policy.is_inherited() || dynamic.is_some() {
      verified_cwd
        .map(|cwd| managed_thread_cwd(Some(cwd)).map(str::to_owned))
        .transpose()
        .map_err(NotActivated)?
    } else {
      None
    };
    let params = serde_json::to_value(wire::ThreadResumeParams {
      thread_id: session_id.into(),
      path: path.map(str::to_owned),
      cwd: cwd.clone(),
      config: (!config.is_empty()).then_some(config),
      exclude_turns: true,
      ..Default::default()
    })
    .map_err(|_| NotActivated(InteractionError::invalid("Invalid Codex thread resume configuration")))?;
    self
      .prepare_view_image_open(managed.view_image_policy)
      .await
      .map_err(NotActivated)?;
    let result = self
      .open_thread_rpc(
        "thread/resume",
        params,
        roles.is_some(),
        dynamic.is_some(),
        managed.view_image_policy,
        Some(session_id),
      )
      .await
      .map_err(|error| {
        if (!managed.view_image_policy.is_inherited() || dynamic.is_some()) && view_image_open_not_sent(&error) {
          NotActivated(error)
        } else {
          Native(error)
        }
      })?;
    if (!managed.view_image_policy.is_inherited() || dynamic.is_some())
      && cwd
        .as_deref()
        .is_some_and(|expected| result["thread"]["cwd"].as_str() != Some(expected))
    {
      return Err(Native(InteractionError::uncertain(
        "Codex resumed a thread in an unexpected working directory",
      )));
    }
    if dynamic_history.is_some_and(|expected| {
      result["thread"]["path"]
        .as_str()
        .and_then(|path| rollout_path::logical_rollout_path(Path::new(path)))
        != Some(expected)
    }) {
      return Err(Native(InteractionError::uncertain(
        "Codex returned a different rollout source for managed dynamic tools",
      )));
    }
    let target = self.bind_thread(result, Some(session_id)).map_err(Native)?;
    if !managed.view_image_policy.is_inherited() {
      self.verify_disabled_view_image(&target).await.map_err(Native)?;
    }
    if let Some(dynamic) = dynamic {
      self.enroll_dynamic_tools(&target, dynamic).map_err(|_| {
        Native(InteractionError::uncertain(
          "Could not confirm dynamic tools on the resumed Codex thread",
        ))
      })?;
    }
    Ok(target)
  }

  fn managed_roles(&self) -> Result<Option<Arc<subagents::RoleOverlay>>, InteractionError> {
    let roles = self.inner.transport.role_overlay();
    if roles.is_some()
      && !self
        .inner
        .server_version()
        .is_some_and(|version| version >= Version::parse("0.163.0-alpha.11").expect("valid Codex version"))
    {
      return Err(InteractionError::unsupported(
        "This Codex app-server does not support managed subagent roles",
      ));
    }
    Ok(roles)
  }

  async fn open_thread_rpc(
    &self,
    method: &str,
    params: Value,
    has_private_roles: bool,
    has_dynamic_tools: bool,
    view_image_policy: wire::CodexViewImagePolicy,
    resume_id: Option<&str>,
  ) -> Result<Value, InteractionError> {
    let epoch = Some(self.inner.epoch());
    let transport = &self.inner.transport;
    if !view_image_policy.is_inherited() {
      transport
        .stage_thread_open(method, params, epoch)
        .await
        .map_err(|error| {
          if view_image_open_not_sent(&error)
            || resume_id.is_some_and(|id| classify_thread_resume_failure(id, &error) != ThreadResumeFailure::Other)
          {
            self.release_unactivated_view_image_open();
            return error;
          }
          // A generic error from Codex can arrive after it has created or loaded
          // the thread. Preserve the unresolved reservation and mask diagnostics.
          InteractionError::uncertain("Codex did not confirm opening the thread with the managed image viewer policy")
        })
    } else if has_private_roles || has_dynamic_tools {
      transport
        .rpc_private_with_context(method, params, true, epoch)
        .await
        .map_err(|error| {
          if resume_id.is_some_and(|id| classify_thread_resume_failure(id, &error) != ThreadResumeFailure::Other) {
            return error;
          }
          if has_dynamic_tools {
            let kind = if view_image_open_not_sent(&error) {
              error.kind
            } else {
              ErrorKind::Uncertain
            };
            return InteractionError::new(
              kind,
              "Could not confirm opening the thread with managed Codex dynamic tools",
            );
          }
          InteractionError::new(
            error.kind,
            "Could not open the thread with managed Codex subagent roles",
          )
        })
    } else {
      transport.rpc_with_context(method, params, true, epoch).await
    }
  }

  /// Whether exact thread working-directory verification is required on cold bind.
  pub fn has_managed_subagents(&self) -> bool {
    self.inner.transport.role_overlay().is_some()
  }

  fn apply_web_search_policy(
    &self,
    config: &mut BTreeMap<String, Value>,
    policy: wire::CodexWebSearchPolicy,
  ) -> Result<(), InteractionError> {
    if policy.is_inherited() {
      return Ok(());
    }
    if self.inner.descriptor.ownership != Ownership::Managed {
      return Err(InteractionError::unsupported(
        "A Codex web-search policy requires a locally managed app-server",
      ));
    }
    // Codex 0.82.0 supports the typed web_search mode and config
    // overrides for both start and resume. Older peers may ignore the key.
    if !self
      .inner
      .server_version()
      .is_some_and(|version| version >= Version::new(0, 82, 0))
    {
      return Err(InteractionError::unsupported(
        "This Codex app-server does not support a managed web-search policy",
      ));
    }
    config.insert("web_search".into(), json!("disabled"));
    Ok(())
  }

  fn bind_thread(&self, result: Value, expected: Option<&str>) -> Result<SessionTarget, InteractionError> {
    let thread = result
      .get("thread")
      .ok_or_else(|| InteractionError::uncertain("Codex may have loaded a thread, but returned no identity"))?;
    let id = thread
      .get("id")
      .and_then(Value::as_str)
      .filter(|id| mapping::valid_id(id))
      .map(str::to_owned)
      .ok_or_else(|| InteractionError::uncertain("Codex returned an invalid thread identity"))?;
    if expected.is_some_and(|expected| expected != id) {
      return Err(InteractionError::uncertain("Codex resumed an unexpected thread"));
    }
    // Thread responses are applied by the ordered event pump before waking
    // their caller; applying the returned snapshot here could overwrite a
    // newer notification that has already been processed.
    Ok(SessionTarget {
      runtime_id: self.inner.descriptor.runtime_id.clone(),
      instance_id: self.inner.descriptor.instance_id.clone(),
      session_id: Some(id),
    })
  }

  async fn read_thread_metadata(&self, id: &str, include_turns: bool) -> Result<wire::Thread, InteractionError> {
    let epoch = self.inner.epoch();
    let result = self
      .inner
      .transport
      .rpc_with_context(
        "thread/read",
        json!({"threadId":id,"includeTurns":include_turns}),
        false,
        Some(epoch),
      )
      .await?;
    let parsed: wire::ThreadReadResponse = serde_json::from_value(result)
      .map_err(|_| InteractionError::unavailable("Codex returned an incompatible thread response"))?;
    if parsed.thread.id != id {
      return Err(InteractionError::new(
        ErrorKind::StaleTarget,
        "Codex returned a different thread",
      ));
    }
    Ok(parsed.thread)
  }

  fn thread_record(&self, id: &str) -> Result<SessionRecord, InteractionError> {
    self
      .inner
      .snapshot
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .sessions
      .get(id)
      .cloned()
      .ok_or_else(|| InteractionError::unavailable("Codex thread state is unavailable"))
  }

  async fn read_thread(&self, id: &str, include_turns: bool) -> Result<SessionRecord, InteractionError> {
    self.read_thread_metadata(id, include_turns).await?;
    self.thread_record(id)
  }

  /// Inspect a live turn without loading or subscribing to the saved thread.
  pub async fn inspect_active_thread(&self, id: &str) -> Result<ActiveThread, InteractionError> {
    self.inner.ensure_open()?;
    if !mapping::valid_id(id) {
      return Err(InteractionError::invalid("Invalid Codex thread ID"));
    }
    let native = self.read_thread_metadata(id, false).await?;
    let record = self.thread_record(id)?;
    if record.state.status != ExecutionState::Running {
      return Err(no_active_turn());
    }
    let turn_id = match record.turn_id {
      Some(turn_id) => turn_id,
      None => {
        self.read_latest_turn(id).await?;
        self.cached_active_turn(id).ok_or_else(no_active_turn)?
      }
    };
    if !mapping::valid_id(&turn_id) {
      return Err(InteractionError::unavailable(
        "Codex returned an invalid active turn ID",
      ));
    }
    Ok(ActiveThread {
      target: SessionTarget {
        runtime_id: self.inner.descriptor.runtime_id.clone(),
        instance_id: self.inner.descriptor.instance_id.clone(),
        session_id: Some(native.id),
      },
      turn_id,
      working_directory: native.cwd.map(PathBuf::from),
      history_path: native.path.map(PathBuf::from),
    })
  }

  /// Steer the exact turn observed by `inspect_active_thread` on this connection.
  pub async fn steer_active_thread(
    &self,
    thread: ActiveThread,
    request_id: String,
    text: String,
  ) -> Result<InputReceipt, InteractionError> {
    let request = InteractionRequest {
      request_id,
      target: thread.target,
      command: Command::Message {
        input: MessageInput {
          text,
          expected_revision: Some(thread.turn_id.clone()),
          ..Default::default()
        },
        delivery: DeliveryMode::Steer,
      },
    };
    match self
      .execute_scoped_request(request, ControlScope::ObservedActiveTurn)
      .await?
    {
      Reply::Admission(receipt)
        if receipt.disposition == InputDisposition::Steered
          && receipt.native_id.as_deref() == Some(thread.turn_id.as_str()) =>
      {
        Ok(receipt)
      }
      _ => Err(InteractionError::uncertain(
        "Codex did not confirm steering for the selected turn",
      )),
    }
  }

  async fn perform(&self, request: &InteractionRequest, scope: ControlScope) -> Result<Reply, InteractionError> {
    self.inner.check_target(&request.target)?;
    let session = request.target.session_id.as_deref();
    if request.command.is_mutation() {
      let id = session.ok_or_else(|| InteractionError::invalid("Codex mutations require an explicit thread ID"))?;
      let snapshot = self.inner.snapshot.lock().unwrap_or_else(|error| error.into_inner());
      if snapshot.staged_threads.contains(id) || (scope == ControlScope::BoundThread && !snapshot.bound.contains(id)) {
        return Err(InteractionError::new(
          ErrorKind::StaleTarget,
          "Explicitly create or resume this thread before controlling it; inspection does not subscribe to live requests",
        ));
      }
    }
    match &request.command {
      Command::Models => {
        let mut result = Vec::new();
        let mut cursor: Option<String> = None;
        let mut cursors = std::collections::HashSet::new();
        for _ in 0..32 {
          let value = self
            .inner
            .transport
            .rpc("model/list", json!({"cursor":cursor,"limit":100}), false)
            .await?;
          let page: wire::ModelListResponse = serde_json::from_value(value)
            .map_err(|_| InteractionError::unavailable("Codex returned an incompatible model catalog"))?;
          if result.len() + page.data.len() > 2048 {
            return Err(InteractionError::unavailable("Codex model catalog exceeds its bound"));
          }
          for model in page.data.into_iter().filter(|model| !model.hidden) {
            result.push(ModelChoice {
              supports_images: model
                .input_modalities
                .as_ref()
                .is_some_and(|input| input.iter().any(|kind| kind == "image")),
              model: ModelIdentity {
                model_id: model.model,
                model_provider: None,
                display_name: Some(model.display_name),
              },
            });
          }
          cursor = page.next_cursor;
          if cursor.is_none() {
            return Ok(Reply::Models(result));
          }
          if !cursors.insert(cursor.clone()) {
            break;
          }
        }
        Err(InteractionError::unavailable(
          "Codex model pagination did not terminate",
        ))
      }
      Command::Metadata => {
        let record = if let Some(id) = session {
          Some(self.read_thread(id, false).await?)
        } else {
          None
        };
        Ok(Reply::Metadata(Metadata {
          name: record
            .as_ref()
            .and_then(|record| record.name.clone())
            .or_else(|| Some("Codex app-server".into())),
          version: self
            .inner
            .initialize
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get("userAgent")
            .and_then(Value::as_str)
            .map(str::to_owned),
          model: record.and_then(|record| record.state.model),
          ..Metadata::default()
        }))
      }
      Command::State => {
        let id = session.ok_or_else(|| InteractionError::invalid("Codex state requires a native thread ID"))?;
        Ok(Reply::State(self.read_thread(id, false).await?.state))
      }
      Command::PendingInteractions => {
        let snapshot = self.inner.snapshot.lock().unwrap_or_else(|error| error.into_inner());
        Ok(Reply::Interactions(
          snapshot
            .interactions
            .values()
            .filter(|record| {
              !record.responding && (session.is_none() || record.interaction.session_id.as_deref() == session)
            })
            .map(|record| record.interaction.clone())
            .collect(),
        ))
      }
      Command::PendingChildInteractions => self.pending_child_interactions(&request.target).await,
      Command::RespondChild {
        child_session_id,
        interaction_id,
        response,
      } => {
        self
          .respond_child_interaction(&request.target, child_session_id, interaction_id, response)
          .await
      }
      Command::Message { input, delivery } => {
        let id = session.ok_or_else(|| InteractionError::invalid("Codex messages require an explicit thread ID"))?;
        if input.model.is_some() {
          return Err(InteractionError::unsupported(
            "Codex turn/start applies model overrides while steering; atomic model-on-send is unavailable",
          ));
        }
        if matches!(
          delivery,
          DeliveryMode::Prompt | DeliveryMode::Start | DeliveryMode::Guide | DeliveryMode::Queue
        ) {
          return Err(InteractionError::unsupported(
            "Codex supports start_or_steer and strict steer; strict start, advisory guide and automatic follow-up queue are unavailable",
          ));
        }
        if input.expected_revision.is_some() && *delivery != DeliveryMode::Steer {
          return Err(InteractionError::unsupported(
            "Codex revision preconditions require strict steering",
          ));
        }
        let input_items = mapping::input(input)?;
        let (method, params, expected_turn) = if *delivery == DeliveryMode::Steer {
          let turn = self.active_turn(id).await?;
          if input
            .expected_revision
            .as_ref()
            .is_some_and(|expected| expected != &turn)
          {
            return Err(InteractionError::new(ErrorKind::Conflict, "Codex active turn changed"));
          }
          (
            "turn/steer",
            json!({"threadId":id,"expectedTurnId":turn,"input":input_items}),
            Some(turn),
          )
        } else {
          ("turn/start", json!({"threadId":id,"input":input_items}), None)
        };
        let value = self.inner.transport.rpc(method, params, true).await?;
        let turn_id = if *delivery == DeliveryMode::Steer {
          value.get("turnId")
        } else {
          value.get("turn").and_then(|turn| turn.get("id"))
        }
        .and_then(Value::as_str)
        .filter(|id| mapping::valid_id(id))
        .map(str::to_owned)
        .ok_or_else(|| InteractionError::uncertain("Codex may have accepted input, but returned no valid turn ID"))?;
        if expected_turn.as_deref().is_some_and(|expected| expected != turn_id) {
          return Err(InteractionError::uncertain(
            "Codex acknowledged steering for a different turn",
          ));
        }
        Ok(Reply::Admission(InputReceipt {
          disposition: if *delivery == DeliveryMode::Steer {
            InputDisposition::Steered
          } else {
            InputDisposition::Accepted
          },
          model: None,
          model_ignored: false,
          native_id: Some(turn_id),
        }))
      }
      Command::EditLastMessage { .. } => Err(InteractionError::unsupported(
        "Codex adapter does not support editing the last user message",
      )),
      Command::ListMcpServers | Command::ReplaceMcpServers { .. } => Err(InteractionError::unsupported(
        "This adapter does not expose MCP configuration for a single session",
      )),
      Command::ListSubagents => self.list_subagents(&request.target).await.map(Reply::Subagents),
      Command::CancelSubagent { .. } => Err(InteractionError::unsupported(
        "This adapter does not expose native Codex subagent cancellation",
      )),
      Command::CancelTurn { execution_id } => {
        let id =
          session.ok_or_else(|| InteractionError::invalid("Codex cancellation requires an explicit thread ID"))?;
        let turn = self.active_turn(id).await?;
        if execution_id.as_ref().is_some_and(|expected| expected != &turn) {
          return Err(InteractionError::new(
            ErrorKind::StaleTarget,
            "The active Codex turn changed",
          ));
        }
        self
          .inner
          .transport
          .rpc("turn/interrupt", json!({"threadId":id,"turnId":turn}), true)
          .await?;
        Ok(Reply::Acknowledged)
      }
      Command::Respond {
        interaction_id,
        response,
      } => {
        let id = session.ok_or_else(|| InteractionError::invalid("Codex replies require an explicit thread ID"))?;
        self.respond_to_pending(id, interaction_id, response).await
      }
    }
  }

  async fn active_turn(&self, id: &str) -> Result<String, InteractionError> {
    if let Some(turn) = self.cached_active_turn(id) {
      return Ok(turn);
    }
    // Late attachments inspect one turn's metadata, never a full history.
    self.read_thread(id, false).await?;
    if let Some(turn) = self.cached_active_turn(id) {
      return Ok(turn);
    }
    self.read_latest_turn(id).await?;
    self.cached_active_turn(id).ok_or_else(no_active_turn)
  }

  fn cached_active_turn(&self, id: &str) -> Option<String> {
    self
      .inner
      .snapshot
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .sessions
      .get(id)
      .filter(|record| record.state.status == ExecutionState::Running)
      .and_then(|record| record.turn_id.clone())
  }

  async fn read_latest_turn(&self, id: &str) -> Result<(), InteractionError> {
    let epoch = self.inner.epoch();
    self
      .inner
      .transport
      .rpc_with_context(
        "thread/turns/list",
        json!({"threadId":id,"limit":1,"sortDirection":"desc","itemsView":"notLoaded"}),
        false,
        Some(epoch),
      )
      .await?;
    Ok(())
  }

  async fn execute_request(&self, request: InteractionRequest) -> Result<Reply, InteractionError> {
    self.execute_scoped_request(request, ControlScope::BoundThread).await
  }

  async fn execute_scoped_request(
    &self,
    request: InteractionRequest,
    scope: ControlScope,
  ) -> Result<Reply, InteractionError> {
    self.inner.check_identity(&request.target)?;
    if !mapping::valid_id(&request.request_id) {
      return Err(InteractionError::invalid("Invalid Codex request ID"));
    }
    if !request.command.is_mutation() {
      return self.perform(&request, scope).await;
    }
    let fingerprint: [u8; 32] =
      Sha256::digest(serde_json::to_vec(&request).map_err(|_| InteractionError::invalid("Invalid Codex request"))?)
        .into();
    {
      let mut snapshot = self.inner.snapshot.lock().unwrap_or_else(|error| error.into_inner());
      let admission = snapshot
        .receipts
        .admit(
          request.request_id.clone(),
          self.inner.descriptor.instance_id.clone(),
          fingerprint,
          Ok(Reply::Pending),
        )
        .map_err(|error| {
          InteractionError::new(
            ErrorKind::Conflict,
            format!("Codex admission receipt unavailable: {error:?}"),
          )
        })?;
      if let ReceiptAdmission::Replay(result) = admission {
        return result;
      }
    }
    let adapter = self.clone();
    tokio::spawn(async move {
      let result = adapter.perform(&request, scope).await;
      let mut snapshot = adapter.inner.snapshot.lock().unwrap_or_else(|error| error.into_inner());
      if result
        .as_ref()
        .err()
        .is_some_and(|error| error.kind == ErrorKind::Uncertain)
      {
        snapshot.receipts.retain_outcome(&request.request_id, result.clone());
      } else {
        snapshot.receipts.complete(&request.request_id, result.clone());
      }
      result
    })
    .await
    .map_err(|_| InteractionError::uncertain("Codex admission task was interrupted"))?
  }
}

fn managed_thread_cwd(path: Option<&Path>) -> Result<&str, InteractionError> {
  path
    .filter(|path| path.is_absolute())
    .and_then(Path::to_str)
    .filter(|cwd| !cwd.contains('\0'))
    .ok_or_else(|| {
      InteractionError::invalid("Managed Codex thread overrides require a verified absolute working directory")
    })
}

fn view_image_open_not_sent(error: &InteractionError) -> bool {
  // The staged transport uses these kinds before writing. Partial writes,
  // missing replies and malformed thread acknowledgments are Uncertain.
  matches!(error.kind, ErrorKind::InvalidRequest | ErrorKind::Unavailable)
}

fn no_active_turn() -> InteractionError {
  InteractionError::new(
    ErrorKind::Conflict,
    "Codex has no known active turn to steer or interrupt",
  )
}

fn params_session(native: &Value) -> Option<String> {
  native.get("params")?.get("threadId")?.as_str().map(str::to_owned)
}
fn validate_options(options: &EndpointOptions) -> Result<(), InteractionError> {
  if !mapping::valid_id(&options.runtime_id)
    || !mapping::valid_id(&options.instance_id)
    || options.request_timeout.is_zero()
    || options.request_timeout > Duration::from_secs(300)
  {
    Err(InteractionError::invalid(
      "Codex needs valid runtime identities and a bounded request timeout",
    ))
  } else {
    Ok(())
  }
}
fn capabilities() -> Capabilities {
  let mut result = Capabilities::default()
    .with(Operation::Metadata)
    .with(Operation::State)
    .with(Operation::Models)
    .with(Operation::Message)
    .with(Operation::Steer)
    .with(Operation::CancelTurn)
    .with(Operation::Respond)
    .with(Operation::PendingInteractions);
  result.operations.insert(
    Operation::Queue,
    Capability::unavailable("Codex does not expose automatic native follow-up delivery through turn/start"),
  );
  result
}
impl InteractionAdapter for CodexAdapter {
  fn descriptor(&self) -> RuntimeDescriptor {
    let mut descriptor = self.inner.descriptor.clone();
    descriptor.capabilities.named_mcp_server_status = self.supports_named_mcp_server_status();
    if self.native_roster_supported() {
      descriptor.capabilities = descriptor
        .capabilities
        .with(Operation::ListSubagents)
        .with(Operation::ChildInteractions);
    }
    descriptor
  }
  fn execute(&self, request: InteractionRequest) -> AdapterFuture<'_, Result<Reply, InteractionError>> {
    Box::pin(self.execute_request(request))
  }
  fn codex_mcp_server_status<'a>(
    &'a self,
    target: &'a SessionTarget,
    server_name: &'a str,
  ) -> AdapterFuture<'a, Result<CodexMcpServerState, InteractionError>> {
    Box::pin(self.named_mcp_server_status(target, server_name))
  }
  fn pending_app_tool_calls<'a>(
    &'a self,
    target: &'a SessionTarget,
  ) -> AdapterFuture<'a, Result<Vec<AppToolCall>, InteractionError>> {
    Box::pin(async move { self.pending_dynamic_tool_calls(target) })
  }
  fn respond_to_app_tool_call<'a>(
    &'a self,
    target: &'a SessionTarget,
    call_id: &'a str,
    request_id: &'a str,
    result: &'a AppToolResult,
  ) -> AdapterFuture<'a, Result<AppToolReceiptStatus, InteractionError>> {
    Box::pin(self.respond_dynamic_tool_call(target, call_id, request_id, result))
  }
  fn app_tool_receipt<'a>(
    &'a self,
    target: &'a SessionTarget,
    call_id: &'a str,
    request_id: &'a str,
    result: &'a AppToolResult,
  ) -> AdapterFuture<'a, Result<AppToolReceiptStatus, InteractionError>> {
    Box::pin(async move { self.dynamic_tool_receipt(target, call_id, request_id, result) })
  }
  fn subscribe(&self) -> broadcast::Receiver<RuntimeEvent> {
    self.inner.events.subscribe()
  }
  fn close(&self) -> AdapterFuture<'_, Result<(), InteractionError>> {
    Box::pin(async {
      self.inner.human_commands.cancel_all();
      self.inner.transport.close().await
    })
  }
}
impl Drop for Inner {
  fn drop(&mut self) {
    if let Some(pump) = self.pump.get_mut().unwrap_or_else(|error| error.into_inner()).take() {
      pump.abort();
    }
  }
}

#[cfg(test)]
mod human_tests;
#[cfg(test)]
mod tests;
