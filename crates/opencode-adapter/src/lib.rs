//! Rust control adapter for OpenCode's native V2 server, not its historical V1 store.

mod api;
mod child_interactions;
mod coordinator_mcp;
mod coordinator_runtime;
mod forms;
mod live;
mod managed;
mod normalize;
mod subagents;
mod transport;

use base64::Engine;
pub use coordinator_mcp::{
  COORDINATOR_BRIDGE_ARG, COORDINATOR_BRIDGE_ENV, CoordinatorBridgeConfig, run_coordinator_bridge,
};
use coordinator_runtime::CoordinatorRuntime;
use serde_json::{Value, json};
use std::{
  collections::BTreeMap,
  path::PathBuf,
  sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
  },
  time::Duration,
};
use tokio::{
  process::Child,
  sync::{Mutex, broadcast, watch},
  task::JoinHandle,
};
use tokn_interaction_core::*;
use tokn_opencode_protocol::rpc::{self as wire, Envelope, SessionToolDenials};
pub use transport::Credentials;
use transport::Transport;

/// Endpoint and credentials are host configuration, never frontend command fields.
pub struct ConnectionOptions {
  pub runtime_id: String,
  pub endpoint: String,
  pub directory: String,
  pub workspace_id: Option<String>,
  pub credentials: Option<Credentials>,
}

/// The adapter creates a distinct authenticated, loopback-only server process.
pub struct LaunchOptions {
  pub runtime_id: String,
  pub executable: PathBuf,
  pub directory: String,
  pub port: u16,
  pub environment: BTreeMap<String, String>,
}

#[derive(Clone, Debug)]
pub struct CreatedSession {
  pub target: SessionTarget,
  pub working_directory: PathBuf,
  pub workspace_id: Option<String>,
}

/// Reserve an opaque native ID before a creation write is admitted.
pub fn new_session_id() -> String {
  format!("ses_{}", uuid::Uuid::new_v4())
}

struct Inner {
  descriptor: RuntimeDescriptor,
  transport: Transport,
  directory: String,
  workspace_id: Option<String>,
  version: Option<String>,
  dialect: api::Dialect,
  has_runtime_mcp_status: bool,
  has_session_tool_denials: bool,
  events: broadcast::Sender<RuntimeEvent>,
  live: Arc<live::LiveState>,
  closed: AtomicBool,
  valid_instance: Arc<AtomicBool>,
  stop: watch::Sender<bool>,
  event_task: Mutex<Option<JoinHandle<()>>>,
  child: Arc<Mutex<Option<Child>>>,
  output_tasks: Mutex<Vec<JoinHandle<()>>>,
  coordinator: Option<CoordinatorRuntime>,
}

impl Drop for Inner {
  fn drop(&mut self) {
    let _ = self.stop.send(true);
    if let Some(task) = self.event_task.get_mut().take() {
      task.abort();
    }
    for task in self.output_tasks.get_mut().drain(..) {
      task.abort();
    }
    // Managed children were spawned with kill_on_drop. Attached endpoints have no child.
  }
}

#[derive(Clone)]
pub struct OpenCodeAdapter {
  inner: Arc<Inner>,
}

impl OpenCodeAdapter {
  pub async fn connect(options: ConnectionOptions) -> Result<Self, InteractionError> {
    Self::connect_inner(options, None, None).await
  }

  pub async fn launch(options: LaunchOptions) -> Result<Self, InteractionError> {
    Self::launch_inner(options, None).await
  }

  pub async fn launch_coordinator(
    options: LaunchOptions,
    bridge: CoordinatorBridgeConfig,
    bridge_executable: PathBuf,
    database: PathBuf,
  ) -> Result<Self, InteractionError> {
    let (options, scope) = tokio::task::spawn_blocking(move || {
      let scope = CoordinatorRuntime::prepare(&options, bridge, &bridge_executable, &database)?;
      Ok::<_, InteractionError>((options, scope))
    })
    .await
    .map_err(|_| InteractionError::unavailable("Could not prepare an isolated OpenCode coordinator"))??;
    coordinator_runtime::verify_binary(&options.executable, &scope).await?;
    Self::launch_inner(options, Some(scope)).await
  }

  async fn launch_inner(
    options: LaunchOptions,
    coordinator: Option<CoordinatorRuntime>,
  ) -> Result<Self, InteractionError> {
    let password = uuid::Uuid::new_v4().to_string();
    let launch = match &coordinator {
      Some(scope) => managed::Launch::start_coordinator(&options, &password, scope).await?,
      None => managed::Launch::start(&options, &password).await?,
    };
    let connection = ConnectionOptions {
      runtime_id: options.runtime_id,
      endpoint: launch.endpoint.clone(),
      directory: options.directory,
      workspace_id: None,
      credentials: Some(Credentials {
        username: "opencode".into(),
        password,
      }),
    };
    Self::connect_inner(connection, Some(launch), coordinator).await
  }

