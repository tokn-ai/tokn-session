//! Managed Grok CLI interaction through ACP v1.
mod coordinator_mcp;
mod grok;
mod mcp;
mod models;
mod permissions;
mod plugins;
mod queue;
mod session;
mod subagents;
mod transport;

use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::{
  collections::BTreeMap,
  fmt,
  path::PathBuf,
  sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicBool, AtomicU64, Ordering},
  },
};
use tokio::sync::{Mutex as AsyncMutex, broadcast, watch};
use tokn_acp_protocol as acp;
use tokn_grok_protocol::{GrokWebPolicy, acp as grok_acp, subagents::GrokSubagent};
use tokn_interaction_core::*;

pub struct LaunchOptions {
  pub runtime_id: String,
  pub executable: PathBuf,
  pub arguments: Vec<String>,
  pub directory: PathBuf,
  pub environment: BTreeMap<String, String>,
}

/// A startup failure with evidence that the runtime slot can be released.
#[derive(Debug)]
pub struct GrokLaunchError {
  pub error: InteractionError,
  /// The launch stopped before spawning, or the spawned child was reaped.
  pub cleanup_confirmed: bool,
}

impl GrokLaunchError {
  fn not_started(error: InteractionError) -> Self {
    Self {
      error,
      cleanup_confirmed: true,
    }
  }
}

impl fmt::Display for GrokLaunchError {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    self.error.fmt(formatter)
  }
}

impl std::error::Error for GrokLaunchError {
  fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
    Some(&self.error)
  }
}

#[derive(Clone, Debug)]
pub struct CreatedSession {
  pub target: SessionTarget,
  pub working_directory: PathBuf,
}

#[derive(Clone)]
pub struct GrokAdapter {
  inner: Arc<Inner>,
  _lease: Arc<Lease>,
}
struct Lease(Weak<Inner>);
impl Drop for Lease {
  fn drop(&mut self) {
    if let Some(inner) = self.0.upgrade() {
      inner.disconnect("Grok adapter was dropped");
    }
  }
}

struct Prompt {
  delivery: DeliveryMode,
  observed: bool,
  admission: watch::Sender<Option<Result<InputDisposition, InteractionError>>>,
}
struct Session {
  state: SessionState,
  models: Vec<ModelChoice>,
  model_route: models::Route,
  prompts: BTreeMap<String, Prompt>,
  queue: Option<queue::NativeQueue>,
  initial_mcp: Option<mcp::McpBaseline>,
}
struct Inner {
  descriptor: Mutex<RuntimeDescriptor>,
  directory: PathBuf,
  transport: transport::Transport,
  package: Option<plugins::ProcessPackage>,
  native: Mutex<acp::AgentCapabilities>,
  agent: Mutex<Option<acp::AgentInfo>>,
  root_questions: AtomicBool,
  sessions: Mutex<BTreeMap<String, Session>>,
  binding: AsyncMutex<()>,
  dispatch: Arc<AsyncMutex<()>>,
  permissions: Mutex<permissions::Permissions>,
  coordinator_mcp: Option<coordinator_mcp::CoordinatorMcp>,
  events: broadcast::Sender<RuntimeEvent>,
  sequence: AtomicU64,
  disconnected: AtomicBool,
}

impl GrokAdapter {
  pub async fn launch(options: LaunchOptions) -> Result<Self, InteractionError> {
    Self::launch_with_web_policy(options, GrokWebPolicy::Inherit).await
  }

  /// Start an owned Grok process with the requested native web tool policy.
  /// A non-default policy requires a verified Grok shell version.
  pub async fn launch_with_web_policy(
    options: LaunchOptions,
    web_policy: GrokWebPolicy,
  ) -> Result<Self, InteractionError> {
    Self::launch_with_web_policy_and_cleanup(options, web_policy)
      .await
      .map_err(|failure| failure.error)
  }

