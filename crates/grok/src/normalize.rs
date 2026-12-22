use serde_json::{Value, json};
use std::collections::HashMap;
use tokn_grok_protocol::rollout::{is_provider_update, params, tag, update};
use tokn_session_core::*;

fn string(value: &Value, key: &str) -> Option<String> {
  value[key].as_str().map(str::to_owned)
}
fn time(row: &Value) -> Option<String> {
  params(row)["_meta"]["agentTimestampMs"]
    .as_i64()
    .and_then(chrono::DateTime::from_timestamp_millis)
    .or_else(|| {
      row["timestamp"]
        .as_i64()
        .and_then(|seconds| chrono::DateTime::from_timestamp(seconds, 0))
    })
    .map(|value| value.to_rfc3339())
}

/// Same progressive prompt-run rule as native `filter_rewind_by`: after the
/// first promptIndex only marked user runs count, and host turns never count.
fn active_rows(rows: &[Value]) -> Vec<usize> {
  let mut kept = Vec::new();
  let mut starts = Vec::new();
  let (mut seen_marker, mut in_user, mut previous_index) = (false, false, None);
  for (index, row) in rows.iter().enumerate() {
    let value = update(row);
    if is_provider_update(row) && tag(row) == Some("rewind_marker") {
      if let Some(target) = value["target_prompt_index"]
        .as_u64()
        .and_then(|value| usize::try_from(value).ok())
      {
        kept.truncate(starts.get(target).copied().unwrap_or(kept.len()));
        starts.truncate(target);
        in_user = false;
        previous_index = None;
        continue;
      }
    }
    if !is_provider_update(row) && tag(row) == Some("user_message_chunk") && value["_meta"]["hostTurn"] != true {
      let prompt_index = value["_meta"]["promptIndex"].as_u64();
      if prompt_index.is_some() {
        seen_marker = true;
      }
      let new_run = !in_user || ((seen_marker || prompt_index.is_some()) && prompt_index != previous_index);
      if new_run && (!seen_marker || prompt_index.is_some()) {
        starts.push(kept.len());
      }
      previous_index = prompt_index;
      in_user = true;
    } else {
      in_user = false;
      previous_index = None;
    }
    kept.push(index);
  }
  kept
}

struct Group {
  start: usize,
  key: String,
  event: AgentEvent,
}
struct Tool {
  name: Option<String>,
  kind: ToolKind,
  input: Option<Value>,
}

pub(crate) fn normalize(reference: &SessionRef, rows: &[Value], positions: &[usize]) -> (Vec<Vec<AgentEvent>>, usize) {
  let mut normalizer = Normalizer {
    reference,
    batches: vec![Vec::new(); rows.len()],
    group: None,
    tools: HashMap::new(),
    response_id: None,
    response_model: None,
    current_prompt: None,
    last_assistant: None,
  };
  // A completion can change the delivery of the preceding assistant row.
  // Only a completion that closed its prompt makes that prefix immutable.
  let mut sealed = 0;
  for index in active_rows(rows) {
    normalizer.row(&rows[index], index, positions[index]);
    if normalizer.current_prompt.is_none()
      && normalizer.batches[index]
        .iter()
        .any(|event| matches!(event, AgentEvent::Lifecycle(_)))
    {
      sealed = index + 1;
    }
  }
  normalizer.flush();
  (normalizer.batches, sealed)
}

struct Normalizer<'a> {
  reference: &'a SessionRef,
  batches: Vec<Vec<AgentEvent>>,
  group: Option<Group>,
  tools: HashMap<String, Tool>,
  response_id: Option<String>,
  response_model: Option<ModelObservation>,
  current_prompt: Option<String>,
  last_assistant: Option<(usize, usize)>,
}

