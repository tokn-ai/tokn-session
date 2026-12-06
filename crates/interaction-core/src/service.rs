use crate::*;
use sha2::{Digest, Sha256};
use std::{
  collections::{BTreeMap, HashMap, HashSet},
  sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
  },
};
use tokio::sync::{broadcast, watch};

const MAX_RUNTIMES: usize = 64;
const MAX_SESSIONS: usize = 1024;
const MAX_INTERACTIONS: usize = 256;
const MAX_SUBAGENTS: usize = 512;
const CHILD_INTERACTION_READ_RETRIES: usize = 2;

type Outcome = Result<Reply, InteractionError>;
type InteractionKey = (Option<String>, String);
type ShutdownCompletion = watch::Receiver<Option<Vec<InteractionError>>>;

pub(crate) enum ReadFailure {
  GenerationAdvanced,
  Interaction(InteractionError),
}

impl From<InteractionError> for ReadFailure {
  fn from(error: InteractionError) -> Self {
    Self::Interaction(error)
  }
}

impl From<ReadFailure> for InteractionError {
  fn from(error: ReadFailure) -> Self {
    match error {
      ReadFailure::GenerationAdvanced => {
        Self::unavailable("Live state advanced during the query; refresh its baseline")
      }
      ReadFailure::Interaction(error) => error,
    }
  }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct RuntimeSnapshot {
  pub descriptor: RuntimeDescriptor,
  pub connected: bool,
  pub recovery_required: bool,
  /// Recovery coverage exceeded its bound; mutations require a fresh attachment.
  pub reattach_required: bool,
  pub last_sequence: Option<u64>,
  pub states: Vec<SessionState>,
  pub pending_interactions: Vec<PendingInteraction>,
}

struct Cache {
  generation: u64,
  interaction_generation: u64,
  recovery_epoch: u64,
  connected: bool,
  terminal: bool,
  coordinator_suspended: bool,
  recovery_required: bool,
  reattach_required: bool,
  last_sequence: Option<u64>,
  states: BTreeMap<Option<String>, SessionState>,
  pending: BTreeMap<InteractionKey, PendingInteraction>,
  claims: HashMap<InteractionKey, String>,
  required_scopes: HashSet<Option<String>>,
  state_baselines: HashSet<Option<String>>,
  pending_baselines: HashSet<Option<String>>,
}
impl Default for Cache {
  fn default() -> Self {
    Self {
      generation: 0,
      interaction_generation: 0,
      recovery_epoch: 0,
      connected: false,
      terminal: false,
      coordinator_suspended: false,
      recovery_required: true,
      reattach_required: false,
      last_sequence: None,
      states: BTreeMap::new(),
      pending: BTreeMap::new(),
      claims: HashMap::new(),
      required_scopes: HashSet::new(),
      state_baselines: HashSet::new(),
      pending_baselines: HashSet::new(),
    }
  }
}
impl Cache {
  fn interactions_changed(&mut self) {
    self.generation = self.generation.wrapping_add(1);
    self.interaction_generation = self.interaction_generation.wrapping_add(1);
  }

  fn query_generation(&self, child_interactions: bool) -> u64 {
    if child_interactions {
      self.interaction_generation
    } else {
      self.generation
    }
  }

  fn invalidate(&mut self) {
    self.interactions_changed();
    self.recovery_epoch = self.recovery_epoch.wrapping_add(1);
    self.recovery_required = true;
    for scope in self
      .states
      .keys()
      .chain(self.pending.keys().map(|(session, _)| session))
      .chain(self.claims.keys().map(|(session, _)| session))
    {
      if !self.required_scopes.contains(scope) && self.required_scopes.len() >= MAX_SESSIONS {
        // Truncated recovery coverage cannot safely authorize later mutations.
        self.reattach_required = true;
        break;
      }
      self.required_scopes.insert(scope.clone());
    }
    self.state_baselines.clear();
    self.pending_baselines.clear();
    self.pending.clear();
    for state in self.states.values_mut() {
      state.status = ExecutionState::Unknown;
      state.revision = None;
    }
  }

  fn scope_recovered(&self, scope: &Option<String>) -> bool {
    self.state_baselines.contains(scope)
      && (self.pending_baselines.contains(&None) || self.pending_baselines.contains(scope))
  }

  fn mark_terminal(&mut self) -> bool {
    let was_connected = self.connected;
    if !self.terminal {
      self.invalidate();
      self.connected = false;
      self.terminal = true;
    }
    was_connected
  }

