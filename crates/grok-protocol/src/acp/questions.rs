//! Grok's blocking question callback on an owned ACP stdio connection.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const ASK_USER_QUESTION_METHOD: &str = "_x.ai/ask_user_question";
pub const TESTED_QUESTION_VERSION: &str = "1.0.96";

/// The pinned owned stdio runtime sends these fields directly in JSON-RPC
/// `params`. The leader's nested extension shape is a separate transport.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AskUserQuestionRequest {
  pub session_id: String,
  pub tool_call_id: String,
  pub questions: Vec<AskUserQuestion>,
  pub mode: AskUserQuestionMode,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AskUserQuestion {
  pub question: String,
  pub options: Vec<AskUserQuestionOption>,
  pub multi_select: Option<bool>,
}

#[derive(Deserialize)]
pub struct AskUserQuestionOption {
  pub label: String,
  pub description: String,
  pub preview: Option<String>,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum AskUserQuestionMode {
  Default,
  Plan,
}

/// Direct JSON-RPC result for the ordinary answer and dismissal actions.
#[derive(Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum AskUserQuestionResponse {
  Accepted {
    /// Native question texts are keys and the selected native labels are values.
    answers: BTreeMap<String, Vec<String>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    annotations: BTreeMap<String, QuestionAnnotation>,
  },
  Cancelled,
}

#[derive(Serialize)]
pub struct QuestionAnnotation {
  #[serde(skip_serializing_if = "Option::is_none")]
  pub preview: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub notes: Option<String>,
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::acp::{ChildInteractionKind, ChildPermissionNotification, ChildPermissionUpdate};
  use serde_json::json;

  #[test]
  fn accepts_flat_native_params_and_exact_question_witness() {
    let params = json!({
      "sessionId": "fixture-session",
      "toolCallId": "fixture-tool",
      "mode": "default",
      "questions": [{
        "question": "Choose a fixture.",
        "id": "unused-native-question-id",
        "multiSelect": true,
        "options": [
          {"label":"One","description":"First","preview":"Synthetic preview","id":"unused-native-option-id"},
          {"label":"Two","description":"Second"},
        ],
      }],
    });
    let request: AskUserQuestionRequest = serde_json::from_value(params.clone()).unwrap();
    assert_eq!(request.session_id, "fixture-session");
    assert_eq!(request.tool_call_id, "fixture-tool");
    assert!(matches!(request.mode, AskUserQuestionMode::Default));
    assert_eq!(request.questions[0].question, "Choose a fixture.");
    assert_eq!(request.questions[0].multi_select, Some(true));
    assert_eq!(request.questions[0].options[0].label, "One");
    assert_eq!(
      request.questions[0].options[0].preview.as_deref(),
      Some("Synthetic preview")
    );
    assert!(request.questions[0].options[1].preview.is_none());
    assert!(
      serde_json::from_value::<AskUserQuestionRequest>(json!({"method":"x.ai/ask_user_question","params":params}))
        .is_err()
    );
    let witness: ChildPermissionNotification = serde_json::from_value(json!({
      "sessionId":"fixture-session",
      "update":{"sessionUpdate":"pending_interaction","tool_call_id":"fixture-tool","kind":"question"},
    }))
    .unwrap();
    assert_eq!(witness.session_id, request.session_id);
    assert!(matches!(
      witness.update,
      ChildPermissionUpdate::PendingInteraction { tool_call_id, kind: ChildInteractionKind::Question }
        if tool_call_id == request.tool_call_id
    ));
  }

  #[test]
  fn encodes_direct_native_answers_annotations_and_cancellation() {
    let answers = BTreeMap::from([
      ("Choose a fixture.".into(), vec!["One".into(), "Two".into()]),
      ("Write a note.".into(), vec!["Other".into()]),
    ]);
    let annotations = BTreeMap::from([(
      "Write a note.".into(),
      QuestionAnnotation {
        preview: None,
        notes: Some("Disposable note.".into()),
      },
    )]);
    assert_eq!(
      serde_json::to_value(AskUserQuestionResponse::Accepted { answers, annotations }).unwrap(),
      json!({
        "outcome":"accepted",
        "answers":{"Choose a fixture.":["One","Two"],"Write a note.":["Other"]},
        "annotations":{"Write a note.":{"notes":"Disposable note."}},
      })
    );
    assert_eq!(
      serde_json::to_value(AskUserQuestionResponse::Accepted {
        answers: BTreeMap::from([("Choose a fixture.".into(), vec!["Two".into()])]),
        annotations: BTreeMap::new(),
      })
      .unwrap(),
      json!({"outcome":"accepted","answers":{"Choose a fixture.":["Two"]}})
    );
    assert_eq!(
      serde_json::to_value(AskUserQuestionResponse::Cancelled).unwrap(),
      json!({"outcome":"cancelled"})
    );
  }
}
