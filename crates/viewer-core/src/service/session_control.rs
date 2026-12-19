use super::rpc_runtimes::OPENCODE_READ_ONLY;
use super::*;
use crate::session_supervisor::{
  CancelSessionTurnRequest, SessionControlRequest, SessionControlStatus, SessionTransport, SetSessionControlRequest,
  VerifiedSession,
};
use crate::{input::InputTarget, model::SubmitSessionInputResponse};

pub(super) enum ControlInspection {
  Ready(VerifiedSession),
  ReadOnlyOpenCode { session_key: String },
}

impl ControlInspection {
  pub(super) fn require_control(self) -> Result<VerifiedSession, String> {
    match self {
      Self::Ready(target) => Ok(target),
      Self::ReadOnlyOpenCode { .. } => Err(OPENCODE_READ_ONLY.into()),
    }
  }
}

impl ViewerService {
  pub(super) fn verified_control_target(&self, key: &str) -> Result<VerifiedSession, String> {
    self.inspect_control_target(key)?.require_control()
  }

  fn inspect_control_target(&self, key: &str) -> Result<ControlInspection, String> {
    self.check_managed_workspace()?;
    let locator = decode_session_key(key)?;
    let canonical = encode_session_key(&locator)?;
    // A newly created session may precede the first provider scan.
    let header = if (locator.provider == ViewerProvider::Pi && self.sessions.managed.input_status(&canonical).is_some())
      || self
        .sessions
        .creations
        .get()
        .and_then(|manager| manager.as_ref().ok())
        .is_some_and(|manager| {
          manager
            .list()
            .iter()
            .any(|receipt| receipt.session_key.as_deref() == Some(&canonical))
        }) {
      if !locator.source_path.is_absolute() {
        return Err("Managed session history must have an absolute path".into());
      }
      self
        .repository
        .session_header_exact(locator.provider, &locator.source_path, &locator.session_id)
        .map_err(|_| "Session history is unavailable")?
    } else {
      self.indexed_input_header(&locator)?
    };
    self.inspect_input_header(canonical, locator, header)
  }

  /// Inspect one verified header. Reads can describe a read-only history, but
  /// every operation that can act on a session requires a VerifiedSession.
  pub(super) fn inspect_input_header(
    &self,
    session_key: String,
    locator: SessionLocator,
    header: SessionHeader,
  ) -> Result<ControlInspection, String> {
    if header.id != locator.session_id {
      return Err("The selected session file has changed. Refresh the session list.".into());
    }
    if locator.provider == ViewerProvider::OpenCode && !self.opencode_control_supported(&locator)? {
      return Ok(ControlInspection::ReadOnlyOpenCode { session_key });
    }
    if locator.provider == ViewerProvider::Dsh
      && (header.parent_session_id.is_some() || header.agent_role.as_deref() == Some("subagent"))
    {
      return Err("Control DSH subagents through their parent session".into());
    }
    if locator.provider == ViewerProvider::Grok && !tokn_session_grok::is_root_session(&header) {
      return Err("Grok Build only supports direct control of independent sessions".into());
    }
    if locator.provider == ViewerProvider::ZCode && !input::zcode_is_directly_controllable(&header)
      || locator.provider == ViewerProvider::Qoder && header.parent_session_id.is_some()
    {
      return Err(format!(
        "Control {:?} subagents through their parent session",
        locator.provider
      ));
    }
    if locator.provider == ViewerProvider::Codex && !input::codex_is_directly_controllable(&header) {
      return Err(
        "Codex subagents receive messages through their parent task. Select the parent task to send a message.".into(),
      );
    }
    let cwd = header
      .cwd
      .map(PathBuf::from)
      .filter(|path| path.is_absolute())
      // Some older histories have no working directory. Existing Desktop/Pi
      // controls can still work; RPC activation requires its verified folder.
      .unwrap_or_default();
    Ok(ControlInspection::Ready(VerifiedSession {
      session_key,
      input: InputTarget {
        provider: locator.provider,
        session_id: locator.session_id,
        session_file: locator.source_path,
      },
      cwd,
    }))
  }

  pub(super) async fn inspect_control(&self, key: String) -> Result<ControlInspection, String> {
    let service = self.clone();
    tokio::task::spawn_blocking(move || service.inspect_control_target(&key))
      .await
      .map_err(|_| "Could not verify session control target".to_string())?
  }

  pub(super) async fn control_target(&self, key: String) -> Result<VerifiedSession, String> {
    self.inspect_control(key).await?.require_control()
  }

  pub async fn get_session_control(&self, request: SessionControlRequest) -> Result<SessionControlStatus, String> {
    match self.inspect_control(request.session_key).await? {
      ControlInspection::Ready(target) => self.control_status(&target).await,
      ControlInspection::ReadOnlyOpenCode { session_key } => Ok(SessionControlStatus {
        session_key,
        provider: ViewerProvider::OpenCode,
        transport: SessionTransport::Rpc,
        can_select: false,
        can_cancel: false,
        is_running: None,
        live_output: None,
        available: false,
        message: OPENCODE_READ_ONLY.into(),
        runtime_id: None,
        instance_id: None,
      }),
    }
  }

