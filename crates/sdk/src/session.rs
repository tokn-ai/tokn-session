use super::*;
use serde::Deserialize;
use tokn_interaction_core::{
  admission::SubmitSessionInputRequest, managed_sessions::ManagedSessionRequest, validate_mcp_servers,
};
use tokn_session_daemon::{DaemonEvent, DaemonEvents};
use tokn_viewer_core::{
  model::SessionInputStatusRequest,
  session_supervisor::{CancelSessionTurnRequest, SessionControlRequest},
  workspace::{CreateProjectSessionRequest, CreateSessionWithMcpRequest, SessionCreationError},
};

pub use tokn_interaction_core::managed_sessions::MessageModelSelection;
pub use tokn_viewer_core::{
  background::BackgroundAssistantMessage as AssistantMessagePreview,
  live_output::{SessionLiveOutput, SessionLiveOutputKind, SessionLiveOutputPart},
  model::{SessionInputStatus, ViewerProvider as HistoryProvider},
  session_supervisor::{SessionControlStatus, SessionTransport},
};

/// A launch prepared for a particular project and runtime. Persist it before
/// sending if the application needs to retry the exact request after a crash.
#[derive(Clone, Serialize, Deserialize)]
pub struct CreateSession {
  pub request_id: Uuid,
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  initial_mcp_servers: Vec<McpServer>,
  #[serde(flatten)]
  request: Launch,
}

#[derive(Clone, Serialize, Deserialize)]
struct Launch {
  project_id: String,
  provider: Provider,
  prompt: String,
  runtime_profile_id: Option<String>,
  runtime_revision: Option<u64>,
  runtime_plan_id: String,
}

impl CreateSession {
  pub fn provider(&self) -> Provider {
    self.request.provider
  }

  pub fn project_id(&self) -> &str {
    &self.request.project_id
  }

  /// Supply app-owned MCP servers before the first prompt of a Grok session.
  /// An empty list clears the initial configuration. Finalize the launch before
  /// sending it so retries with the same request ID carry the same settings.
  /// A saved launch can contain MCP credentials. Keep it in private storage.
  pub fn with_initial_mcp_servers(mut self, servers: Vec<McpServer>) -> Result<Self, Error> {
    validate_initial_mcp_servers(self.provider(), &servers)?;
    self.initial_mcp_servers = servers;
    Ok(self)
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
      model: None,
      image_ids: Vec::new(),
    }
  }

  fn prepared_request(&self) -> CreateSessionWithMcpRequest {
    CreateSessionWithMcpRequest {
      creation: self.wire_request(),
      initial_mcp_servers: self.initial_mcp_servers.clone(),
    }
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

  /// Admit the prepared request. Native creation and first-input delivery can
  /// settle later. Reopen the same request ID after an ambiguous outcome.
  pub async fn create_session(&self, launch: &CreateSession) -> Result<Session, Error> {
    validate_initial_mcp_servers(launch.provider(), &launch.initial_mcp_servers)?;
    let response: Result<SessionSnapshot, SessionCreationError> = if launch.initial_mcp_servers.is_empty() {
      self.request("create_project_session", launch.wire_request()).await?
    } else {
      self
        .request("create_session_with_mcp", launch.prepared_request())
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
    validate_initial_mcp_servers(launch.provider(), &launch.initial_mcp_servers)?;
    let observed: Option<SessionSnapshot> = self
      .request("get_prepared_session_receipt", launch.prepared_request())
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
    request: Launch {
      project_id: options.project_id.clone(),
      provider,
      prompt,
      runtime_plan_id,
      runtime_profile_id: profile,
      runtime_revision: revision,
    },
  })
}

