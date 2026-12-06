use super::*;
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, VecDeque};

#[path = "child_permissions.rs"]
mod child_permissions;
use child_permissions::{ChildPermissions, ChildScope};
#[path = "questions.rs"]
mod questions;
use questions::{QuestionDetails, QuestionPhase, QuestionWitness, question_cancelled};

const MAX_PENDING: usize = 64;
const MAX_REVERSE_ID_BYTES: usize = 1024;
const MAX_TOOL_GENERATIONS: usize = 1024;
const MAX_RETIRED: usize = 4096;

#[derive(Default)]
pub(super) struct Permissions {
  records: BTreeMap<String, Record>,
  replies_in_flight: Vec<ReservedReply>,
  tool_generations: BTreeMap<(String, String), String>,
  question_tools: BTreeMap<(String, String), QuestionWitness>,
  children: ChildPermissions,
  retired: BTreeSet<String>,
  retirement_order: VecDeque<String>,
}

struct ReservedReply {
  envelope: Value,
  fingerprint: String,
}

/// Hold the reverse RPC ID until the writer finishes or its future is dropped.
/// Native resolution can retire the interaction while its reply is still queued.
struct ReplyReservation<'a> {
  permissions: &'a Mutex<Permissions>,
  envelope: Value,
}

impl Drop for ReplyReservation<'_> {
  fn drop(&mut self) {
    self
      .permissions
      .lock()
      .unwrap()
      .replies_in_flight
      .retain(|reply| reply.envelope != self.envelope);
  }
}

struct Record {
  owner: PermissionScope,
  tool: String,
  envelope: Value,
  fingerprint: String,
  reply: ReplyKind,
  public: PendingInteraction,
  dispatched: bool,
}

enum ReplyKind {
  Permission {
    allow: Option<String>,
    deny: Option<String>,
  },
  Question(QuestionDetails),
}

#[derive(Clone, Eq, PartialEq)]
enum PermissionScope {
  Root { session: String, generation: String },
  Child(ChildScope),
}

enum Registration {
  Rejected,
  Added(PendingInteraction),
}

impl Record {
  fn pending(&self) -> PendingInteraction {
    let mut public = self.public.clone();
    public.native["response_pending"] = json!(self.dispatched);
    public
  }

  fn result(&self, response: InteractionResponse) -> Result<Value, InteractionError> {
    let (allow, deny) = match &self.reply {
      ReplyKind::Permission { allow, deny } => (allow, deny),
      ReplyKind::Question(details) => return details.respond(&self.public.questions, response),
    };
    let option = match response {
      InteractionResponse::Permission {
        decision: PermissionDecision::AllowOnce,
      } => Some(
        allow
          .as_ref()
          .ok_or_else(|| InteractionError::invalid("Grok did not offer an allow-once option"))?,
      ),
      InteractionResponse::Permission {
        decision: PermissionDecision::Deny,
      }
      | InteractionResponse::Reject => deny.as_ref(),
      _ => {
        return Err(InteractionError::unsupported(
          "Grok supports only the offered allow-once or deny permission response",
        ));
      }
    };
    Ok(json!({"outcome": match option {
      Some(option) => json!({"outcome":"selected","optionId":option}),
      None => json!({"outcome":"cancelled"}),
    }}))
  }

  fn cancelled_result(&self) -> Value {
    match self.reply {
      ReplyKind::Permission { .. } => json!({"outcome":{"outcome":"cancelled"}}),
      ReplyKind::Question(_) => question_cancelled(),
    }
  }
}

impl PermissionScope {
  fn session(&self) -> &str {
    match self {
      Self::Root { session, .. } => session,
      Self::Child(scope) => scope.child(),
    }
  }

  fn is_root(&self, session: &str, generation: &str) -> bool {
    matches!(self, Self::Root { session: owner, generation: prompt } if owner == session && prompt == generation)
  }