  /// Start an owned Grok process and report whether cleanup was confirmed on failure.
  pub async fn launch_with_web_policy_and_cleanup(
    options: LaunchOptions,
    web_policy: GrokWebPolicy,
  ) -> Result<Self, GrokLaunchError> {
    Self::launch_with_extensions_and_cleanup(options, web_policy, &[]).await
  }

  /// Start an owned process with native web settings and one private subagent package.
  pub async fn launch_with_extensions_and_cleanup(
    options: LaunchOptions,
    web_policy: GrokWebPolicy,
    subagents: &[GrokSubagent],
  ) -> Result<Self, GrokLaunchError> {
    Self::launch_inner(options, web_policy, subagents, None).await
  }

  /// Reserve a dedicated Grok process for one conversation using host-provided tools.
  pub async fn launch_coordinator(
    options: LaunchOptions,
    endpoint: CoordinatorToolEndpoint,
    web_policy: GrokWebPolicy,
  ) -> Result<Self, GrokLaunchError> {
    let coordinator_mcp = coordinator_mcp::CoordinatorMcp::new(endpoint).map_err(GrokLaunchError::not_started)?;
    Self::launch_inner(options, web_policy, &[], Some(coordinator_mcp)).await
  }

  async fn launch_inner(
    options: LaunchOptions,
    web_policy: GrokWebPolicy,
    subagents: &[GrokSubagent],
    coordinator_mcp: Option<coordinator_mcp::CoordinatorMcp>,
  ) -> Result<Self, GrokLaunchError> {
    if options.runtime_id.is_empty() || !options.directory.is_absolute() || !options.directory.is_dir() {
      return Err(GrokLaunchError::not_started(InteractionError::invalid(
        "Grok requires a runtime ID and absolute project directory",
      )));
    }
    validate_arguments(&options.arguments).map_err(GrokLaunchError::not_started)?;
    let directory = std::fs::canonicalize(&options.directory)
      .map_err(|_| GrokLaunchError::not_started(InteractionError::invalid("Grok project directory is unavailable")))?;
    let package = plugins::ProcessPackage::install(&directory, subagents).map_err(GrokLaunchError::not_started)?;
    // ACP launch can fail while installing async pipes after spawning.
    let (transport, stdout) = transport::Transport::launch(
      &options,
      web_policy,
      package.as_ref().map(plugins::ProcessPackage::path),
      coordinator_mcp.is_some(),
    )
    .map_err(|error| GrokLaunchError {
      error,
      cleanup_confirmed: false,
    })?;
    let (events, _) = broadcast::channel(256);
    let inner = Arc::new(Inner {
      descriptor: Mutex::new(RuntimeDescriptor {
        runtime_id: options.runtime_id,
        instance_id: uuid::Uuid::new_v4().to_string(),
        provider: Provider::Grok,
        ownership: Ownership::Managed,
        capabilities: Capabilities::default(),
      }),
      directory,
      transport,
      package,
      native: Mutex::new(Default::default()),
      agent: Mutex::new(None),
      root_questions: AtomicBool::new(false),
      sessions: Mutex::new(BTreeMap::new()),
      binding: AsyncMutex::new(()),
      dispatch: Arc::new(AsyncMutex::new(())),
      permissions: Mutex::new(Default::default()),
      coordinator_mcp,
      events,
      sequence: AtomicU64::new(1),
      disconnected: AtomicBool::new(false),
    });
    inner.transport.start_reader(stdout, Arc::downgrade(&inner));
    let mut initialize = json!({
      "protocolVersion":acp::PROTOCOL_VERSION,
      "clientCapabilities":{"fs":{"readTextFile":false,"writeTextFile":false},"terminal":false},
      "clientInfo":{"name":"tokn-session","version":env!("CARGO_PKG_VERSION")}
    });
    if inner.coordinator_mcp.is_some() {
      initialize["_meta"][grok_acp::SDK_MCP_CAPABILITY] = Value::Bool(true);
    }
    let initialized = inner.transport.call("initialize", initialize, false).await;
    let initialization = initialized.and_then(|value| {
      if inner.coordinator_mcp.is_some() && value["_meta"][grok_acp::SDK_MCP_CAPABILITY].as_bool() != Some(true) {
        return Err(InteractionError::unsupported(
          "Grok did not negotiate coordinator tools over reverse ACP",
        ));
      }
      let metadata = grok_acp::ResponseMetadata::from_response(&value);
      grok::verify_directory(metadata, &inner.directory)?;
      let mut result = decode::<acp::InitializeResult>(value.clone(), false)?;
      if result.protocol_version != acp::PROTOCOL_VERSION {
        return Err(InteractionError::unsupported(
          "Grok requires an unsupported ACP version",
        ));
      }
      if result.agent_info.is_none() {
        result.agent_info = grok::agent_info(metadata);
      }
      let grok_shell = value["_meta"]["grokShell"] == true;
      if !web_policy.is_inherited()
        && !(grok_shell && metadata.agent_version == Some(grok_acp::TESTED_WEB_POLICY_VERSION))
      {
        return Err(InteractionError::unsupported(
          "Disabling Grok's native web tools requires the verified Grok Build 1.0.96 shell",
        ));
      }
      if inner.package.is_some() && !plugins::supported(grok_shell, metadata.agent_version) {
        return Err(InteractionError::unsupported(
          "Private subagent packages require the verified Grok Build 1.0.96 shell",
        ));
      }
      let native_queue = queue::supported(grok_shell, metadata.agent_version);
      let child_permissions = grok_shell && metadata.agent_version == Some(grok_acp::TESTED_CHILD_PERMISSION_VERSION);
      let root_questions = grok_shell && metadata.agent_version == Some(grok_acp::TESTED_QUESTION_VERSION);
      Ok((result, grok_shell, native_queue, child_permissions, root_questions))
    });
    let (initialization, grok_shell, native_queue, child_permissions, root_questions) = match initialization {
      Ok(initialization) => initialization,
      Err(error) => {
        let cleanup_confirmed = inner.close_transport().await.is_ok();
        return Err(GrokLaunchError {
          error,
          cleanup_confirmed,
        });
      }
    };
    let mut capabilities = Capabilities::default()
      .with(Operation::Metadata)
      .with(Operation::State)
      .with(Operation::Models)
      .with(Operation::Message)
      .with(Operation::CancelTurn)
      .with(Operation::PendingInteractions)
      .with(Operation::Respond);
    if grok_shell {
      capabilities = capabilities.with(Operation::ListMcpServers);
      if inner.coordinator_mcp.is_none() {
        capabilities = capabilities
          .with(Operation::ReplaceMcpServers)
          .with(Operation::ListSubagents)
          .with(Operation::CancelSubagent);
      }
    }
    if native_queue {
      capabilities = capabilities.with(Operation::Queue);
    }
    if child_permissions && inner.coordinator_mcp.is_none() {
      capabilities = capabilities.with(Operation::ChildInteractions);
    }
    capabilities.image_input = initialization.agent_capabilities.prompt_capabilities.image;
    inner.descriptor.lock().unwrap().capabilities = capabilities;
    *inner.native.lock().unwrap() = initialization.agent_capabilities;
    *inner.agent.lock().unwrap() = initialization.agent_info;
    inner.root_questions.store(root_questions, Ordering::Release);
    let lease = Arc::new(Lease(Arc::downgrade(&inner)));
    Ok(Self { inner, _lease: lease })
  }