  async fn connect_inner(
    options: ConnectionOptions,
    mut launch: Option<managed::Launch>,
    coordinator: Option<CoordinatorRuntime>,
  ) -> Result<Self, InteractionError> {
    if options.runtime_id.trim().is_empty() {
      return Err(InteractionError::invalid("OpenCode runtime ID is required"));
    }
    let transport = if coordinator.is_some() {
      Transport::new_local(&options.endpoint, options.directory.clone(), options.credentials)?
    } else {
      Transport::new(
        &options.endpoint,
        options.directory.clone(),
        options.workspace_id.clone(),
        options.credentials,
      )?
    };
    let (dialect, document, version) = api::discover(&transport).await?;
    if let Some(scope) = &coordinator {
      if dialect != api::Dialect::Current || version.as_deref() != Some(coordinator_runtime::VERSION) {
        return Err(InteractionError::unsupported(
          "OpenCode did not confirm the verified coordinator runtime version",
        ));
      }
      scope.verify_tools(&transport).await?;
      scope.verify_saved_permissions(&transport).await?;
    }
    if dialect == api::Dialect::Current && options.workspace_id.is_some() {
      return Err(InteractionError::unsupported(
        "This OpenCode API does not expose workspace identity; use an explicitly directory-scoped runtime",
      ));
    }
    let capabilities = capabilities(&document, dialect)?;
    let has_runtime_mcp_status = dialect == api::Dialect::Current && document["paths"]["/api/mcp"]["get"].is_object();
    let has_session_tool_denials = dialect == api::Dialect::Current && api::has_session_tool_denials(&document);
    let descriptor = RuntimeDescriptor {
      runtime_id: options.runtime_id,
      instance_id: uuid::Uuid::new_v4().to_string(),
      provider: Provider::OpenCode,
      ownership: if launch.is_some() {
        Ownership::Managed
      } else {
        Ownership::Attached
      },
      capabilities,
    };
    let (events, _) = broadcast::channel(256);
    let (stop, receiver) = watch::channel(false);
    let valid_instance = Arc::new(AtomicBool::new(true));
    let live = Arc::new(live::LiveState::new(descriptor.clone(), events.clone()));
    let child = Arc::new(Mutex::new(launch.as_mut().and_then(|launch| launch.child.take())));
    let event_task = start_events(
      transport.clone(),
      descriptor.clone(),
      options.directory.clone(),
      options.workspace_id.clone(),
      live.clone(),
      receiver,
      valid_instance.clone(),
      coordinator.as_ref().map(|scope| scope.native_id.clone()),
      child.clone(),
    );
    Ok(Self {
      inner: Arc::new(Inner {
        descriptor,
        transport,
        directory: options.directory,
        workspace_id: options.workspace_id,
        version,
        dialect,
        has_runtime_mcp_status,
        has_session_tool_denials,
        events,
        live,
        closed: AtomicBool::new(false),
        valid_instance,
        stop,
        event_task: Mutex::new(Some(event_task)),
        child,
        output_tasks: Mutex::new(
          launch
            .as_mut()
            .map(|launch| std::mem::take(&mut launch.pumps))
            .unwrap_or_default(),
        ),
        coordinator,
      }),
    })
  }

  /// Create an explicitly V2 session. Existing historical V1 conversations are never silently converted.
  pub async fn create_session(
    &self,
    agent: Option<String>,
    model: Option<ModelIdentity>,
  ) -> Result<SessionTarget, InteractionError> {
    self
      .create_session_inner(None, agent, model, None)
      .await
      .map(|created| created.target)
  }

  /// A preallocated identity lets the host reconcile an uncertain creation
  /// without selecting a different native session or replaying input.
  pub async fn create_session_with_id(
    &self,
    session_id: &str,
    agent: Option<String>,
    model: Option<ModelIdentity>,
  ) -> Result<CreatedSession, InteractionError> {
    Self::check_preallocated_id(session_id)?;
    self.create_session_inner(Some(session_id), agent, model, None).await
  }

  /// Create with native persisted tool denials, and confirm them by reading back
  /// the exact session before handing it to the host. A read-back failure after
  /// POST leaves creation uncertain and never retries or repairs the mutation.
  pub async fn create_session_with_id_and_tool_denials(
    &self,
    session_id: &str,
    agent: Option<String>,
    model: Option<ModelIdentity>,
    denials: &SessionToolDenials,
  ) -> Result<CreatedSession, InteractionError> {
    Self::check_preallocated_id(session_id)?;
    if denials.is_empty() {
      return self.create_session_inner(Some(session_id), agent, model, None).await;
    }
    self.require_session_tool_denials()?;
    self
      .create_session_inner(Some(session_id), agent, model, Some(denials))
      .await
  }

  fn check_preallocated_id(session_id: &str) -> Result<(), InteractionError> {
    if !session_id.starts_with("ses")
      || session_id.len() > 512
      || session_id.trim() != session_id
      || session_id.chars().any(char::is_control)
    {
      return Err(InteractionError::invalid("Invalid preallocated OpenCode session ID"));
    }
    Ok(())
  }

  fn require_session_tool_denials(&self) -> Result<(), InteractionError> {
    if self.inner.has_session_tool_denials {
      Ok(())
    } else {
      Err(InteractionError::unsupported(
        "OpenCode native Current V2 creation and read-back of session tool permissions are required",
      ))
    }
  }

