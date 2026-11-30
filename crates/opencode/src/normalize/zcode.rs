//! ZCode's current storage members coexist with frozen rollback snapshots.
//! Project their semantics without rewriting the native JSON or OpenCode wire.
use super::*;

pub(super) type ModelFields = (Option<String>, Option<String>, Option<String>);

pub(super) fn runtime_entry(native_type: &str, data: &Value) -> Option<(MetadataKind, String)> {
  let (kind, summary) = match native_type {
    "runtime/execution_state" => {
      // Native ExecutionState is permission mode + Plan configuration, not
      // Running/Idle evidence. Do not promote this saved snapshot to activity.
      let summary = match (data["mode"].as_str(), data["planEnabled"].as_bool()) {
        (Some(mode @ ("build" | "edit" | "yolo" | "guarded" | "auto")), Some(plan)) => format!(
          "execution settings: {mode} permissions, Plan {}",
          if plan { "enabled" } else { "disabled" }
        ),
        _ => "execution settings".into(),
      };
      return Some((MetadataKind::Configuration, summary));
    }
    "runtime/prompt_snapshot" => (
      MetadataKind::Context,
      if data["cleared"] == true {
        "prompt snapshot cleared"
      } else {
        "prompt snapshot"
      },
    ),
    "runtime/workspace_file_rewind" => (MetadataKind::Context, "workspace file rewind"),
    "runtime/dynamic_workflow_activation" => (MetadataKind::Configuration, "dynamic workflow activation"),
    "runtime/session_features" => (MetadataKind::Diagnostic, "session feature usage"),
    _ => return None,
  };
  Some((kind, summary.into()))
}

