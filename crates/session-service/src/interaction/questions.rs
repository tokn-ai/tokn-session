//! A historical card can name a live question but never authorizes an answer.
//! The runtime, activation and callback remain fixed through admission.
use super::*;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use tokn_interaction_core::{Command, PendingInteraction, QuestionAnswer, admission::MAX_INPUT_LENGTH};

struct LiveQuestion {
  binding: SessionBinding,
  pending: PendingInteraction,
}
impl LiveQuestion {
  fn target(&self) -> QuestionTarget {
    QuestionTarget {
      runtime_id: self.binding.target.runtime_id.clone(),
      instance_id: self.binding.target.instance_id.clone(),
      interaction_id: self.pending.interaction_id.clone(),
    }
  }
}

impl<H: CallbackHost, P> SessionService<H, P> {
  async fn live_question(&self, target: &VerifiedSession, request_id: &str) -> Result<LiveQuestion, String> {
    let binding = self
      .host
      .binding(&target.session_key)
      .ok_or("No connected RPC session owns this request")?;
    if !binding.capabilities.supports(tokn_interaction_core::Operation::Respond)
      || !binding
        .capabilities
        .supports(tokn_interaction_core::Operation::PendingInteractions)
    {
      return Err("The runtime cannot answer a live question".into());
    }
    let requests = self.observed_requests(target, &binding).await?;
    let mut matching = requests.into_iter().filter(|pending| {
      !pending.questions.is_empty()
        && (pending.interaction_id == request_id
          || pending
            .native
            .get("params")
            .and_then(|params| params.get("itemId"))
            .and_then(Value::as_str)
            == Some(request_id))
    });
    let pending = matching
      .next()
      .ok_or("There is no matching live question on this connection.")?;
    if matching.next().is_some() {
      return Err("More than one live request matches this question".into());
    }
    Ok(LiveQuestion { binding, pending })
  }

  async fn question_route(&self, key: String) -> Result<Option<VerifiedSession>, String> {
    let target = self.control_target(key).await?;
    if target.input.provider == Provider::Pi || self.host.transport(&target).await? != SessionTransport::Rpc {
      return Ok(None);
    }
    Ok(Some(target))
  }

  /// None selects the host's asynchronous question transport.
  pub async fn question_status(
    &self,
    request: &SessionQuestionStatusRequest,
  ) -> Result<Option<SessionQuestionStatus>, String> {
    let result = match self.question_route(request.session_key.clone()).await {
      Ok(None) => return Ok(None),
      Ok(Some(target)) => self.live_question(&target, &request.question_request_id).await,
      Err(error) => Err(error),
    };
    Ok(Some(match result {
      Ok(live) => SessionQuestionStatus {
        target: Some(live.target()),
        secret_question_ids: live
          .pending
          .questions
          .iter()
          .filter(|q| q.is_secret)
          .map(|q| q.question_id.clone())
          .collect(),
        available: true,
        message: "Answer the pending RPC request.".into(),
        question_ids: live.pending.questions.into_iter().map(|q| q.question_id).collect(),
        max_length: MAX_INPUT_LENGTH,
      },
      Err(message) => SessionQuestionStatus {
        target: None,
        secret_question_ids: Vec::new(),
        available: false,
        message,
        question_ids: Vec::new(),
        max_length: MAX_INPUT_LENGTH,
      },
    }))
  }