  /// Verify that these definitions match the isolated process configuration.
  pub fn validate_startup_subagents(&self, subagents: &[GrokSubagent]) -> Result<(), InteractionError> {
    self.inner.validate_startup_subagents(subagents)
  }

  pub async fn create_session(&self, model: Option<ModelIdentity>) -> Result<CreatedSession, InteractionError> {
    self.inner.bind(None, model, None, &[]).await
  }
  /// Configure client MCP servers on the native session creation request.
  /// The first prompt waits for these endpoints to become ready.
  pub async fn create_session_with_mcp(
    &self,
    model: Option<ModelIdentity>,
    servers: &[McpServer],
  ) -> Result<CreatedSession, InteractionError> {
    self.inner.bind(None, model, Some(servers), &[]).await
  }
  /// Create a session with the stated MCP baseline and exact startup package.
  pub async fn create_session_with_extensions(
    &self,
    model: Option<ModelIdentity>,
    servers: &[McpServer],
    subagents: &[GrokSubagent],
  ) -> Result<CreatedSession, InteractionError> {
    self.inner.bind(None, model, Some(servers), subagents).await
  }

  pub async fn resume_session(&self, native_id: &str) -> Result<CreatedSession, InteractionError> {
    validate_id(native_id)?;
    self.inner.bind(Some(native_id), None, None, &[]).await
  }
  /// Restore the client MCP servers for an exact native identity.
  /// Reusing a resident binding requires its original authorized baseline.
  pub async fn resume_session_with_mcp(
    &self,
    native_id: &str,
    servers: &[McpServer],
  ) -> Result<CreatedSession, InteractionError> {
    validate_id(native_id)?;
    self.inner.bind(Some(native_id), None, Some(servers), &[]).await
  }
  /// Reattach an exact native session with its configured private subagent definitions.
  /// Resident packages cannot be changed in place.
  pub async fn resume_session_with_extensions(
    &self,
    native_id: &str,
    servers: Option<&[McpServer]>,
    subagents: &[GrokSubagent],
  ) -> Result<CreatedSession, InteractionError> {
    validate_id(native_id)?;
    self.inner.bind(Some(native_id), None, servers, subagents).await
  }
  pub async fn close(&self) -> Result<(), InteractionError> {
    self.inner.disconnect("Grok runtime was closed");
    let _binding = self.inner.binding.lock().await;
    self.inner.close_transport().await
  }
}