fn identity(value: &Value) -> Option<String> {
  value
    .as_str()
    // Match the Selection schema's JavaScript String.trim(), including BOM.
    .map(|value| {
      value.trim_matches(|c| {
        matches!(c,
      '\u{0009}'..='\u{000d}' | ' ' | '\u{00a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}'
      | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
      })
    })
    .filter(|value| !value.is_empty())
    .map(str::to_owned)
}

pub(super) fn selection(value: &Value) -> Option<ModelFields> {
  // The native storage reader accepts only the current Selection structure.
  // A null/invalid current member must not resurrect its old rollback snapshot.
  let object = value.as_object()?;
  if object
    .keys()
    .any(|key| !matches!(key.as_str(), "providerId" | "modelId" | "options"))
  {
    return None;
  }
  let provider = identity(&value["providerId"])?;
  let model = identity(&value["modelId"])?;
  let reasoning = match object.get("options") {
    None => None,
    Some(options) => {
      let options = options.as_object()?;
      if options.keys().any(|key| key != "reasoningLevel") {
        return None;
      }
      match options.get("reasoningLevel") {
        None => None,
        Some(level) => Some(identity(level)?),
      }
    }
  };
  Some((Some(provider), Some(model), reasoning))
}

pub(super) fn message_model(native: &Value, current: bool) -> Option<ModelFields> {
  match native["role"].as_str() {
    Some("user") if current || native.get("modelSelection").is_some() => {
      Some(selection(&native["modelSelection"]).unwrap_or_default())
    }
    Some("assistant")
      if current
        || ["providerId", "modelId", "reasoningLevel"]
          .iter()
          .any(|key| native.get(key).is_some()) =>
    {
      Some((
        identity(&native["providerId"]),
        identity(&native["modelId"]),
        identity(&native["reasoningLevel"]),
      ))
    }
    _ => None,
  }
}

pub(super) fn order_assistant_blocks(row: &mut OpenCodeMessageRow) {
  if row.data.native()["role"] != "assistant" {
    return;
  }
  let is_block = |part: &OpenCodePartRow| {
    let native = part.data.native();
    matches!(native["type"].as_str(), Some("text" | "reasoning" | "tool"))
      && !(native["type"] == "tool"
        && native.pointer("/state/input/source").and_then(Value::as_str) == Some("browser_turn_end"))
  };
  let mut blocks = Vec::new();
  for (position, part) in row.parts.iter().enumerate().filter(|(_, part)| is_block(part)) {
    let Some(index) = part.data.native()["blockIndex"].as_u64() else {
      return;
    };
    blocks.push((index, position));
  }
  // Stable sorting preserves physical order for duplicate block indexes.
  if blocks.windows(2).all(|pair| pair[0].0 <= pair[1].0) {
    return;
  }
  blocks.sort_by_key(|(index, _)| *index);
  let mut parts: Vec<_> = std::mem::take(&mut row.parts).into_iter().map(Some).collect();
  let ordered: Vec<_> = blocks
    .into_iter()
    .map(|(_, position)| parts[position].take().unwrap())
    .collect();
  let mut ordered = ordered.into_iter();
  row.parts = parts
    .into_iter()
    .map(|part| part.unwrap_or_else(|| ordered.next().unwrap()))
    .collect();
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  #[test]
  fn runtime_bookkeeping_is_passive_metadata_with_bounded_summaries_and_exact_native_payloads() {
    let mut normalizer = OpenCodeNormalizer::with_provider("session".into(), Provider::ZCode);
    for (native_type, data, kind, summary) in [
      (
        "runtime/execution_state",
        json!({"mode":"guarded","planEnabled":true}),
        "configuration",
        "execution settings: guarded permissions, Plan enabled",
      ),
      (
        "runtime/execution_state",
        json!({"mode":"running","planEnabled":false}),
        "configuration",
        "execution settings",
      ),
      (
        "runtime/prompt_snapshot",
        json!({"model":{"providerId":"snapshot-provider","modelId":"snapshot-model"},
        "system":[{"role":"system","content":"system content ".repeat(500)}]}),
        "context",
        "prompt snapshot",
      ),
      (
        "runtime/prompt_snapshot",
        json!({"cleared":true}),
        "context",
        "prompt snapshot cleared",
      ),
      (
        "runtime/workspace_file_rewind",
        json!({"eventId":"rewind","payload":{"rewindId":"rewind"}}),
        "context",
        "workspace file rewind",
      ),
      (
        "runtime/dynamic_workflow_activation",
        json!({"activated":true,"source":"command"}),
        "configuration",
        "dynamic workflow activation",
      ),
      (
        "runtime/session_features",
        json!({"features":["tool_search_called"]}),
        "diagnostic",
        "session feature usage",
      ),
    ] {
      let before = normalizer.clone();
      let event = normalizer.normalize_session_entry(OpenCodeSessionEntryRow {
        id: "entry".into(),
        native_type: native_type.into(),
        time_created: Some(1),
        data: data.clone(),
      });
      assert_eq!(normalizer, before);
      let AgentEvent::Metadata(event) = event else {
        panic!("routine entry must be passive metadata");
      };
      assert_eq!(serde_json::to_value(event.kind).unwrap(), json!(kind));
      assert_eq!(event.native_type, native_type);
      assert_eq!(event.summary, summary);
      assert!(event.summary.len() < 100);
      assert_eq!(event.native, json!({"id":"entry","type":native_type,"data":data}));
    }
    for native_type in ["runtime/future_entry", "target_completion_verification"] {
      assert!(matches!(
        normalizer.normalize_session_entry(OpenCodeSessionEntryRow {
          id: "unknown".into(),
          native_type: native_type.into(),
          time_created: Some(1),
          data: json!({"future":true}),
        }),
        AgentEvent::Unknown(_)
      ));
    }
  }

  #[test]
  fn current_selection_matches_native_strict_schema_and_trimming() {
    assert_eq!(
      selection(&json!({"providerId":" provider ","modelId":" model ",
      "options":{"reasoningLevel":" high "}})),
      Some((Some("provider".into()), Some("model".into()), Some("high".into())))
    );
    assert_eq!(
      selection(&json!({"providerId":"\u{feff}provider\u{00a0}","modelId":"model"})),
      Some((Some("provider".into()), Some("model".into()), None))
    );
    for invalid in [
      Value::Null,
      json!(false),
      json!({}),
      json!({"providerId":"provider","modelId":" "}),
      json!({"providerId":"provider","modelId":"model","extra":true}),
      json!({"providerId":"provider","modelId":"model","options":null}),
      json!({"providerId":"provider","modelId":"model","options":{"reasoningLevel":null}}),
      json!({"providerId":"provider","modelId":"model","options":{"future":true}}),
    ] {
      assert!(selection(&invalid).is_none(), "{invalid}");
    }
  }

  #[test]
  fn explicit_invalid_current_members_block_legacy_model_fallback() {
    assert_eq!(
      message_model(
        &json!({"role":"user","modelSelection":null,
      "model":{"providerID":"stale","modelID":"old"}}),
        false
      ),
      Some((None, None, None))
    );
    assert_eq!(
      message_model(
        &json!({"role":"assistant","reasoningLevel":"high",
      "providerID":"stale","modelID":"old"}),
        false
      ),
      Some((None, None, Some("high".into())))
    );
  }
}
