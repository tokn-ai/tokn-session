use super::*;
use crate::codex::CodexDynamicTool;
use crate::grok::{GrokSubagent, session_definitions};
use crate::zcode::{ZCodeSubagentConfiguration, ZCodeSubagentSource};
use serde::Deserialize;
use tokn_grok_protocol::subagents::{GrokSubagent as NativeDefinition, validate_session_subagents};
use tokn_interaction_core::{
  ModelIdentity,
  admission::SubmitSessionInputRequest,
  managed_sessions::{ListSessionModelsRequest, ManagedSessionRequest, SessionModelStatusRequest},
  validate_mcp_servers,
};
use tokn_opencode_protocol::rpc::SessionToolDenials;
use tokn_session_daemon::{DaemonEvent, DaemonEvents};
use tokn_session_service::interaction::{CancelSessionTurnRequest, SessionControlRequest, SessionInputStatusRequest};
use tokn_viewer_core::{
  images::ImageTarget,
  workspace::{
    CreateProjectSessionRequest, CreateSessionWithExtensionsRequest, ListSessionCreationModelsRequest,
    SessionCreationError, SessionCreationModelSelection, SessionCreationModels, validate_codex_dynamic_tools,
  },
};

pub use tokn_interaction_core::{
  ModelChoice,
  managed_sessions::{
    ListSessionModelsResponse as SessionModels, MessageModelSelection, ModelInputMode, SessionModelStatus,
  },
};
pub use tokn_session_service::interaction::{SessionControlStatus, SessionInputStatus, SessionTransport, TurnTarget};
pub use tokn_session_service::live_output::{SessionLiveOutput, SessionLiveOutputKind, SessionLiveOutputPart};
pub use tokn_viewer_core::background::BackgroundAssistantMessage as AssistantMessagePreview;

/// A launch prepared for a particular project and runtime. Persist it before
/// sending if the application needs to retry the exact request after a crash.
#[derive(Clone, Serialize, Deserialize)]
pub struct CreateSession {
  pub request_id: Uuid,
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  initial_mcp_servers: Vec<McpServer>,
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  initial_grok_subagents: Vec<NativeDefinition>,
  #[serde(default, skip_serializing_if = "SessionToolDenials::is_empty")]
  initial_opencode_tool_denials: SessionToolDenials,
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  initial_codex_dynamic_tools: Vec<CodexDynamicTool>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  initial_zcode_subagent_configuration: Option<ZCodeSubagentConfiguration>,
  #[serde(default, skip_serializing_if = "HiddenTools::is_empty")]
  initial_hidden_tools: HiddenTools,
  #[serde(flatten)]
  request: Launch,
}

#[derive(Clone, Serialize, Deserialize)]
struct Launch {
  project_id: String,
  provider: Provider,
  prompt: String,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  model: Option<SessionCreationModelSelection>,
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  image_ids: Vec<String>,
  runtime_profile_id: Option<String>,
  runtime_revision: Option<u64>,
  runtime_plan_id: String,
}

/// Model choices observed for one project's prepared runtime selection.
#[derive(Clone, Debug)]
pub struct LaunchModels {
  scope: ListSessionCreationModelsRequest,
  catalog: SessionCreationModels,
}

impl LaunchModels {
  fn from_response(scope: ListSessionCreationModelsRequest, catalog: SessionCreationModels) -> Result<Self, Error> {
    if catalog.runtime_plan_id != scope.runtime_plan_id
      || catalog.runtime_profile_id.is_some() != catalog.runtime_revision.is_some()
      || scope.runtime_profile_id.is_some()
        && (catalog.runtime_profile_id != scope.runtime_profile_id
          || catalog.runtime_revision != scope.runtime_revision)
    {
      return Err(Error::InvalidResponse(
        "The daemon returned models for a different launch runtime.".into(),
      ));
    }
    if catalog
      .catalog_revision
      .as_deref()
      .map_or(!catalog.models.is_empty(), |revision| {
        revision.len() != 64 || !revision.bytes().all(|byte| byte.is_ascii_hexdigit())
      })
    {
      return Err(Error::InvalidResponse(
        "The daemon returned an invalid model catalog revision.".into(),
      ));
    }
    Ok(Self { scope, catalog })
  }

  pub fn models(&self) -> &[ModelChoice] {
    &self.catalog.models
  }

  /// The daemon's explanation when this runtime cannot list model choices.
  pub fn reason(&self) -> Option<&str> {
    self.catalog.reason.as_deref()
  }
}

impl CreateSession {
  pub fn provider(&self) -> Provider {
    self.request.provider
  }

  pub fn project_id(&self) -> &str {
    &self.request.project_id
  }

  /// Select a model advertised for this launch's project and runtime. The
  /// daemon revalidates the catalog before starting a new session.
  pub fn with_model(mut self, catalog: &LaunchModels, choice: &ModelChoice) -> Result<Self, Error> {
    if catalog.scope != self.creation_model_scope() {
      return Err(Error::InvalidRequest(
        "Choose a model from this launch's runtime catalog.".into(),
      ));
    }
    let model = &choice.model;
    if !catalog.models().iter().any(|advertised| {
      advertised.model.model_provider == model.model_provider && advertised.model.model_id == model.model_id
    }) {
      return Err(Error::InvalidRequest(
        "The model was not offered by this launch's runtime catalog.".into(),
      ));
    }
    let catalog_revision = catalog
      .catalog
      .catalog_revision
      .clone()
      .ok_or_else(|| Error::InvalidResponse("The daemon omitted verification for the chosen model.".into()))?;
    self.request.model = Some(SessionCreationModelSelection {
      model_provider: model.model_provider.clone(),
      model_id: model.model_id.clone(),
      catalog_revision,
      runtime_profile_id: catalog.catalog.runtime_profile_id.clone(),
      runtime_revision: catalog.catalog.runtime_revision,
      runtime_plan_id: catalog.catalog.runtime_plan_id.clone(),
    });
    Ok(self)
  }

  /// The requested first-prompt model identity, when the app selected one.
  pub fn selected_model(&self) -> Option<ModelIdentity> {
    self.request.model.as_ref().map(|model| ModelIdentity {
      model_provider: model.model_provider.clone(),
      model_id: model.model_id.clone(),
      display_name: None,
    })
  }

  /// Clear the draft model selection and use the runtime default.
  pub fn with_runtime_default_model(mut self) -> Self {
    self.request.model = None;
    self
  }

  /// Attach staged images from the same project before submitting the launch.
  pub fn with_images(mut self, images: &[StagedImage]) -> Result<Self, Error> {
    self.request.image_ids = crate::images::image_ids(
      &ImageTarget::Project {
        project_id: self.project_id().into(),
      },
      images,
    )?;
    Ok(self)
  }

  /// Supply app-owned MCP servers at creation for Grok or ZCode.
  /// For ZCode, a nonempty list replaces the native file-backed server set and
  /// an empty list inherits native settings. Keep a saved launch private and
  /// carry the original settings on exact retries.
  pub fn with_initial_mcp_servers(mut self, servers: Vec<McpServer>) -> Result<Self, Error> {
    validate_initial_mcp_servers(self.provider(), &servers)?;
    self.initial_mcp_servers = servers;
    Ok(self)
  }

  /// Install custom Grok subagents before the first prompt and save them for
  /// future attachments of the native session. Persist this launch privately.
  pub fn with_initial_grok_subagents(mut self, agents: Vec<GrokSubagent>) -> Result<Self, Error> {
    if !agents.is_empty() && self.provider() != Provider::Grok {
      return Err(Error::InvalidRequest(
        "Initial Grok subagents require a Grok session.".into(),
      ));
    }
    self.initial_grok_subagents = session_definitions(agents)?;
    Ok(self)
  }

