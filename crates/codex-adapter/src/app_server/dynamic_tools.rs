//! Exact app-owned reverse calls on the managed root thread that declared them.
use super::*;
use tokio::sync::watch;

const MAX_CALLBACKS: usize = 128;
const MAX_TRACKED_IDS: usize = 4096;
const MAX_ARGUMENT_BYTES: usize = 64 * 1024;
const MAX_PENDING_ARGUMENT_BYTES: usize = 512 * 1024;
const MAX_RESULT_BYTES: usize = 64 * 1024;

/// Codex can echo the logical plain path when reading its compressed sibling.
/// Compare canonical location plus logical filename, including when only the
/// sibling currently exists on disk.
pub(super) fn logical_rollout_path(path: &Path) -> Option<PathBuf> {
  if !path.is_absolute() || path.to_str().is_none() || normalize_rollout_path(path).is_none() {
    return None;
  }
  let resolved = match path.canonicalize() {
    Ok(path) => path,
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
      path.parent()?.canonicalize().ok()?.join(path.file_name()?)
    }
    Err(_) => return None,
  };
  normalize_rollout_path(&resolved)
}

fn normalize_rollout_path(path: &Path) -> Option<PathBuf> {
  match path.extension()?.to_str()? {
    "jsonl" => Some(path.to_owned()),
    "zst" => {
      let plain = path.with_extension("");
      (plain.extension()?.to_str()? == "jsonl").then_some(plain)
    }
    _ => None,
  }
}

type CallKey = (String, String); // native thread ID and native call ID
type Digest32 = [u8; 32];

pub(super) struct ManagedDefinitions {
  pub(super) native: Value,
  registration: Registration,
}

struct Registration {
  fingerprint: Digest32,
  names: BTreeMap<String, BTreeSet<String>>,
}

struct Witness {
  turn_id: String,
  namespace: String,
  name: String,
  fingerprint: Digest32,
}

struct PendingCall {
  call: AppToolCall,
  rpc_id: wire::RpcId,
  bytes: usize,
  responding: bool,
  live: watch::Sender<bool>,
}

pub(super) struct DynamicTools {
  registrations: BTreeMap<String, Registration>,
  witnesses: BTreeMap<CallKey, Witness>,
  pending: BTreeMap<CallKey, PendingCall>,
  pending_bytes: usize,
  // Native IDs and caller receipts are never evicted while an instance lives.
  seen_rpc: BTreeMap<wire::RpcId, Digest32>,
  seen_calls: BTreeSet<CallKey>,
  receipts: ReceiptLedger<AppToolReceiptStatus>,
}

impl Default for DynamicTools {
  fn default() -> Self {
    Self {
      registrations: BTreeMap::new(),
      witnesses: BTreeMap::new(),
      pending: BTreeMap::new(),
      pending_bytes: 0,
      seen_rpc: BTreeMap::new(),
      seen_calls: BTreeSet::new(),
      receipts: ReceiptLedger::new(MAX_TRACKED_IDS),
    }
  }
}

enum CallAdmission {
  Accepted(String),
  Duplicate,
  Unavailable,
  UnsafeEnvelope,
}

impl DynamicTools {
  pub(super) fn holds_rpc(&self, id: &wire::RpcId) -> bool {
    self.seen_rpc.contains_key(id)
  }

  fn allows(&self, thread: &str, namespace: &str, tool: &str) -> bool {
    self
      .registrations
      .get(thread)
      .and_then(|registration| registration.names.get(namespace))
      .is_some_and(|names| names.contains(tool))
  }

