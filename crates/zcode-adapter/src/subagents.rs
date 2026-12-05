//! Read direct children without activating the parent and stop only an observed execution.
use super::*;
use tokn_zcode_protocol::rpc::{SessionSubagents, SubagentChange, SubagentEvent};

const MAX_ACTIVE: usize = 512;
const MAX_OBSERVATIONS: usize = 128;

pub(super) type SharedObservations = Arc<Mutex<Observations>>;

/// Notifications can arrive before the subscribe and ready-generation replies
/// are consumed. Keep bounded evidence private to the pending binding.
#[derive(Default)]
pub(super) struct PendingObservations {
  events: BTreeMap<u64, SubagentEvent<String>>,
  discarded_through: u64,
}

impl PendingObservations {
  fn stage(&mut self, event: SubagentEvent<String>) {
    if event.sequence <= self.discarded_through {
      return;
    }
    self.events.entry(event.sequence).or_insert(event);
    if self.events.len() > MAX_OBSERVATIONS
      && let Some((sequence, _)) = self.events.pop_first()
    {
      self.discarded_through = sequence;
    }
  }

  pub(super) fn confirm(self, sequence: u64) -> SharedObservations {
    // A discarded terminal update cannot turn an older start into live evidence.
    let mut confirmed = Observations::new(sequence.max(self.discarded_through));
    for event in self.events.into_values() {
      confirmed.observe(event);
    }
    Arc::new(Mutex::new(confirmed))
  }
}

/// Live evidence starts at the exact subscription's native sequence. Durable
/// event history can retain starts from an earlier runtime without a stop.
pub(super) struct Observations {
  subscribed_after: u64,
  evicted_through: u64,
  children: BTreeMap<String, ObservedChild>,
}

struct ObservedChild {
  sequence: u64,
  task_id: String,
  execution_id: String,
  tool_call_id: String,
  kind: String,
  description: String,
  resumed: bool,
  active: bool,
}

struct VerifiedRoster {
  entries: Vec<Subagent>,
  observations: Option<SharedObservations>,
}

impl Inner {
  pub(super) fn observe_subagent_event(&self, parent: &str, params: &Value) {
    let Some(event) = SubagentEvent::from_notification(parent, params).and_then(|event| bounded_event(parent, event))
    else {
      return;
    };
    match self.sessions.lock().unwrap().get_mut(parent) {
      Some(Subscription::Pending(pending)) => pending.stage(event),
      Some(Subscription::Bound(_, Some(observations))) => observations.lock().unwrap().observe(event),
      _ => {}
    }
  }

  fn subagent_observations(&self, parent: &str) -> Option<SharedObservations> {
    match self.sessions.lock().unwrap().get(parent) {
      Some(Subscription::Bound(_, Some(observations))) => Some(Arc::clone(observations)),
      _ => None,
    }
  }

  pub(super) async fn list_subagents(&self, target: &SessionTarget) -> Result<Vec<Subagent>, InteractionError> {
    Ok(self.inspect_subagents(target).await?.entries)
  }

  async fn inspect_subagents(&self, target: &SessionTarget) -> Result<VerifiedRoster, InteractionError> {
    self.require_verified_cli("live subagent control")?;
    let parent = self.check_target(target)?;
    let generation = self.recovery_generation(target)?;
    let observations = self.subagent_observations(parent);
    self.read_ready_generation(parent, Some(generation.get())).await?;
    let native: SessionSubagents = wire::decode(
      self
        .transport
        .call("session/subagents", json!({"sessionId":parent, "endedLimit":1}), false)
        .await?,
      false,
    )?;
    self.read_ready_generation(parent, Some(generation.get())).await?;
    let current = self.subagent_observations(parent);
    if self.recovery_generation(target)? != generation
      || match (&observations, &current) {
        (Some(original), Some(latest)) => !Arc::ptr_eq(original, latest),
        (None, None) => false,
        _ => true,
      }
    {
      return Err(stale_execution());
    }
    let entries = project_roster(
      parent,
      native,
      observations.as_ref().map(|state| state.lock().unwrap()).as_deref(),
    )?;
    Ok(VerifiedRoster { entries, observations })
  }

