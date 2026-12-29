//! Public app-server items, independent of the shape of persisted JSONL.
//! Completed items supersede their text fragments in the engine. A turn
//! summary must never repeat items already delivered by the notification pump.
use super::*;
pub use tokn_codex_protocol::rpc::{ThreadHistoryContext, ThreadTurnsPage, Turn};
use tokn_session_core::{
  LifecycleEvent, LifecycleOutcome, LifecycleScope, MetadataEvent, MetadataKind, NormalizedRecord, TextUpdate,
  UsageEvent, UsageKind,
};
mod item;
#[cfg(test)]
mod tests;

pub struct Transcript {
  session: String,
  native: bool,
  active: Option<String>,
  completed: HashSet<String>,
  started: HashMap<String, MessageDelivery>,
  closed: VecDeque<String>,
}

impl Transcript {
  pub fn reset(&mut self) {
    self.active = None;
    self.completed.clear();
    self.started.clear();
    self.closed.clear();
  }

  pub fn new(session: &str, native: bool) -> Self {
    Self {
      session: session.to_owned(),
      native,
      active: None,
      completed: HashSet::new(),
      started: HashMap::new(),
      closed: VecDeque::new(),
    }
  }

  pub fn context(&self, context: ThreadHistoryContext, beginning: bool) -> Result<NormalizedRecord, String> {
    if context.id != self.session {
      return Err("Wrong Codex thread context".into());
    }
    let mut events = Vec::new();
    if beginning {
      events.push(AgentEvent::SessionStarted(SessionStarted {
        provider: Provider::Codex,
        session_id: self.session.clone(),
        cwd: context.cwd.clone(),
        timestamp: context
          .created_at
          .and_then(|s| s.checked_mul(1000))
          .map(|n| n.to_string()),
      }));
    }
    if let Some(model) = context.model.as_deref().filter(|id| !id.is_empty()) {
      events.push(self.model(model, context.model_provider.clone()));
    }
    let native = serde_json::to_value(context).map_err(|e| e.to_string())?;
    Ok(self.record("rpc.thread".into(), native, events))
  }

  fn model(&self, model: &str, provider: Option<String>) -> AgentEvent {
    AgentEvent::ProviderChanged(ProviderChanged {
      provider: Provider::Codex,
      session_id: Some(self.session.clone()),
      native_id: None,
      native_parent_id: None,
      model_origin: Some(tokn_session_core::ModelOrigin::Selection),
      model_provider: provider,
      model_id: Some(model.into()),
      thinking_level: None,
      timestamp: None,
    })
  }

  fn record(&self, record_id: String, native: Value, events: Vec<AgentEvent>) -> NormalizedRecord {
    let mut row = NormalizedRecord {
      record_id,
      native: self.native.then_some(native),
      events,
    };
    row.redact_native();
    row
  }

  /// Append a complete native turn in chronological order. Keep the item
  /// payloads on their own records so a lifecycle row never embeds the body.
  pub fn turn(&mut self, mut turn: Turn) -> Result<Vec<NormalizedRecord>, String> {
    let items = std::mem::take(&mut turn.items);
    let id = turn.id.clone();
    let finished = turn.status != "inProgress";
    let native = serde_json::to_value(turn).map_err(|e| e.to_string())?;
    let mut rows = Vec::with_capacity(items.len() + 2);
    let prefix = format!("rpc.turn.{}", serde_json::to_string(&id).unwrap());
    let start = self.lifecycle(&id, &native, true);
    rows.push(self.record(format!("{prefix}.start"), native.clone(), start));
    let count = items.len();
    for (i, item) in items.into_iter().enumerate() {
      // Text items have no status field. On an active page the trailing
      // snapshot can still be streaming. Keep its ID open for later deltas
      // and the authoritative item/completed snapshot.
      let streaming = !finished
        && i + 1 == count
        && item["completedAtMs"].is_null()
        && matches!(item["type"].as_str(), Some("agentMessage" | "plan" | "reasoning"))
        && item["delivery"].is_null();
      let phase = if streaming || item["status"] == "inProgress" {
        Phase::Started
      } else {
        Phase::Finished
      };
      let timestamp = item_time(&item);
      let events = self.item(&id, &item, phase, timestamp);
      rows.push(self.record(format!("{prefix}.item.{i}"), item, events));
    }
    if finished {
      let end = self.lifecycle(&id, &native, false);
      rows.push(self.record(format!("{prefix}.end"), native, end));
    }
    Ok(rows)
  }