  fn accept(&mut self, rpc_id: &wire::RpcId, params: Value, current: Option<&str>) -> CallAdmission {
    if matches!(rpc_id, wire::RpcId::String(value) if !mapping::valid_id(value)) {
      return CallAdmission::UnsafeEnvelope;
    }
    let fingerprint = serde_json::to_vec(&params)
      .map(|data| Sha256::digest(data).into())
      .expect("JSON Value serializes");
    if let Some(previous) = self.seen_rpc.get(rpc_id) {
      return if *previous == fingerprint {
        CallAdmission::Duplicate
      } else {
        CallAdmission::UnsafeEnvelope
      };
    }
    if self.seen_rpc.len() >= MAX_TRACKED_IDS {
      return CallAdmission::UnsafeEnvelope;
    }
    self.seen_rpc.insert(rpc_id.clone(), fingerprint);
    let Ok(params) = serde_json::from_value::<wire::DynamicToolCallParams>(params) else {
      return CallAdmission::Unavailable;
    };
    if !mapping::valid_id(&params.call_id) {
      return CallAdmission::Unavailable;
    }
    let key = (params.thread_id, params.call_id.clone());
    if self.pending.contains_key(&key) {
      // A second envelope for the same live native call cannot be answered
      // safely. Exact retransmits of the original envelope were handled above.
      return CallAdmission::UnsafeEnvelope;
    }
    if current != Some(params.turn_id.as_str()) || !self.allows(&key.0, &params.namespace, &params.tool) {
      return CallAdmission::Unavailable;
    }
    let Some((fingerprint, bytes)) = argument_evidence(&params.arguments) else {
      return CallAdmission::Unavailable;
    };
    let Some(witness) = self.witnesses.remove(&key) else {
      return CallAdmission::Unavailable;
    };
    if witness.turn_id != params.turn_id
      || witness.namespace != params.namespace
      || witness.name != params.tool
      || witness.fingerprint != fingerprint
      || self.pending.len() >= MAX_CALLBACKS
      || self.pending_bytes + bytes > MAX_PENDING_ARGUMENT_BYTES
      || !self.seen_calls.insert(key.clone())
    {
      return CallAdmission::Unavailable;
    }
    let thread = key.0.clone();
    self.pending_bytes += bytes;
    self.pending.insert(
      key,
      PendingCall {
        call: AppToolCall {
          id: params.call_id,
          turn_id: params.turn_id,
          namespace: params.namespace,
          name: params.tool,
          arguments: params.arguments,
        },
        rpc_id: rpc_id.clone(),
        bytes,
        responding: false,
        live: watch::channel(false).0,
      },
    );
    CallAdmission::Accepted(thread)
  }

  fn remove_call(&mut self, key: &CallKey) -> bool {
    let Some(call) = self.pending.remove(key) else {
      return false;
    };
    self.pending_bytes -= call.bytes;
    // Dropping the writer fence cancels any response still waiting to write.
    !call.responding
  }

  pub(super) fn retire_thread(&mut self, id: &str) -> bool {
    self.registrations.remove(id);
    self.retire_calls(id, |_| true)
  }

  pub(super) fn retire_calls(&mut self, id: &str, retire: impl Fn(&str) -> bool) -> bool {
    self
      .witnesses
      .retain(|(thread, _), witness| thread != id || !retire(&witness.turn_id));
    let keys: Vec<_> = self
      .pending
      .iter()
      .filter(|((thread, _), record)| thread == id && retire(&record.call.turn_id))
      .map(|(key, _)| key.clone())
      .collect();
    let mut changed = false;
    for key in keys {
      changed |= self.remove_call(&key);
    }
    changed
  }

  pub(super) fn resolve_rpc(&mut self, thread_id: &str, rpc_id: &wire::RpcId) -> bool {
    let key = self
      .pending
      .iter()
      .find(|((thread, _), call)| thread == thread_id && &call.rpc_id == rpc_id)
      .map(|(key, _)| key.clone());
    key.is_some_and(|key| self.remove_call(&key))
  }

  pub(super) fn disconnect(&mut self) {
    self.witnesses.clear();
    self.pending.clear();
    self.pending_bytes = 0;
  }
}

impl Snapshot {
  fn dynamic_turn(&self, id: &str) -> Option<&str> {
    if !self.bound.contains(id) || self.staged_threads.contains(id) {
      return None;
    }
    let record = self.sessions.get(id)?;
    (record.state.status == ExecutionState::Running)
      .then_some(record.turn_id.as_deref())
      .flatten()
  }
}

impl CodexAdapter {
  pub(super) fn managed_dynamic_tools(
    &self,
    specs: Option<&[wire::CodexDynamicTool]>,
  ) -> Result<Option<ManagedDefinitions>, InteractionError> {
    let Some(specs) = specs.filter(|specs| !specs.is_empty()) else {
      return Ok(None);
    };
    if self.inner.descriptor.ownership != Ownership::Managed
      || !self
        .inner
        .server_version()
        .is_some_and(|version| version >= Version::parse("0.163.0-alpha.11").expect("valid Codex version"))
    {
      return Err(InteractionError::unsupported(
        "Managed dynamic tools require a compatible locally managed Codex runtime",
      ));
    }
    let native = wire::encode_codex_dynamic_tools(specs).map_err(InteractionError::invalid)?;
    let mut names = BTreeMap::<String, BTreeSet<String>>::new();
    for spec in specs {
      names
        .entry(spec.namespace.clone())
        .or_default()
        .insert(spec.name.clone());
    }
    let fingerprint = Sha256::digest(serde_json::to_vec(&native).expect("JSON Value serializes")).into();
    Ok(Some(ManagedDefinitions {
      native,
      registration: Registration { fingerprint, names },
    }))
  }

