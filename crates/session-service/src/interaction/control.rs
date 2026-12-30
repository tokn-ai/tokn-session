//! Inspect live capabilities separately from history. Terminal actions can
//! only use an existing verified binding. They cannot activate a runtime.
use super::*;
use tokn_interaction_core::{
  Command, DeliveryMode, InputDisposition, MessageInput, Reply, RuntimeSnapshot, admission::MAX_INPUT_LENGTH,
};
use tokn_session_source::identity::{decode_session_key, encode_session_key};

pub trait LiveHost: SessionHost {
  fn binding(&self, key: &str) -> Option<SessionBinding>;
}

pub trait ControlHost: LiveHost {
  fn binding_snapshot(&self, key: &str) -> Option<RuntimeSnapshot>;
  fn managed_instance(&self, key: &str) -> Option<String>;
  fn control_readiness(&self, target: &VerifiedSession) -> impl Future<Output = Result<(), DeliveryError>> + Send;
  fn live_output(&self, binding: &SessionBinding) -> Option<crate::live_output::SessionLiveOutput>;
  fn cancel(&self, target: VerifiedSession, route: CancelRoute, request_id: String) -> Dispatch;
  fn native_bindings(&self, provider: RuntimeProvider, id: &str) -> Result<Vec<SessionBinding>, String>;
  fn execute_bound(
    &self,
    target: VerifiedSession,
    binding: SessionBinding,
    request_id: String,
    command: Command,
  ) -> impl Future<Output = Result<Reply, String>> + Send;
}

/// A terminal names a selected local transcript. Only an already bound
/// runtime can handle this request.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BoundInputRequest {
  pub provider: Provider,
  pub session_id: String,
  pub source_path: PathBuf,
  pub request_id: String,
  pub text: String,
  pub action: BoundAction,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum BoundAction {
  Steer,
  Edit { expected_message_id: String },
}

/// Echo the exact target supplied by control status. Some runtimes expose
/// a native execution ID, others only a session on a specific instance.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum TurnTarget {
  Managed {
    instance_id: String,
  },
  Bound {
    runtime_id: String,
    instance_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    execution_id: Option<String>,
  },
}

/// Only the host receives the authoritative binding. No wire request can
/// supply a profile or replace the verified session identity.
pub enum CancelRoute {
  Managed {
    instance_id: String,
  },
  Bound {
    binding: Box<SessionBinding>,
    execution_id: Option<String>,
  },
}

struct LiveControl {
  binding: Option<SessionBinding>,
  connected: bool,
  is_running: Option<bool>,
  cancel_target: Option<TurnTarget>,
}

impl<H: ControlHost, P> SessionService<H, P> {
  pub async fn control(&self, key: String) -> Result<SessionControlStatus, String> {
    match self.inspect(key).await? {
      ControlInspection::Ready(target) => self.control_status(&target).await,
      ControlInspection::ReadOnly(status) => Ok(status),
    }
  }

  fn live_control(&self, target: &VerifiedSession) -> LiveControl {
    use tokn_interaction_core::{ExecutionState, Operation};
    let key = &target.session_key;
    let binding = self.host.binding(key).filter(|binding| target.matches(binding));
    let snapshot = binding.as_ref().and_then(|binding| {
      self.host.binding_snapshot(key).filter(|snapshot| {
        snapshot.descriptor.runtime_id == binding.target.runtime_id
          && snapshot.descriptor.instance_id == binding.target.instance_id
          && snapshot.connected
          && !snapshot.recovery_required
          && !snapshot.reattach_required
      })
    });
    let state = snapshot.as_ref().and_then(|snapshot| {
      snapshot
        .states
        .iter()
        .find(|state| state.session_id.as_deref() == Some(&target.input.session_id))
    });
    let is_running = state.and_then(|state| match state.status {
      ExecutionState::Running | ExecutionState::Stopping => Some(true),
      ExecutionState::Idle | ExecutionState::Stopped => Some(false),
      ExecutionState::Unknown => None,
    });
    let managed = if binding.is_none() {
      self.host.managed_instance(key)
    } else {
      None
    };
    let connected = snapshot.is_some() || managed.is_some();
    let cancel_target = match &binding {
      Some(binding)
        if snapshot.is_some() && binding.capabilities.supports(Operation::CancelTurn) && is_running != Some(false) =>
      {
        let execution_id = state
          .filter(|_| binding.capabilities.turn_scoped_cancel && is_running == Some(true))
          .and_then(|s| s.revision.clone())
          .filter(|id| !id.is_empty());
        if binding.capabilities.turn_scoped_cancel && execution_id.is_none() {
          None
        } else {
          Some(TurnTarget::Bound {
            runtime_id: binding.target.runtime_id.clone(),
            instance_id: binding.target.instance_id.clone(),
            execution_id,
          })
        }
      }
      None => managed.map(|instance_id| TurnTarget::Managed { instance_id }),
      _ => None,
    };
    LiveControl {
      binding,
      connected,
      is_running,
      cancel_target,
    }
  }

  async fn control_status(&self, target: &VerifiedSession) -> Result<SessionControlStatus, String> {
    let LiveControl {
      binding,
      connected,
      is_running,
      cancel_target,
    } = self.live_control(target);
    let readiness = self.host.control_readiness(target).await;
    let live_output = (matches!(target.input.provider, Provider::Qoder | Provider::Grok) && is_running == Some(true))
      .then(|| binding.as_ref().and_then(|binding| self.host.live_output(binding)))
      .flatten();
    Ok(SessionControlStatus {
      session_key: target.session_key.clone(),
      provider: target.input.provider,
      read_only: false,
      connected,
      cancel_target,
      is_running,
      live_output,
      available: readiness.is_ok(),
      message: match readiness {
        Err(error) => error.message,
        Ok(()) if is_running == Some(true) => "A turn is running.".into(),
        Ok(()) if connected => "Connected to the live session.".into(),
        Ok(()) => "Send to resume this session.".into(),
      },
      runtime_id: binding.as_ref().map(|binding| binding.target.runtime_id.clone()),
      instance_id: binding.map(|binding| binding.target.instance_id),
    })
  }