  fn interaction_id(&self, tool: &str) -> String {
    match self {
      Self::Root { session, generation } => business_id(session, generation, tool),
      Self::Child(scope) => scope.interaction_id(tool),
    }
  }
}
impl Permissions {
  fn callback_fingerprint(&self, envelope: &Value) -> Option<&str> {
    self
      .replies_in_flight
      .iter()
      .find(|reply| &reply.envelope == envelope)
      .map(|reply| reply.fingerprint.as_str())
      .or_else(|| {
        self
          .records
          .values()
          .find(|record| &record.envelope == envelope)
          .map(|record| record.fingerprint.as_str())
      })
  }

  fn is_retransmission(&self, envelope: &Value, fingerprint: Option<&str>) -> Result<bool, InteractionError> {
    match self.callback_fingerprint(envelope) {
      None => Ok(false),
      Some(previous) if Some(previous) == fingerprint => Ok(true),
      Some(_) => Err(reused_envelope()),
    }
  }

  fn ensure_reply_capacity(&self, count: usize) -> Result<(), InteractionError> {
    if self.replies_in_flight.len() + count > MAX_PENDING {
      return Err(InteractionError::unavailable(
        "Too many Grok interaction replies are still in flight",
      ));
    }
    Ok(())
  }

  // The caller has checked capacity and that the locked record is not dispatched.
  fn reserve_reply(&mut self, id: &str) -> Value {
    let record = self.records.get_mut(id).expect("checked locked permission");
    record.dispatched = true;
    let envelope = record.envelope.clone();
    debug_assert!(!self.replies_in_flight.iter().any(|reply| reply.envelope == envelope));
    self.replies_in_flight.push(ReservedReply {
      envelope: envelope.clone(),
      fingerprint: record.fingerprint.clone(),
    });
    envelope
  }

  fn insert(&mut self, record: Record) -> Result<Registration, InteractionError> {
    let key = &record.public.interaction_id;
    if self.callback_fingerprint(&record.envelope).is_some() {
      return Err(reused_envelope());
    }
    if self.retired.contains(key) || self.records.contains_key(key) || self.records.len() >= MAX_PENDING {
      return Ok(Registration::Rejected);
    }
    let public = record.public.clone();
    self.records.insert(key.clone(), record);
    Ok(Registration::Added(public))
  }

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

  fn retire_resolved_root(&mut self, session: &str, generation: &str, tool: &str) -> Option<String> {
    let key = (session.to_owned(), tool.to_owned());
    if let Some(witness) = self.question_tools.get_mut(&key)
      && witness.generation == generation
      && witness.phase != QuestionPhase::ToolObserved
    {
      // The native question may expire with no reply. Do not reopen its witness.
      witness.phase = QuestionPhase::ClosedToNewRequests;
      let id = question_id(session, generation, tool);
      if self.records.contains_key(&id) {
        self.retire(id.clone());
        return Some(id);
      }
      return None;
    }
    if self.tool_generations.get(&key).map(String::as_str) != Some(generation) {
      return None;
    }
    let id = business_id(session, generation, tool);
    let record = self.records.get(&id)?;
    if !record.dispatched || !record.owner.is_root(session, generation) || record.tool != tool {
      return None;
    }
    self.retire(id.clone());
    Some(id)
  }
}
fn business_id(session: &str, generation: &str, tool: &str) -> String {
  format!(
    "grok-permission-{:x}",
    Sha256::digest(format!("{session}\0{generation}\0{tool}").as_bytes())
  )
}

fn question_id(session: &str, generation: &str, tool: &str) -> String {
  format!(
    "grok-question-{:x}",
    Sha256::digest(format!("question\0{session}\0{generation}\0{tool}").as_bytes())
  )
}