  pub(super) fn require_compatible_dynamic_thread(
    &self,
    id: &str,
    dynamic: Option<&ManagedDefinitions>,
  ) -> Result<(), InteractionError> {
    let snapshot = self.inner.snapshot.lock().unwrap_or_else(|error| error.into_inner());
    if snapshot
      .dynamic_tools
      .registrations
      .get(id)
      .is_some_and(|registration| {
        !dynamic.is_some_and(|tools| tools.registration.fingerprint == registration.fingerprint)
      })
    {
      return Err(InteractionError::new(
        ErrorKind::Conflict,
        "Cannot change the dynamic tool declarations of a live Codex thread",
      ));
    }
    Ok(())
  }

  pub(super) fn enroll_dynamic_tools(
    &self,
    target: &SessionTarget,
    dynamic: ManagedDefinitions,
  ) -> Result<(), InteractionError> {
    let id = self.dynamic_target(target)?;
    let mut snapshot = self.inner.snapshot.lock().unwrap_or_else(|error| error.into_inner());
    self.inner.ensure_open()?;
    if !snapshot.bound.contains(id) || snapshot.staged_threads.contains(id) {
      return Err(stale_call());
    }
    if let Some(registered) = snapshot.dynamic_tools.registrations.get(id) {
      if registered.fingerprint != dynamic.registration.fingerprint {
        return Err(InteractionError::new(
          ErrorKind::Conflict,
          "Cannot change the dynamic tool declarations of a live Codex thread",
        ));
      }
    } else {
      snapshot
        .dynamic_tools
        .registrations
        .insert(id.into(), dynamic.registration);
    }
    Ok(())
  }

  fn dynamic_target<'a>(&self, target: &'a SessionTarget) -> Result<&'a str, InteractionError> {
    self.inner.check_identity(target)?;
    target
      .session_id
      .as_deref()
      .ok_or_else(|| InteractionError::invalid("Codex dynamic tools require an exact thread ID"))
  }

  pub(super) fn pending_dynamic_tool_calls(
    &self,
    target: &SessionTarget,
  ) -> Result<Vec<AppToolCall>, InteractionError> {
    let id = self.dynamic_target(target)?;
    let snapshot = self.inner.snapshot.lock().unwrap_or_else(|error| error.into_inner());
    self.inner.ensure_open()?;
    if !snapshot.bound.contains(id) {
      return Err(stale_call());
    }
    let turn = snapshot.dynamic_turn(id);
    Ok(
      snapshot
        .dynamic_tools
        .pending
        .iter()
        .filter(|((thread, _), record)| thread == id && !record.responding && turn == Some(&record.call.turn_id))
        .map(|(_, record)| record.call.clone())
        .collect(),
    )
  }

  pub(super) fn dynamic_tool_receipt(
    &self,
    target: &SessionTarget,
    call_id: &str,
    request_id: &str,
    result: &AppToolResult,
  ) -> Result<AppToolReceiptStatus, InteractionError> {
    let id = self.dynamic_target(target)?;
    let (scope, fingerprint) = response_identity(id, call_id, request_id, result)?;
    let snapshot = self.inner.snapshot.lock().unwrap_or_else(|error| error.into_inner());
    Ok(
      snapshot
        .dynamic_tools
        .receipts
        .lookup(request_id, &scope, &fingerprint)
        .map_err(receipt_error)?
        .unwrap_or(AppToolReceiptStatus::Unknown),
    )
  }

  pub(super) async fn respond_dynamic_tool_call(
    &self,
    target: &SessionTarget,
    call_id: &str,
    request_id: &str,
    result: &AppToolResult,
  ) -> Result<AppToolReceiptStatus, InteractionError> {
    let id = self.dynamic_target(target)?;
    let (scope, fingerprint) = response_identity(id, call_id, request_id, result)?;
    let key = (id.to_owned(), call_id.to_owned());
    let (rpc_id, cancellation) = {
      let mut snapshot = self.inner.snapshot.lock().unwrap_or_else(|error| error.into_inner());
      if let Some(previous) = snapshot
        .dynamic_tools
        .receipts
        .lookup(request_id, &scope, &fingerprint)
        .map_err(receipt_error)?
      {
        return Ok(previous);
      }
      self.inner.ensure_open()?;
      let turn = snapshot.dynamic_turn(id).ok_or_else(stale_call)?;
      let Some(call) = snapshot
        .dynamic_tools
        .pending
        .get(&key)
        .filter(|call| !call.responding && call.call.turn_id == turn)
      else {
        return Err(stale_call());
      };
      let reservation = (call.rpc_id.clone(), call.live.subscribe());
      match snapshot
        .dynamic_tools
        .receipts
        .admit(request_id.to_owned(), scope, fingerprint, AppToolReceiptStatus::Pending)
        .map_err(receipt_error)?
      {
        ReceiptAdmission::New => {
          snapshot
            .dynamic_tools
            .pending
            .get_mut(&key)
            .expect("reserved call")
            .responding = true;
          self.inner.publish_app_tool_calls_changed(id);
        }
        ReceiptAdmission::Replay(status) => return Ok(status),
      }
      reservation
    };
    let inner = self.inner.clone();
    let request_id = request_id.to_owned();
    let response = wire::dynamic_tool_text_result(result.success, &result.text);
    // A disconnected SDK waiter cannot release the reservation or repeat a write.
    tokio::spawn(async move {
      let status = match inner
        .transport
        .respond_to_dynamic_tool(&rpc_id, response, &cancellation)
        .await
      {
        Ok(true) => AppToolReceiptStatus::Sent,
        Ok(false) | Err(_) => AppToolReceiptStatus::Unknown,
      };
      let mut snapshot = inner.snapshot.lock().unwrap_or_else(|error| error.into_inner());
      snapshot.dynamic_tools.remove_call(&key);
      snapshot.dynamic_tools.receipts.retain_outcome(&request_id, status);
      status
    })
    .await
    .map_err(|_| InteractionError::uncertain("Could not confirm the Codex dynamic tool response"))
  }
}

