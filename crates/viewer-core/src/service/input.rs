use super::*;
use crate::input::{self, InputTarget, MAX_INPUT_LENGTH};
use crate::model::{
  InputDeliveryStatus, SessionInputStatus, SessionInputStatusRequest, SubmitSessionInputRequest,
  SubmitSessionInputResponse,
};
use tokn_interaction_core::admission::{SessionInputReceiptLookup, input_fingerprint};
use tokn_interaction_core::{DeliveryMode, Operation};

enum InputReply {
  Delivery,
  Reservation,
}

pub(super) fn codex_is_directly_controllable(header: &SessionHeader) -> bool {
  header.parent_session_id.as_deref().is_none_or(str::is_empty)
    && header
      .agent_path
      .as_deref()
      .is_none_or(|path| path.is_empty() || path == "/root")
}

pub(super) fn zcode_is_directly_controllable(header: &SessionHeader) -> bool {
  match header.agent_role.as_deref() {
    // Native forks and workflow parents are independent tasks. Their parent
    // identifies lineage, not ownership of their live runtime.
    Some("fork" | "workflow_parent") => true,
    // Older stores lack task_type. A parented legacy/interactive record must
    // remain a child until the native kind explicitly establishes independence.
    None | Some("interactive") => header.parent_session_id.is_none(),
    Some(_) => false,
  }
}

impl ViewerService {
  /// Prepare a portable receipt for an exact input without reserving delivery.
  pub async fn prepare_session_input_receipt(
    &self,
    mut request: SubmitSessionInputRequest,
  ) -> Result<SessionInputReceiptLookup, String> {
    input::validate_request(&mut request)?;
    self.control_target(request.session_key.clone()).await?;
    let fingerprint = input_fingerprint(&request);
    Ok(SessionInputReceiptLookup {
      session_key: request.session_key,
      request_id: request.request_id,
      fingerprint,
    })
  }

  /// Check the exact retained receipt without supplying or resending a prompt.
  /// The session may no longer have readable history or a live connection.
  pub async fn lookup_session_input_receipt(
    &self,
    request: SessionInputReceiptLookup,
  ) -> Result<SubmitSessionInputResponse, String> {
    self.check_managed_workspace()?;
    if uuid::Uuid::parse_str(&request.request_id).is_ok()
      && let Ok(locator) = decode_session_key(&request.session_key)
      && let Some(receipt) = self
        .input_broker
        .message_receipt_by_fingerprint(&locator.into(), &request.request_id, &request.fingerprint)
        .await?
    {
      return Ok(receipt);
    }
    Ok(SubmitSessionInputResponse {
      model_result: None,
      request_id: request.request_id,
      status: InputDeliveryStatus::Unknown,
      message: "The daemon has no retained receipt for this exact input".into(),
    })
  }

  /// Recover the exact retained outcome using the original input. Native daemon only.
  pub async fn get_session_input_receipt(
    &self,
    mut request: SubmitSessionInputRequest,
  ) -> Result<SubmitSessionInputResponse, String> {
    self.check_managed_workspace()?;
    let Ok(()) = input::validate_request(&mut request) else {
      return Ok(SubmitSessionInputResponse {
        model_result: None,
        request_id: request.request_id,
        status: InputDeliveryStatus::Unknown,
        message: "The daemon has no retained receipt for this exact input".into(),
      });
    };
    let fingerprint = input_fingerprint(&request);
    self
      .lookup_session_input_receipt(SessionInputReceiptLookup {
        session_key: request.session_key,
        request_id: request.request_id,
        fingerprint,
      })
      .await
  }

  /// Inspect an exact RPC interaction answer without checking or opening live state.
  /// For the authenticated native daemon route only.
  pub fn lookup_session_interaction_receipt(
    &self,
    request: SessionInputReceiptLookup,
  ) -> Result<SubmitSessionInputResponse, String> {
    self.check_managed_workspace()?;
    let fingerprint = uuid::Uuid::parse_str(&request.request_id)
      .is_ok()
      .then_some(request.fingerprint);
    let mut receipt = self.retained_input_receipt(
      &request.session_key,
      request.request_id,
      fingerprint,
      input::InputBroker::retained_interaction_receipt_by_fingerprint,
    );
    // Adapter diagnostics can quote a rejected answer. Readback exposes only
    // admission status and a fixed message about the original response.
    receipt.message = match receipt.status {
      InputDeliveryStatus::Accepted => "The original response was sent.",
      InputDeliveryStatus::NotSent => "The original response was not sent.",
      InputDeliveryStatus::Pending => "The original response is pending.",
      InputDeliveryStatus::Unknown => "The daemon cannot confirm the original response.",
    }
    .into();
    receipt.model_result = None;
    Ok(receipt)
  }

  pub(super) fn retained_input_receipt(
    &self,
    session_key: &str,
    request_id: String,
    fingerprint: Option<[u8; 32]>,
    lookup: impl FnOnce(&input::InputBroker, &InputTarget, &str, &[u8; 32]) -> Option<SubmitSessionInputResponse>,
  ) -> SubmitSessionInputResponse {
    let receipt = fingerprint.and_then(|fingerprint| {
      let locator = decode_session_key(session_key).ok()?;
      lookup(
        &self.input_broker,
        &InputTarget {
          provider: locator.provider,
          session_id: locator.session_id,
          session_file: locator.source_path,
        },
        &request_id,
        &fingerprint,
      )
    });
    receipt.unwrap_or_else(|| SubmitSessionInputResponse {
      model_result: None,
      request_id,
      status: InputDeliveryStatus::Unknown,
      message: "The daemon has no retained receipt for this exact input".into(),
    })
  }