  pub(super) async fn stop_subagent(
    &self,
    target: &SessionTarget,
    request_id: &str,
    task_id: &str,
    child: &str,
    execution_id: Option<&str>,
  ) -> Result<Reply, InteractionError> {
    let parent = self.check_target(target)?;
    let execution_id = execution_id
      .filter(|id| valid_identity(id))
      .ok_or_else(|| InteractionError::invalid("ZCode Stop requires an observed native execution ID"))?;
    if child == parent || !valid_identity(child) || !valid_identity(task_id) {
      return Err(InteractionError::invalid("Invalid ZCode subagent identity"));
    }
    let roster = self.inspect_subagents(target).await?;
    if !roster.entries.iter().any(|entry| {
      entry.id == task_id && entry.session_id == child && entry.execution_id.as_deref() == Some(execution_id)
    }) {
      return Err(stale_execution());
    }
    // The runtime-owner check is repeated by native stopBackgroundTask during
    // dispatch, using the caller's original execution ID to fence a resume.
    let result = self
      .native_command(
        parent,
        request_id,
        "stopSubagent",
        json!({"taskId":task_id, "executionId":execution_id}),
        None,
      )
      .await;
    if (result.is_ok() || result.as_ref().is_err_and(|error| error.kind == ErrorKind::StaleTarget))
      && let Some(observations) = roster.observations
    {
      observations.lock().unwrap().retire(child, task_id, execution_id);
    }
    result.map(|_| Reply::Acknowledged)
  }
}

impl Observations {
  fn new(sequence: u64) -> Self {
    Self {
      subscribed_after: sequence,
      evicted_through: sequence,
      children: BTreeMap::new(),
    }
  }

  fn observe(&mut self, event: SubagentEvent<String>) {
    if event.sequence <= self.subscribed_after {
      return;
    }
    if let Some(current) = self.children.get_mut(&event.child_session_id) {
      if event.sequence <= current.sequence || event.task_id != current.task_id {
        return;
      }
      match &event.change {
        SubagentChange::Stopped { execution_id }
          if current.active && &current.execution_id == execution_id && current.tool_call_id == event.tool_call_id =>
        {
          current.active = false;
          current.sequence = event.sequence;
        }
        SubagentChange::BackgroundCompleted if current.active && current.tool_call_id == event.tool_call_id => {
          current.active = false;
          current.sequence = event.sequence;
        }
        SubagentChange::Started {
          execution_id,
          resumed: true,
          ..
        } if &current.execution_id != execution_id => {
          if let Some((_, replacement)) = ObservedChild::from_start(event) {
            *current = replacement;
          }
        }
        _ => {}
      }
      return;
    }
    if event.sequence <= self.evicted_through {
      return;
    }
    let Some((child, started)) = ObservedChild::from_start(event) else {
      return;
    };
    if self.children.len() == MAX_OBSERVATIONS {
      // Keep long-running children. Evicted terminal observations still fence
      // replay of an older start through their native sequence number.
      let Some(child) = self
        .children
        .iter()
        .filter(|(_, item)| !item.active)
        .min_by_key(|(_, item)| item.sequence)
        .map(|(id, _)| id.clone())
      else {
        return;
      };
      let retired = self.children.remove(&child).expect("selected retired child");
      self.evicted_through = self.evicted_through.max(retired.sequence);
      if started.sequence <= self.evicted_through {
        return;
      }
    }
    self.children.insert(child, started);
  }

  fn retire(&mut self, child: &str, task: &str, execution: &str) {
    if let Some(entry) = self.children.get_mut(child)
      && entry.task_id == task
      && entry.execution_id == execution
    {
      entry.active = false;
    }
  }
}

impl ObservedChild {
  fn from_start(event: SubagentEvent<String>) -> Option<(String, Self)> {
    let SubagentChange::Started {
      execution_id,
      agent_type,
      description,
      resumed,
    } = event.change
    else {
      return None;
    };
    Some((
      event.child_session_id,
      Self {
        sequence: event.sequence,
        task_id: event.task_id,
        execution_id,
        tool_call_id: event.tool_call_id,
        kind: agent_type,
        description,
        resumed,
        active: true,
      },
    ))
  }
}

fn bounded_event(parent: &str, event: SubagentEvent<&str>) -> Option<SubagentEvent<String>> {
  if event.child_session_id == parent
    || ![event.child_session_id, event.task_id, event.tool_call_id]
      .into_iter()
      .all(valid_identity)
  {
    return None;
  }
  let change = match event.change {
    SubagentChange::Started {
      execution_id,
      agent_type,
      description,
      resumed,
    } if valid_identity(execution_id) => SubagentChange::Started {
      execution_id: execution_id.to_owned(),
      agent_type: label(agent_type, 128),
      description: label(description, 512),
      resumed,
    },
    SubagentChange::Stopped { execution_id } if valid_identity(execution_id) => SubagentChange::Stopped {
      execution_id: execution_id.to_owned(),
    },
    SubagentChange::BackgroundCompleted => SubagentChange::BackgroundCompleted,
    _ => return None,
  };
  Some(SubagentEvent {
    sequence: event.sequence,
    child_session_id: event.child_session_id.to_owned(),
    task_id: event.task_id.to_owned(),
    tool_call_id: event.tool_call_id.to_owned(),
    change,
  })
}