impl Normalizer<'_> {
  fn flush(&mut self) {
    if let Some(group) = self.group.take() {
      let event_index = self.batches[group.start].len();
      if matches!(&group.event, AgentEvent::Message(message) if message.role == Role::Assistant) {
        self.last_assistant = Some((group.start, event_index));
      }
      self.batches[group.start].push(group.event);
    }
  }
  fn row(&mut self, row: &Value, index: usize, position: usize) {
    let value = update(row);
    let kind = tag(row).unwrap_or("unknown");
    let native_method = row["method"].as_str();
    if native_method.is_some_and(|method| !matches!(method, "session/update" | "_x.ai/session/update")) {
      self.flush();
      self.unknown(row, index);
      return;
    }
    if let Some(prompt) = params(row)["_meta"]["promptId"].as_str() {
      if self.current_prompt.as_deref().is_some_and(|old| old != prompt) {
        self.flush();
        self.last_assistant = None;
        self.response_id = None;
        self.response_model = None;
      }
      self.current_prompt = Some(prompt.to_owned());
    }
    if !is_provider_update(row)
      && matches!(
        kind,
        "user_message_chunk" | "agent_message_chunk" | "agent_thought_chunk"
      )
    {
      self.chunk(row, index, position, kind);
      return;
    }
    self.flush();
    if !is_provider_update(row) {
      match kind {
        "tool_call" | "tool_call_update" if value["toolCallId"].is_string() => {
          self.tool(row, index);
          return;
        }
        "available_commands_update" if value["availableCommands"].is_array() => {
          self.metadata(row, index, MetadataKind::Configuration, "Available commands");
          return;
        }
        "config_option_update" if value["configOptions"].is_array() => {
          self.metadata(row, index, MetadataKind::Configuration, "Session configuration");
          return;
        }
        "current_mode_update" if value["currentModeId"].is_string() => {
          self.metadata(row, index, MetadataKind::Configuration, "Session mode");
          return;
        }
        "session_info_update" => {
          self.metadata(row, index, MetadataKind::Session, "Session information");
          return;
        }
        _ => {
          self.unknown(row, index);
          return;
        }
      }
    }
    match kind {
      "response_started" if optional_strings(value, &["message_id", "model"]) => {
        self.response_id = string(value, "message_id");
        self.response_model = ResponseMetadata::recorded_model(None, value["model"].as_str(), ModelOrigin::Response);
        self.metadata(row, index, MetadataKind::Stream, "Model response started");
      }
      "response_completed" if optional_strings(value, &["message_id", "stop_reason", "signature", "stop_sequence"]) => {
        self.response_id = None;
        self.response_model = None;
        self.metadata(row, index, MetadataKind::Stream, "Model response completed");
      }
      "reasoning_completed" if optional_strings(value, &["signature"]) => {
        self.metadata(row, index, MetadataKind::Stream, "Reasoning block completed")
      }
      "turn_completed" if value["prompt_id"].is_string() && value["stop_reason"].is_string() => {
        self.completed(row, index)
      }
      "model_changed" if value["model_id"].is_string() => {
        self.batches[index].push(AgentEvent::ProviderChanged(ProviderChanged {
          provider: Provider::Grok,
          session_id: Some(self.reference.id.clone()),
          native_id: None,
          native_parent_id: None,
          model_provider: None,
          model_id: string(value, "model_id"),
          model_origin: Some(ModelOrigin::Selection),
          thinking_level: string(value, "reasoning_effort"),
          timestamp: time(row),
        }));
      }
      "auto_compact_started" if value["tokens_used"].is_u64() && value["context_window"].is_u64() => {
        self.compaction(row, index, CompactionState::Started)
      }
      "auto_compact_completed" if value["tokens_after"].is_u64() => {
        self.compaction(row, index, CompactionState::Completed)
      }
      "auto_compact_failed" if value["error"].is_string() => self.compaction(row, index, CompactionState::Failed),
      "auto_compact_cancelled" if value["reason"].is_string() => {
        self.compaction(row, index, CompactionState::Interrupted)
      }
      "compaction_checkpoint" if value["checkpoint_file"].is_string() => {
        self.metadata(row, index, MetadataKind::Context, "Compaction checkpoint")
      }
      "session_summary_generated" if value["session_summary"].is_string() => {
        self.metadata(row, index, MetadataKind::Session, "Session title generated")
      }
      // These contain richer native data; retaining Unknown makes unsupported
      // workflows visible instead of pretending they are ordinary replies.
      _ => self.unknown(row, index),
    }
  }
  fn chunk(&mut self, row: &Value, index: usize, position: usize, kind: &str) {
    let value = update(row);
    let content = &value["content"];
    let text = content["_meta"]["displayText"]
      .as_str()
      .or_else(|| content["text"].as_str());
    let image = if content["type"] == "image"
      && content["mimeType"]
        .as_str()
        .is_some_and(|mime| mime.starts_with("image/"))
    {
      content["data"].as_str().map(|data| RecordedImage {
        image_id: format!("row:{position}:image"),
        mime_type: string(content, "mimeType"),
        name: None,
        source: RecordedImageSource::Base64 { data: data.into() },
      })
    } else {
      None
    };
    if !(content["type"] == "text" && text.is_some()) && image.is_none() {
      self.flush();
      self.unknown(row, index);
      return;
    }
    let host_turn = value["_meta"]["hostTurn"] == true;
    let key = format!(
      "{kind}:{}:{host_turn}:{}",
      value["_meta"]["promptIndex"],
      self.response_id.as_deref().unwrap_or("")
    );
    if self.group.as_ref().is_none_or(|group| group.key != key) {
      self.flush();
      if kind == "user_message_chunk" {
        self.last_assistant = None;
      }
      let provenance = Some(MessageProvenance {
        source: json!(kind),
        display: host_turn.then_some(false),
        native: None,
        surface_op: None,
        source_event_seqs: None,
      });
      let id = self
        .response_id
        .clone()
        .filter(|_| kind != "user_message_chunk")
        .unwrap_or_else(|| format!("row:{position}"));
      let event = if kind == "agent_thought_chunk" {
        AgentEvent::Reasoning(ReasoningEvent {
          text_update: tokn_session_core::TextUpdate::Snapshot,
          provenance,
          provider: Provider::Grok,
          session_id: Some(self.reference.id.clone()),
          message_id: Some(id),
          parent_id: None,
          phase: Phase::Finished,
          text: Some(String::new()),
          summary: None,
          redacted: None,
          encrypted_content: None,
          signature: None,
          timestamp: time(row),
        })
      } else {
        AgentEvent::Message(MessageEvent {
          text_update: tokn_session_core::TextUpdate::Snapshot,
          provenance,
          response_metadata: if kind == "agent_message_chunk" {
            ResponseMetadata::new(self.response_model.clone(), None)
          } else {
            None
          },
          provider: Provider::Grok,
          session_id: Some(self.reference.id.clone()),
          message_id: Some(id),
          parent_id: self.current_prompt.clone(),
          role: if kind == "user_message_chunk" {
            Role::User
          } else {
            Role::Assistant
          },
          delivery: MessageDelivery::Unspecified,
          phase: Phase::Finished,
          text: String::new(),
          images: Vec::new(),
          timestamp: time(row),
        })
      };
      self.group = Some(Group {
        start: index,
        key,
        event,
      });
    }
    match &mut self.group.as_mut().expect("created group").event {
      AgentEvent::Message(message) => {
        if let Some(text) = text {
          message.text.push_str(text);
        }
        message.images.extend(image);
      }
      AgentEvent::Reasoning(reasoning) => {
        if let Some(text) = text {
          reasoning.text.as_mut().expect("text group").push_str(text);
        }
      }
      _ => unreachable!(),
    }
  }
  fn tool(&mut self, row: &Value, index: usize) {
    // Text preceding a tool invocation is work commentary, not the final
    // answer merely because a subsequent failed turn has no more text.
    if tag(row) == Some("tool_call") {
      if let Some((row, event)) = self.last_assistant.take() {
        if let AgentEvent::Message(message) = &mut self.batches[row][event] {
          message.delivery = MessageDelivery::Commentary;
        }
      }
    }
    let value = update(row);
    let id = value["toolCallId"].as_str().expect("checked ID").to_owned();
    let canonical = &value["_meta"]["x.ai/tool"];
    let previous = self.tools.get(&id);
    let name = string(canonical, "name").or_else(|| previous.and_then(|tool| tool.name.clone()));
    let kind = match canonical["kind"].as_str().or_else(|| value["kind"].as_str()) {
      Some("read") => ToolKind::FileRead,
      Some("edit") => ToolKind::FileEdit,
      Some("execute") => ToolKind::Shell,
      Some("search") => ToolKind::Search,
      Some("fetch") => ToolKind::Web,
      Some("think") => ToolKind::Unknown,
      _ => previous
        .map(|tool| tool.kind)
        .unwrap_or_else(|| tool_kind_for_optional_name(name.as_deref())),
    };
    let input = value
      .get("rawInput")
      .filter(|value| !value.is_null())
      .cloned()
      .or_else(|| previous.and_then(|tool| tool.input.clone()));
    let output = value
      .get("rawOutput")
      .filter(|value| !value.is_null())
      .cloned()
      .or_else(|| value.get("content").cloned());
    let status = value["status"].as_str();
    let finished = matches!(status, Some("completed" | "failed"));
    let record_kind = if finished {
      ToolRecordKind::Result
    } else if tag(row) == Some("tool_call") {
      ToolRecordKind::Invocation
    } else {
      ToolRecordKind::Progress
    };
    self.batches[index].push(AgentEvent::ToolCall(ToolCallEvent {
      provider: Provider::Grok,
      session_id: Some(self.reference.id.clone()),
      turn_id: self.current_prompt.clone(),
      message_id: self.response_id.clone(),
      parent_id: None,
      record_kind,
      tool_call_id: Some(id.clone()),
      provider_tool_name: name.clone(),
      tool_name: name,
      tool_kind: kind,
      transport: Some(ToolTransport::Native),
      summary: tool_summary_for_kind_io(kind, input.as_ref(), output.as_ref()),
      phase: if finished {
        Phase::Finished
      } else if record_kind == ToolRecordKind::Invocation {
        Phase::Started
      } else {
        Phase::Updated
      },
      input: input.clone(),
      output,
      images: tool_images(value),
      is_error: status.map(|status| status == "failed"),
      native: Some(row.clone()),
      timestamp: time(row),
    }));
    self.tools.insert(
      id,
      Tool {
        name: string(canonical, "name").or_else(|| previous.and_then(|tool| tool.name.clone())),
        kind,
        input,
      },
    );
  }
  fn completed(&mut self, row: &Value, index: usize) {
    let value = update(row);
    let prompt = value["prompt_id"].as_str().expect("validated prompt");
    let stop = value["stop_reason"].as_str().expect("validated stop");
    let outcome = match stop {
      "end_turn" | "stop_sequence" => Some(LifecycleOutcome::Completed),
      "cancelled" => Some(LifecycleOutcome::Cancelled),
      "max_tokens" => Some(LifecycleOutcome::TokenLimit),
      "error" | "rate_limit" => Some(LifecycleOutcome::Failed),
      _ => None,
    };
    if self.current_prompt.as_deref().is_none_or(|current| current == prompt) {
      if let Some((row, event)) = self.last_assistant.take() {
        if let AgentEvent::Message(message) = &mut self.batches[row][event] {
          message.delivery = MessageDelivery::Final;
        }
      }
      self.current_prompt = None;
      self.response_id = None;
      self.response_model = None;
    }
    self.batches[index].push(AgentEvent::Lifecycle(LifecycleEvent {
      provider: Provider::Grok,
      session_id: Some(self.reference.id.clone()),
      turn_id: prompt.into(),
      step_id: None,
      scope: LifecycleScope::Turn,
      phase: Phase::Finished,
      outcome,
      native: row.clone(),
      timestamp: time(row),
    }));
    if matches!(stop, "error" | "rate_limit") {
      self.batches[index].push(AgentEvent::Error(ErrorEvent {
        provider: Provider::Grok,
        session_id: Some(self.reference.id.clone()),
        message: value["agent_result"]
          .as_str()
          .filter(|message| !message.trim().is_empty())
          .unwrap_or(if stop == "rate_limit" {
            "Grok request was rate limited"
          } else {
            "Grok turn failed"
          })
          .to_owned(),
        native: Some(row.clone()),
        timestamp: time(row),
      }));
    }
    let usage = &value["usage"];
    if let (Some(input_tokens), Some(output_tokens)) = (usage["inputTokens"].as_u64(), usage["outputTokens"].as_u64()) {
      self.batches[index].push(AgentEvent::Usage(UsageEvent {
        kind: UsageKind::OperationTotal,
        provider: Provider::Grok,
        session_id: Some(self.reference.id.clone()),
        turn_id: Some(prompt.into()),
        step_id: None,
        message_id: None,
        record_id: Some(format!("turn:{prompt}")),
        input_tokens,
        output_tokens,
        total_tokens: usage["totalTokens"].as_u64(),
        cache_read_tokens: usage["cachedReadTokens"].as_u64(),
        cache_write_tokens: usage["cacheCreationTokens"].as_u64(),
        reasoning_tokens: usage["reasoningTokens"].as_u64(),
        native: usage.clone(),
        timestamp: time(row),
      }));
    }
  }
  fn compaction(&mut self, row: &Value, index: usize, state: CompactionState) {
    let value = update(row);
    let mut event = CompactionEvent::new(Provider::Grok, Some(self.reference.id.clone()), state);
    event.timestamp = time(row);
    event.turn_id = self.current_prompt.clone();
    event.reason = string(value, "reason").or_else(|| string(value, "error"));
    event.summary = string(value, "summary_preview");
    if let Some(tokens) = value["tokens_used"]
      .as_u64()
      .or_else(|| value["tokens_before"].as_u64())
    {
      event.tokens(CompactionTokenScope::ContextBefore, tokens, None);
    }
    if let Some(tokens) = value["tokens_after"].as_u64() {
      event.tokens(CompactionTokenScope::ContextAfter, tokens, None);
    }
    self.batches[index].push(AgentEvent::Compaction(event));
  }
  fn metadata(&mut self, row: &Value, index: usize, kind: MetadataKind, summary: &str) {
    self.batches[index].push(AgentEvent::Metadata(MetadataEvent {
      provider: Provider::Grok,
      session_id: Some(self.reference.id.clone()),
      kind,
      native_type: tag(row).unwrap_or("unknown").into(),
      summary: summary.into(),
      native: row.clone(),
      timestamp: time(row),
    }));
  }
  fn unknown(&mut self, row: &Value, index: usize) {
    self.batches[index].push(AgentEvent::Unknown(UnknownEvent {
      provider: Provider::Grok,
      session_id: Some(self.reference.id.clone()),
      native_type: tag(row).map(str::to_owned).or_else(|| string(row, "method")),
      native: Some(row.clone()),
      timestamp: time(row),
    }));
  }
}

fn optional_strings(value: &Value, keys: &[&str]) -> bool {
  keys
    .iter()
    .all(|key| value.get(*key).is_none_or(|field| field.is_null() || field.is_string()))
}

fn tool_images(value: &Value) -> Vec<RecordedImage> {
  value["content"]
    .as_array()
    .into_iter()
    .flatten()
    .enumerate()
    .filter_map(|(index, item)| {
      let image = &item["content"];
      if item["type"] != "content" || image["type"] != "image" {
        return None;
      }
      let mime = image["mimeType"].as_str().filter(|mime| mime.starts_with("image/"))?;
      let data = image["data"].as_str()?;
      Some(RecordedImage {
        image_id: format!("tool-image:{index}"),
        mime_type: Some(mime.into()),
        name: None,
        source: RecordedImageSource::Base64 { data: data.into() },
      })
    })
    .collect()
}
