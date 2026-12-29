use super::*;
use tokn_session_core::{CompactionEvent, CompactionState};

impl Transcript {
  pub(super) fn item(&mut self, turn: &str, item: &Value, phase: Phase, timestamp: Option<String>) -> Vec<AgentEvent> {
    let kind = item["type"].as_str().unwrap_or("unknown");
    let fallback = || {
      vec![unknown_event(
        Some(self.session.clone()),
        Some(format!("rpc.item.{kind}")),
        Some(item.clone()),
        timestamp.clone(),
      )]
    };
    let Some(id) = string_field(item, "id").filter(|s| s.len() <= 512) else {
      return fallback();
    };
    if self.closed.iter().any(|s| s == turn) {
      return vec![];
    }
    if self.active.as_deref() != Some(turn) {
      self.active = Some(turn.to_owned());
      self.started.clear();
      self.completed.clear();
    }
    if self.completed.contains(&id) {
      return vec![];
    }
    let delivery = match (kind, item["phase"].as_str()) {
      ("plan", _) => MessageDelivery::Commentary,
      (_, Some("finalAnswer")) => MessageDelivery::Final,
      (_, phase) => codex_message_delivery(phase),
    };
    // User items are already complete when announced. Their completion is
    // an acknowledgement of the same prompt, including on a native steer.
    if phase == Phase::Finished || kind == "userMessage" {
      self.completed.insert(id.clone());
    } else if self.started.insert(id.clone(), delivery).is_some() {
      return vec![];
    }
    let session_id = Some(self.session.clone());
    let time = timestamp.clone();
    let event = match kind {
      "userMessage" => {
        let mut user = item.clone();
        user["type"] = json!("UserMessage");
        if let Some(blocks) = user["content"].as_array_mut() {
          for block in blocks {
            match block["type"].as_str() {
              Some("localImage") => block["type"] = json!("local_image"),
              Some("image") if block["url"].is_string() => block["image_url"] = block["url"].take(),
              Some("image") if block["fileId"].is_string() => block["file_id"] = block["fileId"].take(),
              Some("localAudio") => block["type"] = json!("local_audio"),
              Some("audio") if block["url"].is_string() => block["audio_url"] = block["url"].take(),
              _ => {}
            }
          }
        }
        let payload = json!({"type":"item_completed","thread_id":self.session,"turn_id":turn,"item":user});
        return async_replies::from_payload(&payload, session_id.clone(), time.clone())
          .unwrap_or_else(|| normalize_item_lifecycle(session_id, &payload, Phase::Finished, time));
      }
      "agentMessage" | "plan" => {
        let Some(text) = item["text"].as_str() else {
          return fallback();
        };
        if item["delivery"] == "async" || !item["questions"].is_null() {
          if phase == Phase::Started {
            return vec![];
          }
          let payload = json!({"item":item, "thread_id": self.session, "turn_id":turn});
          return questions::async_message(session_id, item, &payload, text.into(), phase, time)
            .map(|event| vec![event])
            .unwrap_or_else(fallback);
        }
        if text.is_empty() {
          return vec![];
        }
        assistant(session_id, id, phase, delivery, text.into(), time)
      }
      "reasoning" => {
        let mut lines = Vec::new();
        for name in ["summary", "content"] {
          if item[name].is_null() {
            continue;
          }
          let Some(blocks) = item[name].as_array() else {
            return fallback();
          };
          for part in blocks {
            let Some(text) = part.as_str() else { return fallback() };
            if !text.is_empty() {
              lines.push(text);
            }
          }
        }
        if lines.is_empty() {
          return vec![];
        }
        reasoning(session_id, id, phase, lines.join("\n"), time)
      }
      "contextCompaction" => AgentEvent::Compaction(CompactionEvent {
        provider: Provider::Codex,
        session_id,
        compaction_id: Some(id),
        turn_id: Some(turn.into()),
        state: if phase == Phase::Finished {
          CompactionState::Completed
        } else {
          CompactionState::Started
        },
        timestamp: time,
        trigger: None,
        reason: None,
        provider_phase: None,
        summary: None,
        summary_opaque: false,
        model_provider: None,
        model_id: None,
        context: Default::default(),
        measurements: vec![],
        source_refs: vec![],
      }),
      "subAgentActivity" => {
        if phase != Phase::Finished {
          return vec![];
        }
        let (Some(target), Some(activity)) = (string_field(item, "agentThreadId"), string_field(item, "kind")) else {
          return fallback();
        };
        AgentEvent::AgentActivity(AgentActivity {
          provider: Provider::Codex,
          session_id,
          event_id: Some(id),
          actor_session_id: None,
          actor_agent_path: None,
          target_session_id: Some(target),
          target_agent_path: string_field(item, "agentPath"),
          kind: activity,
          communication: None,
          occurred_at_ms: time.as_ref().and_then(|v| v.parse().ok()),
          native: Some(item.clone()),
          timestamp: time,
        })
      }
      "enteredReviewMode" | "exitedReviewMode" | "hookPrompt" => AgentEvent::Metadata(MetadataEvent {
        provider: Provider::Codex,
        session_id,
        kind: MetadataKind::Context,
        native_type: format!("rpc.item.{kind}"),
        summary: kind.to_owned(),
        native: item.clone(),
        timestamp: time,
      }),
      _ => {
        let Some(tool) = tool(session_id, turn, id, item, phase, time) else {
          return fallback();
        };
        tool
      }
    };
    vec![event]
  }
}