  async fn create_session_inner(
    &self,
    session_id: Option<&str>,
    agent: Option<String>,
    model: Option<ModelIdentity>,
    tool_denials: Option<&SessionToolDenials>,
  ) -> Result<CreatedSession, InteractionError> {
    self.ensure_open()?;
    self.check_child().await?;
    let agent = if let Some(scope) = &self.inner.coordinator {
      if session_id != Some(scope.native_id.as_str()) || agent.is_some() || tool_denials.is_some() {
        return Err(InteractionError::invalid(
          "OpenCode coordinator creation requires its reserved session and agent",
        ));
      }
      Some(scope.agent.clone())
    } else {
      agent
    };
    let model = model
      .map(|model| {
        model
          .model_provider
          .map(|provider| wire::ModelRef {
            id: model.model_id,
            provider_id: provider,
            variant: None,
          })
          .ok_or_else(|| InteractionError::invalid("OpenCode models require a provider ID"))
      })
      .transpose()?;
    let request = wire::SessionCreateRequest {
      id: session_id.map(str::to_owned),
      location: wire::Location {
        directory: self.inner.directory.clone(),
        workspace_id: self.inner.workspace_id.clone(),
        extra: BTreeMap::new(),
      },
      agent: agent.clone(),
      model,
    };
    let body = match tool_denials {
      Some(denials) => serde_json::to_value(wire::SessionCreateWithToolDenialsRequest::new(request, denials)),
      None => serde_json::to_value(request),
    }
    .map_err(|_| InteractionError::invalid("Invalid OpenCode creation request"))?;
    self.ensure_open()?;
    let value = self.inner.transport.post(&["api", "session"], body).await?;
    let session: Envelope<wire::SessionInfo> = serde_json::from_value(value)
      .map_err(|_| InteractionError::uncertain("OpenCode session creation was not confirmed"))?;
    self.check_location(&session.data.location).map_err(|_| {
      InteractionError::uncertain("OpenCode may have created a session, but returned an unexpected location identity")
    })?;
    if session.data.id.is_empty() || session.data.id.len() > 512 || session.data.id.chars().any(char::is_control) {
      return Err(InteractionError::uncertain(
        "OpenCode may have created a session, but returned an invalid session identity",
      ));
    }
    if session_id.is_some_and(|expected| expected != session.data.id) {
      return Err(InteractionError::uncertain(
        "OpenCode may have created a session, but returned a different preallocated identity",
      ));
    }
    if self.inner.coordinator.is_some() && session.data.agent != agent {
      return Err(InteractionError::uncertain(
        "OpenCode returned a different coordinator agent",
      ));
    }
    if session
      .location
      .as_ref()
      .is_some_and(|location| self.check_location(location).is_err())
    {
      return Err(InteractionError::uncertain(
        "OpenCode may have created a session, but returned an unexpected envelope location",
      ));
    }
    if let Some(denials) = tool_denials {
      self
        .verify_session_tool_denials(&session.data.id, &denials.fingerprint())
        .await
        .map_err(|_| {
          InteractionError::uncertain("OpenCode may have created a session without confirmed tool denials")
        })?;
    } else {
      self.inner.live.remember_info(&session.data);
    }
    Ok(CreatedSession {
      target: SessionTarget {
        runtime_id: self.inner.descriptor.runtime_id.clone(),
        instance_id: self.inner.descriptor.instance_id.clone(),
        session_id: Some(session.data.id),
      },
      working_directory: PathBuf::from(session.data.location.directory),
      workspace_id: session.data.location.workspace_id,
    })
  }

  fn ensure_open(&self) -> Result<(), InteractionError> {
    if self.inner.closed.load(Ordering::Acquire) {
      return Err(InteractionError::unavailable("OpenCode connection is closed"));
    }
    if !self.inner.valid_instance.load(Ordering::Acquire) {
      return Err(InteractionError::new(
        ErrorKind::StaleTarget,
        "OpenCode connection lost its runtime identity; attach again before issuing commands",
      ));
    }
    Ok(())
  }

  async fn check_child(&self) -> Result<(), InteractionError> {
    if let Some(child) = self.inner.child.lock().await.as_mut() {
      if child
        .try_wait()
        .map_err(|_| InteractionError::unavailable("Could not inspect the owned OpenCode process"))?
        .is_some()
      {
        self.inner.valid_instance.store(false, Ordering::Release);
        return Err(InteractionError::new(
          ErrorKind::StaleTarget,
          "The owned OpenCode runtime exited",
        ));
      }
    }
    Ok(())
  }

  fn check_location(&self, location: &wire::Location) -> Result<(), InteractionError> {
    if location.directory != self.inner.directory || location.workspace_id != self.inner.workspace_id {
      Err(InteractionError::new(
        ErrorKind::StaleTarget,
        "OpenCode response belongs to another directory or workspace",
      ))
    } else {
      Ok(())
    }
  }

  fn check_envelope<T>(&self, envelope: &Envelope<T>) -> Result<(), InteractionError> {
    let location = envelope
      .location
      .as_ref()
      .ok_or_else(|| InteractionError::unavailable("OpenCode metadata response has no location identity"))?;
    self.check_location(location)
  }

  async fn fetch_session(&self, id: &str) -> Result<Envelope<wire::SessionInfo>, InteractionError> {
    self.check_coordinator_target(id)?;
    let envelope: Envelope<wire::SessionInfo> = self.inner.transport.json(&["api", "session", id]).await?;
    Self::check_session_identity(&envelope.data, id)?;
    self.check_location(&envelope.data.location)?;
    if let Some(scope) = &self.inner.coordinator
      && envelope.data.agent.as_deref() != Some(scope.agent.as_str())
    {
      return Err(InteractionError::new(
        ErrorKind::StaleTarget,
        "The OpenCode coordinator agent changed",
      ));
    }
    Ok(envelope)
  }

  fn check_session_identity(info: &wire::SessionInfo, expected_id: &str) -> Result<(), InteractionError> {
    if info.id != expected_id {
      return Err(InteractionError::new(
        ErrorKind::StaleTarget,
        "OpenCode returned another session",
      ));
    }
    Ok(())
  }

  async fn scoped_session_info(&self, id: &str) -> Result<wire::SessionInfo, InteractionError> {
    let envelope = self.fetch_session(id).await?;
    if let Some(location) = &envelope.location {
      self.check_location(location)?;
    }
    Ok(envelope.data)
  }

  async fn session(&self, id: &str) -> Result<wire::SessionInfo, InteractionError> {
    let envelope = self.fetch_session(id).await?;
    self.inner.live.remember_info(&envelope.data);
    Ok(envelope.data)
  }

