use super::*;
use crate::models::{ListSessionModelsResponse, ModelInputMode, SessionModelState, SessionModelStatus};
use crate::rpc_runtime::RpcSessionBinding;
use tokn_interaction_core::{
  Command, ErrorKind, ImageInput, InputDisposition, InteractionError, MessageInput, ModelIdentity, Operation,
  PendingInteraction, Reply, runtime::SessionInputActivation,
};

impl SessionSupervisor {
  pub(super) async fn rpc_input_status(
    &self,
    target: &VerifiedSession,
    inspect_images: bool,
  ) -> Result<input::InputCapability, DeliveryError> {
    let provider = target.provider().map_err(DeliveryError::not_sent)?;
    if self.runtimes.binding_needs_recovery(&target.session_key) {
      return Err(DeliveryError::not_sent(
        "RPC event loss paused input. Attach all suspended sessions where supported, or close the runtime.",
      ));
    }
    if let Some(binding) = self.runtimes.binding(&target.session_key) {
      let snapshot = self
        .runtimes
        .binding_snapshot(&target.session_key)
        .ok_or_else(|| DeliveryError::not_sent("RPC runtime disconnected; reconnect it before sending"))?;
      if !snapshot.connected || snapshot.recovery_required || snapshot.reattach_required {
        return Err(DeliveryError::not_sent(
          "RPC state requires recovery; reconnect the runtime before sending",
        ));
      }
      if !binding.capabilities.supports(Operation::Message) {
        return Err(DeliveryError::not_sent("This runtime does not support message input"));
      }
      let images_available = if matches!(target.input.provider, ViewerProvider::Qoder | ViewerProvider::Grok) {
        binding.capabilities.image_input
      } else if inspect_images
        && matches!(
          target.input.provider,
          ViewerProvider::Codex | ViewerProvider::OpenCode | ViewerProvider::ZCode
        )
      {
        self.rpc_models(target, true).await.ok().is_some_and(|catalog| {
          catalog.status.state.model.as_ref().is_some_and(|current| {
            catalog.models.iter().any(|choice| {
              choice.supports_images
                && choice.model.model_id == current.model_id
                && choice.model.model_provider == current.model_provider
            })
          })
        })
      } else {
        false
      };
      return Ok(input::InputCapability {
        message: if provider == Provider::Qoder {
          "Connected through Qoder ACP. Send submits a prompt; Qoder controls how it is scheduled."
        } else if provider == Provider::Grok && binding.capabilities.supports(Operation::Queue) {
          "Connected through Grok Build ACP. Queue adds input during a running turn, using Grok's follow-up settings."
        } else if provider == Provider::Grok {
          "Connected through Grok Build ACP. Send submits a prompt to the bound session."
        } else if provider == Provider::ZCode {
          "Connected through ZCode. Send starts idle sessions or guides active work; guidance may become a follow-up. Queue waits for the current turn."
        } else {
          "Connected through agent RPC. Send starts or steers this session."
        }
        .into(),
        images_available,
      });
    }
    self
      .resolve_session_resume(target)
      .await
      .map_err(|error| DeliveryError::not_sent(error.message))?;
    Ok(input::InputCapability {
      message: "Send will connect the configured RPC runtime and resume this session.".into(),
      images_available: matches!(
        target.input.provider,
        ViewerProvider::Codex | ViewerProvider::Qoder | ViewerProvider::Grok
      ),
    })
  }