impl Inner {
  fn validate_startup_subagents(&self, subagents: &[GrokSubagent]) -> Result<(), InteractionError> {
    plugins::ProcessPackage::check_definitions(self.package.as_ref(), subagents)
  }

  async fn close_transport(&self) -> Result<(), InteractionError> {
    self.transport.close().await?;
    if let Some(package) = &self.package {
      package.remove_after_reap();
    }
    Ok(())
  }

  fn check_extension_operation(&self, operation: Operation) -> Result<(), InteractionError> {
    if self.descriptor.lock().unwrap().capabilities.supports(operation) {
      Ok(())
    } else {
      Err(InteractionError::unsupported(
        "This Grok runtime does not expose the requested operation",
      ))
    }
  }

  fn supports_child_permissions(&self) -> bool {
    self
      .descriptor
      .lock()
      .unwrap()
      .capabilities
      .supports(Operation::ChildInteractions)
  }

  fn supports_root_questions(&self) -> bool {
    self.root_questions.load(Ordering::Acquire)
  }

  async fn extension_call(
    &self,
    operation: Operation,
    method: &str,
    params: Value,
    mutation: bool,
  ) -> Result<Value, InteractionError> {
    self.check_extension_operation(operation)?;
    let result = self.transport.call(method, params, mutation).await;
    if let Err(error) = &result
      && error.kind == ErrorKind::Unsupported
    {
      self.descriptor.lock().unwrap().capabilities.operations.insert(
        operation,
        Capability::unavailable("This Grok version does not support the requested operation"),
      );
    }
    let reply: grok_acp::ExtensionResult<Value> = decode(result?, mutation)?;
    match (reply.result, reply.error) {
      (Some(value), None) => Ok(value),
      _ if mutation => Err(InteractionError::uncertain(
        "Grok did not confirm the update; inspect current state before retrying",
      )),
      _ => Err(InteractionError::unavailable(
        "Grok could not complete the requested operation",
      )),
    }
  }