  /// Configure ZCode subagents before the first prompt and retain the
  /// configuration for later cold attachments. Persist this launch privately.
  pub fn with_initial_zcode_subagent_configuration(
    mut self,
    configuration: ZCodeSubagentConfiguration,
  ) -> Result<Self, Error> {
    validate_initial_zcode_subagent_configuration(self.provider(), Some(&configuration))?;
    self.initial_zcode_subagent_configuration =
      (configuration.source() != ZCodeSubagentSource::Inherit).then_some(configuration);
    Ok(self)
  }

  /// Hide exact model-tool names for the first parent prompt of a verified
  /// ZCode launch. The daemon uses native Queue admission for this input.
  pub fn with_initial_hidden_tools(
    mut self,
    tools: impl IntoIterator<Item = impl Into<String>>,
  ) -> Result<Self, Error> {
    self.initial_hidden_tools = HiddenTools::new(tools)?;
    self.validate_initial_hidden_tools()?;
    Ok(self)
  }

  /// Deny exact native OpenCode tool actions for this new session. The policy
  /// is part of the prepared launch and is verified before the first prompt.
  pub fn with_opencode_tool_denials(
    mut self,
    actions: impl IntoIterator<Item = impl Into<String>>,
  ) -> Result<Self, Error> {
    self.initial_opencode_tool_denials =
      SessionToolDenials::new(actions).map_err(|error| Error::InvalidRequest(error.to_string()))?;
    self.validate_opencode_tool_denials()?;
    Ok(self)
  }

  /// Declare app-owned tools for a new managed Codex thread. The daemon
  /// retains the declarations with that thread and exposes its callbacks
  /// through [`Session::pending_app_tool_calls`].
  pub fn with_codex_dynamic_tools(mut self, tools: Vec<CodexDynamicTool>) -> Result<Self, Error> {
    validate_initial_codex_dynamic_tools(self.provider(), &tools)?;
    self.initial_codex_dynamic_tools = tools;
    Ok(self)
  }

  fn validate_opencode_tool_denials(&self) -> Result<(), Error> {
    if !self.initial_opencode_tool_denials.is_empty() && self.provider() != Provider::OpenCode {
      return Err(Error::InvalidRequest(
        "OpenCode tool denials require an OpenCode session.".into(),
      ));
    }
    Ok(())
  }

  fn validate_initial_hidden_tools(&self) -> Result<(), Error> {
    if !self.initial_hidden_tools.is_empty() && self.provider() != Provider::ZCode {
      return Err(Error::InvalidRequest(
        "First-prompt tool visibility requires a ZCode session.".into(),
      ));
    }
    Ok(())
  }

  fn wire_request(&self) -> CreateProjectSessionRequest {
    CreateProjectSessionRequest {
      request_id: self.request_id.to_string(),
      project_id: self.request.project_id.clone(),
      provider: self.request.provider,
      prompt: self.request.prompt.clone(),
      runtime_profile_id: self.request.runtime_profile_id.clone(),
      runtime_revision: self.request.runtime_revision,
      runtime_plan_id: Some(self.request.runtime_plan_id.clone()),
      model: self.request.model.clone(),
      image_ids: self.request.image_ids.clone(),
    }
  }

  fn creation_model_scope(&self) -> ListSessionCreationModelsRequest {
    ListSessionCreationModelsRequest {
      project_id: self.project_id().into(),
      provider: self.provider(),
      runtime_profile_id: self.request.runtime_profile_id.clone(),
      runtime_revision: self.request.runtime_revision,
      runtime_plan_id: Some(self.request.runtime_plan_id.clone()),
    }
  }

  fn prepared_request(&self) -> CreateSessionWithExtensionsRequest {
    CreateSessionWithExtensionsRequest {
      creation: self.wire_request(),
      initial_mcp_servers: self.initial_mcp_servers.clone(),
      initial_grok_subagents: self.initial_grok_subagents.clone(),
      initial_opencode_tool_denials: self.initial_opencode_tool_denials.clone(),
      initial_codex_dynamic_tools: self.initial_codex_dynamic_tools.clone(),
      initial_zcode_subagent_configuration: self.initial_zcode_subagent_configuration.clone(),
      initial_hidden_tools: self.initial_hidden_tools.clone(),
    }
  }

  fn validate_extensions(&self) -> Result<(), Error> {
    validate_initial_mcp_servers(self.provider(), &self.initial_mcp_servers)?;
    validate_initial_grok_subagents(self.provider(), &self.initial_grok_subagents)?;
    validate_initial_codex_dynamic_tools(self.provider(), &self.initial_codex_dynamic_tools)?;
    validate_initial_zcode_subagent_configuration(self.provider(), self.initial_zcode_subagent_configuration.as_ref())?;
    self.validate_initial_hidden_tools()?;
    self.validate_opencode_tool_denials()
  }

  fn handle(&self, client: &Client, session_key: Option<String>) -> Session {
    Session {
      client: client.clone(),
      locator: Locator::Request {
        request_id: self.request_id,
        launch: Some(ExpectedLaunch {
          project_id: self.project_id().into(),
          provider: self.provider(),
          session_key,
        }),
      },
    }
  }
}

impl Client {
  /// Prepare an initial prompt using the project's automatic runtime selection.
  pub async fn prepare_session(
    &self,
    project: &Project,
    provider: Provider,
    prompt: impl Into<String>,
  ) -> Result<CreateSession, Error> {
    self
      .prepare_session_using(project, provider, None, Uuid::new_v4(), prompt)
      .await
  }

  /// Prepare a launch using an explicit request identity and optional runtime profile.
  pub async fn prepare_session_using(
    &self,
    project: &Project,
    provider: Provider,
    profile_id: Option<&str>,
    request_id: Uuid,
    prompt: impl Into<String>,
  ) -> Result<CreateSession, Error> {
    let options = self.launch_options(project).await?;
    prepare(&options, provider, profile_id, request_id, prompt.into())
  }

  /// Discover choices for a prepared launch. The daemon may start or consult
  /// its configured runtime for this catalog. It sends no session prompt.
  pub async fn creation_models(&self, launch: &CreateSession) -> Result<LaunchModels, Error> {
    let scope = launch.creation_model_scope();
    let catalog = self.request("list_session_creation_models", &scope).await?;
    LaunchModels::from_response(scope, catalog)
  }

  /// Admit the prepared request. Native creation and first-input delivery can
  /// settle later. Reopen the same request ID after an ambiguous outcome.
  pub async fn create_session(&self, launch: &CreateSession) -> Result<Session, Error> {
    launch.validate_extensions()?;
    let response: Result<SessionSnapshot, SessionCreationError> = if launch.initial_mcp_servers.is_empty()
      && launch.initial_grok_subagents.is_empty()
      && launch.initial_opencode_tool_denials.is_empty()
      && launch.initial_codex_dynamic_tools.is_empty()
      && launch.initial_zcode_subagent_configuration.is_none()
      && launch.initial_hidden_tools.is_empty()
    {
      self.request("create_project_session", launch.wire_request()).await?
    } else {
      self
        .request("create_session_with_extensions", launch.prepared_request())
        .await?
    };
    let snapshot = response.map_err(|error| Error::Creation {
      request_id: launch.request_id,
      message: error.message,
      may_have_started: error.may_have_started,
    })?;
    let session = launch.handle(self, snapshot.session_key.clone());
    session.check_snapshot(&snapshot)?;
    Ok(session)
  }

  /// Read the receipt for this exact launch without dispatching or refreshing it.
  /// Supply the verified key when an earlier observation already identified
  /// the native session. A successful recovery retains its validated key.
  pub async fn recover_session(
    &self,
    launch: &CreateSession,
    verified_key: Option<&str>,
  ) -> Result<Option<Session>, Error> {
    launch.validate_extensions()?;
    let observed: Option<SessionSnapshot> = self
      .request(
        "get_prepared_session_with_extensions_receipt",
        launch.prepared_request(),
      )
      .await?;
    let Some(snapshot) = observed else {
      return Ok(None);
    };
    launch
      .handle(self, verified_key.map(str::to_owned))
      .check_snapshot(&snapshot)?;
    Ok(Some(launch.handle(self, snapshot.session_key)))
  }