  fn check_coordinator_target(&self, id: &str) -> Result<(), InteractionError> {
    if self
      .inner
      .coordinator
      .as_ref()
      .is_some_and(|scope| scope.native_id != id)
    {
      return Err(InteractionError::new(
        ErrorKind::StaleTarget,
        "OpenCode coordinator tools belong to another session",
      ));
    }
    Ok(())
  }

  /// Compare fresh native state against a durable witness before opening or
  /// sending input to a restricted session. Current V2 has no atomic witness
  /// check on prompt admission, so the read and any later write are separate.
  pub async fn verify_session_tool_denials(
    &self,
    id: &str,
    expected_fingerprint: &[u8; 32],
  ) -> Result<(), InteractionError> {
    self.require_session_tool_denials()?;
    Self::check_preallocated_id(id)?;
    self.ensure_open()?;
    self.check_child().await?;
    let envelope = self.fetch_session(id).await?;
    if let Some(location) = &envelope.location {
      self.check_location(location)?;
    }
    let observed = envelope
      .data
      .extra
      .get("permissions")
      .and_then(|permissions| SessionToolDenials::from_native_permissions(permissions).ok());
    if !observed.is_some_and(|denials| &denials.fingerprint() == expected_fingerprint) {
      return Err(InteractionError::new(
        ErrorKind::Conflict,
        "OpenCode session does not retain the expected tool denials",
      ));
    }
    self.ensure_open()?;
    self.inner.live.remember_info(&envelope.data);
    Ok(())
  }

  async fn require_v2_session(&self, id: &str) -> Result<(), InteractionError> {
    self.session(id).await?;
    // Current server handlers resolve only session_v2; legacy V1 rows are not
    // accepted by that namespace. Earlier V2 shared metadata with V1 instead.
    if self.inner.dialect == api::Dialect::LegacyV2 && !self.inner.transport.legacy_messages(id).await?.is_empty() {
      return Err(InteractionError::unsupported(
        "This OpenCode session has legacy V1 history; it cannot be controlled by the native V2 adapter",
      ));
    }
    Ok(())
  }

  async fn metadata(&self, session: Option<&str>) -> Result<Metadata, InteractionError> {
    let mut metadata = Metadata {
      name: Some("OpenCode".into()),
      version: self.inner.version.clone(),
      ..Metadata::default()
    };
    if let Some(session) = session {
      metadata.model = self.session(session).await?.model.as_ref().map(normalize::model);
    }
    for (route, destination) in [
      ("command", &mut metadata.commands),
      ("agent", &mut metadata.agents),
      ("provider", &mut metadata.providers),
    ] {
      let response: Envelope<Vec<Value>> = self.inner.transport.json(&["api", route]).await?;
      self.check_envelope(&response)?;
      *destination = response
        .data
        .iter()
        .filter_map(|value| {
          value
            .get("id")
            .or_else(|| value.get("name"))?
            .as_str()
            .map(str::to_owned)
        })
        .collect();
    }
    Ok(metadata)
  }

  async fn state(&self, session: &str) -> Result<SessionState, InteractionError> {
    let epoch = self.inner.live.epoch();
    let info = self.session(session).await?;
    // Verify compatibility before treating V2's process-local active map as authority.
    if self.inner.dialect == api::Dialect::LegacyV2 && !self.inner.transport.legacy_messages(session).await?.is_empty()
    {
      let state = SessionState {
        session_id: Some(session.into()),
        status: ExecutionState::Unknown,
        model: info.model.as_ref().map(normalize::model),
        pending_inputs: None,
        revision: None,
      };
      self.inner.live.remember_state(&state, epoch);
      return Ok(state);
    }
    let active: Envelope<BTreeMap<String, Value>> = self.inner.transport.json(&["api", "session", "active"]).await?;
    let state = SessionState {
      session_id: Some(session.into()),
      status: if active.data.contains_key(session) {
        ExecutionState::Running
      } else {
        ExecutionState::Idle
      },
      model: info.model.as_ref().map(normalize::model),
      pending_inputs: None,
      revision: None,
    };
    self.inner.live.remember_state(&state, epoch);
    Ok(state)
  }

  async fn models(&self) -> Result<Vec<ModelChoice>, InteractionError> {
    let models: Envelope<Vec<wire::ModelInfo>> = self.inner.transport.json(&["api", "model"]).await?;
    self.check_envelope(&models)?;
    Ok(
      models
        .data
        .into_iter()
        .filter(|model| model.enabled)
        .map(|model| ModelChoice {
          model: ModelIdentity {
            model_provider: Some(model.provider_id),
            model_id: model.id,
            display_name: Some(model.name),
          },
          supports_images: model.capabilities.input.iter().any(|input| input == "image"),
        })
        .collect(),
    )
  }

  async fn pending(&self, session: &str) -> Result<Vec<PendingInteraction>, InteractionError> {
    self.session(session).await?;
    if self.inner.dialect == api::Dialect::Current {
      let forms: Envelope<Vec<wire::current::FormRequest>> =
        self.inner.transport.json(&["api", "session", session, "form"]).await?;
      let permissions: Envelope<Vec<wire::PermissionRequest>> = self
        .inner
        .transport
        .json(&["api", "session", session, "permission"])
        .await?;
      if forms.data.iter().any(|form| form.session_id != session)
        || permissions.data.iter().any(|request| request.session_id != session)
      {
        return Err(InteractionError::new(
          ErrorKind::StaleTarget,
          "OpenCode pending interaction belongs to another session",
        ));
      }
      return Ok(
        forms
          .data
          .into_iter()
          .map(forms::project)
          .chain(permissions.data.into_iter().map(normalize::permission))
          .collect(),
      );
    }
    let questions: Envelope<Vec<wire::QuestionRequest>> = self
      .inner
      .transport
      .json(&["api", "session", session, "question"])
      .await?;
    let permissions: Envelope<Vec<wire::PermissionRequest>> = self
      .inner
      .transport
      .json(&["api", "session", session, "permission"])
      .await?;
    if questions.data.iter().any(|request| request.session_id != session)
      || permissions.data.iter().any(|request| request.session_id != session)
    {
      return Err(InteractionError::new(
        ErrorKind::StaleTarget,
        "OpenCode pending interaction belongs to another session",
      ));
    }
    Ok(
      questions
        .data
        .into_iter()
        .map(normalize::question)
        .chain(permissions.data.into_iter().map(normalize::permission))
        .collect(),
    )
  }