  pub async fn answer_question(
    &self,
    request: &SubmitSessionQuestionAnswersRequest,
  ) -> Result<Option<SubmitSessionInputResponse>, String> {
    let reject = |error: &str| Some(not_sent(request.request_id.clone(), error));
    if uuid::Uuid::parse_str(&request.request_id).is_err() {
      return Ok(reject("Invalid answer request ID"));
    }
    let target = match self.question_route(request.session_key.clone()).await {
      Ok(None) if request.target.is_none() => return Ok(None),
      Ok(None) => return Ok(reject("The session's control transport changed")),
      Ok(Some(target)) => target,
      Err(error) => return Ok(reject(&error)),
    };
    let Some(expected) = &request.target else {
      return Ok(reject("Refresh this question before answering the live request"));
    };
    let identity = target.input.identity();
    let fingerprint = serde_json::to_vec(&(expected, &request.question_request_id, &request.answers))
      .map_err(|_| "Could not encode answers")?;
    let message = SubmitSessionInputRequest {
      delivery: None,
      session_key: target.session_key.clone(),
      request_id: request.request_id.clone(),
      text: format!("session-control:answer:{:x}", Sha256::digest(fingerprint)),
      image_ids: Vec::new(),
      model_selection: None,
      hidden_tools: Default::default(),
    };
    let broker = self.host.broker();
    if let Some(receipt) = broker.control_receipt(&identity, &message) {
      return Ok(Some(receipt));
    }
    let live = match self.live_question(&target, &request.question_request_id).await {
      Ok(live) if live.target() == *expected => live,
      Ok(_) => return Ok(reject("The live request changed. Refresh before answering.")),
      Err(error) => return Ok(reject(&error)),
    };
    let answers = match rpc_answers(&live.pending, request) {
      Ok(answers) => answers,
      Err(error) => return Ok(reject(&error)),
    };
    let command = Command::Respond {
      interaction_id: live.pending.interaction_id,
      response: InteractionResponse::Answers { answers },
    };
    let delivery = self
      .host
      .answer(target, live.binding, request.request_id.clone(), command);
    Ok(Some(broker.submit_control(&identity, message, delivery).await))
  }
}

fn rpc_answers(
  pending: &PendingInteraction,
  request: &SubmitSessionQuestionAnswersRequest,
) -> Result<Vec<QuestionAnswer>, String> {
  if request.answers.len() != pending.questions.len() {
    return Err("Answer every question in this live request together".into());
  }
  let mut seen = HashSet::new();
  request
    .answers
    .iter()
    .map(|answer| {
      if !seen.insert(&answer.question_id) {
        return Err("Duplicate answer identity".into());
      }
      let question = pending
        .questions
        .iter()
        .find(|question| question.question_id == answer.question_id)
        .ok_or("This question is no longer pending")?;
      let selected = answer
        .option_index
        .map(|index| {
          question
            .options
            .get(index)
            .map(|option| option.label.clone())
            .ok_or("Invalid question option")
        })
        .transpose()?;
      let text = answer.text.as_ref().filter(|text| !text.trim().is_empty());
      if text.is_some_and(|text| {
        text.chars().count() > MAX_INPUT_LENGTH
          || text.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
      }) {
        return Err("Question answer exceeds its limit or contains unsupported controls".into());
      }
      if selected.is_none() && (text.is_none() || !question.allows_free_text)
        || selected.is_some() && text.is_some() && !question.allows_option_notes
      {
        return Err("Provide an allowed option or written answer".into());
      }
      Ok(QuestionAnswer {
        question_id: answer.question_id.clone(),
        answers: selected.into_iter().collect(),
        custom: text.cloned(),
      })
    })
    .collect()
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  #[test]
  fn live_rpc_answers_preserve_option_notes_and_require_exact_complete_batch() {
    let pending: PendingInteraction = serde_json::from_value(json!({
      "interaction_id":"request:7", "session_id":"thread", "kind":"question", "title":"Choose", "native":{},
      "questions":[{"question_id":"one","prompt":"Choose", "options":[{"label":"A","description":null}],
        "allows_free_text":true,"allows_option_notes":true,"multiple":false}]
    }))
    .unwrap();
    let mut request: SubmitSessionQuestionAnswersRequest = serde_json::from_value(json!({
      "session_key":"key","question_request_id":"call","request_id":"attempt",
      "answers":[{"question_id":"one","option_index":0,"text":"with notes"}]
    }))
    .unwrap();
    let answers = rpc_answers(&pending, &request).unwrap();
    assert_eq!(answers[0].answers, ["A"]);
    assert_eq!(answers[0].custom.as_deref(), Some("with notes"));
    request.answers[0].question_id = "other".into();
    assert!(rpc_answers(&pending, &request).is_err());
    request.answers.clear();
    assert!(rpc_answers(&pending, &request).is_err());
  }
}
