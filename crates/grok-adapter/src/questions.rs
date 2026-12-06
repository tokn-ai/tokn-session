//! The pinned Grok shell's flat, root-scoped question requests.
use super::*;
use grok_acp::{AskUserQuestionMode, AskUserQuestionRequest, AskUserQuestionResponse, QuestionAnnotation};

const MAX_QUESTIONS: usize = 16;
const MAX_OPTIONS: usize = 16;
const MAX_PROMPT_BYTES: usize = 4096;
const MAX_LABEL_BYTES: usize = 512;
const MAX_DETAIL_BYTES: usize = 8192;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum QuestionPhase {
  ToolObserved,
  Pending,
  ClosedToNewRequests,
}

pub(super) struct QuestionWitness {
  pub(super) generation: String,
  pub(super) phase: QuestionPhase,
}

pub(super) struct QuestionDetails {
  previews: BTreeMap<(String, String), String>,
}

impl QuestionDetails {
  fn project(request: AskUserQuestionRequest) -> Option<(String, String, Vec<QuestionItem>, Self)> {
    if !matches!(request.mode, AskUserQuestionMode::Default)
      || validate_id(&request.session_id).is_err()
      || validate_id(&request.tool_call_id).is_err()
      || request.questions.is_empty()
      || request.questions.len() > MAX_QUESTIONS
    {
      return None;
    }
    let mut questions = Vec::with_capacity(request.questions.len());
    let mut prompts = BTreeSet::new();
    let mut previews = BTreeMap::new();
    for (index, question) in request.questions.into_iter().enumerate() {
      if !valid_content(&question.question, MAX_PROMPT_BYTES)
        || question.question.trim().is_empty()
        || !prompts.insert(question.question.clone())
        || question.options.len() > MAX_OPTIONS
      {
        return None;
      }
      let question_id = format!("grok-question-{}", index + 1);
      let multiple = question.multi_select.unwrap_or(false);
      let mut labels = BTreeSet::new();
      let mut options = Vec::with_capacity(question.options.len());
      for option in question.options {
        if !valid_content(&option.label, MAX_LABEL_BYTES)
          || option.label.trim().is_empty()
          || option.label.chars().any(char::is_control)
          || !labels.insert(option.label.clone())
          || !valid_content(&option.description, MAX_DETAIL_BYTES)
          || option
            .preview
            .as_ref()
            .is_some_and(|preview| !valid_content(preview, MAX_DETAIL_BYTES))
        {
          return None;
        }
        let description = match option.preview.filter(|preview| !multiple && !preview.is_empty()) {
          Some(preview) => {
            let description = if option.description.is_empty() {
              preview.clone()
            } else {
              format!("{}\n\n{preview}", option.description)
            };
            previews.insert((question_id.clone(), option.label.clone()), preview);
            Some(description)
          }
          None => (!option.description.is_empty()).then_some(option.description),
        };
        options.push(QuestionOption {
          label: option.label,
          description,
        });
      }
      questions.push(QuestionItem {
        question_id,
        prompt: question.question,
        options,
        allows_free_text: true,
        allows_option_notes: true,
        is_secret: false,
        multiple,
      });
    }
    Some((request.session_id, request.tool_call_id, questions, Self { previews }))
  }

  pub(super) fn respond(
    &self,
    questions: &[QuestionItem],
    response: InteractionResponse,
  ) -> Result<Value, InteractionError> {
    let answers = match response {
      InteractionResponse::Answers { answers } => answers,
      InteractionResponse::Reject => return Ok(question_cancelled()),
      _ => return Err(InteractionError::invalid("Grok question requires answers or rejection")),
    };
    let mut by_id = BTreeMap::new();
    for answer in answers {
      if by_id.insert(answer.question_id.clone(), answer).is_some() {
        return Err(InteractionError::invalid(
          "Grok question answer identities must be unique",
        ));
      }
    }
    if by_id.len() != questions.len() {
      return Err(InteractionError::invalid("Answer every question in the Grok request"));
    }
    let mut answers = BTreeMap::new();
    let mut annotations = BTreeMap::new();
    for question in questions {
      let answer = by_id
        .remove(&question.question_id)
        .ok_or_else(|| InteractionError::invalid("Unknown Grok question identity"))?;
      let notes = answer.custom;
      let labels = answer.answers;
      if labels.len() > question.options.len()
        || !question.multiple && labels.len() > 1
        || labels.iter().collect::<BTreeSet<_>>().len() != labels.len()
        || labels
          .iter()
          .any(|label| !question.options.iter().any(|option| option.label == *label))
        || labels.is_empty() && notes.is_none()
        || notes.as_ref().is_some_and(|notes| {
          notes.trim().is_empty()
            || notes.chars().count() > managed_sessions::MAX_INPUT_LENGTH
            || notes.chars().any(unsupported_control)
        })
      {
        return Err(InteractionError::invalid(
          "Provide offered Grok choices or a written answer",
        ));
      }
      let preview = (!question.multiple)
        .then(|| {
          self
            .previews
            .get(&(question.question_id.clone(), labels.first()?.clone()))
            .cloned()
        })
        .flatten();
      let labels = if labels.is_empty() {
        vec!["Other".into()]
      } else {
        labels
      };
      answers.insert(question.prompt.clone(), labels);
      if preview.is_some() || notes.is_some() {
        annotations.insert(question.prompt.clone(), QuestionAnnotation { preview, notes });
      }
    }
    serde_json::to_value(AskUserQuestionResponse::Accepted { answers, annotations })
      .map_err(|_| InteractionError::invalid("Could not encode the Grok question answer"))
  }
}