  pub async fn get_session_input_status(
    &self,
    request: SessionInputStatusRequest,
  ) -> Result<SessionInputStatus, String> {
    let target = match self.control_target(request.session_key).await {
      Ok(target) => target,
      Err(error) => {
        return Ok(input_status_response(
          Err(input::DeliveryError::not_sent(error)),
          false,
          false,
        ));
      }
    };
    if target.input.provider == ViewerProvider::Grok {
      let _ = self.creation_manager();
    }
    let resume_required = self
      .sessions
      .managed
      .input_status(&target.session_key)
      .is_some_and(|status| status.is_ok_and(|status| status.resume_required))
      || (target.input.provider != ViewerProvider::Pi
        && self.sessions.transport(&target).await? == crate::session_supervisor::SessionTransport::Rpc
        && self.sessions.runtimes.binding(&target.session_key).is_none());
    let mut response = input_status_response(self.sessions.input_status(&target).await, resume_required, true);
    if response.available {
      match target.input.provider {
        ViewerProvider::ZCode => {
          let mut modes = Vec::new();
          if let Some(binding) = self.sessions.runtimes.binding(&target.session_key) {
            for (operation, delivery) in [
              (Operation::Guide, DeliveryMode::Guide),
              (Operation::Queue, DeliveryMode::Queue),
            ] {
              if binding.capabilities.supports(operation) {
                modes.push(delivery);
              }
            }
            response.per_input_tool_visibility =
              binding.capabilities.per_input_tool_visibility && modes.contains(&DeliveryMode::Queue);
          }
          response.delivery_modes = Some(modes);
        }
        ViewerProvider::Grok => {
          response.delivery_modes = Some(if self.sessions.grok_queue_binding(&target).is_ok() {
            vec![DeliveryMode::Queue]
          } else {
            Vec::new()
          });
        }
        _ => {}
      }
    }
    Ok(response)
  }

  pub async fn submit_session_input(
    &self,
    request: SubmitSessionInputRequest,
  ) -> Result<SubmitSessionInputResponse, String> {
    self
      .submit_session_input_with_reply(request, InputReply::Delivery)
      .await
  }

  /// Start verified delivery and return the broker's current receipt, allowing
  /// an SDK client to handle interaction requests during native admission.
  pub async fn begin_sdk_session_input(
    &self,
    request: SubmitSessionInputRequest,
  ) -> Result<SubmitSessionInputResponse, String> {
    self
      .submit_session_input_with_reply(request, InputReply::Reservation)
      .await
  }

  async fn submit_session_input_with_reply(
    &self,
    mut request: SubmitSessionInputRequest,
    reply: InputReply,
  ) -> Result<SubmitSessionInputResponse, String> {
    if let Err(message) = input::validate_request(&mut request) {
      return Ok(SubmitSessionInputResponse {
        model_result: None,
        request_id: request.request_id,
        status: InputDeliveryStatus::NotSent,
        message,
      });
    }
    self.check_managed_workspace()?;
    if let Ok(locator) = decode_session_key(&request.session_key)
      && let Some(receipt) = self.input_broker.message_receipt(&locator.into(), &request).await?
    {
      return Ok(receipt);
    }
    let target = match self.control_target(request.session_key.clone()).await {
      Ok(target) => target,
      Err(message) => {
        return Ok(SubmitSessionInputResponse {
          model_result: None,
          request_id: request.request_id,
          status: InputDeliveryStatus::NotSent,
          message,
        });
      }
    };
    if target.input.provider == ViewerProvider::Grok {
      let _ = self.creation_manager();
    }
    if let Some(receipt) = self.input_broker.message_receipt(&target.input, &request).await? {
      return Ok(receipt);
    }
    if !request.hidden_tools.is_empty()
      && (target.input.provider != ViewerProvider::ZCode
        || self
          .sessions
          .runtimes
          .binding(&target.session_key)
          .is_some_and(|binding| !binding.capabilities.per_input_tool_visibility))
    {
      return Ok(SubmitSessionInputResponse {
        model_result: None,
        request_id: request.request_id,
        status: InputDeliveryStatus::NotSent,
        message: if target.input.provider == ViewerProvider::ZCode {
          input::UNVERIFIED_TOOL_VISIBILITY
        } else {
          "This session does not support per-input tool visibility."
        }
        .into(),
      });
    }
    let grok_queue = if target.input.provider == ViewerProvider::Grok && request.delivery == Some(DeliveryMode::Queue) {
      match self.sessions.grok_queue_binding(&target) {
        Ok(binding) => Some(binding),
        Err(error) => {
          return Ok(SubmitSessionInputResponse {
            model_result: None,
            request_id: request.request_id,
            status: InputDeliveryStatus::NotSent,
            message: error.message,
          });
        }
      }
    } else {
      None
    };
    let images = match self
      .resolve_message_images(&target.session_key, &request.image_ids, target.input.provider)
      .await
    {
      Ok(images) => images,
      Err(message) => {
        return Ok(SubmitSessionInputResponse {
          model_result: None,
          request_id: request.request_id,
          status: InputDeliveryStatus::NotSent,
          message,
        });
      }
    };
    let expected_transport = self.sessions.transport(&target).await?;
    let broker_target = target.input.clone();
    let sessions = self.sessions.clone();
    let delivery_request = request.clone();
    let native_queue = grok_queue.is_some();
    let delivery = async move {
      match grok_queue {
        Some(binding) => sessions.submit_grok_queue(binding, delivery_request, images).await,
        None => {
          sessions
            .submit(target, delivery_request, images, expected_transport)
            .await
        }
      }
    };
    Ok(match (reply, native_queue) {
      (InputReply::Delivery, true) => {
        self
          .input_broker
          .submit_native_queue(&broker_target, request, delivery)
          .await
      }
      (InputReply::Reservation, true) => {
        self
          .input_broker
          .begin_native_queue(&broker_target, request, delivery)
          .await
      }
      (InputReply::Delivery, false) => self.input_broker.submit_custom(&broker_target, request, delivery).await,
      (InputReply::Reservation, false) => self.input_broker.begin_custom(&broker_target, request, delivery).await,
    })
  }