  fn check_target(&self, target: &SessionTarget) -> Result<(), InteractionError> {
    let descriptor = self.descriptor.lock().unwrap();
    if descriptor.runtime_id != target.runtime_id || descriptor.instance_id != target.instance_id {
      return Err(InteractionError::new(
        ErrorKind::StaleTarget,
        "Grok runtime instance changed",
      ));
    }
    if !self.transport.is_live() {
      return Err(InteractionError::unavailable("Grok runtime is disconnected"));
    }
    if target
      .session_id
      .as_ref()
      .is_some_and(|id| !self.sessions.lock().unwrap().contains_key(id))
    {
      return Err(InteractionError::new(
        ErrorKind::StaleTarget,
        "Grok session is not bound to this runtime",
      ));
    }
    Ok(())
  }
  fn target(&self, id: &str) -> SessionTarget {
    let descriptor = self.descriptor.lock().unwrap();
    SessionTarget {
      runtime_id: descriptor.runtime_id.clone(),
      instance_id: descriptor.instance_id.clone(),
      session_id: Some(id.into()),
    }
  }
  fn publish(&self, session_id: Option<String>, kind: RuntimeEventKind) {
    let descriptor = self.descriptor.lock().unwrap();
    let _ = self.events.send(RuntimeEvent {
      runtime_id: descriptor.runtime_id.clone(),
      instance_id: descriptor.instance_id.clone(),
      session_id,
      sequence: self.sequence.fetch_add(1, Ordering::Relaxed),
      kind,
    });
  }
  fn publish_state(&self, id: &str) {
    let state = self
      .sessions
      .lock()
      .unwrap()
      .get(id)
      .map(|session| session.state.clone());
    if let Some(state) = state {
      self.publish(Some(id.into()), RuntimeEventKind::State(state));
    }
  }
  fn disconnect(&self, reason: &str) {
    self.transport.terminate();
    if self.disconnected.swap(true, Ordering::SeqCst) {
      return;
    }
    let mut sessions = self.sessions.lock().unwrap();
    for session in sessions.values_mut() {
      session.state.status = ExecutionState::Stopped;
      for prompt in std::mem::take(&mut session.prompts).into_values() {
        prompt.admit(Err(InteractionError::uncertain(
          "Grok disconnected before confirming the prompt",
        )));
      }
    }
    drop(sessions);
    *self.permissions.lock().unwrap() = Default::default();
    self.publish(None, RuntimeEventKind::disconnected(reason));
  }
  async fn receive(&self, mut frame: Value) -> Result<(), InteractionError> {
    if frame.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
      return Err(InteractionError::unavailable("Grok sent an invalid ACP envelope"));
    }
    if (frame.get("result").is_some() && frame.get("error").is_some())
      || (frame.get("method").is_some() && (frame.get("result").is_some() || frame.get("error").is_some()))
    {
      return Err(InteractionError::unavailable("Grok sent an ambiguous ACP envelope"));
    }
    if let Some(id) = frame.get("id") {
      if frame.get("result").is_some() || frame.get("error").is_some() {
        if frame.get("error").is_some_and(|error| {
          !error.is_object() || error["code"].as_i64().is_none() || error["message"].as_str().is_none()
        }) {
          return Err(InteractionError::unavailable("Grok sent a malformed ACP error"));
        }
        self.transport.accept_reply(id, frame.clone());
        return Ok(());
      }
      if let Some(method) = frame.get("method").and_then(Value::as_str) {
        return self
          .receive_request(id.clone(), method, frame.get("params").cloned().unwrap_or(Value::Null))
          .await;
      }
    }
    let method = frame.get("method").and_then(Value::as_str);
    if method == Some(grok_acp::QUEUE_CHANGED_METHOD) {
      self.observe_queue(frame.get_mut("params").map(std::mem::take).unwrap_or(Value::Null))?;
      return Ok(());
    }
    if method == Some(grok_acp::SESSION_NOTIFICATION_METHOD)
      && (self.supports_child_permissions() || self.supports_root_questions())
    {
      self.observe_permission_notification(frame.get_mut("params").map(std::mem::take).unwrap_or(Value::Null));
      return Ok(());
    }
    if method != Some("session/update") {
      return Ok(());
    }
    let params = frame.get_mut("params").map(std::mem::take).unwrap_or(Value::Null);
    let generation = params["_meta"]["promptId"].as_str().map(str::to_owned);
    let live_prompt = if self.supports_child_permissions() || self.supports_root_questions() {
      grok_acp::live_permission_prompt(&params).map(str::to_owned)
    } else {
      None
    };
    let update: acp::SessionUpdate = decode(params, false)?;
    if self.supports_child_permissions()
      && let Some(prompt) = live_prompt.as_deref()
    {
      self.observe_child_permission_tool(&update.session_id, prompt, &update.update);
    }
    self.observe_model_update(&update.session_id, &update.update)?;
    let token = self
      .sessions
      .lock()
      .unwrap()
      .get(&update.session_id)
      .and_then(|session| {
        let active = session.active_managed_prompt()?;
        if session.queue.is_some() && generation.as_deref() != Some(active) {
          return None;
        }
        Some(active.to_owned())
      });
    let kind = update.update.get("sessionUpdate").and_then(Value::as_str).unwrap_or("");
    let Some(token) = token else {
      // An owned process may start autonomous work. Do not keep claiming idle.
      if matches!(
        kind,
        "agent_message_chunk" | "agent_thought_chunk" | "tool_call" | "tool_call_update"
      ) {
        let mut sessions = self.sessions.lock().unwrap();
        if let Some(session) = sessions.get_mut(&update.session_id) {
          if session.queue.is_none() && session.state.status == ExecutionState::Idle {
            session.state.status = ExecutionState::Unknown;
          }
        }
        drop(sessions);
        self.publish_state(&update.session_id);
      }
      return Ok(());
    };
    if self.supports_root_questions() && live_prompt.as_deref() == Some(token.as_str()) {
      self.observe_root_question_tool(&update.session_id, &token, &update.update);
    }
    self.observe_permission_update(&update.session_id, &token, &update.update);
    // Host-only live data includes a generation fence; public consumers must project safe fields.
    self.publish(
      Some(update.session_id),
      RuntimeEventKind::Native(json!({
        "protocol":"acp", "prompt_id":token, "update":update.update
      })),
    );
    Ok(())
  }
}