  fn update_recovery(&mut self) {
    if self.reattach_required {
      self.recovery_required = true;
      return;
    }
    self.recovery_required = if self.required_scopes.is_empty() {
      !self.state_baselines.iter().any(|scope| self.scope_recovered(scope))
    } else {
      !self.required_scopes.iter().all(|scope| self.scope_recovered(scope))
    };
  }
}

pub(crate) struct SessionBaseline {
  pub(crate) epoch: u64,
  pub(crate) recovered: bool,
}

struct RuntimeEntry {
  descriptor: RuntimeDescriptor,
  closing: AtomicBool,
  adapter: Arc<dyn InteractionAdapter>,
  cache: Mutex<Cache>,
  pump: Mutex<Option<tokio::task::JoinHandle<()>>>,
}
impl Drop for RuntimeEntry {
  fn drop(&mut self) {
    if let Some(pump) = self.pump.get_mut().unwrap_or_else(|error| error.into_inner()).take() {
      pump.abort();
    }
  }
}
struct Admission {
  receipts: ReceiptLedger<Outcome>,
  messages: HashSet<String>,
  native_queues: HashSet<String>,
}
struct Inner {
  stopping: AtomicBool,
  runtimes: Mutex<HashMap<String, Arc<RuntimeEntry>>>,
  admission: Mutex<Admission>,
  events: broadcast::Sender<RuntimeEvent>,
  app_tool_invalidations: watch::Sender<()>,
  shutdown: Mutex<Option<ShutdownCompletion>>,
}

/// Host-side orchestration shared by native, CLI, and remote frontends.
/// Register adapters explicitly; inspecting a snapshot never spawns a process.
#[derive(Clone)]
pub struct InteractionService(Arc<Inner>);

impl Default for InteractionService {
  fn default() -> Self {
    Self(Arc::new(Inner {
      stopping: AtomicBool::new(false),
      runtimes: Mutex::new(HashMap::new()),
      admission: Mutex::new(Admission {
        receipts: ReceiptLedger::new(1024),
        messages: HashSet::new(),
        native_queues: HashSet::new(),
      }),
      events: broadcast::channel(256).0,
      app_tool_invalidations: watch::channel(()).0,
      shutdown: Mutex::new(None),
    }))
  }
}

impl InteractionService {
  pub fn register(&self, adapter: Arc<dyn InteractionAdapter>) -> Result<RuntimeDescriptor, InteractionError> {
    let descriptor = adapter.descriptor();
    validate_id(&descriptor.runtime_id)?;
    validate_id(&descriptor.instance_id)?;
    let handle = tokio::runtime::Handle::try_current()
      .map_err(|_| InteractionError::unavailable("Register runtimes inside an async runtime"))?;
    let mut events = adapter.subscribe();
    let entry = Arc::new(RuntimeEntry {
      descriptor: descriptor.clone(),
      closing: AtomicBool::new(false),
      adapter,
      cache: Mutex::new(Cache::default()),
      pump: Mutex::new(None),
    });
    {
      let mut runtimes = self.0.runtimes.lock().unwrap_or_else(|error| error.into_inner());
      if self.0.stopping.load(Ordering::Acquire) {
        return Err(InteractionError::unavailable("Interaction service is shutting down"));
      }
      if runtimes.contains_key(&descriptor.runtime_id) {
        return Err(InteractionError::new(
          ErrorKind::Conflict,
          "Detach the existing runtime before replacing it",
        ));
      }
      if runtimes.len() >= MAX_RUNTIMES {
        return Err(InteractionError::unavailable("Runtime capacity reached"));
      }
      runtimes.insert(descriptor.runtime_id.clone(), entry.clone());
    }
    let weak_entry = Arc::downgrade(&entry);
    let output = self.0.events.clone();
    let app_tool_invalidations = self.0.app_tool_invalidations.clone();
    let managed_codex = is_managed_codex(&descriptor);
    let pump = handle.spawn(async move {
      loop {
        match events.recv().await {
          Ok(event) => {
            let Some(entry) = weak_entry.upgrade() else {
              break;
            };
            let effect = apply_event(&entry, &event);
            if managed_codex && effect.interrupted {
              app_tool_invalidations.send_replace(());
            }
            if effect.forward {
              let _ = output.send(event);
            }
          }
          Err(broadcast::error::RecvError::Lagged(_)) => {
            let Some(entry) = weak_entry.upgrade() else {
              break;
            };
            entry
              .cache
              .lock()
              .unwrap_or_else(|error| error.into_inner())
              .invalidate();
            if managed_codex {
              app_tool_invalidations.send_replace(());
            }
          }
          Err(broadcast::error::RecvError::Closed) => {
            if let Some(entry) = weak_entry.upgrade() {
              let was_connected = {
                let mut cache = entry.cache.lock().unwrap_or_else(|error| error.into_inner());
                cache.mark_terminal()
              };
              if managed_codex && was_connected {
                app_tool_invalidations.send_replace(());
              }
            }
            break;
          }
        }
      }
    });
    *entry.pump.lock().unwrap_or_else(|error| error.into_inner()) = Some(pump);
    Ok(descriptor)
  }

  pub fn subscribe(&self) -> broadcast::Receiver<RuntimeEvent> {
    self.0.events.subscribe()
  }

  /// Coalesced resets for lost managed Codex app-tool hints. These have no adapter sequence number.
  pub(crate) fn subscribe_app_tool_invalidations(&self) -> watch::Receiver<()> {
    self.0.app_tool_invalidations.subscribe()
  }

  pub fn snapshots(&self) -> Vec<RuntimeSnapshot> {
    let entries = self
      .0
      .runtimes
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .values()
      .cloned()
      .collect::<Vec<_>>();
    let mut snapshots = entries.iter().map(snapshot).collect::<Vec<_>>();
    snapshots.sort_by(|a, b| a.descriptor.runtime_id.cmp(&b.descriptor.runtime_id));
    snapshots
  }

  pub fn snapshot(&self, runtime_id: &str) -> Option<RuntimeSnapshot> {
    self
      .0
      .runtimes
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .get(runtime_id)
      .map(snapshot)
  }

  pub(crate) fn session_baseline(&self, target: &SessionTarget) -> Result<SessionBaseline, InteractionError> {
    self.with_session_cache(target, |cache| {
      Ok(SessionBaseline {
        epoch: cache.recovery_epoch,
        recovered: cache.scope_recovered(&target.session_id),
      })
    })
  }

  fn with_session_cache<T>(
    &self,
    target: &SessionTarget,
    access: impl FnOnce(&mut Cache) -> Result<T, InteractionError>,
  ) -> Result<T, InteractionError> {
    if target.session_id.is_none() {
      return Err(InteractionError::invalid(
        "Baseline recovery requires an exact native session",
      ));
    }
    let runtimes = self.0.runtimes.lock().unwrap_or_else(|error| error.into_inner());
    let entry = runtimes.get(&target.runtime_id).ok_or_else(stale)?;
    if entry.descriptor.instance_id != target.instance_id || entry.closing.load(Ordering::Acquire) {
      return Err(stale());
    }
    let mut cache = entry.cache.lock().unwrap_or_else(|error| error.into_inner());
    if !cache.connected || cache.reattach_required {
      return Err(InteractionError::unavailable(
        "The selected runtime needs reattachment before recovering the session",
      ));
    }
    access(&mut cache)
  }