fn tool(
  session_id: Option<String>,
  turn: &str,
  id: String,
  item: &Value,
  phase: Phase,
  timestamp: Option<String>,
) -> Option<AgentEvent> {
  let finished = phase == Phase::Finished;
  let kind = item["type"].as_str()?;
  let mut images = Vec::new();
  let (name, input, output) = match kind {
    "commandExecution" => (
      "exec_command".to_string(),
      json!({"cmd":item["command"].as_str()?,"cwd":item["cwd"]}),
      json!({"aggregated_output":item["aggregatedOutput"],"exit_code":item["exitCode"]}),
    ),
    "fileChange" => (
      "apply_patch".into(),
      json!({"changes":item.get("changes")?}),
      json!({"status":item["status"]}),
    ),
    "mcpToolCall" => {
      let name = format!("mcp__{}__{}", item["server"].as_str()?, item["tool"].as_str()?);
      let output = if item["error"].is_null() {
        item["result"].clone()
      } else {
        item["error"].clone()
      };
      images = images::output_images(&output);
      (name, item["arguments"].clone(), output)
    }
    "dynamicToolCall" => (
      string_field(item, "tool")?,
      Value::Null,
      json!({"status":item["status"]}),
    ),
    "collabAgentToolCall" => (
      string_field(item, "tool")?,
      json!({
        "prompt":item["prompt"], "receivers":item["receiverThreadIds"]
      }),
      item["agentsStates"].clone(),
    ),
    "webSearch" => (
      "web_search".into(),
      json!({"query":item["query"]}),
      item["results"].clone(),
    ),
    "imageView" => {
      images = images::path_images(item["path"].as_str());
      ("view_image".into(), json!({"path":item["path"]}), Value::Null)
    }
    "imageGeneration" => {
      images = images::generated_images(images::generated_image(item), item["savedPath"].as_str());
      (
        "image_generation".into(),
        json!({"prompt":item["revisedPrompt"]}),
        json!({"status":item["status"]}),
      )
    }
    "sleep" => ("sleep".into(), json!({"duration_ms":item["durationMs"]}), Value::Null),
    "functionCallOutput" => (string_field(item, "name")?, Value::Null, item["output"].clone()),
    _ => return None,
  };
  let tool_kind = if kind == "collabAgentToolCall" {
    ToolKind::Task
  } else {
    tool_kind_for_name(&name)
  };
  let input = (!input.is_null()).then_some(input);
  let output = (finished && !output.is_null()).then_some(output);
  let summary = if kind == "fileChange" {
    Some(ToolSummary::FileEdit {
      path: item["changes"]
        .as_array()
        .and_then(|changes| changes.first())
        .and_then(|change| string_field(change, "path")),
      added: None,
      removed: None,
    })
  } else {
    tool_summary_for_io(Some(&name), input.as_ref(), output.as_ref())
  };
  let failed = matches!(item["status"].as_str(), Some("failed" | "declined" | "cancelled"))
    || item["success"] == false
    || item["exitCode"].as_i64().is_some_and(|code| code != 0)
    || item["result"]["isError"] == true
    || !item["error"].is_null();
  Some(AgentEvent::ToolCall(ToolCallEvent {
    provider: Provider::Codex,
    session_id,
    turn_id: Some(turn.into()),
    message_id: None,
    parent_id: None,
    record_kind: if finished {
      ToolRecordKind::Snapshot
    } else {
      ToolRecordKind::Invocation
    },
    tool_call_id: Some(id),
    provider_tool_name: None,
    tool_name: Some(name),
    tool_kind,
    transport: None,
    summary,
    phase,
    input,
    output,
    images,
    is_error: finished.then_some(failed),
    native: None,
    timestamp,
  }))
}

pub(super) fn output_delta(
  session_id: Option<String>,
  turn: &str,
  id: String,
  method: &str,
  delta: String,
) -> AgentEvent {
  let (name, tool_kind) = if method == "item/commandExecution/outputDelta" {
    ("exec_command", ToolKind::Shell)
  } else {
    ("apply_patch", ToolKind::FileEdit)
  };
  AgentEvent::ToolCall(ToolCallEvent {
    provider: Provider::Codex,
    session_id,
    turn_id: Some(turn.into()),
    message_id: None,
    parent_id: None,
    record_kind: ToolRecordKind::Progress,
    tool_call_id: Some(id),
    provider_tool_name: None,
    tool_name: Some(name.into()),
    tool_kind,
    transport: None,
    summary: None,
    phase: Phase::Delta,
    input: None,
    output: Some(Value::String(delta)),
    images: vec![],
    is_error: None,
    native: None,
    timestamp: None,
  })
}