impl Inner {
  pub(super) async fn receive_request(
    &self,
    envelope: Value,
    method: &str,
    params: Value,
  ) -> Result<(), InteractionError> {
    if !envelope.is_number() && envelope.as_str().is_none_or(|id| id.len() > MAX_REVERSE_ID_BYTES) {
      return Err(InteractionError::unavailable("Grok sent an invalid request identity"));
    }
    if method == grok_acp::SDK_MCP_CALL_METHOD
      && let Some(coordinator) = &self.coordinator_mcp
    {
      return self.receive_coordinator_mcp(coordinator, envelope, params).await;
    }
    let permission = method == "session/request_permission";
    let question = method == grok_acp::ASK_USER_QUESTION_METHOD && self.supports_root_questions();
    let fingerprint = (permission || question)
      .then(|| serde_json::to_vec(&params).ok())
      .flatten()
      .filter(|bytes| bytes.len() <= 256 * 1024)
      .map(|bytes| {
        let mut digest = Sha256::new();
        digest.update(method.as_bytes());
        digest.update([0]);
        digest.update(bytes);
        format!("{:x}", digest.finalize())
      });
    if self
      .permissions
      .lock()
      .unwrap()
      .is_retransmission(&envelope, fingerprint.as_deref())?
    {
      return Ok(());
    }
    if question {
      return match fingerprint {
        Some(fingerprint) => self.receive_question(envelope, fingerprint, params).await,
        None => {
          self
            .transport
            .send(
              json!({"jsonrpc":"2.0","id":envelope,"result":question_cancelled()}),
              false,
            )
            .await
        }
      };
    }
    if !permission {
      return self
        .transport
        .send(
          json!({"jsonrpc":"2.0","id":envelope,"error":{"code":-32601,"message":"Client method is not supported"}}),
          false,
        )
        .await;
    }
    let cancelled = json!({"jsonrpc":"2.0","id":envelope,"result":{"outcome":{"outcome":"cancelled"}}});
    let Some(fingerprint) = fingerprint else {
      return self.transport.send(cancelled, false).await;
    };
    let request: acp::PermissionRequest = match serde_json::from_value(params) {
      Ok(request) => request,
      Err(_) => return self.transport.send(cancelled, false).await,
    };
    let origin = match grok_acp::permission_requesting_session(request.tool_call.meta.as_ref()) {
      Ok(origin) => origin,
      Err(_) => return self.transport.send(cancelled, false).await,
    };
    let child_origin = origin.filter(|origin| *origin != request.session_id);
    let child_callback = child_origin.is_some();
    let root_scope = (!child_callback)
      .then(|| self.permission_generation(&request.session_id))
      .flatten();
    if child_callback && !self.supports_child_permissions() || !child_callback && root_scope.is_none() {
      return self.transport.send(cancelled, false).await;
    }
    let valid = validate_id(&request.session_id).is_ok()
      && origin.is_none_or(|id| validate_id(id).is_ok())
      && validate_id(&request.tool_call.tool_call_id).is_ok()
      && request.options.len() <= 16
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
    let tool = request.tool_call.tool_call_id;
    let record = {
      let mut permissions = self.permissions.lock().unwrap();
      let owner = match (child_origin, root_scope) {
        (Some(child), None) => permissions
          .children
          .scope(&request.session_id, child, &tool)
          .map(PermissionScope::Child),
        (None, Some((generation, require_correlation))) => {
          let session = request.session_id;
          let key = (session.clone(), tool.clone());
          let unambiguous = origin.is_some() || !permissions.children.could_own_tool(&session, &tool);
          (unambiguous
            && (!require_correlation || permissions.tool_generations.get(&key) == Some(&generation))
            && !permissions.question_tools.get(&key).is_some_and(|question| {
              question.generation == generation && question.phase != QuestionPhase::ToolObserved
            }))
          .then_some(PermissionScope::Root { session, generation })
        }
        _ => None,
      };
      owner.map(|owner| {
        let public = PendingInteraction {
          interaction_id: owner.interaction_id(&tool),
          session_id: Some(owner.session().to_owned()),
          kind: InteractionKind::Permission,
          title,
          questions: Vec::new(),
          mcp_form: None,
          native: json!({"details":details,"permission_decisions":decisions,"response_pending":false}),
        };
        permissions.insert(Record {
          owner,
          tool,
          envelope,
          fingerprint,
          reply: ReplyKind::Permission { allow, deny },
          public,
          dispatched: false,
        })
      })
    };
    self
      .finish_registration(record.transpose()?.unwrap_or(Registration::Rejected), cancelled)
      .await
  }

