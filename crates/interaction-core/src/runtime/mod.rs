//! Provider-independent runtime lifecycle, binding recovery and ownership.
//! Host configuration and concrete adapter construction stay behind RuntimeHost.
mod app_tools;
mod creation;
mod mcp;
mod models;
mod suspended;
#[cfg(test)]
mod tests;
mod workflow;
pub use creation::{
  CreateNativeSessionRequest, CreatedNativeSession, NativeCreationError, NativeSessionDescriptor, RuntimeSelection,
};
pub use mcp::{PreparedSessionMcpApply, SessionMcpApplyStatus};
pub(crate) use models::{creation_model_identity, validate_creation_model};

use crate::creation::ProviderCreationOptions;
use crate::session_ownership::{SESSION_OWNED, SessionLease, SessionOwnership};
use crate::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
  any::Any,
  collections::BTreeMap,
  fs::File,
  path::{Path, PathBuf},
  sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicBool, Ordering},
  },
};
use tokio::sync::{Mutex as AsyncMutex, Notify, broadcast};

fn stale_runtime() -> InteractionError {
  InteractionError::new(
    ErrorKind::StaleTarget,
    "The selected runtime instance is no longer connected; refresh its status",
  )
}

fn require_managed(handle: Arc<dyn RuntimeHandle>) -> Result<Arc<dyn RuntimeHandle>, InteractionError> {
  if handle.adapter().descriptor().ownership != Ownership::Managed {
    return Err(InteractionError::unsupported(
      "This operation requires a managed runtime",
    ));
  }
  Ok(handle)
}

/// Public configuration metadata; executable paths and credentials stay opaque.
#[derive(Clone, Debug)]
pub struct ProfileDescriptor {
  pub profile_id: String,
  pub revision: u64,
  pub name: String,
  pub provider: Provider,
  pub ownership: Ownership,
}

#[derive(Debug)]
pub enum HistoryActivationError {
  /// The provider confirmed that this attempt did not activate the session.
  NotActivated(String),
  /// The provider refused activation because another native writer owns the session.
  ExternalWriter(String),
  /// The provider did not establish that this attempt left the session inactive.
  Unconfirmed(String),
}

/// Evidence available to a provider before admitting input without a binding.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WriterConflict {
  /// The provider rejected activation of this exact session due to another writer.
  Native,
  /// Another host holds the lease. The provider must independently verify a
  /// live writer on the selected runtime before admitting any input.
  SessionLease,
}

impl HistoryActivationError {
  pub fn into_message(self) -> String {
    match self {
      Self::NotActivated(message) | Self::ExternalWriter(message) | Self::Unconfirmed(message) => message,
    }
  }
}

impl From<String> for HistoryActivationError {
  fn from(message: String) -> Self {
    Self::Unconfirmed(message)
  }
}

impl From<&str> for HistoryActivationError {
  fn from(message: &str) -> Self {
    Self::Unconfirmed(message.to_owned())
  }
}

pub struct RuntimeOpenError {
  pub message: String,
  pub cleanup_confirmed: bool,
}

impl RuntimeOpenError {
  /// Failed before launch. The message must be safe to return to the caller.
  pub fn not_started(message: impl Into<String>) -> Self {
    Self {
      message: message.into(),
      cleanup_confirmed: true,
    }
  }

  pub fn unconfirmed(message: impl Into<String>) -> Self {
    Self {
      message: message.into(),
      cleanup_confirmed: false,
    }
  }
}

/// A concrete provider adapter plus its explicit native-session activation.
/// Generic state inspection must never invoke `bind_native` implicitly.
pub trait RuntimeHandle: Any + Send + Sync {
  fn adapter(&self) -> Arc<dyn InteractionAdapter>;
  /// Reconcile saved host settings on an exact resident session before its
  /// recovered binding is published. This does not activate the session.
  fn reconcile_recovered_session<'a>(
    &'a self,
    _binding: &'a SessionBinding,
  ) -> AdapterFuture<'a, Result<(), InteractionError>> {
    Box::pin(async { Ok(()) })
  }
  /// Prove the already-active native session on this same connection without resuming it.
  fn verify_resident_session<'a>(
    &'a self,
    _target: &'a SessionTarget,
  ) -> AdapterFuture<'a, Result<(), InteractionError>> {
    Box::pin(async {
      Err(InteractionError::unsupported(
        "This runtime cannot verify a resident session",
      ))
    })
  }
  fn inspect_zcode_mcp_activation<'a>(
    &'a self,
    _target: &'a SessionTarget,
  ) -> AdapterFuture<'a, Result<u64, InteractionError>> {
    Box::pin(async {
      Err(InteractionError::unsupported(
        "This runtime cannot inspect a ZCode MCP activation",
      ))
    })
  }

  fn apply_zcode_mcp_configuration<'a>(
    &'a self,
    _target: &'a SessionTarget,
    _expected_generation: u64,
    _servers: &'a [McpServer],
  ) -> AdapterFuture<'a, Result<u64, InteractionError>> {
    Box::pin(async {
      Err(InteractionError::unsupported(
        "This runtime cannot apply ZCode session MCP configuration",
      ))
    })
  }
  /// Verify a durable host-owned guard against the exact native session.
  /// Implementations must not reset or repair mismatching native settings.
  fn verify_native_input_guard<'a>(
    &'a self,
    _native_id: &'a str,
    _expected: &'a [u8; 32],
  ) -> AdapterFuture<'a, Result<(), InteractionError>> {
    Box::pin(async {
      Err(InteractionError::unsupported(
        "This runtime cannot verify the saved session input guard",
      ))
    })
  }
  fn bind_native<'a>(&'a self, native_id: &'a str) -> AdapterFuture<'a, Result<(), String>>;
  /// Activate an exact host-verified history. Hosts can use their opaque key
  /// to verify that the selected runtime owns the same history source.
  fn bind_history<'a>(
    &'a self,
    _key: &'a str,
    native_id: &'a str,
  ) -> AdapterFuture<'a, Result<(), HistoryActivationError>> {
    Box::pin(async move {
      self
        .bind_native(native_id)
        .await
        .map_err(HistoryActivationError::Unconfirmed)
    })
  }
  /// Queue through the provider's shared store after a writer conflict.
  /// The handle must verify that this connection can access the local store.
  /// This must never open the thread, retry the write, or claim it was delivered.
  fn queue_after_writer_conflict<'a>(
    &'a self,
    _conflict: WriterConflict,
    _key: &'a str,
    _native_id: &'a str,
    _request_id: &'a str,
    _text: &'a str,
  ) -> AdapterFuture<'a, Result<(), InteractionError>> {
    Box::pin(async {
      Err(InteractionError::unsupported(
        "This runtime cannot queue input for the existing writer",
      ))
    })
  }
  /// Explicit native creation. This never sends the first message or resumes an
  /// existing session. Unsupported implementations must reject before writing.
  fn create_native<'a>(
    &'a self,
    _request: &'a CreateNativeSessionRequest,
  ) -> AdapterFuture<'a, Result<NativeSessionDescriptor, NativeCreationError>> {
    Box::pin(async {
      Err(NativeCreationError::NotDispatched(InteractionError::unsupported(
        "This runtime cannot create native sessions",
      )))
    })
  }
}