  /// Open a managed session handle using the durable creation request identity.
  pub fn session(&self, request_id: Uuid) -> Session {
    Session {
      client: self.clone(),
      locator: Locator::Request {
        request_id,
        launch: None,
      },
    }
  }

  /// Open a live session handle using an opaque key supplied by Tokn Session.
  /// Operations still validate the key against the daemon's native catalog.
  pub fn session_by_key(&self, session_key: impl Into<String>) -> Session {
    Session {
      client: self.clone(),
      locator: Locator::Key(session_key.into()),
    }
  }
}

fn prepare(
  options: &LaunchOptions,
  provider: Provider,
  profile_id: Option<&str>,
  request_id: Uuid,
  prompt: String,
) -> Result<CreateSession, Error> {
  if request_id.is_nil() {
    return Err(Error::InvalidRequest("Use a non-nil creation request ID.".into()));
  }
  let option = options
    .providers
    .iter()
    .find(|candidate| candidate.provider == provider)
    .ok_or_else(|| Error::InvalidRequest("This project does not offer the selected provider.".into()))?;
  let (available, runtime_plan_id, reason, profile, revision) = match profile_id {
    Some(id) => {
      let runtime = option
        .runtimes
        .iter()
        .find(|candidate| candidate.profile_id == id)
        .ok_or_else(|| {
          Error::InvalidRequest("This runtime profile is unavailable for the selected provider.".into())
        })?;
      (
        runtime.available,
        &runtime.runtime_plan_id,
        &runtime.reason,
        Some(id.into()),
        Some(runtime.revision),
      )
    }
    None => (option.available, &option.runtime_plan_id, &option.reason, None, None),
  };
  let runtime_plan_id = runtime_plan_id.as_ref().filter(|_| available).cloned().ok_or_else(|| {
    Error::InvalidRequest(
      reason
        .clone()
        .unwrap_or_else(|| "The selected runtime is unavailable.".into()),
    )
  })?;
  Ok(CreateSession {
    request_id,
    initial_mcp_servers: Vec::new(),
    initial_grok_subagents: Vec::new(),
    initial_opencode_tool_denials: SessionToolDenials::default(),
    initial_codex_dynamic_tools: Vec::new(),
    initial_zcode_subagent_configuration: None,
    initial_hidden_tools: HiddenTools::default(),
    request: Launch {
      project_id: options.project_id.clone(),
      provider,
      prompt,
      model: None,
      image_ids: Vec::new(),
      runtime_plan_id,
      runtime_profile_id: profile,
      runtime_revision: revision,
    },
  })
}

fn validate_initial_mcp_servers(provider: Provider, servers: &[McpServer]) -> Result<(), Error> {
  if !servers.is_empty() && !matches!(provider, Provider::Grok | Provider::ZCode) {
    return Err(Error::InvalidRequest(
      "Initial MCP servers require a Grok or ZCode session.".into(),
    ));
  }
  if provider == Provider::ZCode {
    return Ok(tokn_interaction_core::validate_zcode_mcp_servers(servers)?);
  }
  Ok(validate_mcp_servers(servers)?)
}

fn validate_initial_grok_subagents(provider: Provider, agents: &[NativeDefinition]) -> Result<(), Error> {
  if !agents.is_empty() && provider != Provider::Grok {
    return Err(Error::InvalidRequest(
      "Initial Grok subagents require a Grok session.".into(),
    ));
  }
  Ok(validate_session_subagents(agents)?)
}

fn validate_initial_zcode_subagent_configuration(
  provider: Provider,
  configuration: Option<&ZCodeSubagentConfiguration>,
) -> Result<(), Error> {
  let Some(configuration) = configuration else {
    return Ok(());
  };
  if provider != Provider::ZCode {
    return Err(Error::InvalidRequest(
      "Initial ZCode subagent settings require a ZCode session.".into(),
    ));
  }
  configuration.validate().map_err(Error::InvalidRequest)
}

fn validate_initial_codex_dynamic_tools(provider: Provider, tools: &[CodexDynamicTool]) -> Result<(), Error> {
  if !tools.is_empty() && provider != Provider::Codex {
    return Err(Error::InvalidRequest(
      "Codex dynamic tools require a managed Codex session.".into(),
    ));
  }
  validate_codex_dynamic_tools(tools).map_err(Error::InvalidRequest)
}

/// Daemon-confirmed progress for a managed session.
#[derive(Clone, Debug, Deserialize)]
pub struct SessionSnapshot {
  pub revision: u64,
  pub request_id: Uuid,
  pub project_id: String,
  #[serde(deserialize_with = "snapshot_provider")]
  pub provider: Provider,
  pub status: ManagedSessionStatus,
  pub session_id: Option<String>,
  pub session_key: Option<String>,
  pub message: Option<String>,
  pub last_turn_error: Option<String>,
  pub pending_dialog: Option<ManagedSessionDialog>,
  pub creation_input_state: Option<FirstInputState>,
  pub creation_phase: Option<CreationPhase>,
}

fn snapshot_provider<'de, D>(deserializer: D) -> Result<Provider, D::Error>
where
  D: serde::Deserializer<'de>,
{
  let name = String::deserialize(deserializer)?;
  // The Viewer stores OpenCode history under its CLI name. Creation commands
  // use the interaction provider's wire enum instead.
  let name = if name == "opencode" { "open_code".into() } else { name };
  Provider::deserialize(Value::String(name)).map_err(serde::de::Error::custom)
}

/// One message admission. Prepare an `InputReceiptLookup` to recover the
/// receipt without retaining the message after a disconnect.
#[derive(Clone, Serialize, Deserialize)]
pub struct Message {
  pub request_id: Uuid,
  pub text: String,
  pub delivery: Option<DeliveryMode>,
  pub image_ids: Vec<String>,
  pub model_selection: Option<MessageModelSelection>,
  #[serde(default, skip_serializing_if = "crate::HiddenTools::is_empty")]
  pub hidden_tools: crate::HiddenTools,
}

impl Message {
  pub fn new(request_id: Uuid, text: impl Into<String>) -> Self {
    Self {
      request_id,
      text: text.into(),
      delivery: None,
      image_ids: Vec::new(),
      model_selection: None,
      hidden_tools: crate::HiddenTools::default(),
    }
  }

  pub fn with_delivery(mut self, delivery: DeliveryMode) -> Self {
    self.delivery = Some(delivery);
    self
  }

  /// Hide exact tool names from the model's catalog for this input.
  /// Use explicit Queue delivery on a ZCode runtime that advertises support.
  pub fn with_hidden_tools(mut self, tools: impl IntoIterator<Item = impl Into<String>>) -> Result<Self, Error> {
    self.hidden_tools = crate::HiddenTools::new(tools)?;
    Ok(self)
  }

  pub(crate) fn wire_request(&self, session_key: String) -> SubmitSessionInputRequest {
    SubmitSessionInputRequest {
      request_id: self.request_id.to_string(),
      session_key,
      text: self.text.clone(),
      delivery: self.delivery,
      image_ids: self.image_ids.clone(),
      model_selection: self.model_selection.clone(),
      hidden_tools: self.hidden_tools.clone(),
    }
  }
}

#[derive(Clone)]
pub(crate) enum Locator {
  Request {
    request_id: Uuid,
    launch: Option<ExpectedLaunch>,
  },
  Key(String),
}

#[derive(Clone)]
pub(crate) struct ExpectedLaunch {
  project_id: String,
  provider: Provider,
  session_key: Option<String>,
}

impl ExpectedLaunch {
  fn check_snapshot(&self, snapshot: &SessionSnapshot) -> Result<(), Error> {
    if self.project_id != snapshot.project_id || self.provider != snapshot.provider {
      return Err(Error::InvalidResponse(
        "The daemon returned a receipt for a different project or provider.".into(),
      ));
    }
    if let Some(session_key) = &self.session_key {
      check_session_key(session_key, snapshot.session_key.as_deref())?;
    }
    Ok(())
  }
}