  async fn message(
    &self,
    session: &str,
    request_id: &str,
    input: MessageInput,
    delivery: DeliveryMode,
  ) -> Result<Reply, InteractionError> {
    if input.model.is_some() || input.expected_revision.is_some() {
      return Err(InteractionError::unsupported(
        "OpenCode V2 cannot atomically apply a model choice only when admission starts a new turn",
      ));
    }
    let delivery = match delivery {
      DeliveryMode::StartOrSteer => wire::Delivery::Steer,
      DeliveryMode::Queue => wire::Delivery::Queue,
      DeliveryMode::Prompt | DeliveryMode::Start | DeliveryMode::Steer | DeliveryMode::Guide => {
        return Err(InteractionError::unsupported(
          "OpenCode V2 offers start-or-steer and queue, without strict start, strict steer or advisory guide admission",
        ));
      }
    };
    if request_id.is_empty()
      || request_id.len() > 160
      || !request_id
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
      return Err(InteractionError::invalid(
        "OpenCode request ID must contain 1–160 ASCII letters, digits, hyphens or underscores",
      ));
    }
    if input.text.len() > 1024 * 1024
      || input.images.len() > 8
      || (input.text.trim().is_empty() && input.images.is_empty())
    {
      return Err(InteractionError::invalid(
        "OpenCode input is empty or exceeds the message limit",
      ));
    }
    let mut files = Vec::new();
    let mut image_bytes = 0_usize;
    for image in input.images {
      image_bytes = image_bytes.saturating_add(image.data.len());
      if !matches!(
        image.mime_type.as_str(),
        "image/png" | "image/jpeg" | "image/webp" | "image/gif"
      ) || image.data.is_empty()
        || image_bytes > 6 * 1024 * 1024
        || base64::engine::general_purpose::STANDARD.decode(&image.data).is_err()
      {
        return Err(InteractionError::invalid(
          "OpenCode image must use a supported image MIME type and bounded base64 data",
        ));
      }
      files.push(wire::FileAttachment {
        uri: format!("data:{};base64,{}", image.mime_type, image.data),
        name: None,
      });
    }
    self.require_v2_session(session).await?;
    if let Some(scope) = &self.inner.coordinator {
      scope.verify_tools(&self.inner.transport).await?;
      scope.verify_saved_permissions(&self.inner.transport).await?;
    }
    let native_id = format!("msg_tokn_{request_id}");
    let prompt = wire::PromptRequest {
      id: native_id.clone(),
      prompt: wire::Prompt {
        text: input.text,
        files,
      },
      delivery,
      resume: true,
    };
    self.ensure_open()?;
    self.check_child().await?;
    let body = if self.inner.dialect == api::Dialect::Current {
      serde_json::to_value(wire::current::PromptRequest {
        id: prompt.id.clone(),
        prompt: prompt.prompt.clone(),
        delivery,
        resume: true,
      })
    } else {
      serde_json::to_value(&prompt)
    }
    .expect("prompt serializes");
    let value = self
      .inner
      .transport
      .post(&["api", "session", session, "prompt"], body)
      .await?;
    let confirmed = if self.inner.dialect == api::Dialect::Current {
      let response: Envelope<wire::current::Admission> = serde_json::from_value(value)
        .map_err(|_| InteractionError::uncertain("OpenCode prompt admission response is incompatible"))?;
      response.data.session_id == session
        && response.data.id == native_id
        && response.data.delivery == delivery
        && response.data.kind == "user"
        && response.data.payload["text"] == prompt.prompt.text
        && response
          .location
          .as_ref()
          .is_none_or(|location| self.check_location(location).is_ok())
    } else {
      let response: Envelope<wire::Admission> = serde_json::from_value(value)
        .map_err(|_| InteractionError::uncertain("OpenCode prompt admission response is incompatible"))?;
      response.data.session_id == session
        && response.data.id == native_id
        && response.data.delivery == delivery
        && response.data.prompt["text"] == prompt.prompt.text
        && response
          .location
          .as_ref()
          .is_none_or(|location| self.check_location(location).is_ok())
    };
    if !confirmed {
      return Err(InteractionError::uncertain(
        "OpenCode admission does not match the submitted message",
      ));
    }
    Ok(Reply::Admission(InputReceipt {
      disposition: if delivery == wire::Delivery::Queue {
        InputDisposition::Queued
      } else {
        InputDisposition::Accepted
      },
      model: None,
      model_ignored: false,
      native_id: Some(native_id),
    }))
  }

  async fn respond(
    &self,
    session: &str,
    interaction_id: String,
    response: InteractionResponse,
  ) -> Result<Reply, InteractionError> {
    if self.inner.coordinator.is_some()
      && matches!(
        response,
        InteractionResponse::Permission {
          decision: PermissionDecision::AllowAlways
        }
      )
    {
      return Err(InteractionError::invalid(
        "OpenCode coordinator tools require an approval for each use",
      ));
    }
    self.require_v2_session(session).await?;
    let pending = self.pending(session).await?;
    let request = pending
      .iter()
      .find(|request| request.interaction_id == interaction_id)
      .ok_or_else(|| InteractionError::new(ErrorKind::StaleTarget, "OpenCode interaction is no longer pending"))?;
    let native_id = request.native["id"]
      .as_str()
      .ok_or_else(|| InteractionError::unavailable("OpenCode interaction has no native ID"))?;
    if self.inner.dialect == api::Dialect::Current && interaction_id.starts_with("form:") {
      self.ensure_open()?;
      self.check_child().await?;
      match response {
        InteractionResponse::Answers { answers } => {
          let body = forms::answer_body(request, answers)?;
          self
            .inner
            .transport
            .post(&["api", "session", session, "form", native_id, "reply"], body)
            .await?;
        }
        InteractionResponse::Reject => {
          self
            .inner
            .transport
            .delete(&["api", "session", session, "form", native_id])
            .await?;
        }
        _ => {
          return Err(InteractionError::invalid(
            "Response type does not match the OpenCode form",
          ));
        }
      }
      return Ok(Reply::Acknowledged);
    }
    let (kind, action, body) = match (&request.kind, response) {
      (InteractionKind::Question, InteractionResponse::Answers { answers }) => {
        ("question", "reply", normalize::answer_body(request, answers)?)
      }
      (InteractionKind::Question, InteractionResponse::Reject) => ("question", "reject", json!({})),
      (InteractionKind::Permission, InteractionResponse::Permission { decision }) => {
        let reply = match decision {
          PermissionDecision::AllowOnce => "once",
          PermissionDecision::AllowAlways => "always",
          PermissionDecision::Deny => "reject",
          PermissionDecision::Cancel => {
            return Err(InteractionError::invalid(
              "OpenCode does not offer a cancel permission decision",
            ));
          }
        };
        ("permission", "reply", json!({"reply": reply}))
      }
      (InteractionKind::Permission, InteractionResponse::Reject) => ("permission", "reply", json!({"reply":"reject"})),
      _ => {
        return Err(InteractionError::invalid(
          "Response type does not match the OpenCode pending interaction",
        ));
      }
    };
    self.ensure_open()?;
    self.check_child().await?;
    let body = if self.inner.dialect == api::Dialect::Current && kind == "permission" {
      json!({"decision":body["reply"]})
    } else {
      body
    };
    self
      .inner
      .transport
      .post(&["api", "session", session, kind, native_id, action], body)
      .await?;
    Ok(Reply::Acknowledged)
  }
}

