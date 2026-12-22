mod codex;
mod zcode;

use tokn_interaction_core::admission::MAX_INPUT_LENGTH;
use tokn_session_client::Source;
use tokn_session_core::{AgentEvent, SessionRef};
use tokn_session_engine::SessionState;
use uuid::Uuid;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ControlOptions {
  endpoint: Option<String>,
  executor: Option<String>,
}

impl ControlOptions {
  pub(crate) fn new(source: Source, endpoint: Option<String>, executor: Option<String>) -> Result<Self, String> {
    if endpoint.is_some() && source != Source::Codex {
      return Err("--endpoint requires --source codex".into());
    }
    if executor.is_some() && source != Source::ZCode {
      return Err("--executor for resume or edit requires --source zcode".into());
    }
    if endpoint.as_deref().is_some_and(|value| value.trim().is_empty()) {
      return Err("--endpoint requires a nonempty endpoint".into());
    }
    if executor.as_deref().is_some_and(|value| value.trim().is_empty()) {
      return Err("--executor requires a nonempty executable".into());
    }
    Ok(Self { endpoint, executor })
  }

  fn codex_endpoint(&self) -> Option<String> {
    self.endpoint.clone().or_else(|| {
      std::env::var("TOKN_SESSION_CODEX_ENDPOINT")
        .ok()
        .filter(|endpoint| !endpoint.trim().is_empty())
    })
  }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum ControlKind {
  Steer,
  Edit,
}

impl ControlKind {
  pub(crate) fn label(self) -> &'static str {
    match self {
      Self::Steer => "Steer",
      Self::Edit => "Edit last message",
    }
  }

  pub(crate) fn ensure_supported(self, source: Source) -> Result<(), String> {
    match (self, source) {
      (Self::Steer, Source::Codex) | (Self::Edit, Source::ZCode) => Ok(()),
      (Self::Steer, _) => Err(format!(
        "Native steering is unavailable for {}. Use a live Codex session.",
        source.as_str()
      )),
      (Self::Edit, _) => Err(format!(
        "Native message editing is unavailable for {}. Use a ZCode session.",
        source.as_str()
      )),
    }
  }

  pub(crate) fn prepare(self, session: &SessionState) -> Result<(ControlTarget, String), String> {
    match self {
      Self::Steer => Ok((ControlTarget::ActiveTurn, String::new())),
      Self::Edit => {
        let turn = session
          .events
          .turns()
          .next_back()
          .ok_or("The session has no visible user message to edit")?;
        let AgentEvent::Message(message) = &session.events[turn.prompt] else {
          unreachable!("turns start at user prompts")
        };
        let expected_message_id = message
          .message_id
          .clone()
          .filter(|id| !id.trim().is_empty())
          .ok_or("The last user message has no native ID for editing")?;
        Ok((ControlTarget::LastMessage(expected_message_id), message.text.clone()))
      }
    }
  }
}

#[derive(Clone)]
pub(crate) enum ControlTarget {
  ActiveTurn,
  LastMessage(String),
}

pub(crate) fn submit(
  source: Source,
  session: &SessionRef,
  options: &ControlOptions,
  target: ControlTarget,
  text: String,
) -> Result<String, String> {
  validate_text(&text)?;
  let kind = match &target {
    ControlTarget::ActiveTurn => ControlKind::Steer,
    ControlTarget::LastMessage(_) => ControlKind::Edit,
  };
  kind.ensure_supported(source)?;
  let runtime = tokio::runtime::Builder::new_current_thread()
    .enable_all()
    .build()
    .map_err(|error| error.to_string())?;
  let request_id = Uuid::new_v4();
  runtime.block_on(async {
    // An explicit native route always wins. Otherwise an existing daemon can
    // deliver to its exact binding without launching or resuming anything.
    let endpoint = if source == Source::Codex { options.codex_endpoint() } else { None };
    if endpoint.is_none() && options.executor.is_none()
      && let Some(client) = tokn_session_daemon::discover().await?
    {
      let action = match &target {
        ControlTarget::ActiveTurn => serde_json::json!({"type":"steer"}),
        ControlTarget::LastMessage(id) => serde_json::json!({"type":"edit", "expected_message_id":id}),
      };
      let path = std::path::absolute(&session.path).map_err(|error| error.to_string())?;
      let result: Option<String> = client
        .call(
          "submit_bound_input",
          serde_json::json!({"request": {
            "provider": source.as_str(),
            "session_id": session.id,
            "source_path": path,
            "request_id": request_id.to_string(),
            "text": text,
            "action": action,
          }}),
        )
        .await?;
      if let Some(receipt) = result {
        return Ok(receipt);
      }
    }
    match target {
      ControlTarget::ActiveTurn => {
        let endpoint = endpoint.ok_or("This Codex session has no daemon binding. Set --endpoint or TOKN_SESSION_CODEX_ENDPOINT for a running App Server.")?;
        codex::steer(session, request_id, &endpoint, text).await
      }
      ControlTarget::LastMessage(expected_message_id) => {
        zcode::edit(
          session,
          request_id,
          options.executor.as_deref(),
          expected_message_id,
          text,
        )
        .await
      }
    }
  })
}

pub(crate) fn validate_text(text: &str) -> Result<(), String> {
  if text.trim().is_empty() {
    return Err("Enter a message before submitting".into());
  }
  if text.chars().take(MAX_INPUT_LENGTH + 1).count() > MAX_INPUT_LENGTH {
    return Err(format!("Enter at most {MAX_INPUT_LENGTH} characters"));
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  #[test]
  fn edit_targets_the_last_visible_user_message_and_preserves_its_text() {
    let mut events: Vec<AgentEvent> = serde_json::from_value(json!([
      message(Some("older"), "user", "Earlier", true),
      message(Some("latest"), "user", "Last\nask", true),
      message(Some("answer"), "assistant", "A reply", true),
      message(Some("hidden"), "user", "Internal context", false),
    ]))
    .unwrap();
    let state = |events: Vec<AgentEvent>| SessionState {
      reference: serde_json::from_value(
        json!({ "id": "fixture", "path": "fixture.db", "message_count": events.len() }),
      )
      .unwrap(),
      history_status: tokn_session_core::SessionHistoryStatus::Complete,
      events: events.into(),
    };
    let (target, text) = ControlKind::Edit.prepare(&state(events.clone())).unwrap();
    assert_eq!(text, "Last\nask");
    assert!(matches!(target, ControlTarget::LastMessage(id) if id == "latest"));

    events.push(serde_json::from_value(message(None, "user", "Missing ID", true)).unwrap());
    assert!(ControlKind::Edit.prepare(&state(events)).is_err());
  }

  fn message(id: Option<&str>, role: &str, text: &str, display: bool) -> serde_json::Value {
    json!({
      "type": "message",
      "provider": "zcode",
      "message_id": id,
      "role": role,
      "delivery": "unspecified",
      "phase": "finished",
      "text_update": "snapshot",
      "text": text,
      "provenance": { "source": "fixture", "display": display },
    })
  }
}