/// Client-side handle. The daemon retains the live runtime when this is dropped.
#[derive(Clone)]
pub struct Session {
  pub(crate) client: Client,
  pub(crate) locator: Locator,
}

impl Session {
  fn locator_request(&self) -> ManagedSessionRequest {
    match &self.locator {
      Locator::Request { request_id, .. } => ManagedSessionRequest {
        request_id: Some(request_id.to_string()),
        session_key: None,
      },
      Locator::Key(key) => ManagedSessionRequest {
        request_id: None,
        session_key: Some(key.clone()),
      },
    }
  }

  /// Recover managed progress after the caller or daemon reconnects.
  pub async fn snapshot(&self) -> Result<Option<SessionSnapshot>, Error> {
    self.read_snapshot("get_managed_session").await
  }

  async fn read_snapshot(&self, command: &'static str) -> Result<Option<SessionSnapshot>, Error> {
    let result = self.client.request(command, self.locator_request()).await?;
    if let Some(snapshot) = &result {
      self.check_snapshot(snapshot)?;
    }
    Ok(result)
  }

  /// Check a pinned launch before an operation that uses its creation ID.
  /// The following request remains attached to the same daemon instance.
  pub(crate) async fn verify_launch(&self) -> Result<(), Error> {
    if matches!(self.locator, Locator::Request { launch: Some(_), .. }) && self.snapshot().await?.is_none() {
      return Err(Error::SessionNotReady);
    }
    Ok(())
  }

  /// Obtain the host-verified session key, waiting for native history in the
  /// caller if the daemon reports `SessionNotReady`.
  pub async fn session_key(&self) -> Result<String, Error> {
    self.session_key_from("get_managed_session").await
  }

  /// Obtain a key that the daemon already published, without reconciling history.
  pub(crate) async fn published_session_key(&self) -> Result<String, Error> {
    self.session_key_from("get_managed_session_receipt").await
  }

  async fn session_key_from(&self, command: &'static str) -> Result<String, Error> {
    match &self.locator {
      Locator::Key(key) => Ok(key.clone()),
      Locator::Request { .. } => self
        .read_snapshot(command)
        .await?
        .and_then(|snapshot| snapshot.session_key)
        .ok_or(Error::SessionNotReady),
    }
  }

  pub async fn input_status(&self) -> Result<SessionInputStatus, Error> {
    self
      .client
      .request(
        "get_session_input_status",
        SessionInputStatusRequest {
          session_key: self.session_key().await?,
        },
      )
      .await
  }

  /// Inspect current live controls and bounded output for this exact session.
  /// This operation only observes the runtime already associated with it.
  pub async fn control_status(&self) -> Result<SessionControlStatus, Error> {
    let session_key = self.session_key().await?;
    let control: SessionControlStatus = self
      .client
      .request(
        "get_session_control",
        SessionControlRequest {
          session_key: session_key.clone(),
        },
      )
      .await?;
    checked_control(&session_key, control)
  }

  /// Inspect the current model reported by the session's existing runtime.
  /// A session without a connected runtime may report unavailable status.
  pub async fn model_status(&self) -> Result<SessionModelStatus, Error> {
    self
      .client
      .request(
        "get_session_model_status",
        SessionModelStatusRequest {
          session_key: self.session_key().await?,
        },
      )
      .await
  }

  /// Inspect the model catalog and capabilities exposed by the connected
  /// runtime. This read never starts an agent or resumes the session.
  pub async fn models(&self) -> Result<SessionModels, Error> {
    self
      .client
      .request(
        "list_session_models",
        ListSessionModelsRequest {
          session_key: self.session_key().await?,
        },
      )
      .await
  }

  /// Submit a message and wait for the provider's delivery outcome. Use
  /// `begin_send` when the same task needs to handle human input while it waits.
  pub async fn send(&self, message: &Message) -> Result<InputReceipt, Error> {
    self.message("submit_session_input", message).await
  }

  /// Start delivery and return the daemon's current receipt. For new work that
  /// receipt is pending. While delivery continues, the caller can answer input
  /// requests and check `input_receipt` or `lookup_input_receipt` for the outcome.
  pub async fn begin_send(&self, message: &Message) -> Result<InputReceipt, Error> {
    self.message("begin_sdk_session_input", message).await
  }

  async fn message(&self, command: &'static str, message: &Message) -> Result<InputReceipt, Error> {
    message.hidden_tools.validate_delivery(message.delivery)?;
    let receipt = self
      .client
      .request(command, message.wire_request(self.session_key().await?))
      .await?;
    checked_input(message.request_id, receipt)
  }

  /// Stop the turn identified by a previously observed control status.
  /// Keep the same observation and request ID when checking a retry.
  pub async fn cancel_turn(&self, request_id: Uuid, observed: &SessionControlStatus) -> Result<InputReceipt, Error> {
    let session_key = self.session_key().await?;
    if session_key != observed.session_key {
      return Err(Error::InvalidRequest(
        "The observed turn belongs to another session.".into(),
      ));
    }
    let target = observed
      .cancel_target
      .clone()
      .ok_or_else(|| Error::InvalidRequest("This observation has no interruptible turn.".into()))?;
    let receipt = self
      .client
      .request(
        "cancel_session_turn",
        CancelSessionTurnRequest {
          request_id: request_id.to_string(),
          session_key,
          target,
        },
      )
      .await?;
    checked_input(request_id, receipt)
  }

  /// Ask the managed session to stop its current turn or in-flight creation.
  pub async fn stop(&self) -> Result<SessionSnapshot, Error> {
    self.verify_launch().await?;
    let snapshot = self
      .client
      .request("stop_managed_session", self.locator_request())
      .await?;
    self.check_snapshot(&snapshot)?;
    Ok(snapshot)
  }

  /// Resume a managed Pi session. RPC providers return their retained
  /// creation snapshot and reconnect through their normal live controls.
  pub async fn resume(&self) -> Result<SessionSnapshot, Error> {
    self.verify_launch().await?;
    let snapshot = self
      .client
      .request("resume_managed_session", self.locator_request())
      .await?;
    self.check_snapshot(&snapshot)?;
    Ok(snapshot)
  }

  pub(crate) fn check_snapshot(&self, snapshot: &SessionSnapshot) -> Result<(), Error> {
    match &self.locator {
      Locator::Request { request_id, launch } => {
        check_request_id(*request_id, snapshot.request_id)?;
        launch.as_ref().map_or(Ok(()), |launch| launch.check_snapshot(snapshot))
      }
      Locator::Key(key) => check_session_key(key, snapshot.session_key.as_deref()),
    }
  }
}

fn checked_control(expected: &str, control: SessionControlStatus) -> Result<SessionControlStatus, Error> {
  check_session_key(expected, Some(&control.session_key))?;
  Ok(control)
}

fn check_session_key(expected: &str, actual: Option<&str>) -> Result<(), Error> {
  if actual != Some(expected) {
    return Err(Error::InvalidResponse(
      "The daemon returned a different session.".into(),
    ));
  }
  Ok(())
}

pub(crate) fn checked_input(expected: Uuid, receipt: InputReceipt) -> Result<InputReceipt, Error> {
  let received =
    Uuid::parse_str(&receipt.request_id).map_err(|_| Error::InvalidResponse("Invalid input receipt ID.".into()))?;
  check_request_id(expected, received)?;
  Ok(receipt)
}

