use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use tokn_interaction_core::{
  InteractionResponse, PermissionDecision as NativePermissionDecision, QuestionAnswer as NativeQuestionAnswer,
  admission::{SessionInputReceiptLookup, interaction_answer_fingerprint},
  runtime::RuntimeRecovery,
};
use tokn_session_sdk::viewer::{
  ManagedSessionDialog, ManagedSessionDialogResponse, RespondSessionInteractionRequest, SessionInteraction,
  SessionInteractionsRequest,
};
use uuid::Uuid;

use super::{Managed, Receipt};

pub(crate) use tokn_session_sdk::{InputDeliveryStatus as ActionStatus, InteractionKind};

pub(crate) const MAX_ANSWER_LENGTH: usize = 16 * 1024;

#[derive(Default, Eq, PartialEq, Serialize)]
pub(crate) struct Attention {
  pub(crate) runtime_id: Option<String>,
  pub(crate) instance_id: Option<String>,
  pub(crate) interactions: Vec<Interaction>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub(crate) runtime_recovery: Option<RuntimeRecovery>,
  pub(crate) pi_dialog: Option<PiDialog>,
  pub(crate) unavailable_reason: Option<&'static str>,
}

impl Attention {
  fn interaction(&self, id: &str) -> Option<&Interaction> {
    self.interactions.iter().find(|item| item.interaction_id == id)
  }

  pub(crate) fn validate_answer(&self, action: &Answer) -> Result<()> {
    match action {
      Answer::Rpc {
        runtime_id,
        instance_id,
        interaction_id,
        response,
        ..
      } => validate_rpc_answer(self, runtime_id, instance_id, interaction_id, response),
      Answer::Pi {
        dialog_id, response, ..
      } => {
        let dialog = self
          .pi_dialog
          .as_ref()
          .filter(|dialog| dialog.dialog_id == *dialog_id)
          .context("This Pi dialog is no longer pending")?;
        validate_pi_answer(dialog, response)
      }
    }
  }

  pub(crate) fn verify_presented_request(&self, presented: &Self, action: &Answer) -> Result<()> {
    self.validate_answer(action)?;
    let unchanged = match action {
      Answer::Rpc { interaction_id, .. } => self.interaction(interaction_id) == presented.interaction(interaction_id),
      Answer::Pi { .. } => self.pi_dialog == presented.pi_dialog,
    };
    ensure!(
      unchanged,
      "The displayed worker request changed; reopen it before answering"
    );
    Ok(())
  }
}

#[derive(Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct PiDialog {
  pub(crate) dialog_id: String,
  pub(crate) kind: String,
  pub(crate) title: String,
  pub(crate) message: Option<String>,
  pub(crate) options: Vec<String>,
}

#[derive(Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Interaction {
  pub(crate) interaction_id: String,
  pub(crate) kind: InteractionKind,
  pub(crate) title: String,
  pub(crate) details: Option<String>,
  pub(crate) questions: Vec<Question>,
  pub(crate) permission_decisions: Vec<PermissionDecision>,
  pub(crate) response_pending: bool,
}

#[derive(Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Question {
  pub(crate) question_id: String,
  pub(crate) prompt: String,
  pub(crate) options: Vec<QuestionOption>,
  pub(crate) allows_free_text: bool,
  #[serde(default)]
  pub(crate) allows_option_notes: bool,
  #[serde(default)]
  pub(crate) is_secret: bool,
  pub(crate) multiple: bool,
}