fn project_roster(
  parent: &str,
  native: SessionSubagents,
  observations: Option<&Observations>,
) -> Result<Vec<Subagent>, InteractionError> {
  if native.running.len() > MAX_ACTIVE {
    return Err(invalid_roster());
  }
  let visible_children: HashSet<_> = native
    .running
    .iter()
    .map(|child| child.child_session_id.as_str())
    .collect();
  if visible_children.len() != native.running.len() {
    return Err(invalid_roster());
  }
  let observed = observations.map(|state| &state.children);
  let mut members = HashSet::new();
  for child in &native.child_session_ids {
    if (visible_children.contains(child.as_str()) || observed.is_some_and(|children| children.contains_key(child)))
      && !members.insert(child.as_str())
    {
      return Err(invalid_roster());
    }
  }

  let mut entries = Vec::new();
  let mut ids = HashSet::new();
  for child in &native.running {
    let session_id = &child.child_session_id;
    let agent_id = child.agent_id.as_deref();
    if session_id == parent
      || !members.contains(session_id.as_str())
      || !valid_identity(session_id)
      || agent_id.is_some_and(|id| !valid_identity(id))
      || child.tool_call_id.as_deref().is_some_and(|id| !valid_identity(id))
    {
      return Err(invalid_roster());
    }
    let proof = observed.and_then(|children| children.get(session_id)).filter(|proof| {
      agent_id.is_none_or(|agent| agent == proof.task_id)
        && (proof.resumed || child.tool_call_id.as_deref() == Some(proof.tool_call_id.as_str()))
    });
    if proof.is_some_and(|proof| !proof.active) {
      continue;
    }
    let id = proof
      .map(|proof| proof.task_id.as_str())
      .or(agent_id)
      .unwrap_or(session_id);
    if !ids.insert(id) {
      return Err(invalid_roster());
    }
    entries.push(Subagent {
      id: id.to_owned(),
      session_id: session_id.clone(),
      kind: label(&child.subagent_type, 128),
      description: label(&child.title, 512),
      codex: None,
      execution_id: proof.map(|proof| proof.execution_id.clone()),
    });
  }
  for (child, proof) in observed.into_iter().flatten() {
    // A resumed execution is omitted by the legacy running projection. Its
    // current subscription event supplies execution proof, while the native
    // membership read still has to prove it belongs to this direct parent.
    if proof.resumed && proof.active && !visible_children.contains(child.as_str()) && members.contains(child.as_str()) {
      if entries.len() == MAX_ACTIVE || !ids.insert(&proof.task_id) {
        return Err(invalid_roster());
      }
      entries.push(Subagent {
        id: proof.task_id.clone(),
        session_id: child.clone(),
        kind: proof.kind.clone(),
        description: proof.description.clone(),
        codex: None,
        execution_id: Some(proof.execution_id.clone()),
      });
    }
  }
  Ok(entries)
}

fn valid_identity(value: &str) -> bool {
  !value.is_empty() && value.len() <= 256 && value.trim() == value && !value.chars().any(char::is_control)
}

fn label(value: &str, limit: usize) -> String {
  value
    .trim()
    .chars()
    .filter(|character| !character.is_control())
    .take(limit)
    .collect()
}

fn invalid_roster() -> InteractionError {
  InteractionError::unavailable("ZCode returned a subagent roster with unverified child identities")
}

pub(super) fn stale_execution() -> InteractionError {
  InteractionError::new(
    ErrorKind::StaleTarget,
    "The observed ZCode subagent execution is no longer running under this parent",
  )
}

#[cfg(test)]
mod tests {
  use super::*;

  fn event(sequence: u64, payload: Value) -> Value {
    json!({"sessionId":"parent","deliveryKind":"desktop-continuous","type":"session.updated","seq":sequence,"payload":payload})
  }

  fn start(sequence: u64, execution: &str, tool_call: &str, resumed: bool) -> Value {
    event(
      sequence,
      json!({"agentId":"task","taskId":"task","childSessionId":"child","executionId":execution,
        "parentToolCallId":tool_call,"status":"running","agentType":"general-purpose",
        "description":"Fixture child","resumed":resumed}),
    )
  }