fn check_request_id(expected: Uuid, received: Uuid) -> Result<(), Error> {
  if expected != received {
    return Err(Error::InvalidResponse(
      "The daemon returned a receipt for a different request.".into(),
    ));
  }
  Ok(())
}
/// Session updates carry revisioned data. Other events indicate which state to refresh.
#[derive(Debug)]
#[non_exhaustive]
pub enum Event {
  Ready,
  ManagedSessionChanged(SessionSnapshot),
  SessionNotification(SessionNotification),
  SessionUpdated(Box<crate::SessionDelta>),
  /// An already observed session committed a new window or a follow error.
  HistoryChanged {
    session_key: String,
  },
  HistoryReset {
    session_key: Option<String>,
  },
  LiveOutputChanged {
    session_key: Option<String>,
  },
  /// Read pending interactions again. A missing key invalidates all observed sessions.
  InteractionsChanged {
    session_key: Option<String>,
  },
  /// Refresh pending app tool calls for this session. A missing key requests
  /// a fresh read for every observed app-tool session after event loss.
  AppToolCallsChanged {
    session_key: Option<String>,
  },
  RuntimesChanged,
}

impl Event {
  /// The opaque native key for events that identify a verified session.
  pub fn session_key(&self) -> Option<&str> {
    match self {
      Self::ManagedSessionChanged(snapshot) => snapshot.session_key.as_deref(),
      Self::SessionNotification(notification) => Some(&notification.session_key),
      Self::SessionUpdated(update) => Some(&update.session_key),
      Self::HistoryChanged { session_key } => Some(session_key),
      Self::HistoryReset { session_key }
      | Self::LiveOutputChanged { session_key }
      | Self::InteractionsChanged { session_key }
      | Self::AppToolCallsChanged { session_key } => session_key.as_deref(),
      Self::Ready | Self::RuntimesChanged => None,
    }
  }
}

/// Indexed activity for an exact session. For native turn state, read
/// `Session::control_status` after reconnecting or missing notifications.
#[derive(Clone, Debug, Deserialize)]
pub struct SessionNotification {
  pub session_key: String,
  pub updated_at_ms: Option<i64>,
  #[serde(default)]
  pub removed: bool,
  pub is_running: bool,
  pub latest_assistant_message: Option<AssistantMessagePreview>,
  pub message_revision: Option<String>,
}

pub struct Events(DaemonEvents);

impl Events {
  pub(crate) fn new(stream: DaemonEvents) -> Self {
    Self(stream)
  }

  pub async fn next(&mut self) -> Result<Option<Event>, Error> {
    while let Some(event) = self.0.next().await? {
      if let Some(decoded) = decode_event(event)? {
        return Ok(Some(decoded));
      }
    }
    Ok(None)
  }
}

fn decode_event(event: DaemonEvent) -> Result<Option<Event>, Error> {
  let value = match event.event.as_str() {
    "ready" => Event::Ready,
    "managed-session-changed" => Event::ManagedSessionChanged(
      serde_json::from_value(event.payload)
        .map_err(|_| Error::InvalidResponse("Invalid managed session event.".into()))?,
    ),
    "session-notification" => Event::SessionNotification(
      serde_json::from_value(event.payload)
        .map_err(|_| Error::InvalidResponse("Invalid session notification.".into()))?,
    ),
    "session-updated" => Event::SessionUpdated(
      serde_json::from_value(event.payload).map_err(|_| Error::InvalidResponse("Invalid session update.".into()))?,
    ),
    "history-changed" => {
      #[derive(Deserialize)]
      struct Change {
        session_key: Option<String>,
        reset: bool,
      }
      let change: Change =
        serde_json::from_value(event.payload).map_err(|_| Error::InvalidResponse("Invalid history reset.".into()))?;
      if change.reset {
        Event::HistoryReset {
          session_key: change.session_key,
        }
      } else if let Some(session_key) = change.session_key {
        Event::HistoryChanged { session_key }
      } else {
        return Ok(None);
      }
    }
    "session-live-output-changed" => {
      #[derive(Deserialize)]
      struct Change {
        #[serde(deserialize_with = "Deserialize::deserialize")]
        session_key: Option<String>,
      }
      let change: Change = serde_json::from_value(event.payload)
        .map_err(|_| Error::InvalidResponse("Invalid live output notification.".into()))?;
      Event::LiveOutputChanged {
        session_key: change.session_key,
      }
    }
    "rpc-runtimes-changed" | "rpc-session-workers-changed" => Event::RuntimesChanged,
    "session-interactions-changed" => {
      #[derive(Deserialize)]
      struct InteractionChange {
        session_key: Option<String>,
      }
      let change: InteractionChange = serde_json::from_value(event.payload)
        .map_err(|_| Error::InvalidResponse("Invalid interaction change event.".into()))?;
      Event::InteractionsChanged {
        session_key: change.session_key,
      }
    }
    "session-app-tool-calls-changed" => {
      #[derive(Deserialize)]
      #[serde(deny_unknown_fields)]
      struct AppToolChange {
        #[serde(deserialize_with = "Deserialize::deserialize")]
        session_key: Option<String>,
      }
      let change: AppToolChange = serde_json::from_value(event.payload)
        .map_err(|_| Error::InvalidResponse("Invalid app tool change event.".into()))?;
      if change.session_key.as_ref().is_some_and(String::is_empty) {
        return Err(Error::InvalidResponse(
          "Empty session key in app tool change event.".into(),
        ));
      }
      Event::AppToolCallsChanged {
        session_key: change.session_key,
      }
    }
    _ => return Ok(None),
  };
  Ok(Some(value))
}

#[cfg(test)]
mod tests {
  use super::*;

  fn launch_options() -> LaunchOptions {
    serde_json::from_value(json!({
      "project_id": "project",
      "providers": [
        {
          "provider": "open_code",
          "available": true,
          "supports_images": false,
          "runtime_plan_id": "automatic-pin",
          "runtimes": [
            {"profile_id": "explicit", "revision": 7, "name": "Fixture", "available": true, "runtime_plan_id": "pinned-profile"}
          ]
        },
        {
          "provider": "grok",
          "available": false,
          "reason": "Install Grok",
          "supports_images": false,
          "runtimes": []
        },
        {
          "provider": "codex",
          "available": true,
          "supports_images": true,
          "runtime_plan_id": "codex-plan",
          "runtimes": []
        },
        {
          "provider": "zcode",
          "available": true,
          "supports_images": false,
          "runtime_plan_id": "zcode-plan",
          "runtimes": []
        }
      ]
    })).unwrap()
  }

  #[test]
  fn prepares_and_replays_the_exact_runtime_plan() {
    let options = launch_options();
    let request_id = Uuid::new_v4();
    let automatic = prepare(&options, Provider::OpenCode, None, request_id, "prompt".into()).unwrap();
    let automatic_wire = automatic.wire_request();
    assert_eq!(automatic.request_id, request_id);
    assert_eq!(automatic_wire.runtime_plan_id.as_deref(), Some("automatic-pin"));
    assert!(automatic_wire.runtime_profile_id.is_none());
    assert!(automatic_wire.runtime_revision.is_none());

    let explicit = prepare(
      &options,
      Provider::OpenCode,
      Some("explicit"),
      request_id,
      "prompt".into(),
    )
    .unwrap();
    let saved = serde_json::to_value(explicit.with_initial_mcp_servers(Vec::new()).unwrap()).unwrap();
    assert!(saved.get("initial_mcp_servers").is_none());
    assert!(saved.get("model").is_none());
    assert!(saved.get("image_ids").is_none());
    let replay = serde_json::from_value::<CreateSession>(saved).unwrap().wire_request();
    assert_eq!(replay.request_id, request_id.to_string());
    assert_eq!(replay.project_id, "project");
    assert_eq!(replay.provider, Provider::OpenCode);
    assert_eq!(replay.runtime_profile_id.as_deref(), Some("explicit"));
    assert_eq!(replay.runtime_revision, Some(7));
    assert_eq!(replay.runtime_plan_id.as_deref(), Some("pinned-profile"));
  }

  fn creation_catalog(plan: &str, profile: &str, revision: u64) -> SessionCreationModels {
    serde_json::from_value(json!({
      "models": [
        {"model": {"model_provider":"first", "model_id":"example-model", "display_name":"Example one"}, "supports_images": false},
        {"model": {"model_provider":"second", "model_id":"example-model", "display_name":"Example two"}, "supports_images": true}
      ],
      "catalog_revision": "a".repeat(64),
      "runtime_profile_id": profile,
      "runtime_revision": revision,
      "runtime_plan_id": plan,
    })).unwrap()
  }