#[derive(Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct QuestionOption {
  pub(crate) label: String,
  pub(crate) description: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PermissionDecision {
  AllowOnce,
  Deny,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Answer {
  Rpc {
    request_id: Uuid,
    runtime_id: String,
    instance_id: String,
    interaction_id: String,
    response: RpcAnswer,
  },
  Pi {
    request_id: Uuid,
    dialog_id: String,
    response: PiAnswer,
  },
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", content = "digest", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum AnswerFingerprint {
  Rpc([u8; 32]),
  Pi([u8; 32]),
}

impl Answer {
  pub(crate) fn request_id(&self) -> Uuid {
    match self {
      Self::Rpc { request_id, .. } | Self::Pi { request_id, .. } => *request_id,
    }
  }

  pub(crate) fn fingerprint(&self) -> Result<AnswerFingerprint> {
    match self {
      Self::Rpc {
        runtime_id,
        instance_id,
        interaction_id,
        response,
        ..
      } => Ok(AnswerFingerprint::Rpc(interaction_answer_fingerprint(
        runtime_id,
        instance_id,
        interaction_id,
        &response.native(),
      ))),
      Self::Pi {
        dialog_id, response, ..
      } => Ok(AnswerFingerprint::Pi(blake3::derive_key(
        "tokn swarm Pi dialog answer v1",
        &serde_json::to_vec(&(dialog_id, response))?,
      ))),
    }
  }
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum RpcAnswer {
  Permission { decision: PermissionDecision },
  Answers { answers: Vec<QuestionAnswer> },
}

impl RpcAnswer {
  fn native(&self) -> InteractionResponse {
    match self {
      Self::Permission { decision } => InteractionResponse::Permission {
        decision: match decision {
          PermissionDecision::AllowOnce => NativePermissionDecision::AllowOnce,
          PermissionDecision::Deny => NativePermissionDecision::Deny,
        },
      },
      Self::Answers { answers } => InteractionResponse::Answers {
        answers: answers
          .iter()
          .map(|answer| NativeQuestionAnswer {
            question_id: answer.question_id.clone(),
            answers: answer.answers.clone(),
            custom: answer.custom.clone(),
          })
          .collect(),
      },
    }
  }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct QuestionAnswer {
  pub(crate) question_id: String,
  pub(crate) answers: Vec<String>,
  pub(crate) custom: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PiAnswer {
  pub(crate) value: Option<String>,
  pub(crate) confirmed: Option<bool>,
  #[serde(default)]
  pub(crate) cancelled: bool,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct ActionResult {
  pub(crate) request_id: Uuid,
  pub(crate) status: ActionStatus,
}

impl From<ManagedSessionDialog> for PiDialog {
  fn from(dialog: ManagedSessionDialog) -> Self {
    Self {
      dialog_id: dialog.dialog_id,
      kind: dialog.kind,
      title: dialog.title,
      message: dialog.message,
      options: dialog.options,
    }
  }
}

impl From<SessionInteraction> for Interaction {
  fn from(interaction: SessionInteraction) -> Self {
    Self {
      interaction_id: interaction.interaction_id,
      kind: interaction.kind,
      title: interaction.title,
      details: interaction.details,
      questions: interaction
        .questions
        .into_iter()
        .map(|question| Question {
          question_id: question.question_id,
          prompt: question.prompt,
          options: question
            .options
            .into_iter()
            .map(|option| QuestionOption {
              label: option.label,
              description: option.description,
            })
            .collect(),
          allows_free_text: question.allows_free_text,
          allows_option_notes: question.allows_option_notes,
          is_secret: question.is_secret,
          multiple: question.multiple,
        })
        .collect(),
      permission_decisions: interaction
        .permission_decisions
        .into_iter()
        .filter_map(|decision| match decision {
          NativePermissionDecision::AllowOnce => Some(PermissionDecision::AllowOnce),
          NativePermissionDecision::Deny => Some(PermissionDecision::Deny),
          NativePermissionDecision::AllowAlways | NativePermissionDecision::Cancel => None,
        })
        .collect(),
      response_pending: interaction.response_pending,
    }
  }
}

impl Managed {
  pub(crate) async fn attention(&self, receipt: &Receipt) -> Result<Attention> {
    if receipt.provider == "pi" {
      let mut current = self
        .managed_snapshot(receipt.request_id)
        .await?
        .context("The Pi dispatch receipt is no longer available")?;
      let dialog = current.pending_dialog.take().map(PiDialog::from);
      verify_receipt(receipt, &Receipt::try_from(current)?)?;
      return Ok(Attention {
        pi_dialog: dialog,
        ..Attention::default()
      });
    }
    if !matches!(
      receipt.provider.as_str(),
      "opencode" | "zcode" | "qoder" | "grok" | "dsh"
    ) {
      return Ok(Attention {
        unavailable_reason: Some("Use the provider's existing viewer controls for interactive requests"),
        ..Attention::default()
      });
    }
    let Some(session_key) = receipt.session_key.as_deref() else {
      return Ok(Attention {
        unavailable_reason: Some("Waiting for the daemon to verify this session"),
        ..Attention::default()
      });
    };
    let current = self
      .0
      .viewer()
      .list_session_interactions(SessionInteractionsRequest {
        session_key: session_key.into(),
      })
      .await?;
    ensure!(
      current.session_key == session_key,
      "The daemon returned requests for a different session"
    );
    ensure!(
      current.runtime_id.is_some() == current.instance_id.is_some()
        && (current.interactions.is_empty() || current.runtime_id.is_some())
        && (current.runtime_recovery.is_none() || current.runtime_id.is_none()),
      "Pending requests lack an exact runtime instance"
    );
    Ok(Attention {
      unavailable_reason: current
        .runtime_id
        .is_none()
        .then_some("The daemon has no live request controls for this session"),
      runtime_id: current.runtime_id,
      instance_id: current.instance_id,
      interactions: current
        .interactions
        .into_iter()
        .filter(|item| item.child_session_id.is_none())
        .map(Interaction::from)
        .collect(),
      pi_dialog: None,
      runtime_recovery: current.runtime_recovery,
    })
  }

  pub(crate) async fn answer(&self, receipt: &Receipt, action: Answer) -> Result<ActionResult> {
    let current = self
      .status(receipt.request_id)
      .await?
      .context("The dispatch receipt is no longer available")?;
    verify_receipt(receipt, &current)?;
    self.validate_answer(&current, &action).await?;
    self.submit_answer(&current, action).await
  }

  pub(crate) async fn validate_answer(&self, receipt: &Receipt, action: &Answer) -> Result<()> {
    self.answer_attention(receipt).await?.validate_answer(action)
  }

  pub(crate) async fn answer_attention(&self, receipt: &Receipt) -> Result<Attention> {
    self
      .attention(receipt)
      .await
      .map_err(|_| anyhow::anyhow!("The worker's pending requests are unavailable"))
  }

  /// Sends one answer after the caller verified it against the exact live request.
  pub(crate) async fn submit_answer(&self, current: &Receipt, action: Answer) -> Result<ActionResult> {
    let request_id = action.request_id();
    ensure!(
      request_id.get_version_num() == 4,
      "Use a version 4 UUID for the response request ID"
    );
    match action {
      Answer::Rpc {
        runtime_id,
        instance_id,
        interaction_id,
        response,
        ..
      } => {
        let session_key = current
          .session_key
          .as_deref()
          .context("The daemon has not verified this session")?;
        let result = self
          .0
          .viewer()
          .respond_session_interaction(RespondSessionInteractionRequest {
            session_key: session_key.into(),
            request_id: request_id.to_string(),
            runtime_id: runtime_id.clone(),
            instance_id: instance_id.clone(),
            interaction_id: interaction_id.clone(),
            child_session_id: None,
            response: response.native(),
          })
          .await;
        // Transport failures and malformed acknowledgements are uncertain. Do
        // not propagate text that might quote an answer or send another write.
        Ok(match result {
          Ok(result) if Uuid::parse_str(&result.request_id).ok() == Some(request_id) => ActionResult {
            request_id,
            status: result.status,
          },
          _ => ActionResult {
            request_id,
            status: ActionStatus::Unknown,
          },
        })
      }
      Answer::Pi {
        dialog_id, response, ..
      } => {
        // Pi fences the reply with its creation and dialog IDs. The separate
        // action ID correlates this client result and never replaces either.
        let result = self
          .0
          .viewer()
          .respond_managed_session_dialog(ManagedSessionDialogResponse {
            request_id: current.request_id.to_string(),
            dialog_id: dialog_id.clone(),
            value: response.value.clone(),
            confirmed: response.confirmed,
            cancelled: response.cancelled,
          })
          .await
          .ok()
          .and_then(|snapshot| Receipt::try_from(snapshot).ok());
        let status = match result {
          Some(updated) if verify_receipt(current, &updated).is_ok() => ActionStatus::Accepted,
          _ => ActionStatus::Unknown,
        };
        Ok(ActionResult { request_id, status })
      }
    }
  }

  pub(crate) async fn lookup_answer_receipt(
    &self,
    receipt: &Receipt,
    request_id: Uuid,
    fingerprint: AnswerFingerprint,
  ) -> Result<ActionResult> {
    let (AnswerFingerprint::Rpc(fingerprint), Some(session_key)) = (fingerprint, receipt.session_key.as_ref()) else {
      // Pi has no native dialog receipt keyed by the answer request ID.
      return Ok(ActionResult {
        request_id,
        status: ActionStatus::Unknown,
      });
    };
    let result = self
      .0
      .viewer()
      .lookup_session_interaction_receipt(SessionInputReceiptLookup {
        session_key: session_key.clone(),
        request_id: request_id.to_string(),
        fingerprint,
      })
      .await?;
    ensure!(
      Uuid::parse_str(&result.request_id).ok() == Some(request_id),
      "The daemon replied for a different answer request"
    );
    Ok(ActionResult {
      request_id,
      status: result.status,
    })
  }
}

pub(crate) fn verify_receipt(expected: &Receipt, current: &Receipt) -> Result<()> {
  ensure!(
    current.request_id == expected.request_id
      && current.project_id == expected.project_id
      && current.provider == expected.provider
      && current.revision >= expected.revision
      && expected
        .session_id
        .as_ref()
        .is_none_or(|id| current.session_id.as_ref() == Some(id))
      && expected
        .session_key
        .as_ref()
        .is_none_or(|key| current.session_key.as_ref() == Some(key)),
    "The daemon returned a different or older dispatch receipt"
  );
  Ok(())
}

fn validate_rpc_answer(
  attention: &Attention,
  runtime_id: &str,
  instance_id: &str,
  interaction_id: &str,
  response: &RpcAnswer,
) -> Result<()> {
  ensure!(
    attention.runtime_id.as_deref() == Some(runtime_id) && attention.instance_id.as_deref() == Some(instance_id),
    "The live runtime changed; inspect pending requests again"
  );
  let interaction = attention
    .interaction(interaction_id)
    .context("This interaction is no longer pending")?;
  ensure!(
    !interaction.response_pending,
    "A response to this interaction is still pending"
  );
  match response {
    RpcAnswer::Permission { decision } => {
      ensure!(
        interaction.kind == InteractionKind::Permission && interaction.permission_decisions.contains(decision),
        "The interaction did not offer that permission decision"
      );
    }
    RpcAnswer::Answers { answers } => {
      ensure!(
        interaction.kind == InteractionKind::Question,
        "The interaction is not a question"
      );
      validate_questions(&interaction.questions, answers)?;
    }
  }
  Ok(())
}

fn validate_questions(questions: &[Question], answers: &[QuestionAnswer]) -> Result<()> {
  ensure!(
    !questions.is_empty() && answers.len() == questions.len(),
    "Answer every question in this request together"
  );
  for question in questions {
    let mut matching = answers
      .iter()
      .filter(|answer| answer.question_id == question.question_id);
    let answer = matching
      .next()
      .context("The response is missing a requested question")?;
    ensure!(
      matching.next().is_none(),
      "The response answers the same question twice"
    );
    ensure!(
      question.multiple || answer.answers.len() <= 1,
      "This question requires one choice"
    );
    for (index, selection) in answer.answers.iter().enumerate() {
      ensure!(
        question.options.iter().any(|option| &option.label == selection)
          && !answer.answers[..index].contains(selection),
        "The response contains an unavailable or duplicate choice"
      );
    }
    if let Some(text) = &answer.custom {
      ensure!(
        question.allows_free_text && (answer.answers.is_empty() || question.allows_option_notes),
        "This question does not accept that written answer"
      );
      ensure!(
        !text.trim().is_empty() && text.chars().count() <= MAX_ANSWER_LENGTH && !text.contains('\0'),
        "The written answer is empty, too long, or contains a NUL character"
      );
    } else {
      ensure!(!answer.answers.is_empty(), "Choose an option or write an answer");
    }
  }
  Ok(())
}

fn validate_pi_answer(dialog: &PiDialog, response: &PiAnswer) -> Result<()> {
  if response.cancelled {
    ensure!(
      response.value.is_none() && response.confirmed.is_none(),
      "Decline the dialog without a value"
    );
    return Ok(());
  }
  match dialog.kind.as_str() {
    "confirm" => ensure!(
      response.value.is_none() && response.confirmed.is_some(),
      "Provide a boolean confirmation"
    ),
    "select" | "input" | "editor" => {
      let value = response.value.as_ref().context("Provide a value for the Pi dialog")?;
      ensure!(response.confirmed.is_none(), "This Pi dialog accepts a value");
      ensure!(
        value.len() <= MAX_ANSWER_LENGTH && !value.contains('\0'),
        "Invalid Pi dialog value"
      );
      if dialog.kind == "select" {
        ensure!(
          dialog.options.contains(value),
          "The Pi dialog did not offer that option"
        );
      }
    }
    _ => bail!("This Pi dialog requires the provider's existing viewer controls"),
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  #[test]
  fn pi_projection_omits_initial_editor_text() {
    let dialog = PiDialog::from(
      serde_json::from_value::<ManagedSessionDialog>(json!({
        "dialog_id": "dialog", "kind": "editor", "title": "Edit", "options": [],
        "initial_value": "private draft"
      }))
      .unwrap(),
    );
    assert!(!serde_json::to_string(&dialog).unwrap().contains("private draft"));
  }

  #[test]
  fn rpc_permission_requires_the_exact_runtime_and_advertised_decision() {
    let interaction = serde_json::from_value(json!({
      "interaction_id":"question", "kind":"permission", "title":"Read one file",
      "questions":[], "permission_decisions":["deny"], "response_pending":false
    }))
    .unwrap();
    let mut attention = Attention {
      runtime_id: Some("runtime".into()),
      instance_id: Some("instance".into()),
      interactions: vec![interaction],
      ..Attention::default()
    };
    let deny = RpcAnswer::Permission {
      decision: PermissionDecision::Deny,
    };
    let allow = RpcAnswer::Permission {
      decision: PermissionDecision::AllowOnce,
    };
    assert!(validate_rpc_answer(&attention, "runtime", "instance", "question", &deny).is_ok());
    assert!(validate_rpc_answer(&attention, "runtime", "older", "question", &deny).is_err());
    assert!(validate_rpc_answer(&attention, "runtime", "instance", "question", &allow).is_err());
    attention.interactions[0].response_pending = true;
    assert!(validate_rpc_answer(&attention, "runtime", "instance", "question", &deny).is_err());
  }

  #[test]
  fn confirmed_preview_checks_the_selected_request_without_requiring_other_requests_to_stay_pending() {
    let permission = |id: &str, title: &str| {
      serde_json::from_value(json!({
        "interaction_id": id, "kind":"permission", "title": title,
        "questions":[], "permission_decisions":["allow_once", "deny"], "response_pending":false
      }))
      .unwrap()
    };
    let preview = Attention {
      runtime_id: Some("runtime".into()),
      instance_id: Some("instance".into()),
      interactions: vec![
        permission("selected", "Read the fixture"),
        permission("another", "Run checks"),
      ],
      ..Attention::default()
    };
    let mut live = Attention {
      runtime_id: preview.runtime_id.clone(),
      instance_id: preview.instance_id.clone(),
      interactions: vec![permission("selected", "Read the fixture")],
      ..Attention::default()
    };
    let answer = Answer::Rpc {
      request_id: Uuid::new_v4(),
      runtime_id: "runtime".into(),
      instance_id: "instance".into(),
      interaction_id: "selected".into(),
      response: RpcAnswer::Permission {
        decision: PermissionDecision::AllowOnce,
      },
    };
    live.verify_presented_request(&preview, &answer).unwrap();
    live.interactions[0].title = "Read a different fixture".into();
    assert_eq!(
      live
        .verify_presented_request(&preview, &answer)
        .unwrap_err()
        .to_string(),
      "The displayed worker request changed; reopen it before answering"
    );
    live.interactions[0].interaction_id = "replacement".into();
    assert_eq!(
      live
        .verify_presented_request(&preview, &answer)
        .unwrap_err()
        .to_string(),
      "This interaction is no longer pending"
    );
  }

  #[test]
  fn secret_question_requires_its_exact_id_and_never_appears_in_result() {
    let questions: Vec<Question> = serde_json::from_value(json!([{
      "question_id": "q", "prompt": "Enter response", "options": [],
      "allows_free_text": true, "is_secret": true, "multiple": false
    }]))
    .unwrap();
    let mut answers = vec![QuestionAnswer {
      question_id: "another".into(),
      answers: vec![],
      custom: Some("generated test secret".into()),
    }];
    let error = validate_questions(&questions, &answers).unwrap_err();
    assert!(!error.to_string().contains("generated test secret"));
    answers[0].question_id = "q".into();
    assert!(validate_questions(&questions, &answers).is_ok());

    let result: ActionResult = serde_json::from_value(json!({
      "request_id": Uuid::new_v4(), "status": "not_sent", "message": "generated test secret"
    }))
    .unwrap();
    assert!(
      !serde_json::to_string(&result)
        .unwrap()
        .contains("generated test secret")
    );
  }
}