pub(super) fn question_cancelled() -> Value {
  json!(AskUserQuestionResponse::Cancelled)
}

fn valid_content(value: &str, byte_limit: usize) -> bool {
  value.len() <= byte_limit && !value.chars().any(unsupported_control)
}

fn unsupported_control(value: char) -> bool {
  value.is_control() && !matches!(value, '\n' | '\r' | '\t')
}

impl Inner {
  pub(super) async fn receive_question(
    &self,
    envelope: Value,
    fingerprint: String,
    params: Value,
  ) -> Result<(), InteractionError> {
    let cancelled = json!({"jsonrpc":"2.0","id":envelope,"result":question_cancelled()});
    let Some((session, tool, questions, details)) =
      serde_json::from_value(params).ok().and_then(QuestionDetails::project)
    else {
      return self.transport.send(cancelled, false).await;
    };
    let registration = self
      .with_current_root_prompt(&session, |generation| -> Result<Registration, InteractionError> {
        let mut permissions = self.permissions.lock().unwrap();
        let key = (session.clone(), tool.clone());
        if !permissions
          .question_tools
          .get(&key)
          .is_some_and(|witness| witness.generation == generation && witness.phase == QuestionPhase::Pending)
          || permissions
            .records
            .contains_key(&business_id(&session, generation, &tool))
        {
          return Ok(Registration::Rejected);
        }
        let owner = PermissionScope::Root {
          session: session.clone(),
          generation: generation.to_owned(),
        };
        let public = PendingInteraction {
          interaction_id: question_id(&session, generation, &tool),
          session_id: Some(session.clone()),
          kind: InteractionKind::Question,
          title: "Grok question".into(),
          questions,
          mcp_form: None,
          native: json!({"response_pending":false}),
        };
        let registration = permissions.insert(Record {
          owner,
          tool,
          envelope,
          fingerprint,
          reply: ReplyKind::Question(details),
          public,
          dispatched: false,
        })?;
        if matches!(registration, Registration::Added(_)) {
          permissions
            .question_tools
            .get_mut(&key)
            .expect("checked locked question witness")
            .phase = QuestionPhase::ClosedToNewRequests;
        }
        Ok(registration)
      })
      .transpose()?
      .unwrap_or(Registration::Rejected);
    self.finish_registration(registration, cancelled).await
  }

  pub(crate) fn observe_root_question_tool(&self, session: &str, generation: &str, update: &Value) {
    if update["sessionUpdate"].as_str() != Some("tool_call")
      || matches!(update["status"].as_str(), Some("completed" | "failed" | "cancelled"))
    {
      return;
    }
    let Some(tool) = update["toolCallId"].as_str().filter(|tool| validate_id(tool).is_ok()) else {
      return;
    };
    let mut permissions = self.permissions.lock().unwrap();
    if permissions.question_tools.len() < MAX_TOOL_GENERATIONS {
      let witness = permissions
        .question_tools
        .entry((session.into(), tool.into()))
        .or_insert_with(|| QuestionWitness {
          generation: generation.into(),
          phase: QuestionPhase::ToolObserved,
        });
      if witness.generation != generation {
        *witness = QuestionWitness {
          generation: generation.into(),
          phase: QuestionPhase::ToolObserved,
        };
      }
    }
  }

  pub(super) fn observe_root_question_pending(&self, session: &str, tool: &str) {
    if validate_id(tool).is_err() {
      return;
    }
    let _ = self.with_current_root_prompt(session, |generation| {
      if let Some(witness) = self
        .permissions
        .lock()
        .unwrap()
        .question_tools
        .get_mut(&(session.into(), tool.into()))
        .filter(|witness| witness.generation == generation && witness.phase == QuestionPhase::ToolObserved)
      {
        witness.phase = QuestionPhase::Pending;
      }
    });
  }
}
