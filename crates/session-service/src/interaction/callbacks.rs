//! A historical question is never a capability to answer a callback. The
//! instance and request must match the exact live binding at dispatch.
use super::*;
use sha2::{Digest, Sha256};
use tokn_interaction_core::{Command, ErrorKind, InteractionError, Operation, PendingInteraction, Reply};
use tokn_session_source::identity::decode_session_key;

/// The transport chooses this policy. It is never deserialized from input.
#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Audience {
  Viewer,
  PrivateSdk,
}

pub trait CallbackHost: LiveHost {
  fn pending(
    &self,
    target: &VerifiedSession,
    binding: &SessionBinding,
  ) -> impl Future<Output = Result<Vec<PendingInteraction>, String>> + Send;
  fn pending_children(&self, binding: &SessionBinding) -> impl Future<Output = Result<Reply, InteractionError>> + Send;
  fn answer(&self, target: VerifiedSession, binding: SessionBinding, request_id: String, command: Command) -> Dispatch;
}

impl<H: CallbackHost, P> SessionService<H, P> {
  fn still_bound(&self, observed: &SessionBinding) -> bool {
    self.host.binding(&observed.session_key).is_some_and(|current| {
      current.session_key == observed.session_key
        && current.target == observed.target
        && current.profile_id == observed.profile_id
    })
  }

  /// Read only direct children that the existing native runtime can verify.
  pub async fn child_interactions(
    &self,
    request: SessionInteractionsRequest,
  ) -> Result<SessionInteractions, InteractionError> {
    let target = self
      .control_target(request.session_key.clone())
      .await
      .map_err(InteractionError::unavailable)?;
    if target.session_key != request.session_key {
      return Err(InteractionError::invalid(
        "Use the exact parent session key reported by the daemon",
      ));
    }
    if self
      .host
      .transport(&target)
      .await
      .map_err(InteractionError::unavailable)?
      != SessionTransport::Rpc
    {
      return Err(InteractionError::unsupported(
        "Child interactions require the native RPC connection",
      ));
    }
    let manager = &self.host;
    let binding = manager
      .binding(&target.session_key)
      .ok_or_else(|| InteractionError::unavailable("The parent session has no live RPC binding"))?;
    if !binding.capabilities.supports(Operation::ChildInteractions) {
      return Err(InteractionError::unsupported(
        "This runtime does not expose native child interactions",
      ));
    }
    let stale = || InteractionError::new(ErrorKind::StaleTarget, "The observed parent session binding changed");
    if !target.matches(&binding) {
      return Err(stale());
    }
    let reply = manager.pending_children(&binding).await?;
    if !self.still_bound(&binding) {
      return Err(stale());
    }
    let Reply::ChildInteractions(pending) = reply else {
      return Err(InteractionError::unavailable(
        "The runtime returned an unexpected child interaction response",
      ));
    };
    Ok(SessionInteractions {
      session_key: target.session_key,
      runtime_id: Some(binding.target.runtime_id),
      instance_id: Some(binding.target.instance_id),
      interactions: pending
        .into_iter()
        .filter(|pending| pending.kind != InteractionKind::McpForm)
        .map(|pending| {
          let child_session_id = pending.session_id.clone();
          SessionInteraction {
            child_session_id,
            ..public_interaction(pending)
          }
        })
        .collect(),
    })
  }

  pub(super) async fn observed_requests(
    &self,
    target: &VerifiedSession,
    binding: &SessionBinding,
  ) -> Result<Vec<PendingInteraction>, String> {
    if !target.matches(binding) {
      return Err("The live runtime does not match this session".into());
    }
    let mut pending = self.host.pending(target, binding).await?;
    if !self.still_bound(binding) {
      return Err("The live runtime changed. Refresh pending requests.".into());
    }
    pending.retain(|request| request.session_id.as_deref() == Some(&target.input.session_id));
    Ok(pending)
  }

