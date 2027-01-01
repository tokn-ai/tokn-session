//! Extract only displayable fields. Native tool arguments and results stay
//! in the provider protocol, outside the live output projection.
use serde_json::Value;
use tokn_session_core::OutputDelta;

pub fn output_delta(native: &Value) -> Option<(&str, OutputDelta<'_>)> {
  if native["protocol"] != "acp" {
    return None;
  }
  let prompt = native["prompt_id"]
    .as_str()
    .filter(|id| !id.is_empty() && id.len() <= 128 && !id.chars().any(char::is_control))?;
  let update = &native["update"];
  let delta = match update["sessionUpdate"].as_str()? {
    kind @ ("agent_message_chunk" | "agent_thought_chunk") if update["content"]["type"] == "text" => {
      let text = update["content"]["text"].as_str()?;
      if kind == "agent_thought_chunk" {
        OutputDelta::Reasoning(text)
      } else {
        OutputDelta::Text(text)
      }
    }
    "tool_call" | "tool_call_update" => OutputDelta::Tool {
      id: update["toolCallId"]
        .as_str()
        .filter(|id| !id.is_empty() && id.len() <= 512)?,
      title: update["title"].as_str(),
      status: update["status"]
        .as_str()
        .filter(|status| matches!(*status, "pending" | "in_progress" | "completed" | "failed")),
    },
    _ => return None,
  };
  Some((prompt, delta))
}