  async fn control_status(&self, target: &VerifiedSession) -> Result<SessionControlStatus, String> {
    let transport = self.sessions.transport(target).await?;
    let binding = (transport == SessionTransport::Rpc)
      .then(|| self.sessions.runtimes.binding(&target.session_key))
      .flatten();
    let snapshot = binding.as_ref().and_then(|binding| {
      self
        .sessions
        .runtimes
        .binding_snapshot(&target.session_key)
        .filter(|snapshot| {
          snapshot.descriptor.instance_id == binding.target.instance_id
            && snapshot.connected
            && !snapshot.recovery_required
            && !snapshot.reattach_required
        })
    });
    let connected = snapshot.is_some();
    let rpc_can_cancel = connected
      && binding.as_ref().is_some_and(|binding| {
        binding
          .capabilities
          .supports(tokn_interaction_core::Operation::CancelTurn)
      });
    let is_running = snapshot
      .as_ref()
      .and_then(|snapshot| {
        snapshot
          .states
          .iter()
          .find(|state| state.session_id.as_deref() == Some(target.input.session_id.as_str()))
      })
      .and_then(|state| match state.status {
        tokn_interaction_core::ExecutionState::Running | tokn_interaction_core::ExecutionState::Stopping => Some(true),
        tokn_interaction_core::ExecutionState::Idle | tokn_interaction_core::ExecutionState::Stopped => Some(false),
        tokn_interaction_core::ExecutionState::Unknown => None,
      });
    let readiness = self.sessions.control_readiness(target).await;
    let live_output = (matches!(target.input.provider, ViewerProvider::Qoder | ViewerProvider::Grok)
      && is_running == Some(true))
    .then(|| {
      binding
        .as_ref()
        .and_then(|binding| self.sessions.runtimes.live_output(binding))
    })
    .flatten();
    Ok(SessionControlStatus {
      session_key: target.session_key.clone(),
      provider: target.input.provider,
      transport,
      can_select: target.input.provider == ViewerProvider::Codex,
      can_cancel: transport == SessionTransport::Rpc
        && (rpc_can_cancel || self.sessions.managed.input_status(&target.session_key).is_some()),
      is_running,
      live_output,
      available: readiness.is_ok(),
      message: if let Err(error) = readiness {
        error.message
      } else {
        match transport {
          SessionTransport::Desktop => "Codex Desktop receives messages for this session.".into(),
          SessionTransport::Rpc if connected => "Connected through agent RPC.".into(),
          SessionTransport::Rpc => "Send will connect and resume through agent RPC.".into(),
        }
      },
      runtime_id: binding.as_ref().map(|binding| binding.target.runtime_id.clone()),
      instance_id: binding.map(|binding| binding.target.instance_id),
    })
  }

  pub async fn set_session_control(&self, request: SetSessionControlRequest) -> Result<SessionControlStatus, String> {
    self.check_managed_workspace()?;
    let service = self.clone();
    // Switching releases an idle binding and saves one host preference. A
    // disconnected client must not interrupt that ownership transition.
    tokio::spawn(async move {
      let target = service.control_target(request.session_key.clone()).await?;
      if service.input_broker.has_unresolved(&target.input) {
        return Err("A submission is pending or its delivery is uncertain; keep its transport until reconciled".into());
      }
      // Desktop has no native idle proof through follower IPC. Refuse takeover
      // while recorded activity is running or another submission is unresolved.
      if service.sessions.transport(&target).await? == SessionTransport::Desktop {
        if service
          .session_index
          .session(&index_session_key(&decode_session_key(&target.session_key)?)?)
          .map_err(|error| error.to_string())?
          .is_some_and(|row| {
            ActivitySummary::parse(row.attention_marker.as_deref()).is_some_and(|activity| activity.running)
          })
        {
          return Err("Wait for Codex Desktop to finish this session before switching transport".into());
        }
      }
      service
        .sessions
        .set_transport(&target, &request, &service.input_broker)
        .await?;
      service.control_status(&target).await
    })
    .await
    .map_err(|_| "Session transport change was interrupted; refresh its state".to_string())?
  }

  pub async fn cancel_session_turn(
    &self,
    request: CancelSessionTurnRequest,
  ) -> Result<SubmitSessionInputResponse, String> {
    uuid::Uuid::parse_str(&request.request_id).map_err(|_| "Invalid cancellation request ID")?;
    let target = self.control_target(request.session_key).await?;
    let broker_target = InputTarget {
      provider: target.input.provider,
      session_id: target.input.session_id.clone(),
      session_file: target.input.session_file.clone(),
    };
    let message = crate::model::SubmitSessionInputRequest {
      delivery: None,
      request_id: request.request_id.clone(),
      session_key: target.session_key.clone(),
      text: "session-control:cancel-turn".into(),
      image_ids: Vec::new(),
      model_selection: None,
      hidden_tools: Default::default(),
    };
    let sessions = self.sessions.clone();
    let request_id = request.request_id;
    Ok(
      self
        .input_broker
        .submit_control(&broker_target, message, async move {
          sessions.cancel(&target, request_id).await
        })
        .await,
    )
  }
}