  pub async fn pending_interactions(
    &self,
    request: SessionInteractionsRequest,
    audience: Audience,
  ) -> Result<SessionInteractions, String> {
    let sdk = audience == Audience::PrivateSdk;
    let inspection = self.inspect(request.session_key).await?;
    let empty = |session_key| SessionInteractions {
      session_key,
      runtime_id: None,
      instance_id: None,
      interactions: Vec::new(),
    };
    let target = match inspection {
      ControlInspection::ReadOnly(status) if !sdk => return Ok(empty(status.session_key)),
      other => other.require_control()?,
    };
    let mut result = empty(target.session_key.clone());
    if !native_interaction_provider(target.input.provider, sdk) {
      return Ok(result);
    }
    let Some(binding) = self.host.binding(&target.session_key) else {
      return Ok(result);
    };
    if !target.matches(&binding)
      || !binding.capabilities.supports(Operation::Respond)
      || !binding.capabilities.supports(Operation::PendingInteractions)
      || self.host.transport(&target).await? != SessionTransport::Rpc
    {
      return Ok(result);
    }
    let pending = self.observed_requests(&target, &binding).await?;
    result.runtime_id = Some(binding.target.runtime_id);
    result.instance_id = Some(binding.target.instance_id);
    let include_forms = sdk && target.input.provider == Provider::ZCode;
    result.interactions = pending
      .into_iter()
      .filter(|pending| include_forms || pending.kind != InteractionKind::McpForm)
      .map(public_interaction)
      .collect();
    Ok(result)
  }

  /// Inspect this exact native response even if its runtime or saved history
  /// has since disappeared. The private daemon can only return retained receipts.
  pub fn interaction_receipt(
    &self,
    request: RespondSessionInteractionRequest,
  ) -> Result<SubmitSessionInputResponse, String> {
    self.authorize()?;
    if valid_response_identity(&request)
      && let Ok(locator) = decode_session_key(&request.session_key)
      && native_interaction_provider(locator.provider, true)
      && let Some(receipt) = self.host.broker().retained_control_receipt(
        &InputTarget::from(locator).identity(),
        &interaction_control_request(&request, &request.session_key)?,
      )
    {
      return Ok(response_status(receipt));
    }
    Ok(SubmitSessionInputResponse {
      model_result: None,
      request_id: request.request_id,
      status: InputDeliveryStatus::Unknown,
      message: "The daemon has no retained receipt for this exact interaction response".into(),
    })
  }

  pub async fn respond(
    &self,
    request: RespondSessionInteractionRequest,
    audience: Audience,
  ) -> Result<SubmitSessionInputResponse, String> {
    self.authorize()?;
    let sdk = audience == Audience::PrivateSdk;
    let rejected = |message: &str| not_sent(request.request_id.clone(), message);
    if !valid_response_identity(&request) {
      return Ok(rejected("Invalid interaction response identity"));
    }
    if request.child_session_id.is_some() && !sdk {
      return Ok(rejected(
        "Child interaction responses require the private SDK connection",
      ));
    }
    let is_form = matches!(&request.response, InteractionResponse::McpForm { .. });
    if is_form && (!sdk || request.child_session_id.is_some()) {
      return Ok(rejected(
        "MCP form responses require the private SDK connection to the requesting session",
      ));
    }
    let target = match self.control_target(request.session_key.clone()).await {
      Ok(target) => target,
      Err(message) => return Ok(rejected(&message)),
    };
    if !native_interaction_provider(target.input.provider, sdk) {
      return Ok(rejected("This provider uses its existing interaction controls"));
    }
    if is_form && (target.input.provider != Provider::ZCode || request.session_key != target.session_key) {
      return Ok(rejected(
        "Use the exact managed ZCode session key from the observed form",
      ));
    }
    if request
      .child_session_id
      .as_ref()
      .is_some_and(|child| child == &target.input.session_id || request.session_key != target.session_key)
    {
      return Ok(rejected("Use the exact parent and child from the observed request"));
    }
    let broker_target = target.input.identity();
    let message = interaction_control_request(&request, &target.session_key)?;
    if let Some(receipt) = self.host.broker().control_receipt(&broker_target, &message) {
      return Ok(response_status(receipt));
    }
    let Some(binding) = self.host.binding(&target.session_key).filter(|binding| {
      binding.target.runtime_id == request.runtime_id
        && binding.target.instance_id == request.instance_id
        && target.matches(binding)
    }) else {
      return Ok(rejected(
        "The live runtime changed. Refresh pending requests before answering.",
      ));
    };
    if self.host.transport(&target).await? != SessionTransport::Rpc {
      return Ok(rejected("This session's control transport changed"));
    }
    let command = match request.child_session_id {
      Some(child_session_id) => Command::RespondChild {
        child_session_id,
        interaction_id: request.interaction_id,
        response: request.response,
      },
      None => Command::Respond {
        interaction_id: request.interaction_id,
        response: request.response,
      },
    };
    if !binding.capabilities.supports(command.operation()) {
      return Ok(rejected("The runtime cannot answer this kind of request"));
    }
    let delivery = self.host.answer(target, binding, request.request_id, command);
    let result = self
      .host
      .broker()
      .submit_control(&broker_target, message, delivery)
      .await;
    Ok(response_status(result))
  }
}