  /// Fence this exact instance even if the interaction event receiver kept up.
  pub(crate) fn invalidate_coordinator_runtime(&self, runtime_id: &str, instance_id: &str, terminal: bool) {
    let runtimes = self.0.runtimes.lock().unwrap_or_else(|error| error.into_inner());
    let Some(entry) = runtimes
      .get(runtime_id)
      .filter(|entry| entry.descriptor.instance_id == instance_id)
    else {
      return;
    };
    {
      let mut cache = entry.cache.lock().unwrap_or_else(|error| error.into_inner());
      if terminal {
        cache.mark_terminal();
      } else if !cache.terminal {
        cache.invalidate();
        cache.coordinator_suspended = true;
      }
    }
    if is_managed_codex(&entry.descriptor) {
      self.0.app_tool_invalidations.send_replace(());
    }
  }

  pub(crate) fn finish_coordinator_recovery(
    &self,
    target: &SessionTarget,
    expected_epoch: u64,
    all_bindings_restored: bool,
  ) -> Result<(), InteractionError> {
    self.with_session_cache(target, |cache| {
      if cache.recovery_epoch != expected_epoch || !cache.scope_recovered(&target.session_id) {
        return Err(InteractionError::unavailable(
          "Live session observations changed during recovery",
        ));
      }
      if all_bindings_restored {
        cache.coordinator_suspended = false;
      }
      Ok(())
    })
  }

  /// Reserve the runtime ID until its owned child has stopped or its endpoint is detached.
  pub async fn detach(&self, runtime_id: &str, expected_instance_id: &str) -> Result<(), InteractionError> {
    let entry = {
      let runtimes = self.0.runtimes.lock().unwrap_or_else(|error| error.into_inner());
      let entry = runtimes
        .get(runtime_id)
        .ok_or_else(|| InteractionError::unavailable("Unknown runtime"))?;
      if entry.descriptor.instance_id != expected_instance_id {
        return Err(stale());
      }
      if entry.closing.swap(true, Ordering::AcqRel) {
        return Err(InteractionError::new(ErrorKind::Conflict, "Runtime is already closing"));
      }
      entry.clone()
    };
    let service = self.clone();
    let runtime_id = runtime_id.to_owned();
    tokio::spawn(async move {
      if let Some(pump) = entry.pump.lock().unwrap_or_else(|error| error.into_inner()).take() {
        pump.abort();
      }
      let result = tokio::time::timeout(std::time::Duration::from_secs(10), entry.adapter.close())
        .await
        .unwrap_or_else(|_| Err(InteractionError::uncertain("Runtime detach timed out")));
      if result.is_ok() {
        service
          .0
          .runtimes
          .lock()
          .unwrap_or_else(|error| error.into_inner())
          .remove(&runtime_id);
      }
      result
    })
    .await
    .unwrap_or_else(|_| Err(InteractionError::uncertain("Runtime detach was interrupted")))
  }

  /// Read a previously admitted MCP replacement without contacting the runtime
  /// or reserving a request ID. No provider details leave the receipt ledger.
  pub fn mcp_replacement_receipt(
    &self,
    target: &SessionTarget,
    request_id: &str,
    servers: &[McpServer],
  ) -> Result<McpReplacementReceiptStatus, InteractionError> {
    validate_mcp_servers(servers)?;
    self.mutation_receipt_status(
      target,
      request_id,
      &Command::ReplaceMcpServers {
        servers: servers.to_vec(),
      },
    )
  }

  /// Inspect the cancellation from this daemon even after the adapter is gone.
  pub fn subagent_cancellation_receipt(
    &self,
    target: &SessionTarget,
    request_id: &str,
    subagent_id: &str,
    child_session_id: &str,
    execution_id: Option<&str>,
  ) -> Result<MutationReceiptStatus, InteractionError> {
    validate_subagent_cancellation(target, subagent_id, child_session_id, execution_id)?;
    self.mutation_receipt_status(
      target,
      request_id,
      &Command::CancelSubagent {
        subagent_id: subagent_id.into(),
        child_session_id: child_session_id.into(),
        execution_id: execution_id.map(str::to_owned),
      },
    )
  }

  fn mutation_receipt_status(
    &self,
    target: &SessionTarget,
    request_id: &str,
    command: &Command,
  ) -> Result<MutationReceiptStatus, InteractionError> {
    validate_id(request_id)?;
    validate_id(&target.runtime_id)?;
    validate_id(&target.instance_id)?;
    let native_id = target
      .session_id
      .as_deref()
      .ok_or_else(|| InteractionError::invalid("Native mutation receipts require an explicit session ID"))?;
    validate_id(native_id)?;
    let (scope, fingerprint) = mutation_receipt_identity(target, command)?;
    let outcome = self
      .0
      .admission
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .receipts
      .lookup(request_id, &scope, &fingerprint)
      .map_err(receipt_error)?;
    Ok(match outcome {
      None => MutationReceiptStatus::Unknown,
      Some(Ok(Reply::Pending)) => MutationReceiptStatus::Pending,
      Some(Ok(Reply::Acknowledged)) => MutationReceiptStatus::Acknowledged,
      Some(Err(error)) if error.kind == ErrorKind::Uncertain => MutationReceiptStatus::Uncertain,
      Some(Err(_)) => MutationReceiptStatus::Failed,
      Some(Ok(_)) => MutationReceiptStatus::Uncertain,
    })
  }