  async fn resolve_message_images(
    &self,
    session_key: &str,
    image_ids: &[String],
    provider: ViewerProvider,
  ) -> Result<Vec<crate::images::ResolvedImage>, String> {
    if image_ids.is_empty() {
      return Ok(Vec::new());
    }
    let store = self.images.clone();
    let target = crate::images::ImageTarget::Session {
      session_key: session_key.into(),
    };
    let ids = image_ids.to_vec();
    tokio::task::spawn_blocking(move || {
      let images = store.resolve(&target, &ids)?;
      // Codex reads these paths after IPC admission. Pi receives embedded
      // bytes owned by detached delivery work. ZCode copies them into native
      // session artifacts before admission, so its host staging can expire too.
      if provider == ViewerProvider::Codex {
        store.retain(&ids)?;
      }
      Ok(images)
    })
    .await
    .map_err(|_| "Could not load image attachments".to_string())?
  }

  pub(super) fn resolve_input_target(&self, session_key: &str) -> Result<InputTarget, String> {
    if self.relay.status().settings.mode == crate::relay::RelayMode::External {
      return Err("Message input is unavailable through the external snapshot connection. Connect to that machine's viewer API instead.".into());
    }
    let locator = decode_session_key(session_key)?;
    if !matches!(
      locator.provider,
      ViewerProvider::Codex
        | ViewerProvider::Pi
        | ViewerProvider::Dsh
        | ViewerProvider::OpenCode
        | ViewerProvider::ZCode
        | ViewerProvider::Qoder
        | ViewerProvider::Grok
    ) {
      return Err("This provider has no compatible live history binding yet.".into());
    }
    // Never trust a client-supplied path, provider, working directory, or
    // parent identity. Resolve the exact catalog key, then recheck its header.
    let catalog = self
      .indexed_session_inventory(locator.provider)?
      .ok_or("Session catalog is not ready")?;
    let catalog_header = catalog
      .headers
      .into_iter()
      .find(|header| locator_for_header(locator.provider, header) == locator)
      .ok_or("Session is not in this machine's catalog")?;
    let session_file = catalog_header.path;
    if !session_file.is_absolute() {
      return Err("The selected session does not have an absolute source path.".into());
    }
    let header = self
      .repository
      .session_header_exact(locator.provider, &session_file, &locator.session_id)
      .map_err(|_| "The selected session file is unavailable or has changed. Refresh the session list.")?;
    if header.id != locator.session_id {
      return Err("The selected session file has changed. Refresh the session list.".into());
    }
    if locator.provider == ViewerProvider::OpenCode {
      self.verify_opencode_control(&locator)?;
    }
    if locator.provider == ViewerProvider::Dsh
      && (header.parent_session_id.is_some() || header.agent_role.as_deref() == Some("subagent"))
    {
      return Err("Control DSH subagents through their parent session".into());
    }
    if locator.provider == ViewerProvider::Grok && !tokn_session_grok::is_root_session(&header) {
      return Err("Grok Build only supports direct control of independent sessions".into());
    }
    if locator.provider == ViewerProvider::ZCode && !zcode_is_directly_controllable(&header)
      || locator.provider == ViewerProvider::Qoder && header.parent_session_id.is_some()
    {
      return Err(format!(
        "Control {:?} subagents through their parent session",
        locator.provider
      ));
    }
    if locator.provider == ViewerProvider::Codex && !codex_is_directly_controllable(&header) {
      return Err(
        "Codex subagents receive messages through their parent task. Select the parent task to send a message.".into(),
      );
    }
    Ok(InputTarget {
      provider: locator.provider,
      session_id: header.id,
      session_file,
    })
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn input_status_preserves_image_support_independently_of_worker_resume() {
    for (images_available, resume_required) in [(true, true), (false, true), (true, false)] {
      let status = input_status_response(
        Ok(input::InputCapability {
          message: "Ready for a new message".into(),
          images_available,
        }),
        resume_required,
        true,
      );
      let wire = serde_json::to_value(status).unwrap();
      assert_eq!(wire["available"], true);
      assert_eq!(wire["images_available"], images_available);
      assert_eq!(
        wire["images_stageable"], true,
        "staging is independent of the active model"
      );
      if resume_required {
        assert_eq!(wire["resume_required"], true);
      } else {
        assert!(wire.get("resume_required").is_none());
      }
      assert!(!wire["image_mime_types"].as_array().unwrap().is_empty());
    }
    let unavailable = input_status_response(Err(input::DeliveryError::not_sent("Worker unavailable")), true, true);
    assert!(!unavailable.available);
    assert!(!unavailable.images_available);
    assert!(!unavailable.images_stageable);
    assert!(!unavailable.resume_required);
    assert_eq!(unavailable.message, "Worker unavailable");
  }

  struct HeaderRepository(Mutex<SessionHeader>);

  impl ViewerRepository for HeaderRepository {
    fn list_session_headers(&self, provider: ViewerProvider) -> Result<Vec<SessionHeader>, String> {
      Ok(
        if matches!(
          provider,
          ViewerProvider::Codex | ViewerProvider::Dsh | ViewerProvider::ZCode
        ) {
          vec![self.0.lock().unwrap().clone()]
        } else {
          vec![]
        },
      )
    }

    fn session_header_at_path(&self, _provider: ViewerProvider, _path: &Path) -> Result<SessionHeader, String> {
      Ok(self.0.lock().unwrap().clone())
    }

    fn load_session(&self, _locator: &SessionLocator) -> Result<LoadedSession, String> {
      panic!("input should inspect the header, not parse the full conversation")
    }
  }

  #[test]
  fn resolves_only_cataloged_sessions_and_rechecks_root_identity() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("session.jsonl");
    std::fs::write(&path, "fixture").unwrap();
    let header: SessionHeader = serde_json::from_value(json!({"id":"session-one", "path":path})).unwrap();
    let locator = locator_for_header(ViewerProvider::Codex, &header);
    let key = encode_session_key(&locator).unwrap();
    let repository = Arc::new(HeaderRepository(Mutex::new(header)));
    let service = ViewerService::new(repository.clone());
    assert!(service.resolve_input_target(&key).is_err());
    service.refresh_provider_catalog(ViewerProvider::Codex).unwrap();
    let target = service.resolve_input_target(&key).unwrap();
    assert_eq!(target.session_id, "session-one");
    assert_eq!(target.session_file, path);

    repository.0.lock().unwrap().parent_session_id = Some("parent".into());
    assert!(service.resolve_input_target(&key).unwrap_err().contains("parent task"));
    repository.0.lock().unwrap().parent_session_id = None;
    repository.0.lock().unwrap().agent_path = Some("/root/child".into());
    assert!(service.resolve_input_target(&key).unwrap_err().contains("parent task"));
    repository.0.lock().unwrap().agent_path = None;
    repository.0.lock().unwrap().id = "replaced".into();
    assert!(service.resolve_input_target(&key).unwrap_err().contains("has changed"));
  }