  pub(super) async fn submit_rpc(
    &self,
    target: &VerifiedSession,
    request: SubmitSessionInputRequest,
    images: Vec<ResolvedImage>,
  ) -> Result<Admission, DeliveryError> {
    // Model intent is never simulated by a racing metadata/read/set sequence.
    // Pi's exclusive driver retains its existing admission workflow separately.
    if request.model_selection.is_some() && target.input.provider != ViewerProvider::ZCode {
      return Err(DeliveryError::not_sent(
        "This RPC runtime cannot atomically apply a draft model on Send",
      ));
    }
    if let Some(selection) = &request.model_selection {
      if selection.model_input_mode != Some(ModelInputMode::PerInput) {
        return Err(DeliveryError::not_sent(
          "Update the Viewer to select a model for each ZCode input, then choose the model again.",
        ));
      }
      let current = self.runtimes.binding(&target.session_key).ok_or_else(|| {
        DeliveryError::not_sent("The model runtime disconnected. Reconnect and choose the model again.")
      })?;
      if selection.runtime_generation.as_deref() != Some(current.target.instance_id.as_str()) {
        return Err(DeliveryError::not_sent(
          "The model runtime changed. Refresh the model picker and choose again.",
        ));
      }
    }
    let provider = target.provider().map_err(DeliveryError::not_sent)?;
    let binding = {
      // Order saved configuration edits with cold ZCode activation. Explicit
      // attach already holds this gate, and input delivery can wait without it.
      let _configuration_gate = if provider == Provider::ZCode {
        Some(self.gate(target).await)
      } else {
        None
      };
      if provider == Provider::Codex
        && self.runtimes.binding(&target.session_key).is_none()
        && images.is_empty()
        && request.model_selection.is_none()
        && request.hidden_tools.is_empty()
      {
        let (plan, descriptor) = self.resolve_session_resume(target).await.map_err(delivery_error)?;
        match self
          .runtimes
          .activate_for_input(
            &request.request_id,
            &target.session_key,
            plan,
            descriptor,
            request.text.clone(),
          )
          .await
          .map_err(delivery_error)?
        {
          SessionInputActivation::Bound(binding) => binding.into(),
          SessionInputActivation::Queued(receipt) => {
            receipt.map_err(delivery_error)?;
            return Ok(Admission::Queued);
          }
        }
      } else {
        self
          .ensure_rpc_binding(target, &request.request_id)
          .await
          .map_err(|error| DeliveryError::not_sent(error.message))?
      }
    };
    if !request.hidden_tools.is_empty() && !binding.capabilities.per_input_tool_visibility {
      return Err(DeliveryError::not_sent(input::UNVERIFIED_TOOL_VISIBILITY));
    }
    let model = if let Some(selection) = &request.model_selection {
      if !binding.capabilities.per_input_model {
        return Err(DeliveryError::not_sent(
          "This RPC runtime cannot bind model intent to each input",
        ));
      }
      let catalog = self.rpc_models(target, true).await.map_err(DeliveryError::not_sent)?;
      Some(selected_rpc_model(
        selection,
        &binding.target.instance_id,
        &catalog.status.state,
        &catalog.models,
      )?)
    } else {
      None
    };
    self
      .dispatch_rpc_message(&binding, request, images, model, provider)
      .await
  }

  /// Capture the exact active attachment before the broker reserves native
  /// queue admission. Queue never connects or reattaches a session on demand.
  pub(crate) fn grok_queue_binding(&self, target: &VerifiedSession) -> Result<RpcSessionBinding, DeliveryError> {
    if target.input.provider != ViewerProvider::Grok {
      return Err(DeliveryError::not_sent("This session does not use Grok"));
    }
    let binding = self
      .runtimes
      .binding(&target.session_key)
      .filter(|binding| binding.target.session_id.as_deref() == Some(target.input.session_id.as_str()))
      .ok_or_else(|| DeliveryError::not_sent("Connect this Grok session before queuing input"))?;
    let healthy = self
      .runtimes
      .binding_snapshot(&target.session_key)
      .is_some_and(|snapshot| {
        snapshot.descriptor.provider == Provider::Grok
          && snapshot.descriptor.runtime_id == binding.target.runtime_id
          && snapshot.descriptor.instance_id == binding.target.instance_id
          && snapshot.connected
          && !snapshot.recovery_required
          && !snapshot.reattach_required
      });
    if !healthy {
      return Err(DeliveryError::not_sent(
        "Reconnect this Grok session before queuing input",
      ));
    }
    if !binding.capabilities.supports(Operation::Queue) {
      return Err(DeliveryError::not_sent(
        "This Grok runtime does not support native queuing",
      ));
    }
    Ok(binding)
  }

  pub(crate) async fn submit_grok_queue(
    &self,
    binding: RpcSessionBinding,
    request: SubmitSessionInputRequest,
    images: Vec<ResolvedImage>,
  ) -> Result<Admission, DeliveryError> {
    if request.model_selection.is_some() {
      return Err(DeliveryError::not_sent(
        "Grok cannot atomically apply a model override to queued input",
      ));
    }
    // execute_binding rechecks this captured attachment and rejects a change
    // in the runtime instance instead of activating any replacement.
    self
      .dispatch_rpc_message(&binding, request, images, None, Provider::Grok)
      .await
  }

  async fn dispatch_rpc_message(
    &self,
    binding: &RpcSessionBinding,
    request: SubmitSessionInputRequest,
    images: Vec<ResolvedImage>,
    model: Option<ModelIdentity>,
    provider: Provider,
  ) -> Result<Admission, DeliveryError> {
    if matches!(provider, Provider::Qoder | Provider::Grok) && !images.is_empty() && !binding.capabilities.image_input {
      return Err(DeliveryError::not_sent(
        "This ACP runtime did not advertise image input",
      ));
    }
    use base64::Engine;
    let images = images
      .into_iter()
      .map(|image| ImageInput {
        mime_type: image.mime_type,
        data: base64::engine::general_purpose::STANDARD.encode(image.bytes.as_slice()),
      })
      .collect();
    let reply = self
      .runtimes
      .execute_binding(
        binding,
        request.request_id,
        Command::Message {
          input: MessageInput {
            text: request.text,
            images,
            model,
            hidden_tools: request.hidden_tools,
            ..Default::default()
          },
          delivery: request.delivery.unwrap_or_else(|| rpc_message_delivery(provider)),
        },
      )
      .await
      .map_err(delivery_error)?;
    admission(reply)
  }