impl InteractionAdapter for OpenCodeAdapter {
  fn descriptor(&self) -> RuntimeDescriptor {
    self.inner.descriptor.clone()
  }

  fn execute(&self, request: InteractionRequest) -> AdapterFuture<'_, Result<Reply, InteractionError>> {
    Box::pin(async move {
      self.ensure_open()?;
      if request.target.runtime_id != self.inner.descriptor.runtime_id
        || request.target.instance_id != self.inner.descriptor.instance_id
      {
        return Err(InteractionError::new(
          ErrorKind::StaleTarget,
          "OpenCode runtime instance changed",
        ));
      }
      if !self.inner.descriptor.capabilities.supports(request.command.operation()) {
        return Err(InteractionError::unsupported(
          "This OpenCode connection does not support the requested operation",
        ));
      }
      if let Some(session_id) = request.target.session_id.as_deref() {
        self.check_coordinator_target(session_id)?;
      }
      if let Command::Metadata = &request.command {
        return self
          .metadata(request.target.session_id.as_deref())
          .await
          .map(Reply::Metadata);
      }
      if let Command::Models = &request.command {
        return self.models().await.map(Reply::Models);
      }
      let session = request
        .target
        .session_id
        .as_deref()
        .filter(|id| !id.is_empty() && id.len() <= 512)
        .ok_or_else(|| InteractionError::invalid("OpenCode command requires a session ID"))?;
      match request.command {
        Command::State => self.state(session).await.map(Reply::State),
        Command::PendingInteractions => self.pending(session).await.map(Reply::Interactions),
        Command::PendingChildInteractions => self.pending_children(session).await.map(Reply::ChildInteractions),
        Command::Message { input, delivery } => self.message(session, &request.request_id, input, delivery).await,
        Command::Respond {
          interaction_id,
          response,
        } => self.respond(session, interaction_id, response).await,
        Command::RespondChild {
          child_session_id,
          interaction_id,
          response,
        } => {
          self
            .respond_child(session, &child_session_id, interaction_id, response)
            .await
        }
        Command::EditLastMessage { .. } => Err(InteractionError::unsupported(
          "OpenCode adapter does not support editing the last user message",
        )),
        Command::ListMcpServers | Command::ReplaceMcpServers { .. } => Err(InteractionError::unsupported(
          "This adapter does not expose MCP configuration for a single session",
        )),
        Command::ListSubagents => self.list_active_subagents(session).await.map(Reply::Subagents),
        Command::CancelSubagent {
          subagent_id,
          child_session_id,
          execution_id: None,
        } => self.interrupt_subagent(session, &subagent_id, &child_session_id).await,
        Command::CancelSubagent { .. } => Err(InteractionError::invalid(
          "OpenCode does not accept a child execution ID",
        )),
        Command::CancelTurn => {
          self.require_v2_session(session).await?;
          self.ensure_open()?;
          self.check_child().await?;
          self
            .inner
            .transport
            .post(&["api", "session", session, "interrupt"], json!({}))
            .await?;
          Ok(Reply::Acknowledged)
        }
        Command::Metadata | Command::Models => unreachable!(),
      }
    })
  }

  fn runtime_mcp_status<'a>(
    &'a self,
    target: &'a RuntimeTarget,
  ) -> AdapterFuture<'a, Result<RuntimeMcpStatus, InteractionError>> {
    Box::pin(async move {
      if !target.matches(&self.inner.descriptor) {
        return Err(InteractionError::new(
          ErrorKind::StaleTarget,
          "OpenCode runtime instance changed",
        ));
      }
      if !self.inner.has_runtime_mcp_status {
        return Err(InteractionError::unsupported(
          "This OpenCode server does not expose directory-scoped V2 MCP status",
        ));
      }
      self.ensure_open()?;
      self.check_child().await?;
      let response: Envelope<Vec<wire::current::McpServerStatus>> = self.inner.transport.json(&["api", "mcp"]).await?;
      self.check_envelope(&response)?;
      self.ensure_open()?;
      self.check_child().await?;
      let status = RuntimeMcpStatus {
        servers: response
          .data
          .into_iter()
          .map(|server| RuntimeMcpServerStatus {
            name: server.name,
            state: match server.status {
              wire::current::McpConnectionStatus::Connected => McpServerState::Ready,
              wire::current::McpConnectionStatus::Pending => McpServerState::Starting,
              wire::current::McpConnectionStatus::Disabled => McpServerState::Disabled,
              wire::current::McpConnectionStatus::Failed => McpServerState::Unavailable,
              wire::current::McpConnectionStatus::NeedsAuth => McpServerState::NeedsAuthentication,
              wire::current::McpConnectionStatus::Unknown => McpServerState::Unresolved,
            },
          })
          .collect(),
      };
      status.validate()?;
      Ok(status)
    })
  }

  fn subscribe(&self) -> broadcast::Receiver<RuntimeEvent> {
    self.inner.events.subscribe()
  }

  fn close(&self) -> AdapterFuture<'_, Result<(), InteractionError>> {
    Box::pin(async move {
      self.inner.closed.store(true, Ordering::Release);
      let _ = self.inner.stop.send(true);
      if let Some(task) = self.inner.event_task.lock().await.take() {
        task.abort();
        let _ = task.await;
      }
      let child_result = match self.inner.child.lock().await.take() {
        Some(mut child) => managed::stop_child(&mut child).await,
        None => Ok(()),
      };
      let output_tasks = std::mem::take(&mut *self.inner.output_tasks.lock().await);
      for task in output_tasks {
        task.abort();
        let _ = task.await;
      }
      child_result
    })
  }
}