  #[tokio::test]
  async fn prepares_the_exact_input_fingerprint_without_delivery() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("session.jsonl");
    std::fs::write(&path, "fixture").unwrap();
    let header: SessionHeader = serde_json::from_value(json!({"id":"session-one", "path":path})).unwrap();
    let session_key = encode_session_key(&locator_for_header(ViewerProvider::Codex, &header)).unwrap();
    let repository = Arc::new(HeaderRepository(Mutex::new(header)));
    let service = ViewerService::new(repository);
    let request = SubmitSessionInputRequest {
      session_key,
      request_id: uuid::Uuid::new_v4().to_string(),
      text: "An exact private prompt.\n".into(),
      image_ids: vec![uuid::Uuid::new_v4().to_string(), uuid::Uuid::new_v4().to_string()],
      model_selection: None,
      delivery: Some(DeliveryMode::Prompt),
      hidden_tools: Default::default(),
    };
    assert!(service.prepare_session_input_receipt(request.clone()).await.is_err());
    service.refresh_provider_catalog(ViewerProvider::Codex).unwrap();
    let lookup = service.prepare_session_input_receipt(request.clone()).await.unwrap();
    assert_eq!(lookup.session_key, request.session_key);
    assert_eq!(lookup.request_id, request.request_id);
    assert_eq!(lookup.fingerprint, input_fingerprint(&request));
    let wire = serde_json::to_value(&lookup).unwrap();
    assert!(wire.get("text").is_none() && wire.get("image_ids").is_none());
    assert_eq!(
      service
        .lookup_session_input_receipt(lookup.clone())
        .await
        .unwrap()
        .status,
      InputDeliveryStatus::Unknown
    );
    let scope = service
      .scoped_to_sessions(std::slice::from_ref(&request.session_key))
      .unwrap();
    assert!(scope.prepare_session_input_receipt(request).await.is_err());
    assert!(scope.lookup_session_input_receipt(lookup).await.is_err());
    assert!(service.list_rpc_runtimes().await.unwrap().runtimes.is_empty());
  }

  #[tokio::test]
  async fn bound_terminal_steering_requires_the_same_history_and_never_resumes_or_starts_a_turn() {
    use crate::rpc_runtime::tests::CodexPeer;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("rollout.jsonl");
    let header: SessionHeader =
      serde_json::from_value(json!({"id":"thread-one","cwd":root.path(),"path":path})).unwrap();
    let row = json!({"type":"session_meta","payload":{"id":"thread-one","cwd":root.path()}});
    std::fs::write(&path, format!("{row}\n")).unwrap();
    let key = encode_session_key(&locator_for_header(ViewerProvider::Codex, &header)).unwrap();
    let repository = Arc::new(HeaderRepository(Mutex::new(header)));
    let service = ViewerService::new(repository.clone());
    service.refresh_provider_catalog(ViewerProvider::Codex).unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    let control = |file: &Path| {
      serde_json::from_value(json!({"provider":"codex","source_path":file,"session_id":"thread-one",
      "action":{"type":"steer"},"text":"Redirect","request_id":id}))
      .unwrap()
    };
    assert_eq!(service.submit_bound_input(control(&path)).await.unwrap(), None);
    let peer = CodexPeer::start(false).await;
    service.save_rpc_runtime_profile(serde_json::from_value(json!({
      "expected_revision":0,"profile":{"name":"Local fixture","provider":"codex","mode":"attached","endpoint":peer.endpoint,"is_default":true}
    })).unwrap()).await.unwrap();
    let prompt =
      serde_json::from_value(json!({"session_key":key,"request_id":uuid::Uuid::new_v4().to_string(),"text":"Begin"}))
        .unwrap();
    let started = service.submit_session_input(prompt).await.unwrap();
    assert_eq!(started.status, InputDeliveryStatus::Accepted, "{}", started.message);
    let copied = root.path().join("copy.jsonl");
    std::fs::copy(&path, &copied).unwrap();
    assert!(
      service
        .submit_bound_input(control(&copied))
        .await
        .unwrap_err()
        .contains("different history")
    );
    repository.0.lock().unwrap().agent_path = Some("/root/child".into());
    assert!(
      service
        .submit_bound_input(control(&path))
        .await
        .unwrap_err()
        .contains("parent")
    );
    repository.0.lock().unwrap().agent_path = None;
    let receipt = service.submit_bound_input(control(&path)).await.unwrap().unwrap();
    assert!(receipt.contains("steering"));
    assert_eq!(service.submit_bound_input(control(&path)).await.unwrap(), Some(receipt));
    #[cfg(unix)]
    {
      let alias = root.path().join("alias.jsonl");
      std::os::unix::fs::symlink(&path, &alias).unwrap();
      assert!(service.submit_bound_input(control(&alias)).await.unwrap().is_some());
    }
    let methods = peer.methods();
    for method in ["thread/resume", "turn/start", "turn/steer"] {
      assert_eq!(methods.iter().filter(|call| *call == method).count(), 1, "{methods:?}");
    }
    service.shutdown_managed_sessions().await;
  }

  #[tokio::test]
  async fn dsh_subagent_origin_without_parent_cannot_gain_root_controls() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("session.jsonl");
    std::fs::write(&path, "fixture").unwrap();
    let header: SessionHeader =
      serde_json::from_value(json!({"id":"child", "path":path,"agent_role":"subagent"})).unwrap();
    let key = encode_session_key(&locator_for_header(ViewerProvider::Dsh, &header)).unwrap();
    let service = ViewerService::new(Arc::new(HeaderRepository(Mutex::new(header))));
    service.refresh_provider_catalog(ViewerProvider::Dsh).unwrap();
    assert!(
      service
        .resolve_input_target(&key)
        .unwrap_err()
        .contains("parent session")
    );
    assert!(
      service
        .control_target(key)
        .await
        .err()
        .unwrap()
        .contains("parent session")
    );
    assert!(service.list_rpc_runtimes().await.unwrap().runtimes.is_empty());
    service.shutdown_managed_sessions().await;
  }

  #[tokio::test]
  async fn zcode_forks_keep_lineage_and_both_control_gates_recheck_native_kind() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("db.sqlite");
    std::fs::write(&path, "header-only fixture").unwrap();
    let header: SessionHeader = serde_json::from_value(json!({
      "id":"sess_fork", "path":path, "parent_session_id":"sess_ancestor", "agent_role":"fork"
    }))
    .unwrap();
    let key = encode_session_key(&locator_for_header(ViewerProvider::ZCode, &header)).unwrap();
    let repository = Arc::new(HeaderRepository(Mutex::new(header)));
    let service = ViewerService::new(repository.clone());
    service.refresh_provider_catalog(ViewerProvider::ZCode).unwrap();
    let bind = || crate::rpc_runtime::RpcBindSessionRequest {
      request_id: uuid::Uuid::new_v4().to_string(),
      session_key: key.clone(),
      profile_id: uuid::Uuid::new_v4().to_string(),
      expected_instance_id: uuid::Uuid::new_v4().to_string(),
    };
    for kind in ["fork", "workflow_parent"] {
      repository.0.lock().unwrap().agent_role = Some(kind.into());
      assert_eq!(service.resolve_input_target(&key).unwrap().session_id, "sess_fork");
      // History verification passes before runtime lookup. Neither checking a
      // root fork nor rejecting a child may start a runtime implicitly.
      assert_eq!(
        service.bind_rpc_session(bind()).await.unwrap_err(),
        "No matching connected runtime instance"
      );
      assert_eq!(
        repository.0.lock().unwrap().parent_session_id.as_deref(),
        Some("sess_ancestor")
      );
    }
    for kind in [
      None,
      Some("interactive"),
      Some("subagent_child"),
      Some("workflow_child"),
      Some("nested_workflow_child"),
      Some("selection_side_chat"),
      Some("future_kind"),
    ] {
      repository.0.lock().unwrap().agent_role = kind.map(str::to_owned);
      assert!(
        service
          .resolve_input_target(&key)
          .unwrap_err()
          .contains("parent session")
      );
      assert!(
        service
          .bind_rpc_session(bind())
          .await
          .unwrap_err()
          .contains("parent session")
      );
    }
    // Removing a child's parent link does not grant it independent ownership.
    repository.0.lock().unwrap().parent_session_id = None;
    repository.0.lock().unwrap().agent_role = Some("subagent_child".into());
    assert!(service.resolve_input_target(&key).is_err());
    assert!(
      service
        .bind_rpc_session(bind())
        .await
        .unwrap_err()
        .contains("parent session")
    );
    assert!(service.list_rpc_runtimes().await.unwrap().runtimes.is_empty());
    service.shutdown_managed_sessions().await;
  }

  #[tokio::test]
  async fn only_codex_paths_require_permanent_retention_before_delivery() {
    use crate::images::{ImageTarget, ReleaseImageUploadRequest, UploadImageChunkRequest};
    use base64::Engine;
    for provider in [ViewerProvider::Codex, ViewerProvider::Pi] {
      let root = tempfile::tempdir().unwrap();
      let service = ViewerService::native(root.path().join("index.sqlite")).unwrap();
      let target = ImageTarget::Session {
        session_key: "synthetic-session".into(),
      };
      let mut encoded = std::io::Cursor::new(Vec::new());
      image::DynamicImage::new_rgb8(1, 1)
        .write_to(&mut encoded, image::ImageFormat::Png)
        .unwrap();
      let bytes = encoded.into_inner();
      let upload_id = uuid::Uuid::new_v4().to_string();
      let uploaded = service
        .images
        .upload(UploadImageChunkRequest {
          target: target.clone(),
          upload_id: upload_id.clone(),
          offset: 0,
          total_bytes: bytes.len(),
          mime_type: "image/png".into(),
          name: None,
          data_base64: base64::engine::general_purpose::STANDARD.encode(&bytes),
        })
        .unwrap();
      let ids = vec![uploaded.image_id.unwrap()];
      let resolved = service
        .resolve_message_images("synthetic-session", &ids, provider)
        .await
        .unwrap();
      service
        .images
        .release(ReleaseImageUploadRequest {
          target: target.clone(),
          upload_id,
        })
        .unwrap();
      assert_eq!(
        resolved[0].bytes.as_slice(),
        bytes.as_slice(),
        "Pi delivery retains bytes independently of its staged file"
      );
      assert_eq!(
        service.images.resolve(&target, &ids).is_ok(),
        provider == ViewerProvider::Codex
      );
      assert_eq!(resolved[0].path.exists(), provider == ViewerProvider::Codex);
    }
  }

  #[tokio::test]
  async fn invalid_input_is_not_sent_and_does_not_replace_an_uncertain_receipt() {
    let root = tempfile::tempdir().unwrap();
    let service = ViewerService::native(root.path().join("index.sqlite")).unwrap();
    let target = InputTarget {
      provider: ViewerProvider::Codex,
      session_id: "owned".into(),
      session_file: root.path().join("session.jsonl"),
    };
    let request = SubmitSessionInputRequest {
      delivery: None,
      model_selection: None,
      session_key: "owned-session".into(),
      request_id: uuid::Uuid::new_v4().to_string(),
      text: "caption".into(),
      image_ids: vec![uuid::Uuid::new_v4().to_string()],
      hidden_tools: Default::default(),
    };
    service
      .input_broker
      .submit_custom(&target, request.clone(), async {
        Err(input::DeliveryError::uncertain("connection ended after writing"))
      })
      .await;
    let mut invalid = request.clone();
    invalid.image_ids = vec!["/client/path.png".into()];
    assert_eq!(
      service.submit_session_input(invalid).await.unwrap().status,
      InputDeliveryStatus::NotSent
    );
    assert_eq!(
      service
        .input_broker
        .message_receipt(&target, &request)
        .await
        .unwrap()
        .unwrap()
        .status,
      InputDeliveryStatus::Unknown
    );
    let result = service
      .input_broker
      .submit_custom(&target, request, async {
        panic!("uncertain receipt must never replay")
      })
      .await;
    assert_eq!(result.status, InputDeliveryStatus::Unknown);
  }

  #[tokio::test]
  async fn session_input_receipt_recovers_the_exact_retained_message_without_a_history_file() {
    use crate::model::SessionLocator;
    use sha2::{Digest, Sha256};

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("index.sqlite");
    let service = ViewerService::native_daemon(&path, None).unwrap();
    let locator = SessionLocator {
      version: 1,
      provider: ViewerProvider::Grok,
      session_id: "worker".into(),
      source_path: root.path().join("missing-history.jsonl"),
    };
    let request = SubmitSessionInputRequest {
      session_key: crate::model::encode_session_key(&locator).unwrap(),
      request_id: uuid::Uuid::new_v4().to_string(),
      text: "Review this change.".into(),
      delivery: Some(tokn_interaction_core::DeliveryMode::Prompt),
      image_ids: vec![uuid::Uuid::new_v4().to_string()],
      hidden_tools: Default::default(),
      model_selection: Some(tokn_interaction_core::managed_sessions::MessageModelSelection {
        model_input_mode: None,
        model_provider: Some("example-provider".into()),
        model_id: "example-model".into(),
        expected_revision: "observed-revision".into(),
        runtime_generation: Some("observed-instance".into()),
      }),
    };
    let lookup = SessionInputReceiptLookup {
      session_key: request.session_key.clone(),
      request_id: request.request_id.clone(),
      fingerprint: input_fingerprint(&request),
    };
    let wrong_session = crate::model::encode_session_key(&SessionLocator {
      session_id: "other-worker".into(),
      ..locator.clone()
    })
    .unwrap();
    assert_eq!(
      service
        .lookup_session_input_receipt(lookup.clone())
        .await
        .unwrap()
        .status,
      InputDeliveryStatus::Unknown
    );
    let target = locator.into();
    let accepted = service
      .input_broker
      .submit_custom(&target, request.clone(), async { Ok(input::Admission::Accepted) })
      .await;
    assert_eq!(accepted.status, InputDeliveryStatus::Accepted);
    let found = service.lookup_session_input_receipt(lookup.clone()).await.unwrap();
    assert_eq!(found.request_id, lookup.request_id);
    assert_eq!(found.status, InputDeliveryStatus::Accepted);
    // Both send timings recover the exact receipt before attempting to read
    // the history file or connect the runtime.
    let begun = service.begin_sdk_session_input(request.clone()).await.unwrap();
    assert_eq!(begun.request_id, lookup.request_id);
    assert_eq!(begun.status, InputDeliveryStatus::Accepted);

    // A supplied final control digest must still pass through the message namespace.
    let command = SubmitSessionInputRequest {
      request_id: uuid::Uuid::new_v4().to_string(),
      ..request.clone()
    };
    assert_eq!(
      service
        .input_broker
        .submit_control(&target, command.clone(), async { Ok(input::Admission::Accepted) })
        .await
        .status,
      InputDeliveryStatus::Accepted,
    );
    let control_fingerprint =
      Sha256::digest([b"session-control:".as_slice(), &input_fingerprint(&command)].concat()).into();
    assert_eq!(
      service
        .lookup_session_input_receipt(SessionInputReceiptLookup {
          request_id: command.request_id,
          fingerprint: control_fingerprint,
          ..lookup.clone()
        })
        .await
        .unwrap()
        .status,
      InputDeliveryStatus::Unknown,
    );

    for mismatch in [
      SessionInputReceiptLookup {
        session_key: wrong_session,
        ..lookup.clone()
      },
      SessionInputReceiptLookup {
        request_id: uuid::Uuid::new_v4().to_string(),
        ..lookup.clone()
      },
      SessionInputReceiptLookup {
        request_id: "not-a-uuid".into(),
        ..lookup.clone()
      },
    ] {
      assert_eq!(
        service.lookup_session_input_receipt(mismatch).await.unwrap().status,
        InputDeliveryStatus::Unknown
      );
    }
    for mismatch in [
      SubmitSessionInputRequest {
        text: "Different text.".into(),
        ..request.clone()
      },
      SubmitSessionInputRequest {
        delivery: None,
        ..request.clone()
      },
      SubmitSessionInputRequest {
        image_ids: Vec::new(),
        ..request.clone()
      },
      SubmitSessionInputRequest {
        model_selection: None,
        ..request.clone()
      },
    ] {
      assert_eq!(
        service
          .lookup_session_input_receipt(SessionInputReceiptLookup {
            fingerprint: input_fingerprint(&mismatch),
            ..lookup.clone()
          })
          .await
          .unwrap()
          .status,
        InputDeliveryStatus::Unknown
      );
    }
    drop(service);
    let restarted = ViewerService::native_daemon(&path, None).unwrap();
    assert_eq!(
      restarted
        .lookup_session_input_receipt(lookup.clone())
        .await
        .unwrap()
        .status,
      InputDeliveryStatus::Accepted
    );
    let changed = SubmitSessionInputRequest {
      text: "A mismatched retry.".into(),
      ..request.clone()
    };
    assert_eq!(
      restarted
        .lookup_session_input_receipt(SessionInputReceiptLookup {
          fingerprint: input_fingerprint(&changed),
          ..lookup
        })
        .await
        .unwrap()
        .status,
      InputDeliveryStatus::Unknown
    );
    assert_eq!(
      restarted.begin_sdk_session_input(request).await.unwrap().status,
      InputDeliveryStatus::Accepted
    );
    let conflict = restarted.submit_session_input(changed).await.unwrap();
    assert_eq!(conflict.status, InputDeliveryStatus::NotSent);
    assert!(conflict.message.contains("different message"));
  }

  #[tokio::test]
  async fn interaction_answer_receipt_lookup_is_exact_read_only_and_redacts_diagnostics() {
    use crate::model::SessionLocator;
    use tokn_interaction_core::{
      InteractionResponse, PermissionDecision,
      admission::interaction_answer_fingerprint,
      managed_sessions::{MessageModelOutcome, MessageModelResult, SessionModelState},
    };

    let root = tempfile::tempdir().unwrap();
    let service = ViewerService::native_daemon(&root.path().join("index.sqlite"), None).unwrap();
    let locator = SessionLocator {
      version: 1,
      provider: ViewerProvider::Grok,
      session_id: "worker".into(),
      source_path: root.path().join("missing-history.jsonl"),
    };
    let session_key = crate::model::encode_session_key(&locator).unwrap();
    let fingerprint = interaction_answer_fingerprint(
      "runtime",
      "instance",
      "permission",
      &InteractionResponse::Permission {
        decision: PermissionDecision::AllowOnce,
      },
    );
    let check = |request_id| SessionInputReceiptLookup {
      session_key: session_key.clone(),
      request_id,
      fingerprint,
    };
    let target = InputTarget {
      provider: locator.provider,
      session_id: locator.session_id,
      session_file: locator.source_path,
    };
    let lookup = check(uuid::Uuid::new_v4().to_string());
    assert_eq!(
      service
        .lookup_session_interaction_receipt(lookup.clone())
        .unwrap()
        .status,
      InputDeliveryStatus::Unknown
    );

    service
      .input_broker
      .submit_interaction(&target, lookup.request_id.clone(), fingerprint, async {
        Ok(input::Admission::Accepted)
      })
      .await;
    let exact = service.lookup_session_interaction_receipt(lookup.clone()).unwrap();
    assert_eq!(exact.request_id, lookup.request_id);
    assert_eq!(exact.status, InputDeliveryStatus::Accepted);
    assert_eq!(
      service
        .lookup_session_input_receipt(lookup.clone())
        .await
        .unwrap()
        .status,
      InputDeliveryStatus::Unknown
    );
    assert_eq!(
      service
        .lookup_session_interaction_receipt(SessionInputReceiptLookup {
          fingerprint: [0; 32],
          ..lookup
        })
        .unwrap()
        .status,
      InputDeliveryStatus::Unknown,
    );

    let rejected = check(uuid::Uuid::new_v4().to_string());
    service
      .input_broker
      .submit_interaction(&target, rejected.request_id.clone(), fingerprint, async {
        Err(
          input::DeliveryError::not_sent("synthetic private answer").with_model_result(MessageModelResult {
            outcome: MessageModelOutcome::Unchanged,
            state: SessionModelState::live(None, "synthetic private model detail"),
          }),
        )
      })
      .await;
    let receipt = service.lookup_session_interaction_receipt(rejected).unwrap();
    assert_eq!(receipt.status, InputDeliveryStatus::NotSent);
    assert!(
      !serde_json::to_string(&receipt)
        .unwrap()
        .contains("synthetic private answer")
    );
    assert!(receipt.model_result.is_none());

    let pending = check(uuid::Uuid::new_v4().to_string());
    let pending_id = pending.request_id.clone();
    let broker = service.input_broker.clone();
    let (started, wait_started) = tokio::sync::oneshot::channel();
    let (finish, wait_finish) = tokio::sync::oneshot::channel();
    let answer = tokio::spawn(async move {
      broker
        .submit_interaction(&target, pending_id, fingerprint, async move {
          started.send(()).unwrap();
          wait_finish.await.unwrap();
          Ok(input::Admission::Accepted)
        })
        .await
    });
    wait_started.await.unwrap();
    let receipt = service.lookup_session_interaction_receipt(pending).unwrap();
    assert_eq!(receipt.status, InputDeliveryStatus::Pending);
    assert_eq!(receipt.message, "The original response is pending.");
    assert!(receipt.model_result.is_none());
    finish.send(()).unwrap();
    assert_eq!(answer.await.unwrap().status, InputDeliveryStatus::Accepted);
    assert!(service.list_rpc_runtimes().await.unwrap().runtimes.is_empty());
  }

  #[tokio::test]
  async fn unsupported_and_forged_targets_are_unavailable_without_delivery() {
    let root = tempfile::tempdir().unwrap();
    let service = ViewerService::native(root.path().join("index.sqlite")).unwrap();
    let status = service
      .get_session_input_status(SessionInputStatusRequest {
        session_key: "forged-key".into(),
      })
      .await
      .unwrap();
    assert!(!status.available);
    let result = service
      .submit_session_input(SubmitSessionInputRequest {
        delivery: None,
        model_selection: None,
        session_key: "forged-key".into(),
        request_id: uuid::Uuid::new_v4().to_string(),
        text: "hello".into(),
        image_ids: Vec::new(),
        hidden_tools: Default::default(),
      })
      .await
      .unwrap();
    assert_eq!(result.status, InputDeliveryStatus::NotSent);
  }
}

fn input_status_response(
  status: Result<input::InputCapability, input::DeliveryError>,
  resume_required: bool,
  image_staging_supported: bool,
) -> SessionInputStatus {
  let (available, message, images_available) = match status {
    Ok(capability) => (true, capability.message, capability.images_available),
    Err(error) => (false, error.message, false),
  };
  SessionInputStatus {
    available,
    message,
    max_length: MAX_INPUT_LENGTH,
    delivery_modes: None,
    per_input_tool_visibility: false,
    resume_required: available && resume_required,
    images_available,
    images_stageable: available && image_staging_supported,
    max_images: crate::images::MAX_IMAGES,
    max_image_bytes: crate::images::MAX_IMAGE_BYTES,
    max_total_image_bytes: crate::images::MAX_TOTAL_IMAGE_BYTES,
    image_mime_types: crate::images::IMAGE_MIME_TYPES
      .iter()
      .map(|mime| (*mime).into())
      .collect(),
  }
}