  /// Bind the existing exact native session without admitting any input.
  pub(crate) async fn ensure_rpc_binding(
    &self,
    target: &VerifiedSession,
    request_id: &str,
  ) -> Result<crate::rpc_runtime::RpcSessionBinding, InteractionError> {
    let provider = target.provider().map_err(InteractionError::unsupported)?;
    let result = if self.runtimes.binding(&target.session_key).is_some() {
      self
        .runtimes
        .ensure_session(
          request_id,
          &target.session_key,
          provider,
          &target.input.session_id,
          &target.cwd,
        )
        .await
    } else {
      let (plan, descriptor) = self.resolve_session_resume(target).await?;
      self
        .runtimes
        .ensure_verified_session(request_id, &target.session_key, plan, descriptor)
        .await
    };
    result.map_err(InteractionError::uncertain)
  }

  /// Query only an existing binding. Model inspection never resumes a thread.
  pub(crate) async fn rpc_models(
    &self,
    target: &VerifiedSession,
    catalog: bool,
  ) -> Result<ListSessionModelsResponse, String> {
    let Some(binding) = self.runtimes.binding(&target.session_key) else {
      return Ok(ListSessionModelsResponse {
        status: SessionModelStatus::unavailable("Send a message to connect this session's RPC runtime"),
        models: Vec::new(),
      });
    };
    let state = match self
      .runtimes
      .execute_binding(&binding, uuid::Uuid::new_v4().to_string(), Command::State)
      .await
    {
      Ok(Reply::State(state)) => state,
      Ok(_) => return Err("RPC runtime returned an unexpected model state".into()),
      Err(error) => return Err(error.message),
    };
    let models = if catalog && binding.capabilities.supports(Operation::Models) {
      match self
        .runtimes
        .execute_binding(&binding, uuid::Uuid::new_v4().to_string(), Command::Models)
        .await
      {
        Ok(Reply::Models(models)) => models,
        Ok(_) => return Err("RPC runtime returned an unexpected model catalog".into()),
        Err(error) => return Err(error.message),
      }
    } else {
      Vec::new()
    };
    let supports_model_input = binding.capabilities.atomic_model_on_send || binding.capabilities.per_input_model;
    Ok(ListSessionModelsResponse {
      status: SessionModelStatus {
        state: SessionModelState::live(state.model, &binding.target.instance_id),
        can_select: supports_model_input,
        can_list: binding.capabilities.supports(Operation::Models),
        reason: (!supports_model_input).then(|| {
          "This RPC runtime exposes its model catalog but cannot atomically apply a draft model on Send".into()
        }),
        runtime_generation: Some(binding.target.instance_id),
        updates_default: false,
        supports_model_input,
        model_input_mode: binding.capabilities.per_input_model.then_some(ModelInputMode::PerInput),
      },
      models,
    })
  }

  pub(crate) async fn pending_rpc(&self, target: &VerifiedSession) -> Result<Vec<PendingInteraction>, String> {
    let binding = self
      .runtimes
      .binding(&target.session_key)
      .ok_or("No connected RPC session owns this request")?;
    let reply = self
      .runtimes
      .execute_binding(&binding, uuid::Uuid::new_v4().to_string(), Command::PendingInteractions)
      .await;
    match reply {
      Ok(Reply::Interactions(interactions)) => Ok(interactions),
      Ok(_) => Err("RPC runtime returned unexpected pending input".into()),
      Err(error) => {
        if error.kind != ErrorKind::Unavailable {
          return Err(error.message);
        }
        let Some(snapshot) = self.runtimes.binding_snapshot(&target.session_key).filter(|snapshot| {
          snapshot.connected
            && !snapshot.recovery_required
            && !snapshot.reattach_required
            && snapshot.descriptor.instance_id == binding.target.instance_id
        }) else {
          return Err(error.message);
        };
        // Reconciliation may publish a newer resolution before its read reply
        // arrives. The core rejects that older baseline; its validated event
        // cache retains the current requests. Responses still recheck native
        // pending state and cannot be authorized by a stale display entry.
        Ok(
          snapshot
            .pending_interactions
            .into_iter()
            .filter(|pending| pending.session_id.as_deref() == Some(target.input.session_id.as_str()))
            .collect(),
        )
      }
    }
  }