  async fn finish_registration(&self, registration: Registration, cancelled: Value) -> Result<(), InteractionError> {
    match registration {
      Registration::Rejected => self.transport.send(cancelled, false).await,
      Registration::Added(public) => {
        self.publish(
          public.session_id.clone(),
          RuntimeEventKind::InteractionRequested(public),
        );
        Ok(())
      }
    }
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
      .filter(|record| record.owner.is_root(session, &generation))
      .map(Record::pending)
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
    let owner = PermissionScope::Root {
      session: session.to_owned(),
      generation,
    };
    self.dispatch_permission(id, &owner, response).await
  }

  async fn dispatch_permission(
    &self,
    id: &str,
    owner: &PermissionScope,
    response: InteractionResponse,
  ) -> Result<Reply, InteractionError> {
    let (frame, reservation) = {
      let mut permissions = self.permissions.lock().unwrap();
      let record = permissions
        .records
        .get(id)
        .filter(|record| &record.owner == owner)
        .ok_or_else(stale_permission)?;
      if let PermissionScope::Child(scope) = owner
        && !permissions.children.is_live(scope, &record.tool)
      {
        return Err(stale_permission());
      }
      if record.dispatched {
        return Err(InteractionError::new(
          ErrorKind::Conflict,
          "A response was already dispatched for this Grok interaction",
        ));
      }
      let result = record.result(response)?;
      permissions.ensure_reply_capacity(1)?;
      let envelope = permissions.reserve_reply(id);
      let frame = json!({"jsonrpc":"2.0","id":envelope,"result":result});
      (
        frame,
        ReplyReservation {
          permissions: &self.permissions,
          envelope,
        },
      )
    };
    let result = self.transport.send(frame, true).await;
    drop(reservation);
    if let Err(error) = result {
      if error.kind != ErrorKind::Uncertain {
        if let Some(record) = self
          .permissions
          .lock()
          .unwrap()
          .records
          .get_mut(id)
          .filter(|record| &record.owner == owner)
        {
          record.dispatched = false;
        }
      }
      return Err(error);
    }
    // A pipe write is not native resolution. Retain disabled pending until Grok confirms resolution.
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

  fn with_current_root_prompt<T>(&self, session: &str, use_prompt: impl FnOnce(&str) -> T) -> Option<T> {
    let sessions = self.sessions.lock().unwrap();
    let current = sessions
      .get(session)
      .filter(|live| live.state.status == ExecutionState::Running)?;
    current.active_managed_prompt().map(use_prompt)
  }

  fn observe_root_permission_resolution(&self, session: &str, tool: &str) {
    if validate_id(tool).is_err() {
      return;
    }
    // The notification has no prompt ID. Both phases require an independent
    // witness in the exact current root generation.
    let resolved = self
      .with_current_root_prompt(session, |generation| {
        self
          .permissions
          .lock()
          .unwrap()
          .retire_resolved_root(session, generation, tool)
      })
      .flatten();
    if let Some(interaction_id) = resolved {
      self.publish(
        Some(session.to_owned()),
        RuntimeEventKind::InteractionResolved { interaction_id },
      );
    }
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
    permissions.question_tools.retain(|(owner, tool_id), observed| {
      owner != session || observed.generation != generation || tool.is_some_and(|tool| tool_id != tool)
    });
    let ids: Vec<_> = permissions
      .records
      .iter()
      .filter(|(_, record)| record.owner.is_root(session, generation) && tool.is_none_or(|tool| record.tool == tool))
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
      let ids: Vec<_> = permissions
        .records
        .iter()
        .filter(|(_, record)| record.owner.is_root(session, generation) && !record.dispatched)
        .map(|(id, _)| id.clone())
        .collect();
      permissions.ensure_reply_capacity(ids.len())?;
      ids
        .iter()
        .map(|id| {
          let result = permissions.records[id].cancelled_result();
          let envelope = permissions.reserve_reply(id);
          let frame = json!({"jsonrpc":"2.0","id":envelope,"result":result});
          (
            frame,
            ReplyReservation {
              permissions: &self.permissions,
              envelope,
            },
          )
        })
        .collect()
    };
    for (frame, _reservation) in frames {
      self.transport.send(frame, true).await?;
    }
    self.retire_permissions(session, generation, None);
    Ok(())
  }
}
fn reused_envelope() -> InteractionError {
  InteractionError::unavailable("Grok reused the RPC identity of a pending interaction")
}
fn stale_permission() -> InteractionError {
  InteractionError::new(
    ErrorKind::StaleTarget,
    "Grok interaction is no longer pending for this turn",
  )
}