fn validate_initial_mcp_servers(provider: Provider, servers: &[McpServer]) -> Result<(), Error> {
  if !servers.is_empty() && provider != Provider::Grok {
    return Err(Error::InvalidRequest(
      "Initial MCP servers require a Grok session.".into(),
    ));
  }
  Ok(validate_mcp_servers(servers)?)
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

/// One message admission. Keep the original request and ID for receipt
/// lookup after a disconnect.
#[derive(Clone, Serialize, Deserialize)]
pub struct Message {
  pub request_id: Uuid,
  pub text: String,
  pub delivery: Option<DeliveryMode>,
  pub image_ids: Vec<String>,
  pub model_selection: Option<MessageModelSelection>,
}

impl Message {
  pub fn new(request_id: Uuid, text: impl Into<String>) -> Self {
    Self {
      request_id,
      text: text.into(),
      delivery: None,
      image_ids: Vec::new(),
      model_selection: None,
    }
  }

  pub fn with_delivery(mut self, delivery: DeliveryMode) -> Self {
    self.delivery = Some(delivery);
    self
  }

  fn wire_request(&self, session_key: String) -> SubmitSessionInputRequest {
    SubmitSessionInputRequest {
      request_id: self.request_id.to_string(),
      session_key,
      text: self.text.clone(),
      delivery: self.delivery,
      image_ids: self.image_ids.clone(),
      model_selection: self.model_selection.clone(),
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
    let result = self
      .client
      .request("get_managed_session", self.locator_request())
      .await?;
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
    match &self.locator {
      Locator::Key(key) => Ok(key.clone()),
      Locator::Request { .. } => self
        .snapshot()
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

  pub async fn send(&self, message: &Message) -> Result<InputReceipt, Error> {
    self.message("submit_session_input", message).await
  }

  /// Inspect the receipt for this exact message without submitting anything.
  /// An unknown receipt indicates the daemon cannot settle its delivery.
  pub async fn input_receipt(&self, message: &Message) -> Result<InputReceipt, Error> {
    self.message("get_session_input_receipt", message).await
  }

  async fn message(&self, command: &'static str, message: &Message) -> Result<InputReceipt, Error> {
    let receipt = self
      .client
      .request(command, message.wire_request(self.session_key().await?))
      .await?;
    checked_input(message.request_id, receipt)
  }

  /// Request cancellation of the provider's active turn.
  pub async fn cancel_turn(&self, request_id: Uuid) -> Result<InputReceipt, Error> {
    let receipt = self
      .client
      .request(
        "cancel_session_turn",
        CancelSessionTurnRequest {
          request_id: request_id.to_string(),
          session_key: self.session_key().await?,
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
/// Events hint that state changed. Read a new snapshot after reconnecting.
#[derive(Debug)]
#[non_exhaustive]
pub enum Event {
  Ready,
  ManagedSessionChanged(SessionSnapshot),
  SessionNotification(SessionNotification),
  /// Read pending interactions again. A missing key invalidates all observed sessions.
  InteractionsChanged {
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
      Self::InteractionsChanged { session_key } => session_key.as_deref(),
      Self::Ready | Self::RuntimesChanged => None,
    }
  }
}

/// Indexed activity for an exact session. For native turn state, read
/// `Session::control_status` after reconnecting or missing notifications.
#[derive(Clone, Debug, Deserialize)]
pub struct SessionNotification {
  pub session_key: String,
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
    let replay = serde_json::from_value::<CreateSession>(saved).unwrap().wire_request();
    assert_eq!(replay.request_id, request_id.to_string());
    assert_eq!(replay.project_id, "project");
    assert_eq!(replay.provider, Provider::OpenCode);
    assert_eq!(replay.runtime_profile_id.as_deref(), Some("explicit"));
    assert_eq!(replay.runtime_revision, Some(7));
    assert_eq!(replay.runtime_plan_id.as_deref(), Some("pinned-profile"));
  }

  #[test]
  fn preserves_grok_initial_mcp_settings_when_reloading_the_launch() {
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
    let launch = grok.with_initial_mcp_servers(vec![server.clone()]).unwrap();
    let saved = serde_json::to_vec(&launch).unwrap();
    let reloaded: CreateSession = serde_json::from_slice(&saved).unwrap();
    let prepared = reloaded.prepared_request();
    let creation = prepared.creation;
    assert_eq!(creation.request_id, request_id.to_string());
    assert_eq!(creation.project_id, "project");
    assert_eq!(creation.provider, Provider::Grok);
    assert_eq!(creation.runtime_plan_id.as_deref(), Some("grok-plan"));
    assert_eq!(prepared.initial_mcp_servers, vec![server.clone()]);

    let opencode = prepare(&options, Provider::OpenCode, None, Uuid::new_v4(), "prompt".into()).unwrap();
    assert!(matches!(
      opencode.with_initial_mcp_servers(vec![server]),
      Err(Error::InvalidRequest(_))
    ));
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
      "can_select": false, "can_cancel": true, "is_running": true,
      "live_output": {"prompt_id": "prompt", "truncated": false, "parts": [{"kind": "text", "text": "Working"}]},
      "available": true, "message": "Connected", "runtime_id": "runtime", "instance_id": "instance"
    }))
    .unwrap();
    assert!(matches!(
      checked_control("other", control.clone()),
      Err(Error::InvalidResponse(_))
    ));
    let control = checked_control("opaque", control).unwrap();
    assert!(control.can_cancel);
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
    assert!(decode_event(raw("relay-changed", json!({}))).unwrap().is_none());
    let attention = decode_event(raw("session-interactions-changed", json!({"session_key":"opaque"})))
      .unwrap()
      .unwrap();
    assert_eq!(attention.session_key(), Some("opaque"));
    assert!(matches!(
      decode_event(raw("session-interactions-changed", json!({"session_key":null}))).unwrap(),
      Some(Event::InteractionsChanged { session_key: None })
    ));
  }
}