  pub fn notification(&mut self, revision: u64, frame: Value) -> Result<NormalizedRecord, String> {
    let p = &frame["params"];
    if p["threadId"] != self.session || frame.get("id").is_some() {
      return Err("Codex notification does not belong to this thread".into());
    }
    let method = frame["method"].as_str().ok_or("Missing Codex notification method")?;
    let events = self.events(method, p).unwrap_or_else(|| {
      vec![unknown_event(
        Some(self.session.clone()),
        Some(format!("rpc.{method}")),
        Some(p.clone()),
        item_time(p),
      )]
    });
    Ok(self.record(format!("rpc.event.{revision}"), frame, events))
  }

  fn events(&mut self, method: &str, p: &Value) -> Option<Vec<AgentEvent>> {
    let session_id = Some(self.session.clone());
    let turn = || p["turnId"].as_str().filter(|id| !id.is_empty());
    let one = |event| Some(vec![event]);
    match method {
      "turn/started" | "turn/completed" => {
        let native = &p["turn"];
        let id = native["id"].as_str().filter(|s| !s.is_empty())?;
        if self.closed.iter().any(|s| s == id) {
          return Some(vec![]);
        }
        let starting = method == "turn/started";
        let mut header = native.clone();
        header.as_object_mut()?.remove("items");
        let mut events = vec![];
        if starting && self.active.as_deref() != Some(id) {
          events.extend(self.lifecycle(id, &header, true));
        }
        if !starting {
          // Some servers only send a final item in the turn receipt.
          if let Some(items) = native["items"].as_array() {
            for item in items {
              events.extend(self.item(id, item, Phase::Finished, item_time(item)));
            }
          }
          events.extend(self.lifecycle(id, &header, false));
        }
        Some(events)
      }
      "item/started" | "item/completed" => {
        let phase = if method == "item/started" {
          Phase::Started
        } else {
          Phase::Finished
        };
        Some(self.item(turn()?, &p["item"], phase, item_time(p)))
      }
      "item/agentMessage/delta"
      | "item/plan/delta"
      | "item/reasoning/summaryTextDelta"
      | "item/reasoning/textDelta"
      | "item/commandExecution/outputDelta"
      | "item/fileChange/outputDelta" => {
        let id = string_field(p, "itemId")?;
        let turn = turn()?;
        if self.closed.iter().any(|s| s == turn)
          || (self.active.as_deref() == Some(turn) && self.completed.contains(&id))
        {
          return Some(vec![]);
        }
        let text = p["delta"].as_str()?.to_owned();
        if method.contains("/reasoning/") {
          return one(reasoning(session_id, id, Phase::Delta, text, None));
        }
        if method.ends_with("/outputDelta") {
          return one(item::output_delta(session_id, turn, id, method, text));
        }
        let delivery = if method == "item/plan/delta" {
          MessageDelivery::Commentary
        } else {
          self.started.get(&id).copied().unwrap_or(MessageDelivery::Unspecified)
        };
        one(assistant(session_id, id, Phase::Delta, delivery, text, None))
      }
      "thread/settings/updated" => {
        let settings = &p["threadSettings"];
        Some(
          settings["model"]
            .as_str()
            .map(|model| self.model(model, string_field(settings, "modelProvider")))
            .into_iter()
            .collect(),
        )
      }
      "thread/tokenUsage/updated" => {
        let total = &p["tokenUsage"]["total"];
        one(AgentEvent::Usage(UsageEvent {
          provider: Provider::Codex,
          kind: UsageKind::SessionSnapshot,
          session_id,
          turn_id: string_field(p, "turnId"),
          step_id: None,
          message_id: None,
          record_id: None,
          input_tokens: total["inputTokens"].as_u64()?,
          output_tokens: total["outputTokens"].as_u64()?,
          total_tokens: total["totalTokens"].as_u64(),
          cache_read_tokens: total["cachedInputTokens"].as_u64(),
          cache_write_tokens: total["cacheWriteInputTokens"].as_u64(),
          reasoning_tokens: total["reasoningOutputTokens"].as_u64(),
          native: p["tokenUsage"].clone(),
          timestamp: None,
        }))
      }
      "thread/goal/updated" | "thread/goal/cleared" => one(AgentEvent::GoalUpdated(GoalUpdated {
        provider: Provider::Codex,
        session_id,
        turn_id: string_field(p, "turnId"),
        goal: if method.ends_with("updated") {
          Some(p.get("goal")?.clone())
        } else {
          None
        },
        timestamp: None,
      })),
      "error" if p["willRetry"] == true => one(AgentEvent::Metadata(MetadataEvent {
        provider: Provider::Codex,
        session_id,
        native_type: "rpc.error".into(),
        kind: MetadataKind::Diagnostic,
        summary: diagnostics::error_message(&p["error"])?,
        native: p.clone(),
        timestamp: None,
      })),
      "error" => Some(diagnostics::error(session_id, &p["error"], p, "error", None)),
      _ => None,
    }
  }