impl Inner {
  // Publish while the caller still holds the snapshot lock so competing
  // reservations and native events cannot reorder changes to the roster.
  pub(super) fn publish_app_tool_calls_changed(&self, id: &str) {
    self.publish(Some(id.to_owned()), RuntimeEventKind::AppToolCallsChanged);
  }

  pub(super) async fn receive_dynamic_tool_call(&self, rpc_id: wire::RpcId, params: Value) {
    let human_id = self.human_commands.contains(&rpc_id);
    let outcome = {
      let mut snapshot = self.snapshot.lock().unwrap_or_else(|error| error.into_inner());
      if human_id || snapshot.interactions.contains_key(&mapping::interaction_id(&rpc_id)) {
        CallAdmission::UnsafeEnvelope
      } else {
        let turn = params["threadId"]
          .as_str()
          .and_then(|id| snapshot.dynamic_turn(id))
          .map(str::to_owned);
        let outcome = snapshot.dynamic_tools.accept(&rpc_id, params, turn.as_deref());
        if let CallAdmission::Accepted(ref thread) = outcome {
          self.publish_app_tool_calls_changed(thread);
        }
        outcome
      }
    };
    match outcome {
      CallAdmission::Accepted(_) | CallAdmission::Duplicate => {}
      CallAdmission::Unavailable => {
        let _ = self
          .transport
          .respond(
            &rpc_id,
            wire::dynamic_tool_text_result(false, "The application tool is unavailable"),
          )
          .await;
      }
      CallAdmission::UnsafeEnvelope => {
        self.disconnect("Codex dynamic tool callback identity could not be verified".into());
        let _ = self.transport.close().await;
      }
    }
  }

