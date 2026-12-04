use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use std::time::Duration;

const MAX_SESSIONS: usize = 128;
const MAX_PROMPTS: usize = 24;
const MAX_SESSION_PROMPTS: usize = 8;
const TURN_TIMEOUT: Duration = Duration::from_secs(60 * 60);
const QUEUE_ADMISSION_TIMEOUT: Duration = Duration::from_secs(20);

impl Inner {
  pub(super) fn observe_model_update(&self, id: &str, update: &Value) -> Result<(), InteractionError> {
    if update["sessionUpdate"] != "config_option_update" {
      return Ok(());
    }
    let options: Vec<acp::SessionConfigOption> = decode(update["configOptions"].clone(), false)?;
    let Some(catalog) = models::from_config(Some(&options), None)? else {
      return Ok(());
    };
    if let Some(session) = self.sessions.lock().unwrap().get_mut(id) {
      apply_catalog(session, catalog);
    }
    self.publish_state(id);
    Ok(())
  }

  pub(super) async fn bind(
    &self,
    native_id: Option<&str>,
    model: Option<ModelIdentity>,
    initial_mcp: Option<&[McpServer]>,
    subagents: Option<&[GrokSubagent]>,
  ) -> Result<CreatedSession, InteractionError> {
    let baseline = initial_mcp.map(mcp::McpBaseline::new).transpose()?;
    let package = subagents.map(plugins::SessionPackage::prepare).transpose()?.flatten();
    let plugin_fingerprint = package.as_ref().map(plugins::SessionPackage::fingerprint);
    let _binding = self.binding.lock().await;
    if !self.transport.is_live() {
      return Err(InteractionError::unavailable("Grok runtime is disconnected"));
    }
    if let Some(id) = native_id {
      let sessions = self.sessions.lock().unwrap();
      if let Some(session) = sessions.get(id) {
        if let Some(expected) = &baseline
          && !session
            .initial_mcp
            .as_ref()
            .is_some_and(|actual| actual.fingerprint == expected.fingerprint)
        {
          return Err(InteractionError::new(
            ErrorKind::Conflict,
            "The resident Grok session was bound with different initial MCP settings",
          ));
        }
        if subagents.is_some() && session.plugin_fingerprint != plugin_fingerprint {
          return Err(InteractionError::new(
            ErrorKind::Conflict,
            "The resident Grok session was bound with different private subagent definitions",
          ));
        }
        return Ok(CreatedSession {
          target: self.target(id),
          working_directory: self.directory.clone(),
        });
      }
    }
    if self.sessions.lock().unwrap().len() >= MAX_SESSIONS {
      return Err(InteractionError::unavailable("Grok resident session limit reached"));
    }
    let method = if native_id.is_none() {
      "session/new"
    } else {
      let native = self.native.lock().unwrap();
      if native.session_capabilities.resume.is_some() {
        "session/resume"
      } else {
        return Err(InteractionError::unsupported(
          "Grok did not negotiate safe session resume; load may restore code",
        ));
      }
    };
    if initial_mcp.is_some_and(|servers| !servers.is_empty()) {
      self.check_extension_operation(Operation::ListMcpServers)?;
    }
    if package.is_some() && !self.session_plugins_supported.load(Ordering::Acquire) {
      return Err(InteractionError::unsupported(
        "This Grok runtime did not negotiate verified session plugin support",
      ));
    }
    let wire_servers = self.wire_mcp_servers(initial_mcp.unwrap_or_default())?;
    let plugin_dir = package
      .as_ref()
      .map(|package| self.packages.lock().unwrap().install(&self.directory, package))
      .transpose()?;
    let params = grok_acp::SessionParams {
      cwd: &self.directory,
      mcp_servers: &wire_servers,
      session_id: native_id,
      // Grok otherwise inherits the configured always-approve and auto modes.
      options: grok_acp::SessionOptions {
        yolo_mode: false,
        auto_mode: false,
        plugin_dirs: plugin_dir.as_slice(),
      },
    };
    let value = self.transport.call(method, json!(params), true).await?;
    let result: acp::SessionResult = decode(value.clone(), true)?;
    let id = match native_id {
      Some(id) if result.session_id.as_ref().is_none_or(|actual| actual == id) => id.to_owned(),
      None => result
        .session_id
        .clone()
        .ok_or_else(|| InteractionError::uncertain("Grok created a session without confirming its identity"))?,
      _ => {
        return Err(InteractionError::uncertain("Grok resumed a different session identity"));
      }
    };
    validate_id(&id).map_err(|_| InteractionError::uncertain("Grok returned an invalid session identity"))?;
    if native_id.is_none() && self.sessions.lock().unwrap().contains_key(&id) {
      return Err(InteractionError::uncertain(
        "Grok returned an already bound session identity for a new session",
      ));
    }
    let metadata = grok_acp::ResponseMetadata::from_response(&value);
    grok::verify_session(metadata, &id, &self.directory)?;
    if let Some((package, path)) = package.as_ref().zip(plugin_dir.as_deref()) {
      self.verify_session_package(&id, path, package).await?;
    }
    let catalog = models::from_config(result.config_options.as_deref(), None)
      .map_err(|_| {
        InteractionError::uncertain("Grok created or resumed a session but returned an invalid model catalog")
      })?
      .unwrap_or_default();
    let mut session = make_session(&id, catalog, baseline);
    session.plugin_fingerprint = plugin_fingerprint;
    if self.descriptor.lock().unwrap().capabilities.supports(Operation::Queue) {
      let running = metadata
        .running_prompt_id
        .and_then(Value::as_str)
        .filter(|id| validate_id(id).is_ok())
        .map(str::to_owned);
      if running.is_some() {
        session.state.status = ExecutionState::Running;
      } else if metadata.running_prompt_id.is_some_and(|id| !id.is_null()) {
        session.state.status = ExecutionState::Unknown;
      }
      session.queue = Some(queue::NativeQueue { running });
      if native_id.is_some() {
        session.state.pending_inputs = None;
      }
    } else if metadata.running_prompt_id.is_some_and(|id| !id.is_null()) {
      session.state.status = ExecutionState::Unknown;
    }
    if let Some(model) = model {
      if model.model_provider.is_some()
        || !session
          .models
          .iter()
          .any(|choice| choice.model.model_id == model.model_id)
      {
        return Err(InteractionError::uncertain(
          "Grok created a session but the requested model is not available",
        ));
      }
      match &session.model_route {
        models::Route::Config { config_id } => {
          let value = self
            .transport
            .call(
              "session/set_config_option",
              json!({"sessionId":id,"configId":config_id,"value":model.model_id}),
              true,
            )
            .await
            .map_err(|_| {
              InteractionError::uncertain("Grok created a session but did not confirm its requested model")
            })?;
          let result: acp::SetSessionConfigOptionResult = decode(value, true)?;
          let catalog = models::from_config(Some(&result.config_options), Some(config_id))
            .map_err(|_| InteractionError::uncertain("Grok returned an invalid model selection state"))?
            .filter(|catalog| {
              catalog
                .current
                .as_ref()
                .is_some_and(|current| current.model_id == model.model_id)
            })
            .ok_or_else(|| InteractionError::uncertain("Grok did not confirm its requested model identity"))?;
          apply_catalog(&mut session, catalog);
        }
        models::Route::Unavailable => {
          return Err(InteractionError::uncertain(
            "Grok created a session but model selection is unavailable",
          ));
        }
      }
    }
    self.sessions.lock().unwrap().insert(id.clone(), session);
    self.publish_state(&id);
    Ok(CreatedSession {
      target: self.target(&id),
      working_directory: self.directory.clone(),
    })
  }

