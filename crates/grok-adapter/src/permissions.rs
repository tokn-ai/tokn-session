use super::*;
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, VecDeque};

const MAX_PENDING: usize = 64;
const MAX_TOOL_GENERATIONS: usize = 1024;
const MAX_RETIRED: usize = 4096;

#[derive(Default)]
pub(super) struct Permissions {
  records: BTreeMap<String, Record>,
  tool_generations: BTreeMap<(String, String), String>,
  retired: BTreeSet<String>,
  retirement_order: VecDeque<String>,
}
struct Record {
  session: String,
  generation: String,
  tool: String,
  envelope: Value,
  fingerprint: String,
  allow: Option<String>,
  deny: Option<String>,
  public: PendingInteraction,
  dispatched: bool,
}
impl Permissions {
  fn retire(&mut self, key: String) {
    self.records.remove(&key);
    if self.retired.insert(key.clone()) {
      self.retirement_order.push_back(key);
    }
    while self.retirement_order.len() > MAX_RETIRED {
      if let Some(key) = self.retirement_order.pop_front() {
        self.retired.remove(&key);
      }
    }
  }
}
fn business_id(session: &str, generation: &str, tool: &str) -> String {
  format!(
    "grok-permission-{:x}",
    Sha256::digest(format!("{session}\0{generation}\0{tool}").as_bytes())
  )
}

impl Inner {
  pub(super) async fn receive_request(
    &self,
    envelope: Value,
    method: &str,
    params: Value,
  ) -> Result<(), InteractionError> {
    if !envelope.is_string() && !envelope.is_number() {
      return Err(InteractionError::unavailable("Grok sent an invalid request identity"));
    }
    if method != "session/request_permission" {
      return self
        .transport
        .send(
          json!({"jsonrpc":"2.0","id":envelope,"error":{"code":-32601,"message":"Client method is not supported"}}),
          false,
        )
        .await;
    }
    let cancelled = json!({"jsonrpc":"2.0","id":envelope,"result":{"outcome":{"outcome":"cancelled"}}});
    let request: acp::PermissionRequest = match serde_json::from_value(params.clone()) {
      Ok(request) => request,
      Err(_) => return self.transport.send(cancelled, false).await,
    };
    let Some((generation, require_correlation)) = self.permission_generation(&request.session_id) else {
      return self.transport.send(cancelled, false).await;
    };
    let valid = validate_id(&request.tool_call.tool_call_id).is_ok()
      && request.options.len() <= 16
      && serde_json::to_vec(&params).is_ok_and(|bytes| bytes.len() <= 256 * 1024)
      && request
        .options
        .iter()
        .all(|option| !option.option_id.is_empty() && option.option_id.len() <= 1024)
      && request
        .options
        .iter()
        .map(|option| &option.option_id)
        .collect::<BTreeSet<_>>()
        .len()
        == request.options.len();
    if !valid {
      return self.transport.send(cancelled, false).await;
    }
    let has_preview = request
      .tool_call
      .raw_input
      .as_ref()
      .is_some_and(|input| !input.is_null())
      || request
        .tool_call
        .content
        .as_ref()
        .is_some_and(|content| !content.is_empty());
    let allow = request
      .options
      .iter()
      .find(|option| has_preview && grok::per_use_option(option))
      .map(|option| option.option_id.clone());
    let deny = request
      .options
      .iter()
      .find(|option| option.kind == "reject_once")
      .map(|option| option.option_id.clone());
    if allow.is_none() && deny.is_none() {
      return self.transport.send(cancelled, false).await;
    }
    let key = business_id(&request.session_id, &generation, &request.tool_call.tool_call_id);
    let fingerprint = format!("{:x}", Sha256::digest(serde_json::to_vec(&params).unwrap()));
    let title = bounded(
      request.tool_call.title.as_deref().unwrap_or("Grok tool permission"),
      4096,
    );
    let details = bounded(
      &serde_json::to_string_pretty(&json!({
        "kind":request.tool_call.kind, "input":request.tool_call.raw_input, "content":request.tool_call.content
      }))
      .unwrap_or_default(),
      16 * 1024,
    );
    let mut decisions = Vec::new();
    if allow.is_some() {
      decisions.push(PermissionDecision::AllowOnce);
    }
    // Deny can always use ACP's cancelled outcome when no explicit reject option exists.
    decisions.push(PermissionDecision::Deny);
    let public = PendingInteraction {
      interaction_id: key.clone(),
      session_id: Some(request.session_id.clone()),
      kind: InteractionKind::Permission,
      title,
      questions: Vec::new(),
      native: json!({"details":details,"permission_decisions":decisions,"response_pending":false}),
    };
    let outcome = {
      let mut permissions = self.permissions.lock().unwrap();
      let tool_key = (request.session_id.clone(), request.tool_call.tool_call_id.clone());
      if permissions.retired.contains(&key)
        || (require_correlation && permissions.tool_generations.get(&tool_key) != Some(&generation))
      {
        0
      } else if let Some(record) = permissions.records.get_mut(&key) {
        if record.fingerprint == fingerprint && record.envelope == envelope {
          1
        } else {
          0
        }
      } else if permissions.records.len() >= MAX_PENDING {
        0
      } else {
        permissions.records.insert(
          key,
          Record {
            session: request.session_id.clone(),
            generation,
            tool: request.tool_call.tool_call_id,
            envelope,
            fingerprint,
            allow,
            deny,
            public: public.clone(),
            dispatched: false,
          },
        );
        2
      }
    };
    if outcome == 0 {
      return self.transport.send(cancelled, false).await;
    }
    if outcome == 1 {
      return Ok(());
    }
    self.publish(Some(request.session_id), RuntimeEventKind::InteractionRequested(public));
    Ok(())
  }