  pub(crate) async fn respond_rpc(
    &self,
    target: &VerifiedSession,
    request_id: String,
    interaction_id: String,
    response: tokn_interaction_core::InteractionResponse,
  ) -> Result<Admission, DeliveryError> {
    if self.transport(target).await.map_err(DeliveryError::not_sent)? != SessionTransport::Rpc {
      return Err(DeliveryError::not_sent("This session's control transport changed"));
    }
    let binding = self
      .runtimes
      .binding(&target.session_key)
      .ok_or_else(|| DeliveryError::not_sent("The live request no longer has an RPC owner"))?;
    self
      .respond_rpc_binding(
        target,
        &binding,
        request_id,
        Command::Respond {
          interaction_id,
          response,
        },
      )
      .await
  }

  pub(crate) async fn respond_rpc_binding(
    &self,
    target: &VerifiedSession,
    binding: &crate::rpc_runtime::RpcSessionBinding,
    request_id: String,
    command: Command,
  ) -> Result<Admission, DeliveryError> {
    if self.transport(target).await.map_err(DeliveryError::not_sent)? != SessionTransport::Rpc {
      return Err(DeliveryError::not_sent("This session's control transport changed"));
    }
    match self
      .runtimes
      .execute_binding(binding, request_id, command)
      .await
      .map_err(delivery_error)?
    {
      Reply::Acknowledged => Ok(Admission::Accepted),
      Reply::Pending => Err(DeliveryError::uncertain(
        "The answer is still awaiting RPC confirmation",
      )),
      _ => Err(DeliveryError::uncertain(
        "RPC returned an unexpected answer acknowledgement",
      )),
    }
  }

  pub(crate) async fn cancel(&self, target: &VerifiedSession, request_id: String) -> Result<Admission, DeliveryError> {
    if self.managed.input_status(&target.session_key).is_some() {
      self
        .managed
        .stop(crate::workspace::ManagedSessionRequest {
          request_id: None,
          session_key: Some(target.session_key.clone()),
        })
        .await
        .map_err(DeliveryError::uncertain)?;
      return Ok(Admission::Accepted);
    }
    if self.transport(target).await.map_err(DeliveryError::not_sent)? != SessionTransport::Rpc {
      return Err(DeliveryError::not_sent("Stop this turn in Codex Desktop"));
    }
    let binding = self
      .runtimes
      .binding(&target.session_key)
      .ok_or_else(|| DeliveryError::not_sent("This session has no connected RPC runtime"))?;
    match self
      .runtimes
      .execute_binding(&binding, request_id, Command::CancelTurn)
      .await
      .map_err(delivery_error)?
    {
      Reply::Acknowledged => Ok(Admission::Accepted),
      _ => Err(DeliveryError::uncertain("Cancellation is awaiting native confirmation")),
    }
  }
}

pub(super) fn selected_rpc_model(
  selection: &crate::models::MessageModelSelection,
  instance: &str,
  state: &SessionModelState,
  models: &[crate::models::ModelChoice],
) -> Result<crate::models::ModelIdentity, DeliveryError> {
  if selection.model_input_mode != Some(ModelInputMode::PerInput) {
    return Err(DeliveryError::not_sent(
      "Update the Viewer to select a model for each ZCode input, then choose the model again.",
    ));
  }
  tokn_interaction_core::managed_sessions::validate_message_selection(selection).map_err(DeliveryError::not_sent)?;
  if selection.runtime_generation.as_deref() != Some(instance) || selection.expected_revision != state.revision {
    return Err(DeliveryError::not_sent(
      "The session model or runtime changed. Refresh the model picker and choose again.",
    ));
  }
  models
    .iter()
    .find(|choice| {
      choice.model.model_provider == selection.model_provider && choice.model.model_id == selection.model_id
    })
    .map(|choice| choice.model.clone())
    .ok_or_else(|| DeliveryError::not_sent("The selected model is no longer available. Choose a model again."))
}

pub(super) fn delivery_error(error: InteractionError) -> DeliveryError {
  if error.kind == ErrorKind::Uncertain {
    DeliveryError::uncertain(error.message)
  } else {
    DeliveryError::not_sent(error.message)
  }
}

fn admission(reply: Reply) -> Result<Admission, DeliveryError> {
  match reply {
    Reply::Admission(receipt) => Ok(match receipt.disposition {
      InputDisposition::Started => Admission::Started,
      InputDisposition::Steered => Admission::Steered,
      InputDisposition::Queued => Admission::Queued,
      InputDisposition::Accepted => Admission::Accepted,
    }),
    Reply::Pending => Err(DeliveryError::uncertain(
      "Message admission is still pending; check the conversation before retrying",
    )),
    _ => Err(DeliveryError::uncertain(
      "RPC runtime returned an unexpected message acknowledgement",
    )),
  }
}