  pub(super) async fn message(
    self: &Arc<Self>,
    id: &str,
    input: MessageInput,
    delivery: DeliveryMode,
    request_id: String,
  ) -> Result<Reply, InteractionError> {
    if !matches!(delivery, DeliveryMode::Prompt | DeliveryMode::Queue) {
      return Err(InteractionError::unsupported(
        "Grok ACP supports ordinary prompts and native queue delivery on verified versions",
      ));
    }
    if delivery == DeliveryMode::Queue {
      self.check_extension_operation(Operation::Queue)?;
    }
    if input.model.is_some() || input.expected_revision.is_some() {
      return Err(InteractionError::unsupported(
        "Grok ACP cannot atomically apply model intent or a revision fence on a prompt",
      ));
    }
    let prompt = prompt_content(input, self.descriptor.lock().unwrap().capabilities.image_input)?;
    let pending = self
      .sessions
      .lock()
      .unwrap()
      .get(id)
      .and_then(|session| session.initial_mcp.as_ref())
      .map(|baseline| baseline.pending.clone())
      .unwrap_or_default();
    let readiness = self.wait_for_initial_mcp(id, &pending).await;
    let dispatch = self.dispatch.clone().lock_owned().await;
    let (admission, mut receiver) = watch::channel(None);
    let token = request_id;
    let native_id = (delivery == DeliveryMode::Queue).then(|| token.clone());
    let native_queue = {
      let mut sessions = self.sessions.lock().unwrap();
      if sessions.values().map(|session| session.prompts.len()).sum::<usize>() >= MAX_PROMPTS {
        return Err(InteractionError::unavailable(
          "Grok runtime has too many pending prompts",
        ));
      }
      let session = sessions.get_mut(id).expect("validated bound session");
      if delivery == DeliveryMode::Prompt
        && (!session.prompts.is_empty() || session.state.status != ExecutionState::Idle)
      {
        return Err(InteractionError::new(
          ErrorKind::Conflict,
          "Grok session is busy or its prior prompt outcome is unknown",
        ));
      }
      // A reserved SDK input may not have reached Grok yet. Follow only a
      // native running identity so this queue request cannot overtake it.
      if delivery == DeliveryMode::Queue
        && session
          .queue
          .as_ref()
          .and_then(|queue| queue.running.as_ref())
          .is_none()
      {
        return Err(InteractionError::new(
          ErrorKind::Conflict,
          "Grok must report an active turn before queuing a follow-up; send a normal prompt while idle",
        ));
      }
      if session.prompts.len() >= MAX_SESSION_PROMPTS || session.prompts.contains_key(&token) {
        return Err(InteractionError::new(
          ErrorKind::Conflict,
          "Grok session has too many pending prompts or already tracks this prompt",
        ));
      }
      if let Some(baseline) = &mut session.initial_mcp {
        if !baseline.pending.is_empty() {
          // An explicitly accepted live replacement may have superseded
          // this check while the original endpoints were initializing.
          readiness?;
        }
        baseline.pending.clear();
      }
      session.prompts.insert(
        token.clone(),
        Prompt {
          delivery,
          observed: false,
          admission,
        },
      );
      if session.state.status != ExecutionState::Stopping {
        session.state.status = ExecutionState::Running;
      }
      session.queue.is_some()
    };
    self.publish_state(id);
    let inner = self.clone();
    let id = id.to_owned();
    tokio::spawn(async move {
      let mut params = json!({"sessionId":id,"prompt":prompt});
      if native_queue {
        params["_meta"] = json!({"promptId":token});
      }
      // The native request spans both time spent waiting and the eventual
      // turn. Keep its bounded tracking slot until the provider responds or
      // disconnects. The separate queue admission wait below still expires.
      let deadline = if delivery == DeliveryMode::Queue {
        Duration::MAX
      } else {
        TURN_TIMEOUT
      };
      let result = inner
        .transport
        .call_with_dispatch("session/prompt", params, true, deadline, Some(dispatch))
        .await;
      inner.finish_prompt(&id, &token, result);
    });
    let admission = async {
      loop {
        if let Some(result) = receiver.borrow_and_update().clone() {
          return result;
        }
        receiver
          .changed()
          .await
          .map_err(|_| InteractionError::uncertain("Grok prompt result became unavailable"))?;
      }
    };
    let disposition = if delivery == DeliveryMode::Queue {
      tokio::time::timeout(QUEUE_ADMISSION_TIMEOUT, admission)
        .await
        .map_err(|_| InteractionError::uncertain("Grok did not confirm queue admission"))??
    } else {
      admission.await?
    };
    Ok(Reply::Admission(InputReceipt {
      disposition,
      model: None,
      model_ignored: false,
      native_id,
    }))
  }

