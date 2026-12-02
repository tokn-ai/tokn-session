//! Bounded turn correlation for clients that keep an owned child alive.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokn_interaction_core::RuntimeEventKind;

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnResult {
  Success,
  Interrupted,
  Failed,
  Unknown,
}

/// Identifiers and outcome only. Prompt text, tool output and native errors stay private.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "type")]
pub enum TurnProgress {
  #[serde(rename = "zcode.turn_started")]
  Started { turn_id: String, input_id: String },
  #[serde(rename = "zcode.turn_finished")]
  Finished {
    turn_id: String,
    input_id: Option<String>,
    result: TurnResult,
  },
}

impl TurnProgress {
  pub fn from_runtime_event(event: &RuntimeEventKind) -> Option<Self> {
    let RuntimeEventKind::Native(value) = event else {
      return None;
    };
    Self::deserialize(value).ok()
  }
}

pub(super) fn native_turn_progress(params: &Value) -> Option<RuntimeEventKind> {
  let turn_id = bounded_id(&params["turnId"])?;
  let payload = &params["payload"];
  let input_id = bounded_id(&payload["inputId"]);
  let progress = match params["type"].as_str()? {
    "turn.started" => {
      let command_id = bounded_id(&payload["intent"]["sourceCommandId"]);
      if input_id.zip(command_id).is_some_and(|pair| pair.0 != pair.1) {
        return None;
      }
      TurnProgress::Started {
        turn_id: turn_id.into(),
        input_id: input_id.or(command_id)?.into(),
      }
    }
    terminal @ ("turn.completed" | "turn.failed") => TurnProgress::Finished {
      turn_id: turn_id.into(),
      input_id: input_id.map(str::to_owned),
      result: if terminal == "turn.failed" {
        TurnResult::Failed
      } else {
        match payload["resultType"].as_str() {
          Some("success") => TurnResult::Success,
          Some("cancelled") => TurnResult::Interrupted,
          Some("error_max_turns" | "error_max_budget" | "error_during_execution" | "error_max_tool_calls") => {
            TurnResult::Failed
          }
          _ => TurnResult::Unknown,
        }
      },
    },
    _ => return None,
  };
  serde_json::to_value(progress).ok().map(RuntimeEventKind::Native)
}

fn bounded_id(value: &Value) -> Option<&str> {
  value
    .as_str()
    .filter(|id| !id.is_empty() && id.len() <= 512 && id.trim() == *id && !id.chars().any(char::is_control))
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  #[test]
  fn native_turn_notifications_report_correlation_without_prompt_or_error_text() {
    let event = native_turn_progress(&json!({
      "type":"turn.started", "turnId":"turn_new",
      "payload":{"inputId":"edit-id","intent":{"sourceCommandId":"edit-id"},"input":"private"}
    }))
    .unwrap();
    assert_eq!(
      TurnProgress::from_runtime_event(&event),
      Some(TurnProgress::Started {
        turn_id: "turn_new".into(),
        input_id: "edit-id".into()
      })
    );
    assert!(!serde_json::to_string(&event).unwrap().contains("private"));
    let event = native_turn_progress(&json!({
      "type":"turn.completed", "turnId":"turn_new", "payload":{"resultType":"cancelled"}
    }))
    .unwrap();
    assert_eq!(
      TurnProgress::from_runtime_event(&event),
      Some(TurnProgress::Finished {
        turn_id: "turn_new".into(),
        input_id: None,
        result: TurnResult::Interrupted
      })
    );
  }
}