  #[test]
  fn automatic_launch_preserves_the_exact_selected_model_and_resolved_runtime_proof() {
    let request_id = Uuid::new_v4();
    let launch = prepare(&launch_options(), Provider::OpenCode, None, request_id, "prompt".into()).unwrap();
    let catalog = LaunchModels::from_response(
      launch.creation_model_scope(),
      creation_catalog("automatic-pin", "resolved-runtime", 12),
    )
    .unwrap();
    let selected = launch.with_model(&catalog, &catalog.models()[1]).unwrap();
    let bytes = serde_json::to_vec(&selected).unwrap();
    let loaded: CreateSession = serde_json::from_slice(&bytes).unwrap();
    let recovery = loaded.prepared_request().creation;
    let creation = selected.wire_request();
    assert_eq!(
      serde_json::to_value(&recovery).unwrap(),
      serde_json::to_value(&creation).unwrap()
    );
    assert_eq!(recovery.request_id, request_id.to_string());
    assert_eq!(recovery.runtime_plan_id.as_deref(), Some("automatic-pin"));
    assert!(recovery.runtime_profile_id.is_none());
    assert!(recovery.runtime_revision.is_none());
    let proof = recovery.model.unwrap();
    assert_eq!(proof.model_provider.as_deref(), Some("second"));
    assert_eq!(proof.model_id, "example-model");
    assert_eq!(proof.catalog_revision, "a".repeat(64));
    assert_eq!(proof.runtime_profile_id.as_deref(), Some("resolved-runtime"));
    assert_eq!(proof.runtime_revision, Some(12));
    assert_eq!(proof.runtime_plan_id.as_deref(), Some("automatic-pin"));
    assert_eq!(
      loaded.selected_model().unwrap().model_provider.as_deref(),
      Some("second")
    );
    assert!(loaded.with_runtime_default_model().wire_request().model.is_none());
  }

  #[test]
  fn launch_models_require_the_matching_project_runtime_and_catalog_choice() {
    let options = launch_options();
    let explicit = prepare(
      &options,
      Provider::OpenCode,
      Some("explicit"),
      Uuid::new_v4(),
      "prompt".into(),
    )
    .unwrap();
    let scope = explicit.creation_model_scope();
    for stale in [
      creation_catalog("different-plan", "explicit", 7),
      creation_catalog("pinned-profile", "different-profile", 7),
      creation_catalog("pinned-profile", "explicit", 8),
    ] {
      assert!(matches!(
        LaunchModels::from_response(scope.clone(), stale),
        Err(Error::InvalidResponse(_))
      ));
    }
    let catalog =
      LaunchModels::from_response(scope.clone(), creation_catalog("pinned-profile", "explicit", 7)).unwrap();
    let model = &catalog.models()[0];
    let automatic = prepare(&options, Provider::OpenCode, None, Uuid::new_v4(), "prompt".into()).unwrap();
    assert!(matches!(
      automatic.with_model(&catalog, model),
      Err(Error::InvalidRequest(_))
    ));
    let mut other = explicit.clone();
    other.request.project_id = "another-project".into();
    assert!(matches!(
      other.with_model(&catalog, model),
      Err(Error::InvalidRequest(_))
    ));

    let mut missing = model.clone();
    missing.model.model_provider = Some("unlisted-provider".into());
    assert!(matches!(
      explicit.clone().with_model(&catalog, &missing),
      Err(Error::InvalidRequest(_))
    ));
    assert!(explicit.with_model(&catalog, model).is_ok());

    let mut empty = creation_catalog("pinned-profile", "explicit", 7);
    empty.catalog_revision = None;
    assert!(matches!(
      LaunchModels::from_response(scope.clone(), empty.clone()),
      Err(Error::InvalidResponse(_))
    ));
    empty.models.clear();
    empty.reason = Some("Use the runtime default.".into());
    let catalog = LaunchModels::from_response(scope, empty).unwrap();
    assert!(catalog.models().is_empty());
    assert_eq!(catalog.reason(), Some("Use the runtime default."));
  }

  #[test]
  fn pi_selection_uses_a_catalog_without_a_shared_runtime_profile() {
    let options: LaunchOptions = serde_json::from_value(json!({
      "project_id":"project",
      "providers":[{"provider":"pi", "available":true, "supports_images":true, "runtime_plan_id":"worker-plan", "runtimes":[]}]
    })).unwrap();
    let launch = prepare(&options, Provider::Pi, None, Uuid::new_v4(), "prompt".into()).unwrap();
    let mut response = creation_catalog("worker-plan", "unused", 0);
    response.runtime_profile_id = None;
    response.runtime_revision = None;
    let catalog = LaunchModels::from_response(launch.creation_model_scope(), response).unwrap();
    let proof = launch
      .with_model(&catalog, &catalog.models()[0])
      .unwrap()
      .wire_request()
      .model
      .unwrap();
    assert!(proof.runtime_profile_id.is_none());
    assert!(proof.runtime_revision.is_none());
    assert_eq!(proof.runtime_plan_id.as_deref(), Some("worker-plan"));
  }

  #[test]
  fn preserves_grok_initial_extensions_when_reloading_the_launch() {
    use crate::mcp::McpTransport;
    use std::collections::BTreeMap;

    let mut options = launch_options();
    let grok = options
      .providers
      .iter_mut()
      .find(|option| option.provider == Provider::Grok)
      .unwrap();
    grok.available = true;
    grok.runtime_plan_id = Some("grok-plan".into());

    let request_id = Uuid::new_v4();
    let grok = prepare(&options, Provider::Grok, None, request_id, "prompt".into()).unwrap();
    let server = McpServer {
      name: "fixture".into(),
      transport: McpTransport::Http {
        url: "https://fixture.example/mcp".into(),
        headers: BTreeMap::from([("Authorization".into(), "Bearer fixture".into())]),
      },
    };
    assert!(matches!(
      grok
        .clone()
        .with_initial_mcp_servers(vec![server.clone(), server.clone()]),
      Err(Error::Interaction(_))
    ));
    let agent = GrokSubagent::new("fixture-agent", "Check fixture data", "Read synthetic examples.").unwrap();
    let launch = grok
      .with_initial_mcp_servers(vec![server.clone()])
      .unwrap()
      .with_initial_grok_subagents(vec![agent.clone()])
      .unwrap();
    let saved = serde_json::to_vec(&launch).unwrap();
    let reloaded: CreateSession = serde_json::from_slice(&saved).unwrap();
    let prepared = reloaded.prepared_request();
    let creation = prepared.creation;
    assert_eq!(creation.request_id, request_id.to_string());
    assert_eq!(creation.project_id, "project");
    assert_eq!(creation.provider, Provider::Grok);
    assert_eq!(creation.runtime_plan_id.as_deref(), Some("grok-plan"));
    assert_eq!(prepared.initial_mcp_servers, vec![server.clone()]);
    assert_eq!(prepared.initial_grok_subagents[0].name(), "fixture-agent");
    assert_eq!(prepared.initial_grok_subagents[0].prompt, "Read synthetic examples.");

    let opencode = prepare(&options, Provider::OpenCode, None, Uuid::new_v4(), "prompt".into()).unwrap();
    assert!(matches!(
      opencode.clone().with_initial_grok_subagents(vec![agent]),
      Err(Error::InvalidRequest(_))
    ));
    assert!(matches!(
      opencode.with_initial_mcp_servers(vec![server]),
      Err(Error::InvalidRequest(_))
    ));
  }

