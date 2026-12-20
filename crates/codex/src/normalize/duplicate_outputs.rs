//! Paginated rollouts already carry canonical tool events. Their raw image
//! results can be many MiB each. Validate the row, borrowing the data URLs,
//! before the protocol decoder would copy them into both its views.
use super::{CodexLine, CodexNormalizer, CodexRolloutHistoryMode, ResponseItem, RolloutItem};
use serde::Deserialize;
use serde_json::{Map, Value};

#[derive(Deserialize)]
struct Envelope<'a> {
  #[serde(borrow)]
  payload: Output<'a>,
  #[serde(flatten)]
  fields: Map<String, Value>,
}

#[derive(Deserialize)]
struct Output<'a> {
  #[serde(borrow)]
  output: Vec<Block<'a>>,
  #[serde(flatten)]
  fields: Map<String, Value>,
}

#[derive(Deserialize)]
struct Block<'a> {
  image_url: Option<&'a str>,
  #[serde(flatten)]
  fields: Map<String, Value>,
}

impl CodexNormalizer {
  /// Only for consumers that discard the native record when no events are
  /// emitted. Still run normal ordinal, call dependency and context handling.
  pub(crate) fn duplicate_image_output(&self, row: &[u8]) -> Option<CodexLine> {
    if self.history_mode != CodexRolloutHistoryMode::Paginated || memchr::memmem::find(row, br#""image_url""#).is_none()
    {
      return None;
    }
    let Envelope { payload, mut fields } = serde_json::from_slice(row).ok()?;
    if !payload
      .output
      .iter()
      .any(|block| block.image_url.is_some() && block.fields.get("type").and_then(Value::as_str) == Some("input_image"))
    {
      return None;
    }
    // Decode the rest with the real wire types. A malformed or unknown
    // result must stay visible in full. Correlated results can emit events
    // independently of the canonical item and need the original body too.
    fields.insert("payload".into(), Value::Object(payload.fields));
    let line: CodexLine = serde_json::from_value(Value::Object(fields)).ok()?;
    let call_id = match line.item() {
      RolloutItem::ResponseItem(ResponseItem::FunctionCallOutput(item)) => item.call_id.as_deref(),
      RolloutItem::ResponseItem(ResponseItem::CustomToolCallOutput(item)) => item.call_id.as_deref(),
      _ => return None,
    }?;
    if self.goals.needs_output(call_id) || self.question_replies.needs_output(call_id) {
      return None;
    }
    Some(line)
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  #[test]
  fn never_skip_legacy_results_or_correlated_replies() {
    let mut session = CodexNormalizer::new_historical();
    let result = |call_id| {
      serde_json::to_vec(&json!({"type":"response_item","payload":{
      "type":"function_call_output","call_id":call_id,"output":[{"type":"input_image","image_url":"data:image/png;base64,AA=="}]
    }})).unwrap()
    };
    assert!(session.duplicate_image_output(&result("legacy")).is_none());
    for row in [
      json!({"type":"session_meta","payload":{"id":"one","history_mode":"paginated"}}),
      json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"turn"}}),
      json!({"type":"response_item","payload":{"type":"function_call","name":"request_user_input","call_id":"ask",
        "arguments":{"questions":[{"id":"confirm","header":"Confirm","question":"Continue?",
          "options":[{"label":"Yes","description":"Proceed"}]}]}}}),
      json!({"type":"response_item","payload":{"type":"function_call","name":"update_goal","call_id":"goal",
        "internal_chat_message_metadata_passthrough":{"turn_id":"turn"},"arguments":{"status":"complete"}}}),
    ] {
      session.normalize(serde_json::from_value(row).unwrap());
    }
    assert!(session.duplicate_image_output(&result("other")).is_some());
    assert!(session.duplicate_image_output(&result("ask")).is_none());
    assert!(session.duplicate_image_output(&result("goal")).is_none());
  }
}