#[cfg(test)]
mod tests {
  use super::*;

  fn root_permission() -> Record {
    let owner = PermissionScope::Root {
      session: "root".into(),
      generation: "prompt".into(),
    };
    Record {
      public: PendingInteraction {
        interaction_id: owner.interaction_id("tool"),
        session_id: Some("root".into()),
        kind: InteractionKind::Permission,
        title: "Fixture permission".into(),
        questions: Vec::new(),
        mcp_form: None,
        native: Value::Null,
      },
      owner,
      tool: "tool".into(),
      envelope: json!(7),
      fingerprint: "original".into(),
      reply: ReplyKind::Permission {
        allow: None,
        deny: None,
      },
      dispatched: false,
    }
  }

  #[test]
  fn native_root_resolution_requires_dispatched_record_and_current_tool_witness() {
    let mut state = Permissions::default();
    let record = root_permission();
    let id = record.public.interaction_id.clone();
    state.insert(record).unwrap();
    let key = ("root".into(), "tool".into());
    state.tool_generations.insert(key.clone(), "prompt".into());
    assert!(state.retire_resolved_root("root", "prompt", "tool").is_none());
    state.reserve_reply(&id);
    state.tool_generations.insert(key.clone(), "older-prompt".into());
    assert!(state.retire_resolved_root("root", "prompt", "tool").is_none());
    state.tool_generations.insert(key, "prompt".into());
    assert!(state.retire_resolved_root("another-root", "prompt", "tool").is_none());
    assert!(state.retire_resolved_root("root", "prompt", "another-tool").is_none());
    assert_eq!(state.retire_resolved_root("root", "prompt", "tool"), Some(id));
    assert!(state.records.is_empty());
    assert!(state.is_retransmission(&json!(7), Some("original")).unwrap());
  }

  #[test]
  fn pending_reverse_write_reserves_envelope_after_record_retirement() {
    let permissions = Mutex::new(Permissions::default());
    let reservation = {
      let mut state = permissions.lock().unwrap();
      let record = root_permission();
      let id = record.public.interaction_id.clone();
      state.insert(record).unwrap();
      state.ensure_reply_capacity(1).unwrap();
      let envelope = state.reserve_reply(&id);
      state.retire(id);
      assert!(state.records.is_empty());
      assert_eq!(
        state.is_retransmission(&json!(7), None).unwrap_err().kind,
        ErrorKind::Unavailable
      );
      assert!(state.is_retransmission(&json!(7), Some("different")).is_err());
      assert!(state.is_retransmission(&json!(7), Some("original")).unwrap());
      assert!(!state.is_retransmission(&json!("7"), Some("original")).unwrap());
      ReplyReservation {
        permissions: &permissions,
        envelope,
      }
    };
    drop(reservation);
    assert!(permissions.lock().unwrap().callback_fingerprint(&json!(7)).is_none());
  }
}
fn bounded(value: &str, maximum: usize) -> String {
  let mut end = value.len().min(maximum);
  while !value.is_char_boundary(end) {
    end -= 1;
  }
  value[..end].to_owned()
}