  pub async fn interrupt(&self, request: CancelSessionTurnRequest) -> Result<SubmitSessionInputResponse, String> {
    uuid::Uuid::parse_str(&request.request_id).map_err(|_| "Invalid cancellation request ID")?;
    let target = self.control_target(request.session_key).await?;
    let identity = target.input.identity();
    let message = SubmitSessionInputRequest {
      delivery: None,
      request_id: request.request_id.clone(),
      session_key: target.session_key.clone(),
      text: format!(
        "session-control:cancel-turn:{}",
        serde_json::to_string(&request.target).map_err(|e| e.to_string())?
      ),
      image_ids: Vec::new(),
      model_selection: None,
      hidden_tools: Default::default(),
    };
    let broker = self.host.broker();
    if let Some(receipt) = broker.control_receipt(&identity, &message) {
      return Ok(receipt);
    }
    let current = self.live_control(&target);
    if current.cancel_target.as_ref() != Some(&request.target) {
      return Ok(not_sent(
        request.request_id,
        "The active turn changed. Refresh before stopping it.",
      ));
    }
    let route = match (request.target, current.binding) {
      (TurnTarget::Managed { instance_id }, None) => CancelRoute::Managed { instance_id },
      (TurnTarget::Bound { execution_id, .. }, Some(binding)) => CancelRoute::Bound {
        binding: Box::new(binding),
        execution_id,
      },
      _ => return Ok(not_sent(request.request_id, "The runtime binding changed")),
    };
    let delivery = self.host.cancel(target, route, request.request_id);
    Ok(broker.submit_control(&identity, message, delivery).await)
  }

  pub async fn submit_bound_input(&self, request: BoundInputRequest) -> Result<Option<String>, String> {
    self.authorize()?;
    let (provider, command) = match (request.provider, request.action) {
      (Provider::Codex, BoundAction::Steer) => (
        RuntimeProvider::Codex,
        Command::Message {
          input: MessageInput {
            text: request.text,
            ..Default::default()
          },
          delivery: DeliveryMode::Steer,
        },
      ),
      (Provider::ZCode, BoundAction::Edit { expected_message_id }) => {
        tokn_interaction_core::validate_edit_last_message(&request.text, &expected_message_id)
          .map_err(|error| error.message)?;
        (
          RuntimeProvider::ZCode,
          Command::EditLastMessage {
            text: request.text,
            expected_message_id,
          },
        )
      }
      _ => return Err("This provider does not support the requested native control".into()),
    };
    if let Command::Message { input, .. } = &command
      && (input.text.trim().is_empty() || input.text.chars().count() > MAX_INPUT_LENGTH)
    {
      return Err(format!("Enter between 1 and {MAX_INPUT_LENGTH} characters"));
    }
    uuid::Uuid::parse_str(&request.request_id).map_err(|_| "Invalid native control request ID")?;
    let bindings = self.host.native_bindings(provider, &request.session_id)?;
    if bindings.is_empty() {
      return Ok(None);
    }

    let locator = SessionLocator {
      version: 1,
      provider: request.provider,
      session_id: request.session_id,
      source_path: request.source_path,
    };
    let binding = tokio::task::spawn_blocking(move || match_history(bindings, &locator))
      .await
      .map_err(|_| "Could not verify the bound history")??;
    let target = self.control_target(binding.session_key.clone()).await?;
    if !target.matches(&binding) {
      return Err("The live runtime does not match this session".into());
    }
    if !binding.capabilities.supports(command.operation()) {
      return Err("The bound runtime does not support this session action".into());
    }
    let reply = self
      .host
      .execute_bound(target, binding, request.request_id, command)
      .await?;
    let message = match (provider, reply) {
      (RuntimeProvider::Codex, Reply::Admission(receipt)) if receipt.disposition == InputDisposition::Steered => {
        "Message accepted as steering for the active turn."
      }
      (RuntimeProvider::ZCode, Reply::Acknowledged) => {
        "ZCode accepted the edit. The daemon is supervising the replacement turn."
      }
      _ => return Err("Admission was not confirmed. Inspect the session before retrying.".into()),
    };
    Ok(Some(message.into()))
  }
}

/// Session keys carry the historical file path. A terminal can open that same
/// file through a symlink, but a copied history with the same ID is a different target.
fn match_history(bindings: Vec<SessionBinding>, locator: &SessionLocator) -> Result<SessionBinding, String> {
  let key = encode_session_key(locator)?;
  if let Some(binding) = bindings.iter().find(|binding| binding.session_key == key) {
    return Ok(binding.clone());
  }
  let path = locator
    .source_path
    .canonicalize()
    .map_err(|_| "Could not resolve the selected history file")?;
  bindings
    .into_iter()
    .find(|binding| {
      decode_session_key(&binding.session_key).is_ok_and(|saved| {
        saved.provider == locator.provider
          && saved.session_id == locator.session_id
          && saved
            .source_path
            .canonicalize()
            .is_ok_and(|candidate| candidate == path)
      })
    })
    .ok_or_else(|| "The daemon owns this session ID using a different history file".to_string())
}