impl InteractionAdapter for GrokAdapter {
  fn descriptor(&self) -> RuntimeDescriptor {
    self.inner.descriptor.lock().unwrap().clone()
  }
  fn subscribe(&self) -> broadcast::Receiver<RuntimeEvent> {
    self.inner.events.subscribe()
  }
  fn close(&self) -> AdapterFuture<'_, Result<(), InteractionError>> {
    Box::pin(GrokAdapter::close(self))
  }
  fn execute(&self, request: InteractionRequest) -> AdapterFuture<'_, Result<Reply, InteractionError>> {
    Box::pin(async move {
      self.inner.check_target(&request.target)?;
      let id = request.target.session_id.as_deref();
      match request.command {
        Command::Metadata => {
          let agent = self.inner.agent.lock().unwrap();
          Ok(Reply::Metadata(Metadata {
            name: agent.as_ref().map(|a| a.name.clone()),
            version: agent.as_ref().map(|a| a.version.clone()),
            model: id.and_then(|id| {
              self
                .inner
                .sessions
                .lock()
                .unwrap()
                .get(id)
                .and_then(|s| s.state.model.clone())
            }),
            ..Default::default()
          }))
        }
        Command::Models => {
          let sessions = self.inner.sessions.lock().unwrap();
          let session = if let Some(id) = id {
            sessions.get(id)
          } else {
            sessions.values().next()
          };
          Ok(Reply::Models(
            session
              .ok_or_else(|| {
                InteractionError::unsupported("Connect a Grok session before inspecting its model catalog")
              })?
              .models
              .clone(),
          ))
        }
        Command::State => Ok(Reply::State(
          self
            .inner
            .sessions
            .lock()
            .unwrap()
            .get(required_session(id)?)
            .unwrap()
            .state
            .clone(),
        )),
        Command::Message { input, delivery } => {
          self
            .inner
            .message(required_session(id)?, input, delivery, request.request_id)
            .await
        }
        Command::EditLastMessage { .. } => Err(InteractionError::unsupported(
          "Grok Build adapter does not support editing the last user message",
        )),
        Command::CancelTurn => self.inner.cancel(required_session(id)?).await,
        Command::ListMcpServers => self
          .inner
          .list_mcp_servers(required_session(id)?)
          .await
          .map(Reply::McpServers),
        Command::ReplaceMcpServers { servers } => {
          self.inner.replace_mcp_servers(required_session(id)?, &servers).await?;
          Ok(Reply::Acknowledged)
        }
        Command::ListSubagents => self
          .inner
          .list_subagents(required_session(id)?)
          .await
          .map(Reply::Subagents),
        Command::CancelSubagent {
          subagent_id,
          child_session_id,
          execution_id: None,
        } => {
          self
            .inner
            .cancel_subagent(required_session(id)?, &subagent_id, &child_session_id)
            .await?;
          Ok(Reply::Acknowledged)
        }
        Command::CancelSubagent { .. } => Err(InteractionError::invalid("Grok does not accept a child execution ID")),
        Command::PendingInteractions => Ok(Reply::Interactions(
          self.inner.pending_permissions(required_session(id)?),
        )),
        Command::PendingChildInteractions => self.inner.pending_child_interactions(&request.target).await,
        Command::RespondChild {
          child_session_id,
          interaction_id,
          response,
        } => {
          self
            .inner
            .respond_child_permission(&request.target, &child_session_id, &interaction_id, response)
            .await
        }
        Command::Respond {
          interaction_id,
          response,
        } => {
          self
            .inner
            .respond_permission(required_session(id)?, &interaction_id, response)
            .await
        }
      }
    })
  }
}