  fn finish_prompt(&self, id: &str, token: &str, result: Result<Value, InteractionError>) {
    let mut metadata = None;
    let result = result.and_then(|value| {
      metadata = value
        .get("_meta")
        .cloned()
        .and_then(|metadata| serde_json::from_value::<grok_acp::PromptCompletionMetadata>(metadata).ok());
      let result: acp::PromptResult = decode(value, true)?;
      if matches!(
        result.stop_reason.as_str(),
        "end_turn" | "max_tokens" | "max_turn_requests" | "refusal" | "cancelled"
      ) {
        Ok(result)
      } else {
        Err(InteractionError::uncertain(
          "Grok returned an unknown prompt termination reason",
        ))
      }
    });
    let mut sessions = self.sessions.lock().unwrap();
    let Some(session) = sessions.get_mut(id) else {
      return;
    };
    let Some(prompt) = session.prompts.remove(token) else {
      return;
    };
    let removed = metadata.as_ref().is_some_and(|metadata| {
      metadata.session_id == id
        && metadata.prompt_id == token
        && metadata.completion_kind.as_deref() == Some(grok_acp::REMOVED_FROM_QUEUE)
    });
    let admission = match &result {
      Ok(result) if prompt.delivery == DeliveryMode::Queue => {
        queue::terminal_admission(id, token, result, metadata.as_ref())
      }
      Ok(_) => Ok(InputDisposition::Accepted),
      Err(error) => Err(error.clone()),
    };
    prompt.admit(admission);
    // A late terminal for A must not mark a newer B idle. Retain Running
    // through an empty handoff snapshot while a local prompt awaits delivery
    // or completion.
    if session.queue.is_none()
      || (!prompt.observed
        && session.prompts.is_empty()
        && session.queue.as_ref().is_some_and(|queue| queue.running.is_none())
        && session.state.pending_inputs.is_none_or(|count| count == 0))
    {
      session.state.status = match &result {
        Ok(_) if prompt.delivery == DeliveryMode::Prompt || removed => ExecutionState::Idle,
        Ok(_) => ExecutionState::Unknown,
        Err(error)
          if matches!(
            error.kind,
            ErrorKind::InvalidRequest | ErrorKind::Rejected | ErrorKind::Unsupported
          ) =>
        {
          ExecutionState::Idle
        }
        Err(_) => ExecutionState::Unknown,
      };
    } else {
      session.project_queue_status(session.state.status == ExecutionState::Stopping);
    }
    drop(sessions);
    self.retire_permissions(id, token, None);
    // Grok reports merged queue followers as removed too, even when their
    // text runs in another turn. They have no separate output to finalize.
    if !removed {
      self.publish(
        Some(id.into()),
        RuntimeEventKind::Native(match result {
          Ok(result) => json!({"type":"grok.prompt_result","prompt_id":token,"stop_reason":result.stop_reason}),
          Err(error) => json!({"type":"grok.prompt_result","prompt_id":token,"error_kind":error.kind}),
        }),
      );
    }
    self.publish_state(id);
  }

