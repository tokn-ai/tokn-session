use super::{
  session::{Locator, checked_input},
  *,
};
use serde::Deserialize;
use tokn_interaction_core::managed_sessions::ManagedSessionDialogResponse;
use tokn_viewer_core::{
  interactions::{RespondSessionInteractionRequest, SessionInteractions, SessionInteractionsRequest},
  model::{SessionQuestionStatusRequest, SubmitSessionQuestionAnswersRequest},
};

pub use tokn_viewer_core::{
  interactions::SessionInteraction as NativeInteraction,
  model::{SessionQuestionAnswer, SessionQuestionStatus},
};

/// A request observed from a native session. The SDK retains the private
/// routing fence and the daemon verifies it before accepting an answer.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PendingInteraction {
  pub request: PendingRequest,
  target: InteractionTarget,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum PendingRequest {
  Native(NativeInteraction),
  ManagedDialog(ManagedSessionDialog),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
enum InteractionTarget {
  Native {
    session_key: String,
    runtime_id: String,
    instance_id: String,
    interaction_id: String,
  },
  ManagedDialog {
    creation_id: Uuid,
    dialog_id: String,
  },
}

#[derive(Debug)]
pub enum ResponseReceipt {
  Native(InputReceipt),
  ManagedDialog(SessionSnapshot),
}

impl Session {
  /// Inspect the current native questions and permissions, plus managed dialogs.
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
    pending.extend(native_interactions(&session_key, native)?);
    Ok(pending)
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
      InteractionTarget::Native {
        session_key,
        runtime_id,
        instance_id,
        interaction_id,
      } => {
        if self.session_key().await?.as_str() != session_key {
          return Err(Error::InvalidRequest(
            "This interaction belongs to a different session.".into(),
          ));
        }
        let receipt = self
          .client
          .request(
            "respond_sdk_session_interaction",
            RespondSessionInteractionRequest {
              session_key: session_key.clone(),
              request_id: request_id.to_string(),
              runtime_id: runtime_id.clone(),
              instance_id: instance_id.clone(),
              interaction_id: interaction_id.clone(),
              response,
            },
          )
          .await?;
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
    request_id: Uuid,
    answers: Vec<SessionQuestionAnswer>,
  ) -> Result<InputReceipt, Error> {
    let receipt = self
      .client
      .request(
        "submit_session_question_answers",
        SubmitSessionQuestionAnswersRequest {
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

fn native_interactions(session_key: &str, response: SessionInteractions) -> Result<Vec<PendingInteraction>, Error> {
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
  Ok(
    response
      .interactions
      .into_iter()
      .map(|native| PendingInteraction {
        target: InteractionTarget::Native {
          session_key: session_key.into(),
          runtime_id: runtime_id.clone(),
          instance_id: instance_id.clone(),
          interaction_id: native.interaction_id.clone(),
        },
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
        kind: InteractionKind::Permission,
        title: "Allow a fixture action?".into(),
        details: None,
        questions: Vec::new(),
        permission_decisions: vec![PermissionDecision::AllowOnce, PermissionDecision::Deny],
        response_pending: false,
      }],
    }
  }

  #[test]
  fn reply_handle_persists_the_exact_target() {
    let pending = native_interactions("session", response()).unwrap().pop().unwrap();
    let stored = serde_json::to_value(pending).unwrap();
    let pending = serde_json::from_value::<PendingInteraction>(stored).unwrap();
    assert!(matches!(
      pending.target,
      InteractionTarget::Native { session_key, runtime_id, instance_id, interaction_id }
      if session_key == "session" && runtime_id == "runtime" && instance_id == "instance" && interaction_id == "ask"
    ));
  }

  #[test]
  fn a_pending_request_requires_the_selected_session_and_runtime_instance() {
    assert!(matches!(
      native_interactions("different_session", response()),
      Err(Error::InvalidResponse(_))
    ));
    let mut response = response();
    response.instance_id = None;
    assert!(matches!(
      native_interactions("session", response),
      Err(Error::InvalidResponse(_))
    ));
  }
}