  pub(super) fn pending_permissions(&self, session: &str) -> Vec<PendingInteraction> {
    let Some((generation, _)) = self.permission_generation(session) else {
      return Vec::new();
    };
    self
      .permissions
      .lock()
      .unwrap()
      .records
      .values()
      .filter(|record| record.session == session && record.generation == generation)
      .map(|record| {
        let mut public = record.public.clone();
        public.native["response_pending"] = json!(record.dispatched);
        public
      })
      .collect()
  }
  pub(super) async fn respond_permission(
    &self,
    session: &str,
    id: &str,
    response: InteractionResponse,
  ) -> Result<Reply, InteractionError> {
    let generation = self
      .permission_generation(session)
      .map(|(generation, _)| generation)
      .ok_or_else(stale_permission)?;
    let frame = {
      let mut permissions = self.permissions.lock().unwrap();
      let record = permissions
        .records
        .get_mut(id)
        .filter(|record| record.session == session && record.generation == generation)
        .ok_or_else(stale_permission)?;
      if record.dispatched {
        return Err(InteractionError::new(
          ErrorKind::Conflict,
          "A response was already dispatched for this Grok permission",
        ));
      }
      let option = match response {
        InteractionResponse::Permission {
          decision: PermissionDecision::AllowOnce,
        } => Some(
          record
            .allow
            .clone()
            .ok_or_else(|| InteractionError::invalid("Grok did not offer an allow-once option"))?,
        ),
        InteractionResponse::Permission {
          decision: PermissionDecision::Deny,
        }
        | InteractionResponse::Reject => record.deny.clone(),
        _ => {
          return Err(InteractionError::unsupported(
            "Grok supports only the offered allow-once or deny permission response",
          ));
        }
      };
      record.dispatched = true;
      json!({"jsonrpc":"2.0","id":record.envelope,"result":{"outcome": match option {
        Some(option) => json!({"outcome":"selected","optionId":option}),
        None => json!({"outcome":"cancelled"}),
      }}})
    };
    if let Err(error) = self.transport.send(frame, true).await {
      if error.kind != ErrorKind::Uncertain {
        if let Some(record) = self.permissions.lock().unwrap().records.get_mut(id) {
          record.dispatched = false;
        }
      }
      return Err(error);
    }
    // A pipe write is not native resolution. Retain disabled pending until a tool/turn terminal event.
    Ok(Reply::Acknowledged)
  }
  fn permission_generation(&self, session: &str) -> Option<(String, bool)> {
    let sessions = self.sessions.lock().unwrap();
    let session = sessions.get(session)?;
    if session.state.status != ExecutionState::Running {
      return None;
    }
    Some((session.active_managed_prompt()?.to_owned(), session.queue.is_some()))
  }

  pub(super) fn observe_permission_update(&self, session: &str, generation: &str, update: &Value) {
    let Some(tool) = update
      .get("toolCallId")
      .and_then(Value::as_str)
      .filter(|id| validate_id(id).is_ok())
    else {
      return;
    };
    if matches!(
      update.get("status").and_then(Value::as_str),
      Some("completed" | "failed" | "cancelled")
    ) {
      self.retire_permissions(session, generation, Some(tool));
    } else if matches!(update["sessionUpdate"].as_str(), Some("tool_call" | "tool_call_update")) {
      // The verified native tool update supplies the generation missing
      // from the reverse ACP permission request.
      let mut permissions = self.permissions.lock().unwrap();
      if permissions.tool_generations.len() < MAX_TOOL_GENERATIONS {
        permissions
          .tool_generations
          .insert((session.into(), tool.into()), generation.into());
      }
    }
  }
  pub(super) fn retire_permissions(&self, session: &str, generation: &str, tool: Option<&str>) {
    let mut permissions = self.permissions.lock().unwrap();
    permissions.tool_generations.retain(|(owner, tool_id), observed| {
      owner != session || observed != generation || tool.is_some_and(|tool| tool_id != tool)
    });
    let ids: Vec<_> = permissions
      .records
      .iter()
      .filter(|(_, record)| {
        record.session == session && record.generation == generation && tool.is_none_or(|tool| record.tool == tool)
      })
      .map(|(id, _)| id.clone())
      .collect();
    for id in &ids {
      permissions.retire(id.clone());
    }
    drop(permissions);
    for id in ids {
      self.publish(
        Some(session.into()),
        RuntimeEventKind::InteractionResolved { interaction_id: id },
      );
    }
  }
  pub(super) async fn cancel_permissions(&self, session: &str, generation: &str) -> Result<(), InteractionError> {
    let frames: Vec<_> = {
      let mut permissions = self.permissions.lock().unwrap();
      permissions
        .records
        .values_mut()
        .filter(|record| record.session == session && record.generation == generation && !record.dispatched)
        .map(|record| {
          record.dispatched = true;
          json!({"jsonrpc":"2.0","id":record.envelope,"result":{"outcome":{"outcome":"cancelled"}}})
        })
        .collect()
    };
    for frame in frames {
      self.transport.send(frame, true).await?;
    }
    self.retire_permissions(session, generation, None);
    Ok(())
  }
}
fn stale_permission() -> InteractionError {
  InteractionError::new(
    ErrorKind::StaleTarget,
    "Grok permission is no longer pending for this turn",
  )
}
fn bounded(value: &str, maximum: usize) -> String {
  let mut end = value.len().min(maximum);
  while !value.is_char_boundary(end) {
    end -= 1;
  }
  value[..end].to_owned()
}
