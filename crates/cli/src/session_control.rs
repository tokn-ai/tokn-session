use serde::{Deserialize, Serialize};
use serde_json::json;
use tokn_session_client::Source;
use tokn_session_core::{AgentEvent, LoadedSession, Role, SessionRef};
use tokn_session_storage::runtime_control;
use uuid::Uuid;

use crate::runtime::RuntimeClient;

const MAX_REQUEST_BYTES: usize = 128 * 1024;
const MAX_TEXT_CHARACTERS: usize = 16_384;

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

  pub(crate) fn prepare(self, session: &LoadedSession) -> Result<(ControlTarget, String), String> {
    match self {
      Self::Steer => Ok((ControlTarget::ActiveTurn, String::new())),
      Self::Edit => {
        let message = session
          .events
          .iter()
          .rev()
          .find_map(|event| {
            if let AgentEvent::Message(message) = event
              && message.role == Role::User
              && !event.is_hidden()
            {
              return Some(message);
            }
            None
          })
          .ok_or("The session has no visible user message to edit")?;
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

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ControlAction {
  Steer { text: String },
  Edit { text: String, expected_message_id: String },
}

#[derive(Deserialize)]
struct ControlResponse {
  message: String,
}

pub(crate) fn submit(
  source: Source,
  session: &SessionRef,
  request_id: Uuid,
  target: ControlTarget,
  text: String,
) -> Result<String, String> {
  validate_text(&text)?;
  let action = match target {
    ControlTarget::ActiveTurn => ControlAction::Steer { text },
    ControlTarget::LastMessage(expected_message_id) => ControlAction::Edit {
      text,
      expected_message_id,
    },
  };
  let path =
    std::path::absolute(&session.path).map_err(|error| format!("Could not resolve the saved session path: {error}"))?;
  let path = path.to_str().ok_or("The saved session path must be valid UTF-8")?;
  let payload = json!({ "request": {
    "request_id": request_id.to_string(),
    "provider": source.as_str(),
    "session_id": session.id,
    "source_path": path,
    "action": action,
  } });
  if serde_json::to_vec(&payload)
    .map_err(|_| "Could not encode session control request")?
    .len()
    > MAX_REQUEST_BYTES
  {
    return Err("The message is too large for Tokn Desktop's local runtime connection".into());
  }

  let endpoint = runtime_control::read()?.ok_or("Open Tokn Desktop to control a live session from the CLI")?;
  let runtime = tokio::runtime::Builder::new_current_thread()
    .enable_all()
    .build()
    .map_err(|error| error.to_string())?;
  runtime.block_on(async move {
    let response: ControlResponse = RuntimeClient::new(endpoint)?
      .call("control_cli_session", payload)
      .await?;
    Ok(response.message)
  })
}

pub(crate) fn validate_text(text: &str) -> Result<(), String> {
  if text.trim().is_empty() {
    return Err("Enter a message before submitting".into());
  }
  if text.chars().take(MAX_TEXT_CHARACTERS + 1).count() > MAX_TEXT_CHARACTERS {
    return Err(format!("Enter at most {MAX_TEXT_CHARACTERS} characters"));
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn edit_targets_the_last_visible_user_message_and_preserves_its_text() {
    let session: LoadedSession = serde_json::from_value(json!({
      "reference": { "id": "fixture", "path": "fixture.db", "message_count": 4 },
      "history_status": "Complete",
      "events": [
        message(Some("older"), "user", "Earlier", true),
        message(Some("latest"), "user", "Last\nask", true),
        message(Some("answer"), "assistant", "A reply", true),
        message(Some("hidden"), "user", "Internal context", false),
      ],
    }))
    .unwrap();
    let (target, text) = ControlKind::Edit.prepare(&session).unwrap();
    assert_eq!(text, "Last\nask");
    assert!(matches!(target, ControlTarget::LastMessage(id) if id == "latest"));

    let mut unaddressable = session;
    unaddressable
      .events
      .push(serde_json::from_value(message(None, "user", "Missing ID", true)).unwrap());
    assert!(ControlKind::Edit.prepare(&unaddressable).is_err());
  }

  fn message(id: Option<&str>, role: &str, text: &str, display: bool) -> serde_json::Value {
    json!({
      "type": "message",
      "provider": "zcode",
      "message_id": id,
      "role": role,
      "delivery": "unspecified",
      "phase": "finished",
      "text": text,
      "provenance": { "source": "fixture", "display": display },
    })
  }
}