  fn request_runtime(&self, request: &InteractionRequest) -> Result<Arc<RuntimeEntry>, InteractionError> {
    validate_id(&request.request_id)?;
    validate_id(&request.target.runtime_id)?;
    validate_id(&request.target.instance_id)?;
    if let Some(id) = &request.target.session_id {
      validate_id(id)?;
    }
    if let Command::ReplaceMcpServers { servers } = &request.command {
      validate_mcp_servers(servers)?;
    }
    if let Command::CancelSubagent {
      subagent_id,
      child_session_id,
      execution_id,
    } = &request.command
    {
      validate_subagent_cancellation(&request.target, subagent_id, child_session_id, execution_id.as_deref())?;
    }
    if let Command::RespondChild { child_session_id, .. } = &request.command {
      validate_id(child_session_id)?;
      if request.target.session_id.as_ref() == Some(child_session_id) {
        return Err(InteractionError::invalid(
          "A child request must name a different session from its parent",
        ));
      }
    }
    if matches!(request.command, Command::PendingChildInteractions) && request.target.session_id.is_none() {
      return Err(InteractionError::invalid(
        "Child interaction discovery requires an explicit native parent",
      ));
    }
    let entry = self
      .0
      .runtimes
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .get(&request.target.runtime_id)
      .cloned()
      .ok_or_else(|| InteractionError::unavailable("Unknown runtime"))?;
    if entry.descriptor.instance_id != request.target.instance_id {
      return Err(stale());
    }
    Ok(entry)
  }

  fn available_descriptor(
    &self,
    entry: &RuntimeEntry,
    operation: Operation,
  ) -> Result<RuntimeDescriptor, InteractionError> {
    if self.0.stopping.load(Ordering::Acquire) || entry.closing.load(Ordering::Acquire) {
      return Err(InteractionError::unavailable("Runtime is closing"));
    }
    let descriptor = current_descriptor(entry)?;
    if !descriptor.capabilities.supports(operation) {
      let reason = descriptor
        .capabilities
        .operations
        .get(&operation)
        .and_then(|capability| capability.reason.clone())
        .unwrap_or_else(|| format!("{operation:?} is unavailable on this runtime"));
      return Err(InteractionError::unsupported(reason));
    }
    Ok(descriptor)
  }

  pub(crate) async fn read_baseline(&self, request: &InteractionRequest) -> Result<Reply, ReadFailure> {
    if !matches!(request.command, Command::State | Command::PendingInteractions) {
      return Err(InteractionError::invalid("Expected a baseline query").into());
    }
    let entry = self.request_runtime(request)?;
    self.available_descriptor(&entry, request.command.operation())?;
    query_runtime(&entry, request).await
  }