  pub(super) fn observe_dynamic_tool_item(&self, method: &str, params: &Value) {
    if !matches!(method, "item/started" | "item/completed") || params["item"]["type"] != "dynamicToolCall" {
      return;
    }
    let item = &params["item"];
    let (Some(thread), Some(turn), Some(call_id)) = (
      params["threadId"].as_str(),
      params["turnId"].as_str(),
      item["id"].as_str(),
    ) else {
      return;
    };
    if ![thread, turn, call_id].into_iter().all(mapping::valid_id) {
      return;
    }
    let key = (thread.to_owned(), call_id.to_owned());
    let mut snapshot = self.snapshot.lock().unwrap_or_else(|error| error.into_inner());
    if method == "item/completed" {
      if snapshot
        .dynamic_tools
        .witnesses
        .get(&key)
        .is_some_and(|witness| witness.turn_id == turn)
      {
        snapshot.dynamic_tools.witnesses.remove(&key);
      }
      if snapshot
        .dynamic_tools
        .pending
        .get(&key)
        .is_some_and(|record| record.call.turn_id == turn)
        && snapshot.dynamic_tools.remove_call(&key)
      {
        self.publish_app_tool_calls_changed(thread);
      }
      return;
    }
    if snapshot.dynamic_turn(thread) != Some(turn)
      || item["status"] != "inProgress"
      || snapshot.dynamic_tools.witnesses.len() >= MAX_CALLBACKS
      || snapshot.dynamic_tools.seen_calls.contains(&key)
    {
      return;
    }
    let (Some(namespace), Some(name), Some((fingerprint, _))) = (
      item["namespace"].as_str(),
      item["tool"].as_str(),
      argument_evidence(&item["arguments"]),
    ) else {
      return;
    };
    if snapshot.dynamic_tools.allows(thread, namespace, name) {
      let witness = Witness {
        turn_id: turn.into(),
        namespace: namespace.into(),
        name: name.into(),
        fingerprint,
      };
      snapshot.dynamic_tools.witnesses.entry(key).or_insert(witness);
    }
  }
}

/// Preserve the tool's name, status and outcome in the event stream while
/// keeping arguments and returned text on the explicitly authorized surface.
pub(super) fn redact_dynamic_items(envelope: &mut Value) {
  match envelope["method"].as_str() {
    Some("item/started" | "item/completed") => {
      if let Some(item) = envelope.pointer_mut("/params/item") {
        redact_item(item);
      }
    }
    Some("turn/started" | "turn/completed") => {
      if let Some(turn) = envelope.pointer_mut("/params/turn") {
        redact_turn(turn);
      }
    }
    Some("thread/started") => redact_turns(envelope.pointer_mut("/params/thread/turns")),
    None if envelope.get("id").is_some() => {
      // An ordinary late-open or turn-page response can reach the generic
      // stream after its matching pending request is gone.
      redact_turns(envelope.pointer_mut("/result/thread/turns"));
      redact_turns(envelope.pointer_mut("/result/data"));
      if let Some(turn) = envelope.pointer_mut("/result/turn") {
        redact_turn(turn);
      }
    }
    _ => {}
  }
}

fn redact_turns(turns: Option<&mut Value>) {
  if let Some(turns) = turns.and_then(Value::as_array_mut) {
    turns.iter_mut().for_each(redact_turn);
  }
}

fn redact_turn(turn: &mut Value) {
  if let Some(items) = turn.get_mut("items").and_then(Value::as_array_mut) {
    items.iter_mut().for_each(redact_item);
  }
}

fn redact_item(item: &mut Value) {
  if let Some(object) = item
    .as_object_mut()
    .filter(|item| item.get("type").and_then(Value::as_str) == Some("dynamicToolCall"))
  {
    object.insert("arguments".into(), Value::Null);
    object.insert("contentItems".into(), Value::Null);
  }
}

fn argument_evidence(arguments: &Value) -> Option<(Digest32, usize)> {
  if !arguments.is_object() {
    return None;
  }
  let data = serde_json::to_vec(arguments).ok()?;
  (data.len() <= MAX_ARGUMENT_BYTES).then(|| (Sha256::digest(&data).into(), data.len()))
}

fn response_identity(
  thread: &str,
  call_id: &str,
  request_id: &str,
  result: &AppToolResult,
) -> Result<(String, Digest32), InteractionError> {
  if !mapping::valid_id(call_id)
    || result.text.len() > MAX_RESULT_BYTES
    || !uuid::Uuid::parse_str(request_id)
      .is_ok_and(|uuid| !uuid.is_nil() && uuid.hyphenated().to_string() == request_id)
  {
    return Err(InteractionError::invalid(
      "Invalid Codex dynamic tool response identity or text size",
    ));
  }
  let scope = serde_json::to_string(&(thread, call_id)).expect("strings serialize");
  let fingerprint = Sha256::digest(serde_json::to_vec(result).expect("tool result serializes")).into();
  Ok((scope, fingerprint))
}

fn receipt_error(error: ReceiptError) -> InteractionError {
  match error {
    ReceiptError::Conflict => InteractionError::new(
      ErrorKind::Conflict,
      "The dynamic tool response request ID was already used with a different scope or result",
    ),
    ReceiptError::Full => {
      InteractionError::unavailable("This Codex runtime reached its retained dynamic tool response limit")
    }
  }
}

fn stale_call() -> InteractionError {
  InteractionError::new(
    ErrorKind::StaleTarget,
    "The dynamic tool call is no longer pending on the selected Codex thread",
  )
}