  fn lifecycle(&mut self, turn: &str, header: &Value, starting: bool) -> Vec<AgentEvent> {
    if starting {
      self.active = Some(turn.to_owned());
    } else {
      self.active = None;
      if self.closed.len() == 32 {
        self.closed.pop_front();
      }
      self.closed.push_back(turn.to_owned());
    }
    self.started.clear();
    self.completed.clear();
    let outcome = if starting {
      None
    } else {
      match header["status"].as_str() {
        Some("completed") => Some(LifecycleOutcome::Completed),
        Some("interrupted") => Some(LifecycleOutcome::Interrupted),
        Some("cancelled" | "canceled") => Some(LifecycleOutcome::Cancelled),
        Some("failed") => Some(LifecycleOutcome::Failed),
        _ => None,
      }
    };
    let timestamp = header[if starting { "startedAt" } else { "completedAt" }]
      .as_i64()
      .and_then(|s| s.checked_mul(1000))
      .map(|ms| ms.to_string());
    let mut events = Vec::new();
    if !starting
      && outcome == Some(LifecycleOutcome::Failed)
      && let Some(message) = diagnostics::error_message(&header["error"])
    {
      events.push(AgentEvent::Error(ErrorEvent {
        provider: Provider::Codex,
        session_id: Some(self.session.clone()),
        message,
        native: Some(header["error"].clone()),
        timestamp: timestamp.clone(),
      }));
    }
    events.push(AgentEvent::Lifecycle(LifecycleEvent {
      provider: Provider::Codex,
      session_id: Some(self.session.clone()),
      turn_id: turn.to_owned(),
      step_id: None,
      scope: LifecycleScope::Turn,
      phase: if starting { Phase::Started } else { Phase::Finished },
      outcome,
      native: header.clone(),
      timestamp,
    }));
    events
  }
}

fn item_time(value: &Value) -> Option<String> {
  value["completedAtMs"]
    .as_i64()
    .or_else(|| value["startedAtMs"].as_i64())
    .map(|n| n.to_string())
}

fn assistant(
  session: Option<String>,
  id: String,
  phase: Phase,
  delivery: MessageDelivery,
  text: String,
  timestamp: Option<String>,
) -> AgentEvent {
  let mut event = message_event(session, Some(id), Role::Assistant, phase, text, timestamp);
  if let AgentEvent::Message(message) = &mut event {
    message.delivery = delivery;
  }
  event
}

fn reasoning(
  session_id: Option<String>,
  id: String,
  phase: Phase,
  text: String,
  timestamp: Option<String>,
) -> AgentEvent {
  AgentEvent::Reasoning(ReasoningEvent {
    provider: Provider::Codex,
    session_id,
    message_id: Some(id),
    parent_id: None,
    phase,
    text_update: if phase == Phase::Delta {
      TextUpdate::Append
    } else {
      TextUpdate::Snapshot
    },
    text: Some(text),
    summary: None,
    redacted: None,
    encrypted_content: None,
    signature: None,
    provenance: None,
    timestamp,
  })
}