fn valid_response_identity(request: &RespondSessionInteractionRequest) -> bool {
  valid_request_id(&request.request_id)
    && [&request.runtime_id, &request.instance_id, &request.interaction_id]
      .into_iter()
      .all(|value| valid_live_id(value))
    && request.child_session_id.as_deref().is_none_or(valid_live_id)
    && match &request.response {
      InteractionResponse::McpForm { response } => {
        request.child_session_id.is_none() && response.validate_payload().is_ok()
      }
      _ => true,
    }
}

pub fn interaction_control_request(
  request: &RespondSessionInteractionRequest,
  session_key: &str,
) -> Result<SubmitSessionInputRequest, String> {
  // The receipt stores only a digest, so large answer batches remain separate
  // from prompt validation and secrets are absent from its display text.
  let identity = (
    &request.runtime_id,
    &request.instance_id,
    &request.interaction_id,
    &request.response,
  );
  let response = match &request.child_session_id {
    Some(child) => serde_json::to_vec(&(child, identity)),
    None => serde_json::to_vec(&identity),
  }
  .map_err(|_| "Could not encode the interaction response")?;
  Ok(SubmitSessionInputRequest {
    delivery: None,
    session_key: session_key.into(),
    request_id: request.request_id.clone(),
    text: format!("session-control:interaction:{:x}", Sha256::digest(response)),
    image_ids: Vec::new(),
    model_selection: None,
    hidden_tools: Default::default(),
  })
}

fn native_interaction_provider(provider: Provider, include_codex: bool) -> bool {
  matches!(
    provider,
    Provider::ZCode | Provider::Qoder | Provider::Grok | Provider::OpenCode | Provider::Dsh
  ) || include_codex && provider == Provider::Codex
}

fn response_status(mut result: SubmitSessionInputResponse) -> SubmitSessionInputResponse {
  if result.status == InputDeliveryStatus::Accepted {
    result.message = "Response sent. Waiting for the agent to resolve the request.".into();
  }
  result
}

fn valid_request_id(id: &str) -> bool {
  uuid::Uuid::parse_str(id).is_ok_and(|parsed| parsed.to_string() == id)
}

fn valid_live_id(id: &str) -> bool {
  !id.is_empty() && id.len() <= 512 && id.trim() == id && !id.chars().any(char::is_control)
}

fn public_interaction(pending: PendingInteraction) -> SessionInteraction {
  let permission_decisions = if pending.kind == InteractionKind::Permission {
    pending.native["permission_decisions"]
      .as_array()
      .into_iter()
      .flatten()
      .filter_map(|value| match value.as_str() {
        Some("allow_once") => Some(PermissionDecision::AllowOnce),
        Some("deny") => Some(PermissionDecision::Deny),
        Some("cancel") => Some(PermissionDecision::Cancel),
        _ => None,
      })
      .fold(Vec::new(), |mut decisions, decision| {
        if !decisions.contains(&decision) {
          decisions.push(decision);
        }
        decisions
      })
  } else {
    Vec::new()
  };
  SessionInteraction {
    interaction_id: pending.interaction_id,
    child_session_id: None,
    kind: pending.kind,
    title: pending.title,
    details: pending.native["details"].as_str().map(str::to_owned),
    questions: pending.questions,
    mcp_form: pending.mcp_form,
    permission_decisions,
    response_pending: pending.native["response_pending"] == true,
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;
  #[test]
  fn public_projection_drops_native_envelopes_and_persistent_permissions() {
    let pending: PendingInteraction = serde_json::from_value(json!({
      "interaction_id":"perm_one", "session_id":"sess_one", "kind":"permission",
      "title":"Run the requested command?", "questions":[], "native":{
        "permission_decisions":["allow_once","allow_always","deny","deny"],
        "details":"echo fixture", "response_pending":true,
        "params":{"credential":"private-native-value"}, "id":"native-envelope"
      }
    }))
    .unwrap();
    let wire = serde_json::to_value(public_interaction(pending)).unwrap();
    assert_eq!(wire["permission_decisions"], json!(["allow_once", "deny"]));
    assert_eq!(wire["details"], "echo fixture");
    assert_eq!(wire["response_pending"], true);
    assert!(!wire.to_string().contains("private-native-value"));
    assert!(wire.get("native").is_none());
    assert!(wire.get("session_id").is_none());
  }

  #[test]
  fn response_ids_are_bounded_and_uuid_aliases_do_not_create_new_receipts() {
    let id = "9a1b2c3d-1234-4321-9876-0123456789ab";
    assert!(valid_request_id(id));
    assert!(!valid_request_id(&id.to_uppercase()));
    assert!(!valid_live_id("request\n"));
    assert!(!valid_live_id(&"x".repeat(513)));
  }
}