/// Host-owned profile policy and native factory. Implementations select and
/// validate configuration without activating a session until `open` is called.
pub trait RuntimeHost: Send + Sync + 'static {
  type Profile: Clone + Send + Sync + 'static;
  fn resolve_profile(&self, profile_id: &str, revision: u64) -> Result<Self::Profile, String>;
  fn describe(&self, profile: &Self::Profile) -> ProfileDescriptor;
  /// An attached client of an independently owned server can be discarded
  /// after transport loss. Other runtimes require explicit cleanup.
  fn detach_on_disconnect(&self, _profile: &Self::Profile) -> bool {
    false
  }
  fn validate_launch_ready(&self, profile: &Self::Profile) -> Result<(), String>;
  /// Reject unsupported creation-time model overrides before opening a runtime.
  fn validate_creation_model(&self, _profile: &Self::Profile, _model: &ModelIdentity) -> Result<(), InteractionError> {
    Err(InteractionError::unsupported(
      "This runtime uses its default model for new sessions",
    ))
  }
  /// Resolve the exact private launch options required before native creation.
  fn creation_launch_partition(
    &self,
    _provider: Provider,
    request: &CreateNativeSessionRequest,
  ) -> Result<Option<ProviderCreationOptions>, InteractionError> {
    if request.provider_options.is_some() {
      return Err(InteractionError::unsupported(
        "This host does not support provider creation options",
      ));
    }
    Ok(None)
  }
  /// Resolve saved launch options for an exact history verified by the host.
  fn history_launch_partition<'a>(
    &'a self,
    _key: &'a str,
    _provider: Provider,
    _native_id: &'a str,
    _cwd: &'a Path,
  ) -> AdapterFuture<'a, Result<Option<ProviderCreationOptions>, String>> {
    Box::pin(async { Ok(None) })
  }
  /// Before a binding or input, resolve any durable host guard and verify it
  /// against the selected native session without activating it.
  fn verify_session_input<'a>(
    &'a self,
    _runtime: &'a RuntimeInfo,
    _handle: &'a dyn RuntimeHandle,
    _target: &'a SessionTarget,
    _session_key: Option<&'a str>,
  ) -> AdapterFuture<'a, Result<(), InteractionError>> {
    Box::pin(async { Ok(()) })
  }
  fn select_profile<'a>(
    &'a self,
    provider: Provider,
    cwd: &'a Path,
  ) -> AdapterFuture<'a, Result<(String, u64), String>>;
  fn open<'a>(
    &'a self,
    runtime_id: &'a str,
    profile: &'a Self::Profile,
  ) -> AdapterFuture<'a, Result<Arc<dyn RuntimeHandle>, String>>;
  /// Open a temporary runtime for model metadata without session activation.
  /// Hosts can omit capabilities reserved for an explicitly activated runtime.
  fn open_metadata<'a>(
    &'a self,
    runtime_id: &'a str,
    profile: &'a Self::Profile,
  ) -> AdapterFuture<'a, Result<Arc<dyn RuntimeHandle>, String>> {
    self.open(runtime_id, profile)
  }
  /// Hosts may report a proven pre-launch refusal or a confirmed cleanup.
  fn open_with_cleanup<'a>(
    &'a self,
    runtime_id: &'a str,
    profile: &'a Self::Profile,
    metadata_only: bool,
  ) -> AdapterFuture<'a, Result<Arc<dyn RuntimeHandle>, RuntimeOpenError>> {
    Box::pin(async move {
      let result = if metadata_only {
        self.open_metadata(runtime_id, profile).await
      } else {
        self.open(runtime_id, profile).await
      };
      result.map_err(RuntimeOpenError::unconfirmed)
    })
  }
  /// Open a managed runtime restricted to the exact partition options.
  fn open_partitioned_with_cleanup<'a>(
    &'a self,
    _runtime_id: &'a str,
    _profile: &'a Self::Profile,
    _partition: &'a ProviderCreationOptions,
  ) -> AdapterFuture<'a, Result<Arc<dyn RuntimeHandle>, RuntimeOpenError>> {
    Box::pin(async {
      Err(RuntimeOpenError::not_started(
        "This host does not support partitioned runtimes",
      ))
    })
  }
  fn redact_error(&self, error: &str, profile: &Self::Profile) -> String;
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StartRuntimeRequest {
  pub request_id: String,
  pub profile_id: String,
  pub expected_revision: u64,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CloseRuntimeRequest {
  pub request_id: String,
  pub runtime_id: String,
  pub expected_instance_id: String,
}
#[derive(Clone, Debug, Serialize)]
pub struct CloseRuntimeResponse {
  pub runtime_id: String,
  pub instance_id: String,
  pub closed: bool,
}
#[derive(Clone, Debug, Serialize)]
pub struct RuntimeInfo {
  pub runtime_id: String,
  pub instance_id: String,
  pub profile_id: String,
  pub profile_revision: u64,
  pub name: String,
  pub provider: Provider,
  pub ownership: Ownership,
  pub status: String,
  pub capabilities: Capabilities,
  pub session_count: usize,
  pub last_error: Option<String>,
}
#[derive(Clone, Debug, Serialize)]
pub struct RuntimeInventory {
  pub version: u32,
  pub runtimes: Vec<RuntimeInfo>,
}
#[derive(Clone, Debug, Serialize)]
pub struct SessionBinding {
  pub session_key: String,
  pub profile_id: String,
  pub target: SessionTarget,
  pub capabilities: Capabilities,
}

pub struct RuntimeCoordinator<H: RuntimeHost>(Arc<Inner<H>>);

impl<H: RuntimeHost> Clone for RuntimeCoordinator<H> {
  fn clone(&self) -> Self {
    Self(self.0.clone())
  }
}

struct Inner<H: RuntimeHost> {
  host: H,
  session_ownership: Result<SessionOwnership, String>,
  interactions: InteractionService,
  lease_directory: Option<PathBuf>,
  state: Mutex<State>,
  changes: broadcast::Sender<()>,
  stopping: AtomicBool,
  settled: Notify,
}
struct State {
  runtimes: BTreeMap<String, Record>,
  quarantined: BTreeMap<String, QuarantinedRecord>,
  bindings: BTreeMap<String, SessionBinding>,
  suspended_bindings: BTreeMap<String, SessionBinding>,
  binding_owners: BTreeMap<String, BindingOwner>,
  gates: BTreeMap<String, Weak<AsyncMutex<()>>>,
  receipts: ReceiptLedger<Result<ActionReply, String>>,
  active_actions: usize,
}

impl State {
  fn can_publish_binding(&self, key: &str) -> bool {
    !self.suspended_bindings.contains_key(key)
      && (self.bindings.contains_key(key) || self.bindings.len() + self.suspended_bindings.len() < 1024)
  }

  fn needs_session_lease(&self, owner_key: &str, info: &RuntimeInfo) -> Result<bool, InteractionError> {
    if let Some(owner) = self.binding_owners.get(owner_key) {
      if owner.runtime_id == info.runtime_id && owner.instance_id == info.instance_id {
        return Ok(false);
      }
      return Err(InteractionError::new(
        ErrorKind::Conflict,
        "This native session already has another runtime owner",
      ));
    }
    if self.binding_owners.len() >= 1024 {
      return Err(InteractionError::unavailable("Runtime session-owner limit reached"));
    }
    Ok(true)
  }

  /// The caller holds the exact session gate. Returns whether this call installed an owner.
  fn commit_session_owner(
    &mut self,
    owner_key: String,
    info: &RuntimeInfo,
    lease: Option<SessionLease>,
  ) -> Result<bool, InteractionError> {
    // Other native IDs can claim capacity while a lease is being acquired.
    if !self.needs_session_lease(&owner_key, info)? {
      return Ok(false);
    }
    let lease = lease.ok_or_else(|| InteractionError::unavailable("Native session ownership changed"))?;
    self.binding_owners.insert(
      owner_key,
      BindingOwner {
        runtime_id: info.runtime_id.clone(),
        instance_id: info.instance_id.clone(),
        _lease: lease,
      },
    );
    Ok(true)
  }

  /// The caller holds the exact session gate and installed this owner.
  fn remove_matching_session_owner(&mut self, owner_key: &str, runtime_id: &str, instance_id: &str) {
    if self
      .binding_owners
      .get(owner_key)
      .is_some_and(|owner| owner.runtime_id == runtime_id && owner.instance_id == instance_id)
    {
      self.binding_owners.remove(owner_key);
    }
  }

  fn owns_connected_handle(&self, info: &RuntimeInfo, handle: &Arc<dyn RuntimeHandle>) -> bool {
    self.runtimes.get(&info.runtime_id).is_some_and(|record| {
      record.info.instance_id == info.instance_id
        && record.info.status == "connected"
        && Arc::ptr_eq(&record.handle, handle)
    })
  }

  fn runtime_session_keys(
    &self,
    runtime_id: &str,
    instance_id: &str,
    keep: impl Fn(&SessionBinding) -> bool,
  ) -> Vec<String> {
    self
      .bindings
      .values()
      .filter(|binding| {
        binding.target.runtime_id == runtime_id && binding.target.instance_id == instance_id && keep(binding)
      })
      .map(|binding| binding.session_key.clone())
      .collect()
  }

  fn profile_cleanup_unconfirmed(&self, profile_id: &str) -> bool {
    self
      .quarantined
      .values()
      .any(|record| record.info.profile_id == profile_id)
      || self
        .runtimes
        .values()
        .any(|record| record.info.profile_id == profile_id && record.info.status == "closing")
  }
}

struct BindingOwner {
  runtime_id: String,
  instance_id: String,
  _lease: SessionLease,
}

/// Own the lock's lifetime independently of descriptors inherited by a
/// concurrent fork before exec. Closing only our descriptor cannot release a
/// lock while another descriptor shares its open-file description.
struct RuntimeLease(File);

impl RuntimeLease {
  fn acquire(path: &Path) -> Result<Self, String> {
    tokn_session_storage::acquire_private_lock(path).map(Self)
  }
}

impl Drop for RuntimeLease {
  fn drop(&mut self) {
    let _ = self.0.unlock();
  }
}

struct Record {
  info: RuntimeInfo,
  handle: Arc<dyn RuntimeHandle>,
  retiring_disconnected_client: bool,
  suspension_epoch: u64,
  partitioned: bool,
  lease: Option<Arc<RuntimeLease>>,
  pump: tokio::task::JoinHandle<()>,
}
struct QuarantinedRecord {
  info: RuntimeInfo,
  _handle: Option<Arc<dyn RuntimeHandle>>,
  _lease: Option<Arc<RuntimeLease>>,
}
impl Drop for Record {
  fn drop(&mut self) {
    self.pump.abort();
  }
}
#[derive(Clone)]
enum ActionReply {
  Started(RuntimeInfo),
  Closed(CloseRuntimeResponse),
  Bound(SessionBinding),
  InputActivation(SessionInputActivation),
  ZCodeMcpApply(SessionMcpApplyStatus),
}

#[derive(Clone)]
pub enum SessionInputActivation {
  Bound(SessionBinding),
  Queued(Result<(), InteractionError>),
}

impl SessionInputActivation {
  fn into_binding(self) -> Result<SessionBinding, String> {
    match self {
      Self::Bound(binding) => Ok(binding),
      Self::Queued(Err(error)) => Err(error.message),
      Self::Queued(Ok(())) => Err("Input was queued for the existing writer".into()),
    }
  }
}

struct WriterQueueInput {
  request_id: String,
  text: String,
}

enum ActionAdmissionError {
  Conflict,
  Unavailable(String),
  Interrupted,
}

impl ActionAdmissionError {
  fn into_message(self) -> String {
    match self {
      Self::Conflict => "Runtime action ID conflicts".into(),
      Self::Unavailable(message) => message,
      Self::Interrupted => "Runtime action was interrupted; inspect status before retrying".into(),
    }
  }
}

struct ActiveAction<H: RuntimeHost> {
  inner: Arc<Inner<H>>,
  pending_receipt: Option<String>,
}
impl<H: RuntimeHost> Drop for ActiveAction<H> {
  fn drop(&mut self) {
    let mut state = self.inner.state.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(id) = &self.pending_receipt {
      state.receipts.retain_outcome(
        id,
        Err("Runtime action was interrupted; reconcile its state before another attempt".into()),
      );
    }
    state.active_actions = state.active_actions.saturating_sub(1);
    drop(state);
    self.inner.settled.notify_waiters();
  }
}

impl<H: RuntimeHost> RuntimeCoordinator<H> {
  pub fn new(
    host: H,
    interactions: InteractionService,
    lease_directory: Option<PathBuf>,
    session_ownership: Result<SessionOwnership, String>,
  ) -> Self {
    Self(Arc::new(Inner {
      host,
      session_ownership,
      interactions,
      lease_directory,
      state: Mutex::new(State {
        runtimes: BTreeMap::new(),
        quarantined: BTreeMap::new(),
        bindings: BTreeMap::new(),
        suspended_bindings: BTreeMap::new(),
        binding_owners: BTreeMap::new(),
        gates: BTreeMap::new(),
        receipts: ReceiptLedger::new(512),
        active_actions: 0,
      }),
      changes: broadcast::channel(32).0,
      stopping: AtomicBool::new(false),
      settled: Notify::new(),
    }))
  }

  pub fn with_session_ownership(&mut self, ownership: SessionOwnership) -> Result<(), String> {
    Arc::get_mut(&mut self.0)
      .ok_or("Session ownership must be configured before sharing the runtime manager")?
      .session_ownership = Ok(ownership);
    Ok(())
  }

  pub fn subscribe(&self) -> broadcast::Receiver<()> {
    self.0.changes.subscribe()
  }

  /// Instance-validated adapter events for host-owned live presentation. Native
  /// payloads remain internal to the host and do not authorize mutations.
  pub fn subscribe_events(&self) -> broadcast::Receiver<RuntimeEvent> {
    self.0.interactions.subscribe()
  }

  pub fn changed(&self) {
    let _ = self.0.changes.send(());
  }

  pub fn is_stopping(&self) -> bool {
    self.0.stopping.load(Ordering::Acquire)
  }

  pub fn ensure_open(&self) -> Result<(), String> {
    if self.0.stopping.load(Ordering::Acquire) {
      Err("Runtime manager is shutting down".into())
    } else {
      Ok(())
    }
  }
  fn gate(&self, id: &str) -> Arc<AsyncMutex<()>> {
    let mut state = self.0.state.lock().unwrap_or_else(|error| error.into_inner());
    state.gates.retain(|_, gate| gate.strong_count() > 0);
    if let Some(gate) = state.gates.get(id).and_then(Weak::upgrade) {
      return gate;
    }
    let gate = Arc::new(AsyncMutex::new(()));
    state.gates.insert(id.to_owned(), Arc::downgrade(&gate));
    gate
  }
  /// Validate the exact event producer without constructing an inventory or
  /// enumerating its session bindings for each output fragment.
  pub fn connected_provider(&self, runtime_id: &str, instance_id: &str) -> Option<Provider> {
    let state = self.0.state.lock().unwrap_or_else(|error| error.into_inner());
    let info = &state.runtimes.get(runtime_id)?.info;
    (info.instance_id == instance_id && info.status == "connected").then_some(info.provider)
  }

  pub fn inventory(&self) -> RuntimeInventory {
    let state = self.0.state.lock().unwrap_or_else(|error| error.into_inner());
    let mut counts = BTreeMap::new();
    for binding in state.bindings.values().chain(state.suspended_bindings.values()) {
      *counts.entry(&binding.target.runtime_id).or_insert(0) += 1;
    }
    RuntimeInventory {
      version: 1,
      runtimes: state
        .runtimes
        .values()
        .map(|record| &record.info)
        .chain(state.quarantined.values().map(|record| &record.info))
        .map(|record| {
          let mut info = record.clone();
          info.session_count = counts.get(&info.runtime_id).copied().unwrap_or(0);
          info
        })
        .collect(),
    }
  }
  /// Run a blocking host configuration edit while deletion, startup and
  /// uncertain cleanup are fenced by the same gate and cross-process lease.
  /// Cancellation cannot release ownership before the host edit completes.
  pub async fn with_inactive_profile<T: Send + 'static>(
    &self,
    profile_id: String,
    edit: impl FnOnce() -> Result<T, String> + Send + 'static,
  ) -> Result<T, String> {
    validate_uuid(&profile_id)?;
    self.ensure_open()?;
    let gate = self.gate(&profile_id);
    let guard = gate.lock_owned().await;
    self.ensure_open()?;
    {
      let state = self.0.state.lock().unwrap_or_else(|error| error.into_inner());
      if state.profile_cleanup_unconfirmed(&profile_id) {
        return Err("Runtime cleanup was not confirmed; this profile remains reserved until host shutdown".into());
      }
      if state
        .runtimes
        .values()
        .any(|record| record.info.profile_id == profile_id)
      {
        return Err("Stop or detach this runtime before deleting its profile".into());
      }
    }
    let lease_path = self
      .0
      .lease_directory
      .as_ref()
      .map(|directory| directory.join(format!("{profile_id}.lock")));
    let result = tokio::task::spawn_blocking(move || {
      let _guard = guard;
      let _lease = lease_path.map(|path| RuntimeLease::acquire(&path)).transpose()?;
      edit()
    })
    .await
    .map_err(|_| "Could not remove runtime profile")??;
    self.changed();
    Ok(result)
  }

  pub async fn start(&self, request: StartRuntimeRequest) -> Result<RuntimeInfo, String> {
    validate_uuid(&request.request_id)?;
    validate_uuid(&request.profile_id)?;
    let fingerprint: [u8; 32] =
      Sha256::digest(serde_json::to_vec(&request).map_err(|_| "Invalid start request")?).into();
    let manager = self.clone();
    match self
      .action(&request.request_id, "start", fingerprint, {
        let request = request.clone();
        async move {
          manager
            .start_inner(&request.profile_id, request.expected_revision, None, None)
            .await
            .map(ActionReply::Started)
        }
      })
      .await?
    {
      ActionReply::Started(info) => Ok(info),
      _ => Err("Request ID belongs to another runtime action".into()),
    }
  }
  pub async fn close(&self, request: CloseRuntimeRequest) -> Result<CloseRuntimeResponse, String> {
    validate_uuid(&request.request_id)?;
    if request.runtime_id.len() > 512 || request.expected_instance_id.len() > 512 {
      return Err("Invalid runtime identity".into());
    }
    let fingerprint: [u8; 32] =
      Sha256::digest(serde_json::to_vec(&request).map_err(|_| "Invalid close request")?).into();
    let manager = self.clone();
    match self
      .action(&request.request_id, "close", fingerprint, {
        let request = request.clone();
        async move { manager.close_inner(request).await.map(ActionReply::Closed) }
      })
      .await?
    {
      ActionReply::Closed(info) => Ok(info),
      _ => Err("Request ID belongs to another runtime action".into()),
    }
  }
  async fn action(
    &self,
    id: &str,
    scope: &str,
    fingerprint: [u8; 32],
    operation: impl std::future::Future<Output = Result<ActionReply, String>> + Send + 'static,
  ) -> Result<ActionReply, String> {
    self
      .action_with_pending(
        id,
        scope,
        fingerprint,
        Err("Runtime action is still pending; check status before retrying".into()),
        operation,
      )
      .await
      .map_err(ActionAdmissionError::into_message)?
  }

  async fn action_with_pending(
    &self,
    id: &str,
    scope: &str,
    fingerprint: [u8; 32],
    pending: Result<ActionReply, String>,
    operation: impl std::future::Future<Output = Result<ActionReply, String>> + Send + 'static,
  ) -> Result<Result<ActionReply, String>, ActionAdmissionError> {
    {
      let mut state = self.0.state.lock().unwrap_or_else(|error| error.into_inner());
      if let Some(result) = state
        .receipts
        .lookup(id, scope, &fingerprint)
        .map_err(|_| ActionAdmissionError::Conflict)?
      {
        return Ok(result);
      }
      self.ensure_open().map_err(ActionAdmissionError::Unavailable)?;
      state
        .receipts
        .admit(id.to_owned(), scope.to_owned(), fingerprint, pending)
        .map_err(|_| ActionAdmissionError::Unavailable("Runtime action receipt limit reached".into()))?;
      state.active_actions += 1;
    }
    let manager = self.clone();
    let id = id.to_owned();
    tokio::spawn(async move {
      let mut active = ActiveAction {
        inner: manager.0.clone(),
        pending_receipt: Some(id.clone()),
      };
      let result = operation.await;
      {
        let mut state = manager.0.state.lock().unwrap_or_else(|error| error.into_inner());
        if result.is_err()
          || matches!(
            result,
            Ok(
              ActionReply::ZCodeMcpApply(SessionMcpApplyStatus::Unknown)
                | ActionReply::InputActivation(SessionInputActivation::Queued(Err(_)))
            )
          )
        {
          state.receipts.retain_outcome(&id, result.clone());
        } else {
          state.receipts.complete(&id, result.clone());
        }
      }
      active.pending_receipt = None;
      result
    })
    .await
    .map_err(|_| ActionAdmissionError::Interrupted)
  }
  /// The caller must hold the profile gate when acquiring or sharing a lease.
  async fn acquire_profile_lease(&self, profile_id: &str) -> Result<Option<Arc<RuntimeLease>>, String> {
    let Some(directory) = &self.0.lease_directory else {
      return Ok(None);
    };
    {
      let state = self.0.state.lock().unwrap_or_else(|error| error.into_inner());
      if let Some(lease) = state
        .runtimes
        .values()
        .filter(|record| record.info.profile_id == profile_id)
        .find_map(|record| record.lease.clone())
      {
        return Ok(Some(lease));
      }
    }
    let path = directory.join(format!("{profile_id}.lock"));
    let lease = tokio::task::spawn_blocking(move || RuntimeLease::acquire(&path))
      .await
      .map_err(|_| "Could not acquire runtime ownership")??;
    Ok(Some(Arc::new(lease)))
  }

  async fn start_inner(
    &self,
    profile_id: &str,
    revision: u64,
    partition: Option<&ProviderCreationOptions>,
    expected_provider: Option<Provider>,
  ) -> Result<RuntimeInfo, String> {
    self.ensure_open()?;
    let gate = self.gate(profile_id);
    let _guard = gate.lock().await;
    self.ensure_open()?;
    let manager = self.clone();
    let id = profile_id.to_owned();
    let resolved = tokio::task::spawn_blocking(move || {
      let resolved = manager.0.host.resolve_profile(&id, revision)?;
      manager.0.host.validate_launch_ready(&resolved)?;
      Ok::<_, String>(resolved)
    })
    .await
    .map_err(|_| "Could not read runtime profile")??;
    let profile = self.0.host.describe(&resolved);
    if profile.profile_id != profile_id
      || profile.revision != revision
      || expected_provider.is_some_and(|provider| profile.provider != provider)
    {
      return Err("Resolved runtime configuration no longer matches the selected profile".into());
    }
    if partition.is_some() && profile.ownership != Ownership::Managed {
      return Err("An isolated session requires a managed runtime profile".into());
    }
    let runtime_id = profile_runtime_id(profile_id, revision, partition);
    let disconnected = {
      let state = self.0.state.lock().unwrap_or_else(|error| error.into_inner());
      if state.profile_cleanup_unconfirmed(profile_id) {
        return Err("Runtime cleanup was not confirmed; this profile remains reserved until host shutdown".into());
      }
      if let Some(record) = state.runtimes.get(&runtime_id) {
        if record.info.status == "connected" && record.info.profile_revision == revision {
          return Ok(record.info.clone());
        }
        if !record.retiring_disconnected_client {
          return Err("Close this runtime instance before applying a new configuration or reconnecting".into());
        }
        Some(record.info.instance_id.clone())
      } else {
        if state.runtimes.len() + state.quarantined.len() >= 32 {
          return Err("Runtime limit reached; stop an existing runtime".into());
        }
        None
      }
    };
    // A new explicit action can win the profile gate before the disconnect
    // task. Finish the same fenced detach here before opening a replacement.
    if let Some(instance) = disconnected {
      self.detach_under_profile_gate(&runtime_id, &instance).await?;
      self.ensure_open()?;
    }
    let lease = self.acquire_profile_lease(profile_id).await?;
    // Another host process may have deleted this profile after the first read but
    // before we acquired ownership. Recheck while deletion is fenced by lease.
    let manager = self.clone();
    let profile_id = profile_id.to_owned();
    tokio::task::spawn_blocking(move || manager.0.host.resolve_profile(&profile_id, revision).map(|_| ()))
      .await
      .map_err(|_| "Could not recheck runtime configuration")??;
    let opened = match partition {
      Some(partition) => {
        self
          .0
          .host
          .open_partitioned_with_cleanup(&runtime_id, &resolved, partition)
          .await
      }
      None => self.0.host.open_with_cleanup(&runtime_id, &resolved, false).await,
    };
    let handle = match opened {
      Ok(handle) => handle,
      Err(error) => {
        let reason = if error.cleanup_confirmed {
          error.message
        } else {
          self.0.host.redact_error(&error.message, &resolved)
        };
        if profile.ownership == Ownership::Managed && !error.cleanup_confirmed {
          // Launch errors do not currently prove whether a child was spawned
          // and reaped. Reserve ownership rather than risk a second process.
          self.retain_unconfirmed_start(&runtime_id, None, lease, &profile);
          return Err(format!(
            "{reason} Startup cleanup was not confirmed; reserved until host shutdown."
          ));
        }
        return Err(reason);
      }
    };
    let adapter = handle.adapter();
    let mut events = adapter.subscribe();
    let native = adapter.descriptor();
    let duplicate_instance = {
      let state = self.0.state.lock().unwrap_or_else(|error| error.into_inner());
      state
        .runtimes
        .values()
        .any(|record| record.info.profile_id == profile.profile_id && record.info.instance_id == native.instance_id)
    };
    if native.runtime_id != runtime_id
      || native.provider != profile.provider
      || native.ownership != profile.ownership
      || duplicate_instance
    {
      return Err(
        self
          .retire_unregistered(
            &runtime_id,
            handle,
            lease,
            &profile,
            "Runtime returned a different identity".into(),
          )
          .await,
      );
    }
    if let Err(error) = adapter
      .execute(InteractionRequest {
        request_id: uuid::Uuid::new_v4().to_string(),
        target: SessionTarget {
          runtime_id: native.runtime_id,
          instance_id: native.instance_id,
          session_id: None,
        },
        command: Command::Metadata,
      })
      .await
    {
      let reason = self.0.host.redact_error(&error.to_string(), &resolved);
      return Err(
        self
          .retire_unregistered(&runtime_id, handle, lease, &profile, reason)
          .await,
      );
    }
    if self.0.stopping.load(Ordering::Acquire) {
      return Err(
        self
          .retire_unregistered(
            &runtime_id,
            handle,
            lease,
            &profile,
            "Runtime manager is shutting down".into(),
          )
          .await,
      );
    }
    let descriptor = match self.0.interactions.register(adapter.clone()) {
      Ok(descriptor) => descriptor,
      Err(error) => {
        let reason = self.0.host.redact_error(&error.to_string(), &resolved);
        return Err(
          self
            .retire_unregistered(&runtime_id, handle, lease, &profile, reason)
            .await,
        );
      }
    };
    let info = runtime_info(descriptor, &profile, "connected", None);
    let detach_on_disconnect = profile.ownership == Ownership::Attached && self.0.host.detach_on_disconnect(&resolved);
    let profile_gate = gate.clone();
    let weak = Arc::downgrade(&self.0);
    let instance = info.instance_id.clone();
    let runtime = info.runtime_id.clone();
    let (ready, start) = tokio::sync::oneshot::channel::<()>();
    let pump = tokio::spawn(async move {
      if start.await.is_err() {
        return;
      }
      loop {
        let event = events.recv().await;
        let Some(inner) = weak.upgrade() else {
          return;
        };
        let mut state = inner.state.lock().unwrap_or_else(|error| error.into_inner());
        let Some(record) = state
          .runtimes
          .get_mut(&runtime)
          .filter(|record| record.info.instance_id == instance)
        else {
          return;
        };
        if record.info.status == "closing" {
          return;
        }
        if event
          .as_ref()
          .is_ok_and(|event| event.runtime_id != runtime || event.instance_id != instance)
        {
          continue;
        }
        let terminated = match event {
          Ok(RuntimeEvent {
            kind: RuntimeEventKind::Native(_) | RuntimeEventKind::AppToolCallsChanged,
            ..
          }) => continue,
          Ok(RuntimeEvent {
            kind: RuntimeEventKind::Disconnected { .. },
            ..
          })
          | Err(broadcast::error::RecvError::Closed) => {
            record.info.status = "disconnected".into();
            record.retiring_disconnected_client = detach_on_disconnect;
            record.info.last_error = Some(if detach_on_disconnect {
              "RPC connection ended".into()
            } else {
              "RPC connection ended; close this instance before reconnecting".into()
            });
            state
              .bindings
              .retain(|_, binding| binding.target.runtime_id != runtime || binding.target.instance_id != instance);
            state
              .suspended_bindings
              .retain(|_, binding| binding.target.runtime_id != runtime || binding.target.instance_id != instance);
            inner
              .interactions
              .invalidate_coordinator_runtime(&runtime, &instance, true);
            true
          }
          Err(broadcast::error::RecvError::Lagged(_)) => {
            record.suspension_epoch = record.suspension_epoch.wrapping_add(1);
            record.info.status = "recovery_required".into();
            record.info.last_error =
              Some("RPC event delivery was interrupted; attach an already bound session to recover it".into());
            let suspended: Vec<_> = state
              .bindings
              .extract_if(.., |_, binding| {
                binding.target.runtime_id == runtime && binding.target.instance_id == instance
              })
              .collect();
            state.suspended_bindings.extend(suspended);
            inner
              .interactions
              .invalidate_coordinator_runtime(&runtime, &instance, false);
            false
          }
          _ => false,
        };
        let retire = terminated && detach_on_disconnect && !inner.stopping.load(Ordering::Acquire);
        if retire {
          state.active_actions += 1;
        }
        drop(state);
        let _ = inner.changes.send(());
        if !terminated {
          continue;
        }
        if retire {
          // Detach survives dropping the event pump and participates in host
          // shutdown. Never start a replacement or replay a request here.
          let active = ActiveAction {
            inner: inner.clone(),
            pending_receipt: None,
          };
          let manager = Self(inner);
          tokio::spawn(async move {
            let _active = active;
            let _guard = profile_gate.lock().await;
            let _ = manager.detach_under_profile_gate(&runtime, &instance).await;
          });
        }
        return;
      }
    });
    self
      .0
      .state
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .runtimes
      .insert(
        runtime_id,
        Record {
          info: info.clone(),
          handle,
          retiring_disconnected_client: false,
          suspension_epoch: 0,
          partitioned: partition.is_some(),
          lease,
          pump,
        },
      );
    let _ = ready.send(());
    self.changed();
    Ok(info)
  }
  async fn retire_unregistered(
    &self,
    runtime_id: &str,
    handle: Arc<dyn RuntimeHandle>,
    lease: Option<Arc<RuntimeLease>>,
    profile: &ProfileDescriptor,
    reason: String,
  ) -> String {
    if handle.adapter().close().await.is_ok() {
      return reason;
    }
    self.retain_unconfirmed_start(runtime_id, Some(handle), lease, profile);
    format!("{reason} Cleanup was not confirmed; this profile remains reserved until host shutdown.")
  }
  fn retain_unconfirmed_start(
    &self,
    runtime_id: &str,
    handle: Option<Arc<dyn RuntimeHandle>>,
    lease: Option<Arc<RuntimeLease>>,
    profile: &ProfileDescriptor,
  ) {
    // Some adapters consume their child while attempting cleanup. A second close
    // can succeed without proving that first child exited, so never retry-unlock.
    let info = runtime_info(
      RuntimeDescriptor {
        runtime_id: runtime_id.to_owned(),
        instance_id: uuid::Uuid::new_v4().to_string(),
        provider: profile.provider,
        ownership: profile.ownership,
        capabilities: Capabilities::default(),
      },
      profile,
      "cleanup_failed",
      Some("Startup failed and cleanup was not confirmed; reserved until host shutdown".into()),
    );
    self
      .0
      .state
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .quarantined
      .insert(
        info.runtime_id.clone(),
        QuarantinedRecord {
          info,
          _handle: handle,
          _lease: lease,
        },
      );
    self.changed();
  }
  async fn close_inner(&self, request: CloseRuntimeRequest) -> Result<CloseRuntimeResponse, String> {
    self.ensure_open()?;
    if self
      .0
      .state
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .quarantined
      .contains_key(&request.runtime_id)
    {
      return Err("Runtime cleanup was not confirmed; this instance remains reserved until host shutdown".into());
    }
    let profile = self
      .0
      .state
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .runtimes
      .get(&request.runtime_id)
      .map(|record| record.info.profile_id.clone())
      .ok_or("Unknown RPC runtime")?;
    let gate = self.gate(&profile);
    let _guard = gate.lock().await;
    self
      .detach_under_profile_gate(&request.runtime_id, &request.expected_instance_id)
      .await?;
    Ok(CloseRuntimeResponse {
      runtime_id: request.runtime_id,
      instance_id: request.expected_instance_id,
      closed: true,
    })
  }

  async fn detach_under_profile_gate(&self, runtime_id: &str, instance_id: &str) -> Result<(), String> {
    {
      let mut state = self.0.state.lock().unwrap_or_else(|error| error.into_inner());
      let record = state
        .runtimes
        .get_mut(runtime_id)
        .filter(|record| record.info.instance_id == instance_id)
        .ok_or("Runtime instance changed; refresh its status")?;
      if record.info.status == "closing" {
        return Err("Runtime cleanup was not confirmed; this instance remains reserved until host shutdown".into());
      }
      record.info.status = "closing".into();
      record.info.last_error = None;
    }
    self.changed();
    let result = self.0.interactions.detach(runtime_id, instance_id).await;
    let mut state = self.0.state.lock().unwrap_or_else(|error| error.into_inner());
    if let Err(_error) = result {
      if let Some(record) = state.runtimes.get_mut(runtime_id) {
        record.retiring_disconnected_client = false;
        record.info.last_error =
          Some("Cleanup was not confirmed; this instance remains reserved until host shutdown".into());
      }
      drop(state);
      self.changed();
      return Err("Runtime cleanup was not confirmed; inspect the host before retrying".into());
    }
    state.runtimes.remove(runtime_id);
    state.binding_owners.retain(|_, owner| owner.runtime_id != runtime_id);
    state
      .bindings
      .retain(|_, binding| binding.target.runtime_id != runtime_id);
    state
      .suspended_bindings
      .retain(|_, binding| binding.target.runtime_id != runtime_id);
    drop(state);
    self.changed();
    Ok(())
  }
  /// Run a synchronous host-owned settings operation on the exact verified
  /// managed connection. The profile gate excludes an explicit close or bind.
  /// Only cached settings are available here. A recovered binding can access
  /// them while other sessions on the runtime are still recovering.
  pub async fn with_managed_session<T>(
    &self,
    binding: &SessionBinding,
    provider: Provider,
    operation: impl FnOnce(&dyn RuntimeHandle) -> Result<T, InteractionError>,
  ) -> Result<T, InteractionError> {
    let gate = self.gate(&binding.profile_id);
    let _guard = gate.lock().await;
    let handle = self.managed_session_handle(binding, provider)?;
    let result = operation(handle.as_ref());
    let current = self.managed_session_handle(binding, provider)?;
    if !Arc::ptr_eq(&current, &handle) {
      return Err(stale_runtime());
    }
    result
  }

  /// Inspect a published local history binding without starting or resuming
  /// anything. The binding comes from the coordinator, never from a caller.
  pub fn native_history_reader<T>(
    &self,
    key: &str,
    provider: Provider,
    read: impl FnOnce(&SessionTarget, &dyn RuntimeHandle) -> Option<T>,
  ) -> Option<T> {
    let binding = self.binding(key)?;
    if !binding.capabilities.native_session_history {
      return None;
    }
    let handle = self.active_session_handle(&binding, provider).ok()?;
    read(&binding.target, handle.as_ref())
  }

  fn managed_session_handle(
    &self,
    binding: &SessionBinding,
    provider: Provider,
  ) -> Result<Arc<dyn RuntimeHandle>, InteractionError> {
    require_managed(self.active_session_handle(binding, provider)?)
  }

  fn active_session_handle(
    &self,
    binding: &SessionBinding,
    provider: Provider,
  ) -> Result<Arc<dyn RuntimeHandle>, InteractionError> {
    self.connected_session(binding, provider).or_else(|error| {
      self
        .recovered_session_handle(binding, provider)
        .and_then(|recovered| recovered.ok_or(error))
    })
  }

  fn connected_managed_session(
    &self,
    binding: &SessionBinding,
    provider: Provider,
  ) -> Result<Arc<dyn RuntimeHandle>, InteractionError> {
    require_managed(self.connected_session(binding, provider)?)
  }

  fn connected_session(
    &self,
    binding: &SessionBinding,
    provider: Provider,
  ) -> Result<Arc<dyn RuntimeHandle>, InteractionError> {
    self.check_binding(binding, Some(provider))?;
    let target = RuntimeTarget {
      runtime_id: binding.target.runtime_id.clone(),
      expected_instance_id: binding.target.instance_id.clone(),
      provider,
    };
    let handle = self.connected_runtime_handle(&target)?;
    if !self.0.interactions.has_active_session(&binding.target, provider) {
      return Err(InteractionError::unavailable("The session has no verified activation"));
    }
    self.check_binding(binding, Some(provider))?;
    Ok(handle)
  }

  fn connected_runtime_handle(&self, target: &RuntimeTarget) -> Result<Arc<dyn RuntimeHandle>, InteractionError> {
    self.ensure_open().map_err(InteractionError::unavailable)?;
    let state = self.0.state.lock().unwrap_or_else(|error| error.into_inner());
    state
      .runtimes
      .get(&target.runtime_id)
      .filter(|record| {
        record.info.instance_id == target.expected_instance_id
          && record.info.provider == target.provider
          && record.info.status == "connected"
      })
      .map(|record| record.handle.clone())
      .ok_or_else(stale_runtime)
  }

  pub fn binding(&self, key: &str) -> Option<SessionBinding> {
    self
      .0
      .state
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .bindings
      .get(key)
      .cloned()
  }

  /// Candidates for passive subscriptions. Resolve each key against its
  /// current binding before reading anything from an adapter.
  pub fn native_history_keys(&self, provider: Provider) -> Vec<String> {
    let state = self.0.state.lock().unwrap_or_else(|error| error.into_inner());
    state
      .bindings
      .values()
      .filter(|binding| {
        state.runtimes.get(&binding.target.runtime_id).is_some_and(|record| {
          record.info.provider == provider
            && record.info.capabilities.native_session_history
            && record.info.instance_id == binding.target.instance_id
        })
      })
      .map(|binding| binding.session_key.clone())
      .collect()
  }

  /// Whether this key still belongs to a runtime whose event delivery needs recovery.
  pub fn binding_needs_recovery(&self, key: &str) -> bool {
    let state = self.0.state.lock().unwrap_or_else(|error| error.into_inner());
    state.suspended_bindings.contains_key(key)
      || state.bindings.get(key).is_some_and(|binding| {
        state.runtimes.get(&binding.target.runtime_id).is_some_and(|record| {
          record.info.instance_id == binding.target.instance_id && record.info.status == "recovery_required"
        })
      })
  }
  /// Resolve published session keys against the exact event producer. A
  /// runtime-wide event applies only to bindings on that same instance.
  pub fn bound_session_keys(&self, runtime_id: &str, instance_id: &str, native_id: Option<&str>) -> Vec<String> {
    self.runtime_session_keys(runtime_id, instance_id, |binding| {
      native_id.is_none_or(|id| binding.target.session_id.as_deref() == Some(id))
    })
  }

  /// A callback's native child may not have a published binding. Wake the
  /// same instance's possible parents and let the native provider verify scope
  /// when the caller reads pending child interactions.
  pub fn interaction_notification_keys(
    &self,
    runtime_id: &str,
    instance_id: &str,
    native_id: Option<&str>,
  ) -> Vec<String> {
    self.runtime_session_keys(runtime_id, instance_id, |binding| {
      native_id.is_none_or(|id| binding.target.session_id.as_deref() == Some(id))
        || binding.capabilities.supports(Operation::ChildInteractions)
    })
  }

  fn runtime_session_keys(
    &self,
    runtime_id: &str,
    instance_id: &str,
    keep: impl Fn(&SessionBinding) -> bool,
  ) -> Vec<String> {
    self
      .0
      .state
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .runtime_session_keys(runtime_id, instance_id, keep)
  }
  /// The owner lease can outlive published history bindings during activation
  /// or recovery. Only the complete absence of an owner permits independent control.
  pub fn native_bindings(&self, provider: Provider, native_id: &str) -> Result<Vec<SessionBinding>, String> {
    let state = self.0.state.lock().unwrap_or_else(|error| error.into_inner());
    let Some(owner) = state.binding_owners.get(&format!("{provider:?}:{native_id}")) else {
      return Ok(Vec::new());
    };
    let bindings: Vec<_> = state
      .bindings
      .values()
      .filter(|binding| {
        binding.target.runtime_id == owner.runtime_id
          && binding.target.instance_id == owner.instance_id
          && binding.target.session_id.as_deref() == Some(native_id)
      })
      .cloned()
      .collect();
    if bindings.is_empty() {
      Err(
        "This runtime still owns the session. Wait for activation or resolve runtime recovery before sending input."
          .into(),
      )
    } else {
      Ok(bindings)
    }
  }
  /// Read one exact instance and its published bindings without activating native sessions.
  pub fn instance_state(
    &self,
    instance_id: &str,
  ) -> Option<(RuntimeInfo, Vec<SessionBinding>, Option<RuntimeSnapshot>)> {
    let state = self.0.state.lock().unwrap_or_else(|error| error.into_inner());
    let mut info = state
      .runtimes
      .values()
      .map(|record| &record.info)
      .chain(state.quarantined.values().map(|record| &record.info))
      .find(|info| info.instance_id == instance_id)?
      .clone();
    let bindings: Vec<_> = state
      .bindings
      .values()
      .filter(|binding| binding.target.instance_id == instance_id && binding.target.runtime_id == info.runtime_id)
      .cloned()
      .collect();
    info.session_count = bindings.len();
    let snapshot = self.0.interactions.snapshot(&info.runtime_id).filter(|snapshot| {
      snapshot.descriptor.instance_id == instance_id
        && snapshot.connected
        && !snapshot.recovery_required
        && !snapshot.reattach_required
        && info.status == "connected"
    });
    Some((info, bindings, snapshot))
  }
  /// Host-verified callers only. A binding never comes from a client-supplied path.
  pub async fn bind(
    &self,
    request_id: String,
    key: String,
    profile_id: String,
    instance: String,
    native_id: String,
    provider: Provider,
  ) -> Result<SessionBinding, String> {
    validate_uuid(&request_id)?;
    validate_uuid(&profile_id)?;
    let fingerprint: [u8; 32] = Sha256::digest(
      serde_json::to_vec(&(&key, &profile_id, &instance, &native_id, provider))
        .map_err(|_| "Invalid binding target")?,
    )
    .into();
    let manager = self.clone();
    match self
      .action(&request_id, "bind", fingerprint, async move {
        manager
          .bind_inner(key, profile_id, instance, native_id, provider)
          .await
          .map(ActionReply::Bound)
      })
      .await?
    {
      ActionReply::Bound(binding) => Ok(binding),
      _ => Err("Request ID belongs to another runtime action".into()),
    }
  }
  async fn bind_inner(
    &self,
    key: String,
    profile_id: String,
    instance: String,
    native_id: String,
    provider: Provider,
  ) -> Result<SessionBinding, String> {
    self.ensure_open()?;
    let owner_key = format!("{provider:?}:{native_id}");
    let session_gate = self.gate(&format!("session:{owner_key}"));
    let _session_guard = session_gate.lock().await;
    self
      .bind_owned_session(key, profile_id, instance, native_id, provider, None)
      .await?
      .into_binding()
  }

  /// The caller holds the exact provider/native-session gate.
  async fn bind_owned_session(
    &self,
    key: String,
    profile_id: String,
    instance: String,
    native_id: String,
    provider: Provider,
    queue: Option<WriterQueueInput>,
  ) -> Result<SessionInputActivation, String> {
    let gate = self.gate(&profile_id);
    let _guard = gate.lock().await;
    self.ensure_open()?;
    let (info, handle) = {
      let state = self.0.state.lock().unwrap_or_else(|error| error.into_inner());
      let record = state
        .runtimes
        .values()
        .find(|record| {
          record.info.profile_id == profile_id
            && record.info.instance_id == instance
            && record.info.provider == provider
            && record.info.status == "connected"
        })
        .ok_or("No matching connected runtime instance")?;
      (record.info.clone(), record.handle.clone())
    };
    let target = SessionTarget {
      runtime_id: info.runtime_id.clone(),
      instance_id: instance,
      session_id: Some(native_id.clone()),
    };
    self
      .0
      .host
      .verify_session_input(&info, handle.as_ref(), &target, Some(&key))
      .await
      .map_err(|error| error.message)?;
    if let Some(binding) = self.binding(&key) {
      if binding.target == target {
        self
          .check_binding(&binding, Some(provider))
          .map_err(|error| error.message)?;
        return Ok(SessionInputActivation::Bound(binding));
      }
    }
    let owner_key = format!("{provider:?}:{native_id}");
    let needs_lease = {
      let state = self.0.state.lock().unwrap_or_else(|error| error.into_inner());
      let needs = state.needs_session_lease(&owner_key, &info).map_err(|error| {
        if error.kind == ErrorKind::Conflict {
          "This session already has another runtime owner; detach it first".into()
        } else {
          error.message
        }
      })?;
      if !state.can_publish_binding(&key) {
        return Err("Runtime session-binding limit reached".into());
      }
      needs
    };
    let lease = if needs_lease {
      let ownership = self.0.session_ownership.as_ref().map_err(Clone::clone)?.clone();
      let id = native_id.clone();
      let lease = tokio::task::spawn_blocking(move || ownership.try_acquire(provider, &id))
        .await
        .map_err(|_| "Could not acquire session ownership")??;
      let Some(lease) = lease else {
        // A peer still controls this session. An explicit Send can ask the
        // provider to queue it, without resuming or installing a binding.
        let input = queue.ok_or(SESSION_OWNED)?;
        self.ensure_open()?;
        if !self
          .0
          .state
          .lock()
          .unwrap_or_else(|error| error.into_inner())
          .owns_connected_handle(&info, &handle)
        {
          return Err("Runtime lost its live connection before queue admission".into());
        }
        let result = handle
          .queue_after_writer_conflict(
            WriterConflict::SessionLease,
            &key,
            &native_id,
            &input.request_id,
            &input.text,
          )
          .await;
        return Ok(SessionInputActivation::Queued(result));
      };
      Some(lease)
    } else {
      None
    };
    let installed_owner = {
      let mut state = self.0.state.lock().unwrap_or_else(|error| error.into_inner());
      self.ensure_open()?;
      if !state.owns_connected_handle(&info, &handle) {
        return Err("Runtime lost its live connection before session activation".into());
      }
      if !state.can_publish_binding(&key) {
        return Err("Runtime session-binding limit reached".into());
      }
      // Uncertain activation retains this lease until the exact runtime closes.
      state
        .commit_session_owner(owner_key.clone(), &info, lease)
        .map_err(|error| error.message)?
    };
    if let Err(error) = handle.bind_history(&key, &native_id).await {
      // An exact writer rejection is evidence for this Send, even when an
      // earlier inconclusive activation reserved the lease. Only a lease
      // acquired by this attempt can be released below.
      let queued = match queue {
        Some(input) if matches!(error, HistoryActivationError::ExternalWriter(_)) => Some(
          handle
            .queue_after_writer_conflict(WriterConflict::Native, &key, &native_id, &input.request_id, &input.text)
            .await,
        ),
        _ => None,
      };
      if installed_owner
        && matches!(
          error,
          HistoryActivationError::NotActivated(_) | HistoryActivationError::ExternalWriter(_)
        )
      {
        let mut state = self.0.state.lock().unwrap_or_else(|error| error.into_inner());
        state.remove_matching_session_owner(&owner_key, &target.runtime_id, &target.instance_id);
      }
      return queued
        .map(SessionInputActivation::Queued)
        .ok_or_else(|| error.into_message());
    }
    self
      .recover_session_baseline(&target, "bind", |_| {
        InteractionError::unavailable("Could not recover live session state")
      })
      .await
      .map_err(|error| error.message)?;
    let binding = SessionBinding {
      session_key: key.clone(),
      profile_id,
      target,
      capabilities: info.capabilities,
    };
    let mut state = self.0.state.lock().unwrap_or_else(|error| error.into_inner());
    if !state.can_publish_binding(&key) {
      return Err("Runtime session-binding limit reached".into());
    }
    self.ensure_open()?;
    if !state
      .runtimes
      .get(&binding.target.runtime_id)
      .is_some_and(|record| record.info.instance_id == binding.target.instance_id && record.info.status == "connected")
    {
      return Err("Runtime disconnected while recovering the session binding".into());
    }
    state.bindings.insert(key, binding.clone());
    drop(state);
    self.changed();
    Ok(SessionInputActivation::Bound(binding))
  }

  async fn recover_session_baseline(
    &self,
    target: &SessionTarget,
    request_label: &str,
    map_read_error: impl Fn(InteractionError) -> InteractionError,
  ) -> Result<(), InteractionError> {
    for (kind, command) in [("state", Command::State), ("pending", Command::PendingInteractions)] {
      self
        .read_session_baseline(
          InteractionRequest {
            request_id: format!("{request_label}-{kind}-{}", uuid::Uuid::new_v4()),
            target: target.clone(),
            command,
          },
          &map_read_error,
        )
        .await?;
    }
    Ok(())
  }

  async fn read_session_baseline(
    &self,
    mut request: InteractionRequest,
    map_read_error: impl Fn(InteractionError) -> InteractionError,
  ) -> Result<Reply, InteractionError> {
    const MAX_READ_ATTEMPTS: usize = 3;
    let retryable = matches!(request.command, Command::State | Command::PendingInteractions);
    let mut attempt = 1;
    loop {
      self.ensure_open().map_err(InteractionError::unavailable)?;
      let error = match self.0.interactions.execute(request.clone()).await {
        Ok(reply) => return Ok(reply),
        Err(error) => error,
      };
      if !retryable || attempt == MAX_READ_ATTEMPTS || error.kind != ErrorKind::Unavailable {
        return Err(map_read_error(error));
      }
      // Native events can advance the cache while a baseline reply is in flight.
      // Retry the read only on the same connected, recoverable instance.
      tokio::task::yield_now().await;
      let target = &request.target;
      if !self
        .0
        .interactions
        .snapshot(&target.runtime_id)
        .is_some_and(|snapshot| {
          snapshot.descriptor.instance_id == target.instance_id && snapshot.connected && !snapshot.reattach_required
        })
      {
        return Err(map_read_error(error));
      }
      request.request_id = uuid::Uuid::new_v4().to_string();
      attempt += 1;
    }
  }

  pub async fn shutdown(&self) {
    self.0.stopping.store(true, Ordering::Release);
    loop {
      let settled = self.0.settled.notified();
      tokio::pin!(settled);
      settled.as_mut().enable();
      if self
        .0
        .state
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .active_actions
        == 0
      {
        break;
      }
      settled.await;
    }
    let _ = self.0.interactions.shutdown().await;
    let mut state = self.0.state.lock().unwrap_or_else(|error| error.into_inner());
    state.runtimes.clear();
    state.quarantined.clear();
    state.bindings.clear();
    state.suspended_bindings.clear();
    state.binding_owners.clear();
  }
}