  fn stop(sequence: u64, execution: &str, tool_call: &str) -> Value {
    event(
      sequence,
      json!({"agentId":"task","childSessionId":"child","executionId":execution,
        "parentToolCallId":tool_call,"status":"stopped"}),
    )
  }

  fn observe(state: &mut Observations, event: Value) {
    let event = SubagentEvent::from_notification("parent", &event).unwrap();
    state.observe(bounded_event("parent", event).unwrap());
  }

  fn roster(state: &Observations, running: bool, member: bool) -> Vec<Subagent> {
    let children = if member { json!(["child"]) } else { json!([]) };
    let running = if running {
      json!([{"childSessionId":"child","agentId":"task","toolCallId":"launch","status":"waiting",
        "subagentType":"general-purpose","title":"Fixture child"}])
    } else {
      json!([])
    };
    let native = serde_json::from_value(json!({"childSessionIds":children,"running":running})).unwrap();
    project_roster("parent", native, Some(state)).unwrap()
  }

  #[test]
  fn requires_live_binding_evidence_and_direct_membership_for_control() {
    let mut state = Observations::new(10);
    observe(&mut state, start(9, "old", "launch", false));
    let read_only = roster(&state, true, true).pop().unwrap();
    assert_eq!(read_only.id, "task");
    assert_eq!(read_only.execution_id, None);
    observe(&mut state, start(12, "first", "launch", false));
    assert_eq!(roster(&state, true, true)[0].execution_id.as_deref(), Some("first"));
    assert!(roster(&state, false, true).is_empty());
    observe(&mut state, start(20, "second", "resume", true));
    assert!(roster(&state, false, false).is_empty());
    let resumed = roster(&state, false, true).pop().unwrap();
    assert_eq!(resumed.description, "Fixture child");
    assert_eq!(resumed.id, "task");
    assert_eq!(resumed.execution_id.as_deref(), Some("second"));
  }

  #[test]
  fn pending_overflow_fences_older_lifecycle_updates() {
    let mut pending = PendingObservations::default();
    for sequence in 1..=(MAX_OBSERVATIONS as u64 + 1) {
      let terminal = stop(sequence, "old", "launch");
      let event = SubagentEvent::from_notification("parent", &terminal).unwrap();
      pending.stage(bounded_event("parent", event).unwrap());
    }
    assert_eq!(pending.events.len(), MAX_OBSERVATIONS);
    let confirmed = pending.confirm(0);
    let mut state = confirmed.lock().unwrap();
    observe(&mut state, start(1, "old", "launch", true));
    assert!(roster(&state, false, true).is_empty());
    observe(&mut state, start(MAX_OBSERVATIONS as u64 + 2, "fresh", "resume", true));
    assert_eq!(roster(&state, false, true)[0].execution_id.as_deref(), Some("fresh"));
  }

  #[test]
  fn acknowledged_stop_and_exact_terminal_fence_their_own_execution() {
    let mut state = Observations::new(0);
    observe(&mut state, start(1, "first", "launch", false));
    state.retire("child", "task", "first");
    observe(&mut state, start(2, "first", "launch", false));
    assert!(roster(&state, true, true).is_empty());

    observe(&mut state, start(3, "second", "resume", true));
    observe(&mut state, stop(4, "first", "launch"));
    observe(
      &mut state,
      event(
        5,
        json!({"taskId":"task","childSessionId":"child","toolCallId":"launch",
      "taskKind":"subagent","status":"cancelled","cancellable":false}),
      ),
    );
    state.retire("child", "task", "first");
    assert_eq!(roster(&state, false, true)[0].execution_id.as_deref(), Some("second"));

    observe(&mut state, stop(6, "second", "resume"));
    observe(&mut state, start(3, "second", "resume", true));
    assert!(roster(&state, false, true).is_empty());
  }

  #[test]
  fn ignores_wrong_stream_and_rejects_unverified_active_membership() {
    let mut update = start(12, "first", "launch", false);
    assert!(SubagentEvent::from_notification("unrelated", &update).is_none());
    update["deliveryKind"] = json!("replayable");
    assert!(SubagentEvent::from_notification("parent", &update).is_none());
    let native = serde_json::from_value(json!({"childSessionIds":[],"running":[{
      "childSessionId":"child","status":"running","subagentType":"general-purpose","title":"Unscoped child"
    }]}))
    .unwrap();
    assert_eq!(
      project_roster("parent", native, None).unwrap_err().kind,
      ErrorKind::Unavailable
    );
  }
}