fn required_session(id: Option<&str>) -> Result<&str, InteractionError> {
  id.ok_or_else(|| InteractionError::invalid("Grok operation requires a bound session"))
}
fn validate_id(id: &str) -> Result<(), InteractionError> {
  if id.is_empty()
    || id.len() > 256
    || id.chars().any(|c| c.is_control() || c == '/' || c == '\\')
    || matches!(id, "." | "..")
  {
    Err(InteractionError::invalid("Invalid Grok session identity"))
  } else {
    Ok(())
  }
}
fn decode<T: DeserializeOwned>(value: Value, mutation: bool) -> Result<T, InteractionError> {
  serde_json::from_value(value).map_err(|_| {
    if mutation {
      InteractionError::uncertain("Grok returned an invalid mutation response")
    } else {
      InteractionError::unavailable("Grok returned an invalid ACP response")
    }
  })
}

fn validate_arguments(arguments: &[String]) -> Result<(), InteractionError> {
  // Prefix arguments are only for an explicit script launcher (for example node /path/grok.js).
  // Native flags/subcommands could override the owned transport, cwd, trust or authentication.
  if !arguments.is_empty()
    && !(arguments.len() == 1 && {
      let path = std::path::Path::new(&arguments[0]);
      path.is_absolute()
        && path.is_file()
        && matches!(
          path.extension().and_then(|value| value.to_str()),
          Some("js" | "cjs" | "mjs")
        )
    })
  {
    Err(InteractionError::invalid(
      "Grok managed ACP arguments cannot override protocol, project, storage, or session startup",
    ))
  } else {
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  #[test]
  fn rejects_native_storage_and_session_overrides_including_attached_short_flags() {
    for flag in [
      "--acp=false",
      "--cwd=other",
      "--workspace",
      "--config-dir",
      "--disable-web-search",
      "--resume",
      "--fork-session",
      "-wother",
      "-pTASK",
      "-rID",
      "-c",
      "--",
    ] {
      assert!(validate_arguments(&[flag.into()]).is_err(), "{flag}");
    }
    assert!(validate_arguments(&[]).is_ok());
  }
}