fn capabilities(document: &Value, dialect: api::Dialect) -> Result<Capabilities, InteractionError> {
  let route = |path: &str, method: &str| document["paths"][path][method].is_object();
  if !route("/api/session/{sessionID}/prompt", "post") || !route("/api/event", "get") {
    return Err(InteractionError::unsupported(
      "OpenCode native V2 prompt admission and event API are required; legacy V1 input is not used",
    ));
  }
  let mut capabilities = Capabilities::default().with(Operation::Message).with(Operation::Queue);
  let questions = match dialect {
    api::Dialect::LegacyV2 => "question",
    api::Dialect::Current => "form",
  };
  capabilities.operations.insert(
    Operation::Steer,
    Capability::unavailable(
      "Native V2 delivery steers when busy and starts when idle; active-only admission is not fenced",
    ),
  );
  for (operation, supported) in [
    (Operation::State, route("/api/session/active", "get")),
    (Operation::Models, route("/api/model", "get")),
    (
      Operation::Metadata,
      ["/api/agent", "/api/provider", "/api/command"]
        .iter()
        .all(|path| route(path, "get")),
    ),
    (
      Operation::CancelTurn,
      route("/api/session/{sessionID}/interrupt", "post"),
    ),
    (
      Operation::PendingInteractions,
      route(&format!("/api/session/{{sessionID}}/{questions}"), "get")
        && route("/api/session/{sessionID}/permission", "get"),
    ),
    (
      Operation::Respond,
      route("/api/session/{sessionID}/permission/{requestID}/reply", "post")
        && match dialect {
          api::Dialect::LegacyV2 => {
            route("/api/session/{sessionID}/question/{requestID}/reply", "post")
              && route("/api/session/{sessionID}/question/{requestID}/reject", "post")
          }
          api::Dialect::Current => {
            route("/api/session/{sessionID}/form/{formID}/reply", "post")
              && route("/api/session/{sessionID}/form/{formID}", "delete")
          }
        },
    ),
  ] {
    capabilities.operations.insert(
      operation,
      if supported {
        Capability::supported()
      } else {
        Capability::unavailable("Required native V2 routes are unavailable on this server")
      },
    );
  }
  if dialect == api::Dialect::Current
    && capabilities.supports(Operation::PendingInteractions)
    && capabilities.supports(Operation::Respond)
    && ["/api/session/{sessionID}", "/api/form", "/api/permission/request"]
      .into_iter()
      .all(|path| route(path, "get"))
  {
    capabilities = capabilities.with(Operation::ChildInteractions);
  }
  if dialect == api::Dialect::Current
    && capabilities.supports(Operation::State)
    && route("/api/session/{sessionID}", "get")
  {
    capabilities = capabilities.with(Operation::ListSubagents);
    if capabilities.supports(Operation::CancelTurn) {
      capabilities = capabilities.with(Operation::CancelSubagent);
    }
  }
  Ok(capabilities)
}

