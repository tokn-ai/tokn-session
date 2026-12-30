use super::{
  session::{Locator, checked_input},
  *,
};
use serde::Deserialize;
use tokn_interaction_core::managed_sessions::ManagedSessionDialogResponse;
use tokn_session_service::interaction::{
  RespondSessionInteractionRequest, SessionInteractions, SessionInteractionsRequest,
};
use tokn_session_service::interaction::{SessionQuestionStatusRequest, SubmitSessionQuestionAnswersRequest};

pub use tokn_session_service::interaction::SessionInteraction as NativeInteraction;
pub use tokn_session_service::interaction::{QuestionTarget, SessionQuestionAnswer, SessionQuestionStatus};

/// A request observed from a native session. The SDK retains the private
/// routing fence and the daemon verifies it before accepting an answer.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PendingInteraction {
  pub request: PendingRequest,
  target: InteractionTarget,
}

impl PendingInteraction {
  /// The typed form requested by an MCP server during this native turn.
  pub fn mcp_form(&self) -> Option<&McpForm> {
    match &self.request {
      PendingRequest::Native(request) => request.mcp_form.as_ref(),
      PendingRequest::ManagedDialog(_) => None,
    }
  }

  /// The exact native child that issued this callback, when observed through its parent.
  pub fn child_session_id(&self) -> Option<&str> {
    match &self.target {
      InteractionTarget::Native(target) => target.child_session_id.as_deref(),
      InteractionTarget::ManagedDialog { .. } => None,
    }
  }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum PendingRequest {
  Native(NativeInteraction),
  ManagedDialog(ManagedSessionDialog),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
enum InteractionTarget {
  Native(NativeTarget),
  ManagedDialog { creation_id: Uuid, dialog_id: String },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct NativeTarget {
  session_key: String,
  runtime_id: String,
  instance_id: String,
  interaction_id: String,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  child_session_id: Option<String>,
}

#[derive(Debug)]
pub enum ResponseReceipt {
  Native(InputReceipt),
  ManagedDialog(SessionSnapshot),
}

impl Session {
  /// Inspect the current native questions, permissions and MCP forms, plus managed dialogs.
  /// During creation only interactions already attached to the receipt are visible.
  pub async fn pending_interactions(&self) -> Result<Vec<PendingInteraction>, Error> {
    let snapshot = self.snapshot().await?;
    let mut pending = Vec::new();
    if let Some(snapshot) = &snapshot
      && let Some(dialog) = &snapshot.pending_dialog
    {
      pending.push(PendingInteraction {
        request: PendingRequest::ManagedDialog(dialog.clone()),
        target: InteractionTarget::ManagedDialog {
          creation_id: snapshot.request_id,
          dialog_id: dialog.dialog_id.clone(),
        },
      });
    }
    let session_key = match &self.locator {
      Locator::Key(key) => Some(key.clone()),
      Locator::Request { .. } => snapshot.and_then(|snapshot| snapshot.session_key),
    };
    let Some(session_key) = session_key else {
      return Ok(pending);
    };
    let native: SessionInteractions = self
      .client
      .request(
        "list_sdk_session_interactions",
        SessionInteractionsRequest {
          session_key: session_key.clone(),
        },
      )
      .await?;
    pending.extend(native_interactions(&session_key, native, NativeScope::Session)?);
    Ok(pending)
  }

  /// Read native questions and permissions from direct children on the current live binding.
  /// Answer a selected request through this parent using [`Session::respond`].
  pub async fn pending_child_interactions(&self) -> Result<Vec<PendingInteraction>, Error> {
    let session_key = self.published_session_key().await?;
    let response: Result<SessionInteractions, InteractionError> = self
      .client
      .request(
        "list_sdk_child_interactions",
        SessionInteractionsRequest {
          session_key: session_key.clone(),
        },
      )
      .await?;
    native_interactions(&session_key, response?, NativeScope::Children)
  }

  /// Answer a request explicitly. For a native interaction, retry with the
  /// original request ID and answer. A managed dialog uses its own native
  /// dialog ID and may disappear immediately after it accepts a response.
  pub async fn respond(
    &self,
    pending: &PendingInteraction,
    request_id: Uuid,
    response: InteractionResponse,
  ) -> Result<ResponseReceipt, Error> {
    match &pending.target {
      InteractionTarget::Native(target) => {
        let request = self.native_response_request(target, request_id, response).await?;
        let receipt = self.client.request("respond_sdk_session_interaction", request).await?;
        Ok(ResponseReceipt::Native(checked_input(request_id, receipt)?))
      }
      InteractionTarget::ManagedDialog { creation_id, dialog_id } => {
        self.verify_launch().await?;
        let observed_id = match &self.locator {
          Locator::Request { request_id, .. } => *request_id,
          Locator::Key(_) => self.snapshot().await?.ok_or(Error::SessionNotReady)?.request_id,
        };
        if observed_id != *creation_id {
          return Err(Error::InvalidRequest(
            "This dialog belongs to a different managed session.".into(),
          ));
        }
        let (value, confirmed, cancelled) = match response {
          InteractionResponse::Dialog {
            value,
            confirmed,
            cancelled,
          } => (value, confirmed, cancelled),
          InteractionResponse::Reject => (None, None, true),
          _ => return Err(Error::InvalidRequest("Use a dialog answer for this request.".into())),
        };
        let snapshot = self
          .client
          .request(
            "respond_managed_session_dialog",
            ManagedSessionDialogResponse {
              request_id: creation_id.to_string(),
              dialog_id: dialog_id.clone(),
              value,
              confirmed,
              cancelled,
            },
          )
          .await?;
        self.check_snapshot(&snapshot)?;
        Ok(ResponseReceipt::ManagedDialog(snapshot))
      }
    }
  }

  /// Read the exact retained native reply receipt without submitting an answer.
  /// Keep the original pending interaction, UUID and response for this lookup.
  /// An unknown receipt can mean that admission evidence is unavailable.
  pub async fn interaction_receipt(
    &self,
    pending: &PendingInteraction,
    request_id: Uuid,
    response: &InteractionResponse,
  ) -> Result<InputReceipt, Error> {
    let InteractionTarget::Native(target) = &pending.target else {
      return Err(Error::InvalidRequest(
        "Read the managed session snapshot for dialog state.".into(),
      ));
    };
    let request = self
      .native_response_request(target, request_id, response.clone())
      .await?;
    let receipt = self
      .client
      .request("get_sdk_session_interaction_receipt", request)
      .await?;
    checked_input(request_id, receipt)
  }

  async fn native_response_request(
    &self,
    target: &NativeTarget,
    request_id: Uuid,
    response: InteractionResponse,
  ) -> Result<RespondSessionInteractionRequest, Error> {
    if let InteractionResponse::McpForm { response } = &response {
      response
        .validate_payload()
        .map_err(|error| Error::InvalidRequest(error.message))?;
    }
    let session_key = if target.child_session_id.is_some() {
      self.published_session_key().await?
    } else {
      self.session_key().await?
    };
    if session_key != target.session_key {
      return Err(Error::InvalidRequest(
        "This interaction belongs to a different session.".into(),
      ));
    }
    Ok(RespondSessionInteractionRequest {
      session_key: target.session_key.clone(),
      request_id: request_id.to_string(),
      runtime_id: target.runtime_id.clone(),
      instance_id: target.instance_id.clone(),
      interaction_id: target.interaction_id.clone(),
      child_session_id: target.child_session_id.clone(),
      response,
    })
  }

  /// Inspect a provider's recorded question by its normalized history ID.
  pub async fn recorded_question(&self, question_id: impl Into<String>) -> Result<SessionQuestionStatus, Error> {
    self
      .client
      .request(
        "get_session_question_status",
        SessionQuestionStatusRequest {
          session_key: self.session_key().await?,
          question_request_id: question_id.into(),
        },
      )
      .await
  }

  /// Submit answers to a still-pending recorded question. The host checks the
  /// exact native request and options before forwarding any answer.
  pub async fn answer_recorded_question(
    &self,
    question_id: impl Into<String>,
    observed: &SessionQuestionStatus,
    request_id: Uuid,
    answers: Vec<SessionQuestionAnswer>,
  ) -> Result<InputReceipt, Error> {
    let receipt = self
      .client
      .request(
        "submit_session_question_answers",
        SubmitSessionQuestionAnswersRequest {
          target: observed.target.clone().filter(|_| observed.available).ok_or_else(|| {
            Error::InvalidRequest("Only a pending question on a live session can be answered.".into())
          })?,
          session_key: self.session_key().await?,
          question_request_id: question_id.into(),
          request_id: request_id.to_string(),
          answers,
        },
      )
      .await?;
    checked_input(request_id, receipt)
  }
}

enum NativeScope {
  Session,
  Children,
}

fn native_interactions(
  session_key: &str,
  response: SessionInteractions,
  scope: NativeScope,
) -> Result<Vec<PendingInteraction>, Error> {
  if response.session_key != session_key {
    return Err(Error::InvalidResponse(
      "The daemon returned interactions for a different session.".into(),
    ));
  }
  if response.interactions.is_empty() {
    return Ok(Vec::new());
  }
  let (Some(runtime_id), Some(instance_id)) = (response.runtime_id, response.instance_id) else {
    return Err(Error::InvalidResponse(
      "The daemon omitted the live interaction target.".into(),
    ));
  };
  if runtime_id.is_empty()
    || instance_id.is_empty()
    || response.interactions.iter().any(|native| {
      native.interaction_id.is_empty()
        || (native.kind == InteractionKind::McpForm) != native.mcp_form.is_some()
        || native
          .mcp_form
          .as_ref()
          .is_some_and(|form| matches!(scope, NativeScope::Children) || form.validate().is_err())
        || match scope {
          NativeScope::Session => native.child_session_id.is_some(),
          NativeScope::Children => native.child_session_id.as_ref().is_none_or(String::is_empty),
        }
    })
  {
    return Err(Error::InvalidResponse(
      "The daemon returned an invalid or mismatched interaction target.".into(),
    ));
  }
  Ok(
    response
      .interactions
      .into_iter()
      .map(|native| PendingInteraction {
        target: InteractionTarget::Native(NativeTarget {
          session_key: session_key.into(),
          runtime_id: runtime_id.clone(),
          instance_id: instance_id.clone(),
          interaction_id: native.interaction_id.clone(),
          child_session_id: native.child_session_id.clone(),
        }),
        request: PendingRequest::Native(native),
      })
      .collect(),
  )
}

#[cfg(test)]
mod tests {
  use super::*;

  fn response() -> SessionInteractions {
    SessionInteractions {
      session_key: "session".into(),
      runtime_id: Some("runtime".into()),
      instance_id: Some("instance".into()),
      interactions: vec![NativeInteraction {
        interaction_id: "ask".into(),
        child_session_id: None,
        kind: InteractionKind::Permission,
        title: "Allow a fixture action?".into(),
        details: None,
        questions: Vec::new(),
        permission_decisions: vec![PermissionDecision::AllowOnce, PermissionDecision::Deny],
        response_pending: false,
        mcp_form: None,
      }],
    }
  }

  #[test]
  fn reply_handle_persists_the_exact_target() {
    let pending = native_interactions("session", response(), NativeScope::Session)
      .unwrap()
      .pop()
      .unwrap();
    let stored = serde_json::to_value(pending).unwrap();
    let pending = serde_json::from_value::<PendingInteraction>(stored).unwrap();
    assert!(matches!(
      pending.target,
      InteractionTarget::Native(NativeTarget { session_key, runtime_id, instance_id, interaction_id, child_session_id: None })
      if session_key == "session" && runtime_id == "runtime" && instance_id == "instance" && interaction_id == "ask"
    ));
  }

  #[test]
  fn a_pending_request_requires_the_selected_session_and_runtime_instance() {
    assert!(matches!(
      native_interactions("different_session", response(), NativeScope::Session),
      Err(Error::InvalidResponse(_))
    ));
    let mut response = response();
    response.instance_id = None;
    assert!(matches!(
      native_interactions("session", response, NativeScope::Session),
      Err(Error::InvalidResponse(_))
    ));
  }

  #[test]
  fn child_observations_preserve_owner_and_require_a_child_target() {
    let mut response = response();
    assert!(native_interactions("session", response.clone(), NativeScope::Children).is_err());
    response.interactions[0].child_session_id = Some("child".into());
    assert!(native_interactions("session", response.clone(), NativeScope::Session).is_err());
    let pending = native_interactions("session", response, NativeScope::Children)
      .unwrap()
      .pop()
      .unwrap();
    let saved = serde_json::to_value(pending).unwrap();
    let restored = serde_json::from_value::<PendingInteraction>(saved).unwrap();
    assert_eq!(restored.child_session_id(), Some("child"));
  }

  #[test]
  fn mcp_form_observations_keep_typed_fields_and_require_root_scope() {
    let mut response = response();
    response.interactions[0].kind = InteractionKind::McpForm;
    response.interactions[0].permission_decisions.clear();
    assert!(native_interactions("session", response.clone(), NativeScope::Session).is_err());

    let form = McpForm {
      server_name: "fixture".into(),
      message: "Choose a count".into(),
      fields: vec![McpFormField {
        name: "count".into(),
        title: None,
        description: None,
        required: false,
        default: Some(McpFormValue::Integer(2)),
        kind: McpFormFieldKind::Integer {
          minimum: Some(1.0),
          maximum: None,
        },
      }],
    };
    response.interactions[0].mcp_form = Some(form.clone());
    let pending = native_interactions("session", response.clone(), NativeScope::Session)
      .unwrap()
      .pop()
      .unwrap();
    let restored: PendingInteraction = serde_json::from_value(serde_json::to_value(pending).unwrap()).unwrap();
    assert_eq!(restored.mcp_form(), Some(&form));
    assert_eq!(restored.child_session_id(), None);

    response.interactions[0].child_session_id = Some("child".into());
    assert!(native_interactions("session", response, NativeScope::Children).is_err());
  }
}