fn requires_native_input_guard(command: &Command) -> bool {
  matches!(
    command,
    Command::Message { .. } | Command::EditLastMessage { .. } | Command::Respond { .. } | Command::RespondChild { .. }
  )
}
fn profile_runtime_id(profile_id: &str, revision: u64, partition: Option<&ProviderCreationOptions>) -> String {
  let Some(partition) = partition else {
    return format!("rpc:{profile_id}");
  };
  let mut digest = Sha256::new();
  digest.update(b"tokn:runtime-launch-partition-v1\0");
  digest.update(revision.to_le_bytes());
  digest.update(partition.as_bytes());
  format!("rpc:{profile_id}:{:x}", digest.finalize())
}

fn runtime_info(
  descriptor: RuntimeDescriptor,
  profile: &ProfileDescriptor,
  status: &str,
  last_error: Option<String>,
) -> RuntimeInfo {
  RuntimeInfo {
    runtime_id: descriptor.runtime_id,
    instance_id: descriptor.instance_id,
    profile_id: profile.profile_id.clone(),
    profile_revision: profile.revision,
    name: profile.name.clone(),
    provider: descriptor.provider,
    ownership: descriptor.ownership,
    status: status.into(),
    capabilities: descriptor.capabilities,
    session_count: 0,
    last_error,
  }
}
fn validate_uuid(id: &str) -> Result<(), String> {
  uuid::Uuid::parse_str(id)
    .map(|_| ())
    .map_err(|_| "Invalid runtime request or profile ID".into())
}
