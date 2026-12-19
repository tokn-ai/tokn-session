//! Live requests are independent of historical question cards and never activate agents.
use super::*;
use crate::{
  input::{DeliveryError, InputTarget},
  interactions::{
    RespondSessionInteractionRequest, SessionInteraction, SessionInteractions, SessionInteractionsRequest,
  },
  model::{InputDeliveryStatus, SubmitSessionInputRequest, SubmitSessionInputResponse},
  session_supervisor::SessionTransport,
};
use tokn_interaction_core::{
  Command, ErrorKind, InteractionError, InteractionKind, InteractionResponse, Operation, PendingInteraction,
  PermissionDecision, Reply,
};

impl ViewerService {
  pub async fn list_session_interactions(
    &self,
    request: SessionInteractionsRequest,
  ) -> Result<SessionInteractions, String> {
    self.list_native_interactions(request, false).await
  }

  pub async fn list_sdk_session_interactions(
    &self,
    request: SessionInteractionsRequest,
  ) -> Result<SessionInteractions, String> {
    self.check_managed_workspace()?;
    self.list_native_interactions(request, true).await
  }

  /// Read only direct children that the existing native runtime can verify.
  pub async fn list_sdk_child_interactions(
    &self,
    request: SessionInteractionsRequest,
  ) -> Result<SessionInteractions, InteractionError> {
    self.check_managed_workspace().map_err(InteractionError::unavailable)?;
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
      .sessions
      .transport(&target)
      .await
      .map_err(InteractionError::unavailable)?
      != SessionTransport::Rpc
    {
      return Err(InteractionError::unsupported(
        "Child interactions require the native RPC connection",
      ));
    }
    let manager = &self.sessions.runtimes;
    let binding = manager
      .binding(&target.session_key)
      .ok_or_else(|| InteractionError::unavailable("The parent session has no live RPC binding"))?;
    if !binding.capabilities.supports(Operation::ChildInteractions) {
      return Err(InteractionError::unsupported(
        "This runtime does not expose native child interactions",
      ));
    }
    let stale = || InteractionError::new(ErrorKind::StaleTarget, "The observed parent session binding changed");
    if binding.target.session_id.as_deref() != Some(target.input.session_id.as_str()) {
      return Err(stale());
    }
    let reply = manager
      .execute_binding(
        &binding,
        uuid::Uuid::new_v4().to_string(),
        Command::PendingChildInteractions,
      )
      .await?;
    if manager
      .binding(&target.session_key)
      .is_none_or(|current| current.target != binding.target || current.profile_id != binding.profile_id)
    {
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

  async fn list_native_interactions(
    &self,
    request: SessionInteractionsRequest,
    sdk: bool,
  ) -> Result<SessionInteractions, String> {
    let inspection = self.inspect_control(request.session_key).await?;
    let empty = |session_key| SessionInteractions {
      session_key,
      runtime_id: None,
      instance_id: None,
      interactions: Vec::new(),
    };
    let target = match inspection {
      session_control::ControlInspection::ReadOnlyOpenCode { session_key } if !sdk => return Ok(empty(session_key)),
      other => other.require_control()?,
    };
    let mut result = empty(target.session_key.clone());
    if !native_interaction_provider(target.input.provider, sdk) {
      return Ok(result);
    }
    let Some(binding) = self.sessions.runtimes.binding(&target.session_key) else {
      return Ok(result);
    };
    if !binding.capabilities.supports(Operation::Respond)
      || !binding.capabilities.supports(Operation::PendingInteractions)
    {
      return Ok(result);
    }
    let pending = self.sessions.pending_rpc(&target).await?;
    if self
      .sessions
      .runtimes
      .binding(&target.session_key)
      .is_none_or(|current| current.target != binding.target)
    {
      return Err("The live runtime changed. Refresh pending requests.".into());
    }
    result.runtime_id = Some(binding.target.runtime_id);
    result.instance_id = Some(binding.target.instance_id);
    let include_forms = sdk && target.input.provider == ViewerProvider::ZCode;
    result.interactions = pending
      .into_iter()
      .filter(|pending| pending.session_id.as_deref() == Some(target.input.session_id.as_str()))
      .filter(|pending| include_forms || pending.kind != InteractionKind::McpForm)
      .map(public_interaction)
      .collect();
    Ok(result)
  }

  pub async fn respond_session_interaction(
    &self,
    request: RespondSessionInteractionRequest,
  ) -> Result<SubmitSessionInputResponse, String> {
    self.respond_native_interaction(request, false).await
  }

  pub async fn respond_sdk_session_interaction(
    &self,
    request: RespondSessionInteractionRequest,
  ) -> Result<SubmitSessionInputResponse, String> {
    self.respond_native_interaction(request, true).await
  }

  /// Inspect this exact native response even if its runtime or saved history
  /// has since disappeared. The private daemon can only return retained receipts.
  pub fn get_sdk_session_interaction_receipt(
    &self,
    request: RespondSessionInteractionRequest,
  ) -> Result<SubmitSessionInputResponse, String> {
    self.check_managed_workspace()?;
    if valid_response_identity(&request)
      && let Ok(locator) = decode_session_key(&request.session_key)
      && native_interaction_provider(locator.provider, true)
      && let Some(receipt) = self.input_broker.retained_control_receipt(
        &InputTarget {
          provider: locator.provider,
          session_id: locator.session_id,
          session_file: locator.source_path,
        },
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

  async fn respond_native_interaction(
    &self,
    request: RespondSessionInteractionRequest,
    sdk: bool,
  ) -> Result<SubmitSessionInputResponse, String> {
    self.check_managed_workspace()?;
    let rejected = |message| {
      crate::session_supervisor::input_response(request.request_id.clone(), Err(DeliveryError::not_sent(message)))
    };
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
    if is_form && (target.input.provider != ViewerProvider::ZCode || request.session_key != target.session_key) {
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
    let broker_target = InputTarget {
      provider: target.input.provider,
      session_id: target.input.session_id.clone(),
      session_file: target.input.session_file.clone(),
    };
    let message = interaction_control_request(&request, &target.session_key)?;
    if let Some(receipt) = self.input_broker.control_receipt(&broker_target, &message) {
      return Ok(response_status(receipt));
    }
    let Some(binding) = self.sessions.runtimes.binding(&target.session_key).filter(|binding| {
      binding.target.runtime_id == request.runtime_id && binding.target.instance_id == request.instance_id
    }) else {
      return Ok(rejected(
        "The live runtime changed. Refresh pending requests before answering.",
      ));
    };
    if self.sessions.transport(&target).await? != SessionTransport::Rpc {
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
    let sessions = self.sessions.clone();
    let result = self
      .input_broker
      .submit_control(&broker_target, message, async move {
        sessions
          .respond_rpc_binding(&target, &binding, request.request_id, command)
          .await
      })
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

fn interaction_control_request(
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

fn native_interaction_provider(provider: ViewerProvider, include_codex: bool) -> bool {
  matches!(
    provider,
    ViewerProvider::ZCode
      | ViewerProvider::Qoder
      | ViewerProvider::Grok
      | ViewerProvider::OpenCode
      | ViewerProvider::Dsh
  ) || include_codex && provider == ViewerProvider::Codex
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

  struct Repository(PathBuf);

  impl ViewerRepository for Repository {
    fn list_session_headers(&self, provider: ViewerProvider) -> Result<Vec<SessionHeader>, String> {
      if provider == ViewerProvider::ZCode {
        tokn_session_zcode::ZCodeSessionSource::new(Some(self.0.clone())).list_session_headers()
      } else {
        Ok(Vec::new())
      }
    }

    fn session_header_exact(&self, _: ViewerProvider, _: &Path, id: &str) -> Result<SessionHeader, String> {
      tokn_session_zcode::ZCodeSessionSource::new(Some(self.0.clone())).session_header_exact(id)
    }

    fn load_session(&self, _: &SessionLocator) -> Result<LoadedSession, String> {
      panic!("interaction inspection must not parse saved messages");
    }
  }

  #[tokio::test]
  async fn inspection_and_stale_responses_never_activate_a_runtime() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("db.sqlite");
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
      .execute_batch(include_str!("../../tests/fixtures/zcode/root_session.sql"))
      .unwrap();
    let header = tokn_session_zcode::ZCodeSessionSource::new(Some(path.clone()))
      .session_header_exact("sess_zcode")
      .unwrap();
    let key = encode_session_key(&locator_for_header(ViewerProvider::ZCode, &header)).unwrap();
    let service = ViewerService::new(Arc::new(Repository(path)));
    service.refresh_provider_catalog(ViewerProvider::ZCode).unwrap();
    let pending = service
      .list_session_interactions(SessionInteractionsRequest {
        session_key: key.clone(),
      })
      .await
      .unwrap();
    assert!(pending.runtime_id.is_none());
    assert!(pending.interactions.is_empty());
    let response = service
      .respond_session_interaction(RespondSessionInteractionRequest {
        session_key: key,
        request_id: uuid::Uuid::new_v4().to_string(),
        runtime_id: "stale-runtime".into(),
        instance_id: "stale-instance".into(),
        interaction_id: "perm_one".into(),
        child_session_id: None,
        response: tokn_interaction_core::InteractionResponse::Permission {
          decision: PermissionDecision::AllowOnce,
        },
      })
      .await
      .unwrap();
    assert_eq!(response.status, InputDeliveryStatus::NotSent);
    assert!(service.list_rpc_runtimes().await.unwrap().runtimes.is_empty());
    service.shutdown_managed_sessions().await;
  }

  struct QoderRepository(PathBuf);

  impl ViewerRepository for QoderRepository {
    fn list_session_headers(&self, provider: ViewerProvider) -> Result<Vec<SessionHeader>, String> {
      if provider == ViewerProvider::Qoder {
        Ok(vec![tokn_session_qoder::read_session_header_exact(
          &self.0,
          "11111111-1111-4111-8111-111111111111",
        )?])
      } else {
        Ok(Vec::new())
      }
    }

    fn session_header_exact(&self, _: ViewerProvider, path: &Path, id: &str) -> Result<SessionHeader, String> {
      tokn_session_qoder::read_session_header_exact(path, id)
    }

    fn load_session(&self, _: &SessionLocator) -> Result<LoadedSession, String> {
      panic!("Qoder interaction inspection must not parse saved messages");
    }
  }

  #[tokio::test]
  async fn qoder_saved_permission_inspection_is_read_only_and_old_instance_response_is_not_sent() {
    let directory = tempfile::tempdir().unwrap();
    let id = "11111111-1111-4111-8111-111111111111";
    let path = directory.path().join(format!("{id}.jsonl"));
    std::fs::write(&path, include_str!("../../tests/fixtures/qoder/root_session.jsonl")).unwrap();
    let header = tokn_session_qoder::read_session_header_exact(&path, id).unwrap();
    let key = encode_session_key(&locator_for_header(ViewerProvider::Qoder, &header)).unwrap();
    let service = ViewerService::new(Arc::new(QoderRepository(path)));
    service.refresh_provider_catalog(ViewerProvider::Qoder).unwrap();
    let pending = service
      .list_session_interactions(SessionInteractionsRequest {
        session_key: key.clone(),
      })
      .await
      .unwrap();
    assert!(pending.runtime_id.is_none());
    assert!(pending.interactions.is_empty());
    let response = service
      .respond_session_interaction(RespondSessionInteractionRequest {
        session_key: key,
        request_id: uuid::Uuid::new_v4().to_string(),
        runtime_id: "old-runtime".into(),
        instance_id: "old-instance".into(),
        interaction_id: "old-permission".into(),
        child_session_id: None,
        response: tokn_interaction_core::InteractionResponse::Permission {
          decision: PermissionDecision::AllowOnce,
        },
      })
      .await
      .unwrap();
    assert_eq!(response.status, InputDeliveryStatus::NotSent);
    assert!(service.list_rpc_runtimes().await.unwrap().runtimes.is_empty());
    service.shutdown_managed_sessions().await;
  }

  #[tokio::test]
  async fn retained_native_response_is_read_only_after_acknowledgement_disconnect() {
    use crate::model::SessionLocator;
    use std::time::Duration;
    use tokio::sync::Notify;

    let root = tempfile::tempdir().unwrap();
    let service = ViewerService::native_daemon(&root.path().join("index.sqlite"), None).unwrap();
    let locator = SessionLocator {
      version: 1,
      provider: ViewerProvider::OpenCode,
      session_id: "fixture-session".into(),
      source_path: root.path().join("missing-history.db"),
    };
    let request = RespondSessionInteractionRequest {
      session_key: encode_session_key(&locator).unwrap(),
      request_id: uuid::Uuid::new_v4().to_string(),
      runtime_id: "fixture-runtime".into(),
      instance_id: "retired-instance".into(),
      interaction_id: "permission".into(),
      child_session_id: None,
      response: tokn_interaction_core::InteractionResponse::Permission {
        decision: PermissionDecision::AllowOnce,
      },
    };
    let lookup = || {
      service
        .get_sdk_session_interaction_receipt(request.clone())
        .unwrap()
        .status
    };
    assert_eq!(lookup(), InputDeliveryStatus::Unknown);

    let broker = service.input_broker.clone();
    let message = interaction_control_request(&request, &request.session_key).unwrap();
    let target = InputTarget {
      provider: locator.provider,
      session_id: locator.session_id,
      session_file: locator.source_path,
    };
    let delivery_started = Arc::new(Notify::new());
    let deliver = Arc::new(Notify::new());
    let caller = tokio::spawn({
      let delivery_started = delivery_started.clone();
      let deliver = deliver.clone();
      async move {
        broker
          .submit_control(&target, message, async move {
            delivery_started.notify_one();
            deliver.notified().await;
            Ok(crate::input::Admission::Accepted)
          })
          .await
      }
    });
    tokio::time::timeout(Duration::from_secs(2), delivery_started.notified())
      .await
      .unwrap();
    assert_eq!(lookup(), InputDeliveryStatus::Pending);
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    deliver.notify_one();
    tokio::time::timeout(Duration::from_secs(2), async {
      while lookup() == InputDeliveryStatus::Pending {
        tokio::task::yield_now().await;
      }
    })
    .await
    .unwrap();
    assert_eq!(lookup(), InputDeliveryStatus::Accepted);
    let wrong_answer = RespondSessionInteractionRequest {
      response: tokn_interaction_core::InteractionResponse::Permission {
        decision: PermissionDecision::Deny,
      },
      ..request.clone()
    };
    let wrong_instance = RespondSessionInteractionRequest {
      instance_id: "replacement-instance".into(),
      ..request.clone()
    };
    let wrong_child = RespondSessionInteractionRequest {
      child_session_id: Some("unrelated-child".into()),
      ..request
    };
    for wrong in [wrong_answer, wrong_instance, wrong_child] {
      assert_eq!(
        service.get_sdk_session_interaction_receipt(wrong).unwrap().status,
        InputDeliveryStatus::Unknown
      );
    }
    assert!(service.list_rpc_runtimes().await.unwrap().runtimes.is_empty());
  }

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