  pub(super) async fn cancel(&self, id: &str) -> Result<Reply, InteractionError> {
    let _dispatch = self.dispatch.lock().await;
    let token = {
      let mut sessions = self.sessions.lock().unwrap();
      let session = sessions.get_mut(id).expect("validated bound session");
      let token = session.active_managed_prompt().map(str::to_owned);
      if token.is_some() {
        session.state.status = ExecutionState::Stopping;
      }
      token
    };
    let Some(token) = token else {
      return Err(InteractionError::new(
        ErrorKind::Conflict,
        "Grok has no active managed prompt to cancel",
      ));
    };
    self.publish_state(id);
    let sent = self
      .transport
      .send(
        json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":id}}),
        true,
      )
      .await;
    if let Err(error) = sent {
      {
        let mut sessions = self.sessions.lock().unwrap();
        if let Some(session) = sessions.get_mut(id) {
          if session.active_managed_prompt() == Some(token.as_str()) {
            session.state.status = if error.kind == ErrorKind::Uncertain {
              ExecutionState::Unknown
            } else {
              ExecutionState::Running
            };
          }
        }
      }
      self.publish_state(id);
      return Err(error);
    }
    self.cancel_permissions(id, &token).await.map_err(|_| {
      InteractionError::uncertain(
        "Grok cancellation was dispatched but pending permission cancellation was not confirmed",
      )
    })?;
    Ok(Reply::Acknowledged)
  }
}

fn make_session(id: &str, catalog: models::Catalog, initial_mcp: Option<mcp::McpBaseline>) -> Session {
  Session {
    state: SessionState {
      session_id: Some(id.into()),
      status: ExecutionState::Idle,
      model: catalog.current,
      pending_inputs: Some(0),
      revision: None,
    },
    models: catalog.choices,
    model_route: catalog.route,
    prompts: BTreeMap::new(),
    queue: None,
    initial_mcp,
    plugin_fingerprint: None,
  }
}
fn apply_catalog(session: &mut Session, catalog: models::Catalog) {
  session.state.model = catalog.current;
  session.models = catalog.choices;
  session.model_route = catalog.route;
}

fn prompt_content(input: MessageInput, images_supported: bool) -> Result<Vec<acp::PromptContent>, InteractionError> {
  if input.text.chars().count() > 16 * 1024 || (input.text.trim().is_empty() && input.images.is_empty()) {
    return Err(InteractionError::invalid(
      "Grok prompt must contain text or images within the text limit",
    ));
  }
  if input.images.len() > 4 {
    return Err(InteractionError::invalid("Grok prompt supports at most four images"));
  }
  if !input.images.is_empty() && !images_supported {
    return Err(InteractionError::unsupported(
      "Grok did not negotiate image prompt support",
    ));
  }
  let mut content = Vec::new();
  if !input.text.is_empty() {
    content.push(acp::PromptContent::Text { text: input.text });
  }
  let mut total = 0;
  for image in input.images {
    if !matches!(
      image.mime_type.as_str(),
      "image/png" | "image/jpeg" | "image/webp" | "image/gif"
    ) || image.data.len() > 12 * 1024 * 1024
    {
      return Err(InteractionError::invalid("Invalid Grok image type or size"));
    }
    let decoded = STANDARD
      .decode(&image.data)
      .map_err(|_| InteractionError::invalid("Invalid Grok image base64"))?;
    total += decoded.len();
    if decoded.is_empty() || decoded.len() > 8 * 1024 * 1024 || total > 24 * 1024 * 1024 {
      return Err(InteractionError::invalid(
        "Grok images exceed the per-image or prompt size limit",
      ));
    }
    content.push(acp::PromptContent::Image {
      data: image.data,
      mime_type: image.mime_type,
    });
  }
  Ok(content)
}