  #[test]
  fn saved_zcode_launch_preserves_the_exact_local_mcp_replacement() {
    let request_id = Uuid::new_v4();
    let launch = prepare(&launch_options(), Provider::ZCode, None, request_id, "prompt".into()).unwrap();
    let stdio = McpServer::stdio("fixture-local", std::env::current_exe().unwrap());
    assert!(
      launch
        .clone()
        .with_initial_mcp_servers(vec![McpServer::http("fixture", "https://fixture.example/mcp")])
        .is_err()
    );
    let launch = launch.with_initial_mcp_servers(vec![stdio.clone()]).unwrap();
    let restored: CreateSession = serde_json::from_slice(&serde_json::to_vec(&launch).unwrap()).unwrap();
    restored.validate_extensions().unwrap();
    let prepared = restored.prepared_request();
    assert_eq!(prepared.creation.request_id, request_id.to_string());
    assert_eq!(prepared.initial_mcp_servers, vec![stdio]);
  }

  #[test]
  fn saved_launch_preserves_canonical_first_prompt_hidden_tools() {
    let request_id = Uuid::new_v4();
    let draft = prepare(&launch_options(), Provider::ZCode, None, request_id, "prompt".into()).unwrap();
    let ordinary = serde_json::to_value(&draft).unwrap();
    assert!(ordinary.get("initial_hidden_tools").is_none());
    let restored: CreateSession = serde_json::from_value(ordinary.clone()).unwrap();
    assert!(restored.prepared_request().initial_hidden_tools.is_empty());
    assert!(
      serde_json::to_value(restored.prepared_request())
        .unwrap()
        .get("initial_hidden_tools")
        .is_none()
    );

    let first = draft
      .clone()
      .with_initial_hidden_tools(["mcp__fixture__lookup", "WebFetch", "Read"])
      .unwrap();
    let reordered = draft
      .with_initial_hidden_tools(["Read", "mcp__fixture__lookup", "WebFetch"])
      .unwrap();
    let serialized = serde_json::to_value(&first).unwrap();
    assert_eq!(serialized, serde_json::to_value(reordered).unwrap());
    assert_eq!(
      serialized["initial_hidden_tools"],
      json!(["Read", "WebFetch", "mcp__fixture__lookup"])
    );

    let restored: CreateSession = serde_json::from_value(serialized).unwrap();
    restored.validate_extensions().unwrap();
    let prepared = restored.prepared_request();
    assert_eq!(prepared.creation.request_id, request_id.to_string());
    assert_eq!(
      prepared.initial_hidden_tools,
      first.prepared_request().initial_hidden_tools
    );
    let cleared = restored.with_initial_hidden_tools(Vec::<String>::new()).unwrap();
    assert_eq!(serde_json::to_value(cleared).unwrap(), ordinary);
  }

  #[test]
  fn first_prompt_hidden_tools_require_exact_names_and_zcode() {
    let options = launch_options();
    let zcode = prepare(&options, Provider::ZCode, None, Uuid::new_v4(), "prompt".into()).unwrap();
    assert!(zcode.clone().with_initial_hidden_tools(["Web*"]).is_err());
    assert!(
      zcode
        .clone()
        .with_initial_hidden_tools(["WebFetch", "WebFetch"])
        .is_err()
    );
    let opencode = prepare(&options, Provider::OpenCode, None, Uuid::new_v4(), "prompt".into()).unwrap();
    assert!(matches!(
      opencode.with_initial_hidden_tools(["WebFetch"]),
      Err(Error::InvalidRequest(_))
    ));

    let launch = zcode.with_initial_hidden_tools(["WebFetch"]).unwrap();
    let mut foreign = serde_json::to_value(launch).unwrap();
    foreign["provider"] = json!("open_code");
    let foreign: CreateSession = serde_json::from_value(foreign).unwrap();
    assert!(matches!(foreign.validate_extensions(), Err(Error::InvalidRequest(_))));
  }

  #[test]
  fn saved_zcode_launch_preserves_subagent_settings_and_the_inheritance_default() {
    use crate::zcode::{ZCodeStockSubagentModels, ZCodeSubagentModel, ZCodeSubagentProfile};

    let request_id = Uuid::new_v4();
    let draft = prepare(&launch_options(), Provider::ZCode, None, request_id, "prompt".into()).unwrap();
    let settings = ZCodeSubagentConfiguration::Managed {
      profiles: vec![ZCodeSubagentProfile {
        name: "Explore".into(),
        description: "Inspect fixture data".into(),
        instructions: "Inspect fixture paths and report the result.".into(),
        model: None,
        tools: Some(vec!["Read".into()]),
      }],
      stock_models: ZCodeStockSubagentModels {
        general_purpose: Some(ZCodeSubagentModel {
          provider_id: "fixture-provider".into(),
          model_id: "fixture-model".into(),
          reasoning_level: None,
        }),
        ..Default::default()
      },
    };
    let original = serde_json::to_value(&draft).unwrap();
    let launch = draft
      .clone()
      .with_initial_zcode_subagent_configuration(settings.clone())
      .unwrap();
    let serialized = serde_json::to_value(&launch).unwrap();
    let reloaded: CreateSession = serde_json::from_value(serialized.clone()).unwrap();
    reloaded.validate_extensions().unwrap();
    let prepared = reloaded.prepared_request();
    assert_eq!(prepared.creation.request_id, request_id.to_string());
    assert_eq!(prepared.initial_zcode_subagent_configuration.as_ref(), Some(&settings));

    let inherited = launch
      .with_initial_zcode_subagent_configuration(ZCodeSubagentConfiguration::Inherit)
      .unwrap();
    assert_eq!(serde_json::to_value(inherited).unwrap(), original);
    let built_in_only = draft
      .with_initial_zcode_subagent_configuration(ZCodeSubagentConfiguration::BuiltInOnly)
      .unwrap();
    assert_eq!(
      built_in_only.prepared_request().initial_zcode_subagent_configuration,
      Some(ZCodeSubagentConfiguration::BuiltInOnly),
    );

    let mut foreign = serialized;
    foreign["provider"] = json!("open_code");
    let foreign: CreateSession = serde_json::from_value(foreign).unwrap();
    assert!(matches!(foreign.validate_extensions(), Err(Error::InvalidRequest(_))));
  }

  #[test]
  fn preserves_opencode_tool_denials_in_the_native_launch() {
    let options = launch_options();
    let request_id = Uuid::new_v4();
    let draft = prepare(&options, Provider::OpenCode, None, request_id, "prompt".into()).unwrap();
    let ordinary = serde_json::to_value(&draft).unwrap();
    assert!(ordinary.get("initial_opencode_tool_denials").is_none());
    assert!(
      serde_json::from_value::<CreateSession>(ordinary)
        .unwrap()
        .validate_extensions()
        .is_ok()
    );
    assert!(draft.clone().with_opencode_tool_denials(["fetch_*"]).is_err());
    let launch = draft
      .with_opencode_tool_denials(["webfetch", "docs_fetch", "webfetch"])
      .unwrap();
    let stored = serde_json::to_vec(&launch).unwrap();
    let restored: CreateSession = serde_json::from_slice(&stored).unwrap();
    restored.validate_extensions().unwrap();
    let prepared = restored.prepared_request();
    assert_eq!(prepared.creation.request_id, request_id.to_string());
    assert_eq!(
      prepared.initial_opencode_tool_denials.actions(),
      ["docs_fetch", "webfetch"]
    );
    let mut foreign = serde_json::to_value(&restored).unwrap();
    foreign["provider"] = json!("grok");
    assert!(
      serde_json::from_value::<CreateSession>(foreign)
        .unwrap()
        .validate_extensions()
        .is_err()
    );
  }