fn start_events(
  transport: Transport,
  descriptor: RuntimeDescriptor,
  directory: String,
  workspace_id: Option<String>,
  live: Arc<live::LiveState>,
  mut stop: watch::Receiver<bool>,
  valid_instance: Arc<AtomicBool>,
  coordinator_id: Option<String>,
  child: Arc<Mutex<Option<Child>>>,
) -> JoinHandle<()> {
  use RuntimeDisconnectCause::*;

  tokio::spawn(async move {
    let emit = |session_id: Option<String>, kind| live.emit(session_id, kind);
    let mut activity = tokio::time::interval(Duration::from_millis(250));
    activity.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut delay = Duration::from_millis(250);
    loop {
      if *stop.borrow() {
        break;
      }
      let connection = tokio::select! { _ = stop.changed() => break, result = transport.events() => result };
      let (cause, reason) = match connection {
        Ok(mut response) => {
          delay = Duration::from_millis(250);
          let mut decoder = wire::SseDecoder::new(1024 * 1024);
          type ActivityRead = std::pin::Pin<
            Box<
              dyn std::future::Future<Output = (u64, Result<Envelope<BTreeMap<String, Value>>, InteractionError>)>
                + Send,
            >,
          >;
          let mut activity_read: Option<ActivityRead> = None;
          loop {
            let chunk = tokio::select! {
              _ = stop.changed() => return,
              _ = activity.tick(), if live.has_running() && activity_read.is_none() => {
                let epoch = live.epoch();
                let transport = transport.clone();
                // Keep exactly one bounded read in flight while continuing to
                // consume SSE. New lifecycle events can invalidate its epoch,
                // and questions/permissions never wait behind HTTP latency.
                activity_read = Some(Box::pin(async move {
                  (epoch, transport.json(&["api", "session", "active"]).await)
                }));
                continue;
              },
              (epoch, result) = async { activity_read.as_mut().expect("active state read").await }, if activity_read.is_some() => {
                activity_read = None;
                match result {
                  Ok(active) => live.active(&active.data, epoch),
                  // An unavailable state query does not invalidate the event
                  // connection or prove the session has stopped running.
                  Err(error) if error.kind == ErrorKind::Unavailable => {
                    activity.reset_after(Duration::from_secs(1));
                  }
                  Err(_) => break (ActivityReadRejected, "OpenCode passive activity state became unavailable".into()),
                }
                continue;
              },
              chunk = response.chunk() => chunk,
            };
            let (payloads, ended) = match chunk {
              Ok(Some(chunk)) => (decoder.push(&chunk), false),
              Ok(None) => (decoder.finish(), true),
              Err(error) if error.is_timeout() => {
                break (EventStreamTimedOut, "OpenCode event stream timed out".into());
              }
              Err(_) => break (EventStreamInterrupted, "OpenCode event stream disconnected".into()),
            };
            let payloads = match payloads {
              Ok(payloads) => payloads,
              Err(error) => break (InvalidEventStream, error.to_string()),
            };
            for payload in payloads {
              let value: Value = match serde_json::from_str(&payload) {
                Ok(value) => value,
                Err(_) => {
                  emit(None, RuntimeEventKind::Native(json!({"malformed_event":payload})));
                  continue;
                }
              };
              if value.get("location").is_some_and(|location| {
                location["directory"].as_str() != Some(directory.as_str())
                  || location["workspaceID"].as_str() != workspace_id.as_deref()
              }) {
                continue;
              }
              let session_id = value["data"]["sessionID"]
                .as_str()
                .or_else(|| value.pointer("/data/form/sessionID").and_then(Value::as_str))
                .map(str::to_owned);
              if coordinator_id
                .as_deref()
                .is_some_and(|id| session_id.as_deref() != Some(id))
              {
                continue;
              }
              // Current durable execution events are process-global and omit
              // location. Admit only their recognized lifecycle shape for an
              // exact identity already checked against this runtime's scope.
              if session_id.as_ref().is_some_and(|id| {
                value.get("location").is_none()
                  && !live.owns_unscoped_lifecycle(value["type"].as_str().unwrap_or_default(), id)
              }) {
                continue;
              }
              let native: wire::NativeEvent = match serde_json::from_value(value.clone()) {
                Ok(native) => native,
                Err(_) => {
                  emit(session_id, RuntimeEventKind::Native(value));
                  continue;
                }
              };
              live.event(&native);
              if let Some(kind) = normalize::event_kind(&native) {
                emit(session_id.clone(), kind);
              }
              emit(session_id, RuntimeEventKind::Native(value));
            }
            if ended {
              break (EventStreamEnded, "OpenCode event stream ended".into());
            }
          }
        }
        Err(error) => (EventStreamUnavailable, error.message),
      };
      let attached = descriptor.ownership == Ownership::Attached;
      if attached {
        valid_instance.store(false, Ordering::Release);
      }
      let owned_process = (!attached).then(|| {
        let Ok(mut child) = child.try_lock() else {
          return RuntimeProcessState::Unknown;
        };
        match child.as_mut().map(Child::try_wait) {
          Some(Ok(Some(_))) => RuntimeProcessState::Exited,
          Some(Ok(None)) => RuntimeProcessState::Running,
          _ => RuntimeProcessState::Unknown,
        }
      });
      emit(
        None,
        RuntimeEventKind::Disconnected {
          reason: format!("{reason}; refresh state and pending interactions after reconnect"),
          detail: Some(RuntimeDisconnect { cause, owned_process }),
        },
      );
      if attached {
        break;
      }
      tokio::select! { _ = stop.changed() => break, _ = tokio::time::sleep(delay) => {} }
      delay = delay.saturating_mul(2).min(Duration::from_secs(5));
    }
  })
}

#[cfg(test)]
mod tests;