  pub async fn execute(&self, request: InteractionRequest) -> Outcome {
    let entry = self.request_runtime(&request)?;
    if let Command::CancelSubagent { execution_id, .. } = &request.command {
      match (entry.descriptor.provider, entry.descriptor.ownership, execution_id) {
        (Provider::ZCode, Ownership::Managed, Some(_)) => {}
        (Provider::ZCode, Ownership::Managed, None) => {
          return Err(InteractionError::invalid(
            "ZCode cancellation requires the observed child execution ID",
          ));
        }
        (Provider::ZCode, _, _) => {
          return Err(InteractionError::unsupported(
            "ZCode child cancellation requires a managed runtime",
          ));
        }
        (_, _, Some(_)) => {
          return Err(InteractionError::invalid(
            "This provider does not accept a child execution ID",
          ));
        }
        (_, _, None) => {}
      }
    }
    let mutation_identity = if request.command.is_mutation() {
      let (scope, fingerprint) = mutation_receipt_identity(&request.target, &request.command)?;
      if let Some(response) = self
        .0
        .admission
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .receipts
        .lookup(&request.request_id, &scope, &fingerprint)
        .map_err(receipt_error)?
      {
        return response;
      }
      Some((scope, fingerprint))
    } else {
      None
    };
    let descriptor = self.available_descriptor(&entry, request.command.operation())?;
    if let Command::Message { input, delivery } = &request.command {
      if input.text.trim().is_empty() && input.images.is_empty() {
        return Err(InteractionError::invalid("Message cannot be empty"));
      }
      input.hidden_tools.validate_delivery(Some(*delivery))?;
      if !input.hidden_tools.is_empty()
        && (descriptor.provider != Provider::ZCode || !descriptor.capabilities.per_input_tool_visibility)
      {
        return Err(InteractionError::unsupported(
          "This runtime does not support per-input tool visibility",
        ));
      }
      if input.model.is_some()
        && !descriptor.capabilities.atomic_model_on_send
        && !descriptor.capabilities.per_input_model
      {
        return Err(InteractionError::unsupported(
          "This runtime cannot bind model intent to input admission",
        ));
      }
    }
    if let Command::EditLastMessage {
      text,
      expected_message_id,
    } = &request.command
    {
      validate_edit_last_message(text, expected_message_id)?;
    }
    match &request.command {
      Command::Respond {
        response: InteractionResponse::McpForm { .. },
        ..
      } if descriptor.ownership != Ownership::Managed => {
        return Err(InteractionError::unsupported(
          "MCP forms require the managed session that requested them",
        ));
      }
      Command::RespondChild {
        response: InteractionResponse::McpForm { .. },
        ..
      } => {
        return Err(InteractionError::unsupported(
          "MCP forms require the managed session that requested them",
        ));
      }
      _ => {}
    }
    let Some((scope, fingerprint)) = mutation_identity else {
      return query_runtime(&entry, &request).await.map_err(Into::into);
    };
    if request.target.session_id.is_none() {
      return Err(InteractionError::invalid(
        "Mutations require an explicit native session ID",
      ));
    }
    let message = matches!(
      request.command,
      Command::Message { .. } | Command::EditLastMessage { .. }
    );
    // Queue support alone does not establish concurrent native admission.
    let native_queue = descriptor.provider == Provider::Grok
      && matches!(
        request.command,
        Command::Message {
          delivery: DeliveryMode::Queue,
          ..
        }
      );
    let response = response_route(&request);
    {
      let mut admission = self.0.admission.lock().unwrap_or_else(|error| error.into_inner());
      if let Some(response) = admission
        .receipts
        .lookup(&request.request_id, &scope, &fingerprint)
        .map_err(receipt_error)?
      {
        return response;
      }
      {
        let cache = entry.cache.lock().unwrap_or_else(|error| error.into_inner());
        if cache.terminal || cache.coordinator_suspended {
          return Err(InteractionError::unavailable(
            "Runtime event delivery needs recovery before writing",
          ));
        }
        if cache.reattach_required {
          return Err(InteractionError::unavailable(
            "Runtime recovery exceeded its session bound; detach and attach again before writing",
          ));
        }
      }
      if message && (admission.native_queues.contains(&scope) || (!native_queue && admission.messages.contains(&scope)))
      {
        return Err(InteractionError::new(
          ErrorKind::Conflict,
          "A message or edit is already awaiting native admission",
        ));
      }
      if let Some((key, _)) = &response {
        validate_id(&key.1)?;
        let cache = entry.cache.lock().unwrap_or_else(|error| error.into_inner());
        if !cache.pending.contains_key(key) {
          return Err(InteractionError::new(
            ErrorKind::StaleTarget,
            "This interaction is no longer known to be pending; refresh live requests",
          ));
        }
        if cache.claims.contains_key(key) {
          return Err(InteractionError::new(
            ErrorKind::Conflict,
            "This interaction already has an answer submission",
          ));
        }
      }
      admission
        .receipts
        .admit(
          request.request_id.clone(),
          scope.clone(),
          fingerprint,
          Ok(Reply::Pending),
        )
        .map_err(receipt_error)?;
      if let Some((key, response)) = response {
        let mut cache = entry.cache.lock().unwrap_or_else(|error| error.into_inner());
        let validation = cache
          .pending
          .get(&key)
          .ok_or_else(|| InteractionError::new(ErrorKind::StaleTarget, "Interaction ended before response admission"))
          .and_then(|pending| validate_response(pending, response));
        if let Err(error) = validation {
          admission.receipts.complete(&request.request_id, Err(error.clone()));
          return Err(error);
        }
        cache.claims.insert(key, request.request_id.clone());
      }
      if native_queue {
        admission.native_queues.insert(scope.clone());
      } else if message {
        admission.messages.insert(scope.clone());
      }
    }
    let service = self.clone();
    // Admission survives a caller's disconnect. No uncertain operation is replayed.
    tokio::spawn(async move {
      let adapter = entry.adapter.clone();
      let mutation = request.clone();
      let result = tokio::spawn(async move { adapter.execute(mutation).await })
        .await
        .unwrap_or_else(|_| {
          Err(InteractionError::uncertain(
            "Native operation was interrupted; inspect state before another attempt",
          ))
        });
      let result = result.and_then(|reply| {
        validate_reply(&request, &reply)?;
        Ok(reply)
      });
      match &result {
        Ok(reply) => apply_reply(
          &mut entry.cache.lock().unwrap_or_else(|error| error.into_inner()),
          &request,
          reply,
        ),
        Err(error) if error.kind != ErrorKind::Uncertain => {
          if let Some((key, _)) = response_route(&request) {
            entry
              .cache
              .lock()
              .unwrap_or_else(|error| error.into_inner())
              .claims
              .remove(&key);
          }
        }
        _ => {}
      }
      let mut admission = service.0.admission.lock().unwrap_or_else(|error| error.into_inner());
      if native_queue {
        admission.native_queues.remove(&scope);
      } else if message {
        admission.messages.remove(&scope);
      }
      if result.as_ref().is_err_and(|error| error.kind == ErrorKind::Uncertain) {
        admission.receipts.retain_outcome(&request.request_id, result.clone());
      } else {
        admission.receipts.complete(&request.request_id, result.clone());
      }
      result
    })
    .await
    .unwrap_or_else(|_| Err(InteractionError::uncertain("Operation admission was interrupted")))
  }

  /// Stop owned children and detach external endpoints. Call before the host runtime exits.
  /// Cleanup survives cancellation; concurrent and later callers await the same result.
  pub async fn shutdown(&self) -> Vec<InteractionError> {
    let mut completion = {
      let mut shutdown = self.0.shutdown.lock().unwrap_or_else(|error| error.into_inner());
      shutdown
        .get_or_insert_with(|| {
          self.0.stopping.store(true, Ordering::Release);
          let (sender, receiver) = watch::channel(None);
          let service = self.clone();
          tokio::spawn(async move {
            let errors = service.close_all().await;
            let _ = sender.send(Some(errors));
          });
          receiver
        })
        .clone()
    };
    loop {
      if let Some(errors) = completion.borrow_and_update().clone() {
        return errors;
      }
      if completion.changed().await.is_err() {
        return vec![InteractionError::uncertain("Runtime shutdown was interrupted")];
      }
    }
  }