  #[test]
  fn saved_codex_launch_retains_the_exact_tool_declarations() {
    let request_id = Uuid::new_v4();
    let draft = prepare(&launch_options(), Provider::Codex, None, request_id, "prompt".into()).unwrap();
    assert!(
      serde_json::to_value(&draft)
        .unwrap()
        .get("initial_codex_dynamic_tools")
        .is_none()
    );
    let tool = CodexDynamicTool {
      namespace: "fixture".into(),
      name: "lookup".into(),
      description: "Read a fixture value.".into(),
      input_schema: json!({"type":"object","properties":{"key":{"type":"string"}},"required":["key"]}),
    };
    assert!(
      draft
        .clone()
        .with_codex_dynamic_tools(vec![tool.clone(), tool.clone()])
        .is_err()
    );
    let launch = draft.with_codex_dynamic_tools(vec![tool.clone()]).unwrap();
    let serialized = serde_json::to_value(&launch).unwrap();
    let restored: CreateSession = serde_json::from_value(serialized.clone()).unwrap();
    restored.validate_extensions().unwrap();
    let prepared = restored.prepared_request();
    assert_eq!(prepared.creation.request_id, request_id.to_string());
    assert_eq!(prepared.initial_codex_dynamic_tools, [tool]);

    let mut foreign = serialized;
    foreign["provider"] = json!("open_code");
    let foreign: CreateSession = serde_json::from_value(foreign).unwrap();
    assert!(matches!(foreign.validate_extensions(), Err(Error::InvalidRequest(_))));
  }

  #[test]
  fn unavailable_or_unknown_runtimes_fail_during_preparation() {
    let options = launch_options();
    let prepare_for = |provider, profile| prepare(&options, provider, profile, Uuid::new_v4(), "prompt".into());
    assert!(
      matches!(prepare_for(Provider::Grok, None), Err(Error::InvalidRequest(reason)) if reason == "Install Grok")
    );
    assert!(matches!(
      prepare_for(Provider::OpenCode, Some("missing")),
      Err(Error::InvalidRequest(_))
    ));
    assert!(matches!(prepare_for(Provider::Pi, None), Err(Error::InvalidRequest(_))));
  }

  #[test]
  fn reads_native_history_spelling_and_rejects_uncorrelated_input() {
    let request_id = Uuid::new_v4();
    let snapshot: SessionSnapshot = serde_json::from_value(json!({
      "revision": 5, "request_id": request_id, "project_id": "fixture",
      "provider": "opencode", "status": "starting", "creation_input_state": "not_attempted"
    }))
    .unwrap();
    assert_eq!(snapshot.request_id, request_id);
    assert_eq!(snapshot.provider, Provider::OpenCode);
    assert_eq!(snapshot.creation_input_state, Some(FirstInputState::NotAttempted));

    let receipt = InputReceipt {
      request_id: Uuid::new_v4().to_string(),
      status: InputDeliveryStatus::Accepted,
      message: "Fixture accepted".into(),
      model_result: None,
    };
    assert!(matches!(
      checked_input(request_id, receipt),
      Err(Error::InvalidResponse(_))
    ));
  }

  #[test]
  fn a_recovered_launch_checks_project_provider_and_any_known_key() {
    let request_id = Uuid::new_v4();
    let snapshot = json!({
      "revision": 5, "request_id": request_id, "project_id": "fixture",
      "provider": "opencode", "status": "idle", "session_key": "persisted"
    });
    let expected = ExpectedLaunch {
      project_id: "fixture".into(),
      provider: Provider::OpenCode,
      session_key: Some("persisted".into()),
    };
    let decode = |value| serde_json::from_value::<SessionSnapshot>(value).unwrap();
    assert!(expected.check_snapshot(&decode(snapshot.clone())).is_ok());
    for (field, wrong) in [
      ("project_id", json!("another_project")),
      ("provider", json!("grok")),
      ("session_key", json!("different_key")),
      ("session_key", json!(null)),
    ] {
      let mut mismatched = snapshot.clone();
      mismatched[field] = wrong;
      assert!(matches!(
        expected.check_snapshot(&decode(mismatched)),
        Err(Error::InvalidResponse(_))
      ));
    }
  }

  #[test]
  fn control_lookup_preserves_live_output_and_checks_the_key() {
    let control: SessionControlStatus = serde_json::from_value(json!({
      "session_key": "opaque", "provider": "grok", "transport": "rpc",
      "can_select": false, "cancel_target": {"type":"rpc","runtime_id":"runtime","instance_id":"instance"}, "is_running": true,
      "live_output": {"prompt_id": "prompt", "truncated": false, "parts": [{"kind": "text", "text": "Working"}]},
      "available": true, "message": "Connected", "runtime_id": "runtime", "instance_id": "instance"
    }))
    .unwrap();
    assert!(matches!(
      checked_control("other", control.clone()),
      Err(Error::InvalidResponse(_))
    ));
    let control = checked_control("opaque", control).unwrap();
    assert!(control.cancel_target.is_some());
    assert_eq!(control.instance_id.as_deref(), Some("instance"));
    assert_eq!(control.live_output.unwrap().parts[0].text, "Working");
  }

  #[test]
  fn decodes_exact_session_notifications_and_ignores_unrelated_event_types() {
    let raw = |event: &str, payload| DaemonEvent {
      event: event.into(),
      payload,
    };
    let event = decode_event(raw("session-notification", json!({
      "session_key": "opaque", "is_running": true,
      "latest_assistant_message": {"message_id": "m1", "preview": "Reviewing results", "delivery": "commentary", "phase": "finished"},
      "message_revision": "index-message.v1.fixture", "unread_final_count": 0
    }))).unwrap().unwrap();
    assert_eq!(event.session_key(), Some("opaque"));
    let Event::SessionNotification(notification) = event else {
      panic!("expected a session notification")
    };
    assert!(notification.is_running);
    assert_eq!(
      notification.latest_assistant_message.unwrap().preview.as_deref(),
      Some("Reviewing results")
    );
    assert!(matches!(
      decode_event(raw("session-notification", json!({"is_running": false}))),
      Err(Error::InvalidResponse(_))
    ));
    assert!(matches!(
      decode_event(raw("history-changed", json!({"session_key":"opaque", "reset":false}))).unwrap(),
      Some(Event::HistoryChanged { session_key }) if session_key == "opaque"
    ));
    assert!(matches!(
      decode_event(raw("history-changed", json!({"session_key":null,"reset":true}))).unwrap(),
      Some(Event::HistoryReset { session_key: None })
    ));
    for (event, payload) in [
      ("history-changed", json!({"session_key":"opaque","reset":true})),
      ("session-live-output-changed", json!({"session_key":"opaque"})),
    ] {
      assert_eq!(
        decode_event(raw(event, payload)).unwrap().unwrap().session_key(),
        Some("opaque")
      );
    }
    for name in ["session-updated", "session-live-output-changed", "history-changed"] {
      assert!(matches!(
        decode_event(raw(name, json!({}))),
        Err(Error::InvalidResponse(_))
      ));
    }
    assert!(decode_event(raw("unrelated", json!({}))).unwrap().is_none());
    let attention = decode_event(raw("session-interactions-changed", json!({"session_key":"opaque"})))
      .unwrap()
      .unwrap();
    assert_eq!(attention.session_key(), Some("opaque"));
    assert!(matches!(
      decode_event(raw("session-interactions-changed", json!({"session_key":null}))).unwrap(),
      Some(Event::InteractionsChanged { session_key: None })
    ));
  }

  #[test]
  fn decodes_only_the_exact_app_tool_session_hint_or_explicit_reset() {
    let decode = |payload| {
      decode_event(DaemonEvent {
        event: "session-app-tool-calls-changed".into(),
        payload,
      })
    };
    let hint = decode(json!({"session_key":"opaque"})).unwrap().unwrap();
    assert_eq!(hint.session_key(), Some("opaque"));
    assert!(matches!(hint, Event::AppToolCallsChanged { session_key: Some(_) }));
    assert!(matches!(
      decode(json!({"session_key":null})).unwrap(),
      Some(Event::AppToolCallsChanged { session_key: None })
    ));
    for payload in [
      json!({}),
      json!({"session_key":""}),
      json!({"session_key":"opaque","arguments":{"key":"fixture"}}),
    ] {
      assert!(matches!(decode(payload), Err(Error::InvalidResponse(_))));
    }
  }
}