  async fn close_all(&self) -> Vec<InteractionError> {
    self.0.stopping.store(true, Ordering::Release);
    let entries = self
      .0
      .runtimes
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .drain()
      .map(|(_, entry)| entry)
      .collect::<Vec<_>>();
    let mut closing = tokio::task::JoinSet::new();
    for entry in entries {
      entry.closing.store(true, Ordering::Release);
      if let Some(pump) = entry.pump.lock().unwrap_or_else(|error| error.into_inner()).take() {
        pump.abort();
      }
      closing.spawn(async move {
        tokio::time::timeout(std::time::Duration::from_secs(10), entry.adapter.close())
          .await
          .unwrap_or_else(|_| Err(InteractionError::uncertain("Runtime shutdown timed out")))
      });
    }
    let mut errors = Vec::new();
    while let Some(result) = closing.join_next().await {
      match result {
        Ok(Ok(())) => {}
        Ok(Err(error)) => errors.push(error),
        Err(_) => errors.push(InteractionError::uncertain("Runtime shutdown was interrupted")),
      }
    }
    errors
  }
}

fn current_descriptor(entry: &RuntimeEntry) -> Result<RuntimeDescriptor, InteractionError> {
  let descriptor = entry.adapter.descriptor();
  if descriptor.runtime_id != entry.descriptor.runtime_id
    || descriptor.instance_id != entry.descriptor.instance_id
    || descriptor.provider != entry.descriptor.provider
    || descriptor.ownership != entry.descriptor.ownership
  {
    return Err(stale());
  }
  Ok(descriptor)
}

async fn query_runtime(entry: &RuntimeEntry, request: &InteractionRequest) -> Result<Reply, ReadFailure> {
  let child_interactions = matches!(request.command, Command::PendingChildInteractions);
  let mut retries = if child_interactions {
    CHILD_INTERACTION_READ_RETRIES
  } else {
    0
  };
  loop {
    if entry.closing.load(Ordering::Acquire) {
      return Err(InteractionError::unavailable("Runtime is closing").into());
    }
    let generation = entry
      .cache
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .query_generation(child_interactions);
    let reply = entry.adapter.execute(request.clone()).await?;
    validate_reply(request, &reply)?;
    let mut cache = entry.cache.lock().unwrap_or_else(|error| error.into_inner());
    if baseline_reply(&reply) && cache.query_generation(child_interactions) != generation {
      // Re-read on the same adapter. A racing callback must not be replaced
      // by an older observation, and this read cannot start or answer one.
      if retries > 0 {
        retries -= 1;
        continue;
      }
      return Err(ReadFailure::GenerationAdvanced);
    }
    if let Reply::ChildInteractions(items) = &reply {
      if cache.reattach_required {
        return Err(
          InteractionError::unavailable("The runtime needs reattachment before inspecting child requests").into(),
        );
      }
      let new_entries = items
        .iter()
        .filter(|item| !cache.pending.contains_key(&pending_key(item)))
        .count();
      if new_entries > MAX_INTERACTIONS.saturating_sub(cache.pending.len()) {
        return Err(InteractionError::unavailable("The runtime cannot retain more child interaction requests").into());
      }
    }
    apply_reply(&mut cache, request, &reply);
    return Ok(reply);
  }
}

fn validate_reply(request: &InteractionRequest, reply: &Reply) -> Result<(), InteractionError> {
  let matches = match (&request.command, reply) {
    (Command::Metadata, Reply::Metadata(_))
    | (Command::Models, Reply::Models(_))
    | (Command::ListMcpServers, Reply::McpServers(_)) => true,
    (Command::ListSubagents, Reply::Subagents(children)) => {
      let mut ids = HashSet::new();
      children.len() <= MAX_SUBAGENTS
        && children.iter().all(|child| {
          validate_id(&child.id).is_ok()
            && validate_id(&child.session_id).is_ok()
            && child.execution_id.as_deref().is_none_or(|id| validate_id(id).is_ok())
            && request.target.session_id.as_deref() != Some(child.session_id.as_str())
            && ids.insert(child.id.as_str())
        })
    }
    (Command::State, Reply::State(state)) => {
      request.target.session_id.is_none() || state.session_id == request.target.session_id
    }
    (Command::PendingInteractions, Reply::Interactions(items)) => items.iter().all(|item| {
      valid_pending(item) && (request.target.session_id.is_none() || item.session_id == request.target.session_id)
    }),
    (Command::PendingChildInteractions, Reply::ChildInteractions(items)) => {
      let mut keys = HashSet::new();
      items.len() <= MAX_INTERACTIONS
        && items.iter().all(|item| {
          item.session_id.as_deref().is_some_and(|child| {
            Some(child) != request.target.session_id.as_deref()
              && validate_id(child).is_ok()
              && item.kind != InteractionKind::McpForm
              && valid_pending(item)
              && keys.insert((child, item.interaction_id.as_str()))
          })
        })
    }
    (Command::Message { .. }, Reply::Admission(_))
    | (
      Command::EditLastMessage { .. }
      | Command::Respond { .. }
      | Command::RespondChild { .. }
      | Command::ReplaceMcpServers { .. }
      | Command::CancelSubagent { .. }
      | Command::CancelTurn,
      Reply::Acknowledged,
    ) => true,
    _ => false,
  };
  if matches {
    Ok(())
  } else if request.command.is_mutation() {
    Err(InteractionError::uncertain(
      "Native reply did not match the admitted operation; inspect state before retrying",
    ))
  } else {
    Err(InteractionError::unavailable(
      "Native reply did not match the queried session or operation",
    ))
  }
}

fn snapshot(entry: &Arc<RuntimeEntry>) -> RuntimeSnapshot {
  let cache = entry.cache.lock().unwrap_or_else(|error| error.into_inner());
  RuntimeSnapshot {
    descriptor: current_descriptor(entry).unwrap_or_else(|_| entry.descriptor.clone()),
    connected: cache.connected,
    recovery_required: cache.recovery_required,
    reattach_required: cache.reattach_required,
    last_sequence: cache.last_sequence,
    states: cache.states.values().cloned().collect(),
    pending_interactions: cache.pending.values().cloned().collect(),
  }
}

fn is_managed_codex(descriptor: &RuntimeDescriptor) -> bool {
  descriptor.provider == Provider::Codex && descriptor.ownership == Ownership::Managed
}

#[derive(Default)]
struct EventEffect {
  forward: bool,
  interrupted: bool,
}

fn apply_event(entry: &RuntimeEntry, event: &RuntimeEvent) -> EventEffect {
  if event.runtime_id != entry.descriptor.runtime_id || event.instance_id != entry.descriptor.instance_id {
    return EventEffect::default();
  }
  match &event.kind {
    RuntimeEventKind::State(state) if state.session_id != event.session_id => return EventEffect::default(),
    RuntimeEventKind::InteractionRequested(item)
      if item.session_id != event.session_id
        || !valid_pending(item)
        || item.kind == InteractionKind::McpForm && entry.descriptor.ownership != Ownership::Managed =>
    {
      return EventEffect::default();
    }
    RuntimeEventKind::AppToolCallsChanged
      if !is_managed_codex(&entry.descriptor)
        || !event.session_id.as_deref().is_some_and(|id| validate_id(id).is_ok()) =>
    {
      return EventEffect::default();
    }
    _ => {}
  }
  let mut cache = entry.cache.lock().unwrap_or_else(|error| error.into_inner());
  if cache.terminal && !matches!(event.kind, RuntimeEventKind::Disconnected { .. }) {
    return EventEffect::default();
  }
  if cache.last_sequence.is_some_and(|last| event.sequence <= last) {
    return EventEffect::default();
  }
  let gap = cache
    .last_sequence
    .is_some_and(|last| event.sequence > last.saturating_add(1));
  if gap {
    cache.invalidate();
  }
  let interrupted = gap || matches!(event.kind, RuntimeEventKind::Disconnected { .. });
  if matches!(
    event.kind,
    RuntimeEventKind::InteractionRequested(_) | RuntimeEventKind::InteractionResolved { .. }
  ) {
    cache.interactions_changed();
  } else if !matches!(
    event.kind,
    RuntimeEventKind::Native(_) | RuntimeEventKind::AppToolCallsChanged
  ) {
    cache.generation = cache.generation.wrapping_add(1);
  }
  cache.last_sequence = Some(event.sequence);
  if cache.reattach_required && !matches!(event.kind, RuntimeEventKind::Disconnected { .. }) {
    return EventEffect {
      forward: false,
      interrupted,
    };
  }
  match &event.kind {
    RuntimeEventKind::State(state) => {
      if cache.states.len() < MAX_SESSIONS || cache.states.contains_key(&state.session_id) {
        cache.states.insert(state.session_id.clone(), state.clone());
      }
      cache.connected = true;
    }
    RuntimeEventKind::InteractionRequested(interaction) => {
      let key = (interaction.session_id.clone(), interaction.interaction_id.clone());
      if cache.pending.len() < MAX_INTERACTIONS || cache.pending.contains_key(&key) {
        cache.pending.insert(key, interaction.clone());
        cache.connected = true;
      } else {
        cache.invalidate();
      }
    }
    RuntimeEventKind::InteractionResolved { interaction_id } => {
      let key = (event.session_id.clone(), interaction_id.clone());
      cache.pending.remove(&key);
      cache.claims.remove(&key);
    }
    RuntimeEventKind::Disconnected { .. } => {
      cache.mark_terminal();
    }
    RuntimeEventKind::Native(_) | RuntimeEventKind::AppToolCallsChanged => {}
  }
  EventEffect {
    forward: true,
    interrupted,
  }
}

fn pending_key(item: &PendingInteraction) -> InteractionKey {
  (item.session_id.clone(), item.interaction_id.clone())
}

fn response_route(request: &InteractionRequest) -> Option<(InteractionKey, &InteractionResponse)> {
  match &request.command {
    Command::Respond {
      interaction_id,
      response,
    } => Some(((request.target.session_id.clone(), interaction_id.clone()), response)),
    Command::RespondChild {
      child_session_id,
      interaction_id,
      response,
    } => Some(((Some(child_session_id.clone()), interaction_id.clone()), response)),
    _ => None,
  }
}

fn baseline_reply(reply: &Reply) -> bool {
  matches!(
    reply,
    Reply::State(_) | Reply::Interactions(_) | Reply::ChildInteractions(_)
  )
}

fn apply_reply(cache: &mut Cache, request: &InteractionRequest, reply: &Reply) {
  if cache.reattach_required || cache.terminal {
    return;
  }
  match reply {
    Reply::State(state) => {
      cache.generation = cache.generation.wrapping_add(1);
      if cache.states.len() < MAX_SESSIONS || cache.states.contains_key(&state.session_id) {
        cache.states.insert(state.session_id.clone(), state.clone());
        cache.state_baselines.insert(state.session_id.clone());
      }
      cache.update_recovery();
      cache.connected = true;
    }
    Reply::Interactions(interactions) => {
      cache.interactions_changed();
      let in_scope =
        |session: &Option<String>| request.target.session_id.is_none() || session == &request.target.session_id;
      cache.pending.retain(|(session, _), _| !in_scope(session));
      let available = MAX_INTERACTIONS.saturating_sub(cache.pending.len());
      for interaction in interactions.iter().take(available) {
        cache.pending.insert(pending_key(interaction), interaction.clone());
      }
      let pending_keys = cache.pending.keys().cloned().collect::<HashSet<_>>();
      cache
        .claims
        .retain(|(session, id), _| !in_scope(session) || pending_keys.contains(&(session.clone(), id.clone())));
      // Recovery requires state and pending-request baselines for every previously known session.
      if interactions.len() <= available && cache.pending_baselines.len() < MAX_SESSIONS {
        cache.pending_baselines.insert(request.target.session_id.clone());
        cache.update_recovery();
      } else {
        cache.invalidate();
      }
      cache.connected = true;
    }
    Reply::ChildInteractions(items) => {
      // This is an observation across several children, not an authoritative
      // baseline for the parent or for other sessions on this runtime.
      if !items.is_empty() {
        cache.interactions_changed();
        cache
          .pending
          .extend(items.iter().map(|item| (pending_key(item), item.clone())));
      }
    }
    Reply::Acknowledged => {
      if let Some((key, _)) = response_route(request) {
        cache.interactions_changed();
        cache.pending.remove(&key);
        cache.claims.remove(&key);
      }
    }
    _ => {}
  }
}

fn validate_response(pending: &PendingInteraction, response: &InteractionResponse) -> Result<(), InteractionError> {
  match response {
    InteractionResponse::McpForm { response } if pending.kind == InteractionKind::McpForm => pending
      .mcp_form
      .as_ref()
      .ok_or_else(|| InteractionError::unavailable("The MCP form definition is missing"))?
      .validate_response(response),
    InteractionResponse::Reject if pending.kind != InteractionKind::McpForm => Ok(()),
    InteractionResponse::Permission { .. } if pending.kind == InteractionKind::Permission => Ok(()),
    InteractionResponse::Dialog { .. }
      if matches!(
        pending.kind,
        InteractionKind::Confirm | InteractionKind::Select | InteractionKind::Input | InteractionKind::Editor
      ) =>
    {
      Ok(())
    }
    InteractionResponse::Answers { answers } if pending.kind == InteractionKind::Question => {
      let mut seen = HashSet::new();
      for answer in answers {
        let Some(question) = pending
          .questions
          .iter()
          .find(|question| question.question_id == answer.question_id)
        else {
          return Err(InteractionError::invalid("Unknown question in answer batch"));
        };
        if !seen.insert(&answer.question_id)
          || answer.answers.is_empty() && answer.custom.as_deref().is_none_or(|value| value.trim().is_empty())
        {
          return Err(InteractionError::invalid("Duplicate or empty question answer"));
        }
        if answer.custom.is_some() && !question.allows_free_text {
          return Err(InteractionError::invalid("This question does not allow free text"));
        }
        let choices = answer.answers.iter().collect::<HashSet<_>>();
        if choices.len() != answer.answers.len()
          || !question.multiple
            && choices.len() + usize::from(answer.custom.is_some() && !question.allows_option_notes) > 1
        {
          return Err(InteractionError::invalid("Invalid number of question choices"));
        }
        if answer
          .answers
          .iter()
          .any(|answer| !question.options.iter().any(|option| &option.label == answer))
        {
          return Err(InteractionError::invalid(
            "Answer contains an unknown option; use the explicit custom field for free text",
          ));
        }
      }
      if seen.len() != pending.questions.len() {
        return Err(InteractionError::invalid("Answer the complete question batch"));
      }
      Ok(())
    }
    _ => Err(InteractionError::invalid(
      "Response kind does not match the live interaction",
    )),
  }
}

fn valid_pending(item: &PendingInteraction) -> bool {
  validate_id(&item.interaction_id).is_ok()
    && match (item.kind, &item.mcp_form) {
      (InteractionKind::McpForm, Some(form)) => {
        item.session_id.as_deref().is_some_and(|id| validate_id(id).is_ok())
          && item.questions.is_empty()
          && form.validate().is_ok()
      }
      (InteractionKind::McpForm, None) | (_, Some(_)) => false,
      (_, None) => true,
    }
}

pub fn validate_edit_last_message(text: &str, expected_message_id: &str) -> Result<(), InteractionError> {
  let max_length = crate::managed_sessions::MAX_INPUT_LENGTH;
  if text.trim().is_empty() || text.chars().count() > max_length {
    return Err(InteractionError::invalid(format!(
      "The replacement message must contain between 1 and {max_length} characters"
    )));
  }
  validate_id(expected_message_id).map_err(|_| InteractionError::invalid("Invalid native user message identity"))
}

fn validate_id(id: &str) -> Result<(), InteractionError> {
  if id.is_empty() || id.len() > 512 || id.trim() != id || id.chars().any(char::is_control) {
    return Err(InteractionError::invalid("Invalid interaction identity"));
  }
  Ok(())
}

fn validate_subagent_cancellation(
  target: &SessionTarget,
  subagent_id: &str,
  child_session_id: &str,
  execution_id: Option<&str>,
) -> Result<(), InteractionError> {
  validate_id(subagent_id)?;
  validate_id(child_session_id)?;
  if let Some(execution_id) = execution_id {
    validate_id(execution_id)?;
  }
  if target
    .session_id
    .as_deref()
    .is_none_or(|parent| parent == child_session_id)
  {
    return Err(InteractionError::invalid(
      "Cancellation requires an explicit parent and a distinct child session",
    ));
  }
  Ok(())
}
fn stale() -> InteractionError {
  InteractionError::new(ErrorKind::StaleTarget, "Runtime instance changed; refresh its binding")
}
fn mutation_receipt_identity(
  target: &SessionTarget,
  command: &Command,
) -> Result<(String, [u8; 32]), InteractionError> {
  if let Command::Respond {
    response: InteractionResponse::McpForm { response },
    ..
  }
  | Command::RespondChild {
    response: InteractionResponse::McpForm { response },
    ..
  } = command
  {
    response.validate_payload()?;
  }
  let scope = serde_json::to_string(target).map_err(|_| InteractionError::invalid("Invalid runtime target"))?;
  let encoded = serde_json::to_vec(command).map_err(|_| InteractionError::invalid("Invalid command"))?;
  Ok((scope, Sha256::digest(encoded).into()))
}
fn receipt_error(error: ReceiptError) -> InteractionError {
  match error {
    ReceiptError::Conflict => InteractionError::new(
      ErrorKind::Conflict,
      "Request ID was already used with another target or command",
    ),
    ReceiptError::Full => InteractionError::unavailable("Too many interaction requests are pending"),
  }
}

#[cfg(test)]
mod tests;
