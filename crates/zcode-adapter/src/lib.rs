//! Managed interaction with the native ZCode Protocol app-server.
mod delivery;
mod images;
mod interactions;
mod mcp_apply;
mod mcp_replace;
mod residency;
mod subagent_config;
mod subagents;
mod tool_visibility;
mod transport;
mod turns;
mod wire;

use residency::{BindGeneration, Subscription};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
  collections::{BTreeMap, HashSet},
  path::{Path, PathBuf},
  sync::{
    Arc, Mutex, OnceLock, Weak,
    atomic::{AtomicBool, AtomicU64, Ordering},
  },
  time::Duration,
};
pub use subagent_config::ZCodeSubagentConfigurationStatus;
use tokio::sync::{Mutex as AsyncMutex, RwLock as AsyncRwLock, broadcast, watch};
pub use tokn_interaction_core::validate_zcode_mcp_servers as validate_mcp_replacement;
use tokn_interaction_core::*;
use tokn_zcode_protocol::rpc::{NativeSession, SessionDirectory, Snapshot, is_response};
use tool_visibility::{LaunchFiles, Probe, Verification};
use transport::Transport;
pub use turns::{TurnProgress, TurnResult};
use wire::SnapshotExt;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_SESSIONS: usize = 128;

pub struct LaunchOptions {
  pub runtime_id: String,
  pub executable: PathBuf,
  /// Launcher prefix, such as the path to the native JavaScript bundle for Node.
  pub arguments: Vec<String>,
  pub directory: PathBuf,
  /// Exact database identity expected from native startup before admitting any mutations.
  pub history_path: PathBuf,
  /// Explicit overrides for the child, inherited from the trusted host profile.
  pub environment: BTreeMap<String, String>,
}

#[derive(Clone, Debug)]
pub struct CreatedSession {
  pub target: SessionTarget,
  pub working_directory: PathBuf,
}

pub fn new_session_id() -> String {
  format!("sess_{}", uuid::Uuid::new_v4())
}

struct Inner {
  descriptor: RuntimeDescriptor,
  directory: PathBuf,
  history_path: PathBuf,
  transport: Transport,
  storage: watch::Sender<Option<bool>>,
  events: broadcast::Sender<RuntimeEvent>,
  sequence: Mutex<u64>,
  disconnected: AtomicBool,
  edit_supported: AtomicBool,
  cli_018: OnceLock<Verification>,
  // Serialize residency transitions while allowing independent controls.
  binding: AsyncMutex<()>,
  sessions: Mutex<BTreeMap<String, Subscription>>,
  session_mutation_gates: Mutex<BTreeMap<String, Weak<SessionMutationGate>>>,
  mcp_activations: Mutex<BTreeMap<String, mcp_replace::Activation>>,
  subagent_configurations: Mutex<BTreeMap<String, subagent_config::Activation>>,
  model_catalog: Mutex<Option<wire::CapturedCatalog>>,
  active_prompts: Mutex<HashSet<String>>,
  state_observations: Mutex<BTreeMap<String, StateObservation>>,
  state_observation_clock: AtomicU64,
  interactions: Mutex<interactions::Interactions>,
}

#[derive(Default)]
struct SessionMutationGate {
  mcp_apply: AsyncRwLock<()>,
  form_and_stop: AsyncMutex<()>,
}

#[derive(Default)]
struct StateObservation {
  generation: u64,
  refreshing: bool,
}

#[derive(Clone)]
pub struct ZCodeAdapter {
  inner: Arc<Inner>,
}

impl ZCodeAdapter {
  pub async fn launch(options: LaunchOptions) -> Result<Self, InteractionError> {
    Self::launch_native(options, Some(tool_visibility::VERSION_DEADLINE)).await
  }

  /// Start a temporary metadata reader with verified native workspace and storage.
  /// CLI-version-gated controls remain unavailable on this instance.
  pub async fn launch_for_metadata(options: LaunchOptions) -> Result<Self, InteractionError> {
    Self::launch_native(options, None).await
  }

  async fn launch_native(options: LaunchOptions, probe_deadline: Option<Duration>) -> Result<Self, InteractionError> {
    if options.runtime_id.trim().is_empty()
      || !options.directory.is_absolute()
      || !options.directory.is_dir()
      || options.directory.to_str().is_none()
      || !options.history_path.is_absolute()
      || options.history_path.to_str().is_none()
    {
      return Err(InteractionError::invalid(
        "ZCode requires an existing absolute working directory and an absolute database path",
      ));
    }
    let launch_files = probe_deadline.map(|deadline| (LaunchFiles::read(&options), deadline));
    let initial_probe = match &launch_files {
      Some((Ok(files), deadline)) => files.probe(&options, *deadline).await,
      _ => Probe::Complete(Verification::Unconfirmed),
    };
    let same_launch = launch_files
      .as_ref()
      .is_some_and(|(files, _)| files.as_ref().is_ok_and(LaunchFiles::matches));
    let (transport, stdout) = Transport::launch(&options)?;
    let (events, _) = broadcast::channel(128);
    let (storage, mut verified) = watch::channel(None);
    let inner = Arc::new(Inner {
      descriptor: RuntimeDescriptor {
        runtime_id: options.runtime_id.clone(),
        instance_id: uuid::Uuid::new_v4().to_string(),
        provider: Provider::ZCode,
        ownership: Ownership::Managed,
        capabilities: Capabilities {
          per_input_model: true,
          ..Capabilities::default()
            .with(Operation::Metadata)
            .with(Operation::State)
            .with(Operation::Models)
            .with(Operation::Message)
            .with(Operation::Guide)
            .with(Operation::Queue)
            .with(Operation::CancelTurn)
            .with(Operation::PendingInteractions)
            .with(Operation::Respond)
        },
      },
      directory: options.directory.clone(),
      history_path: options.history_path.clone(),
      transport,
      storage,
      events,
      sequence: Mutex::new(0),
      disconnected: AtomicBool::new(false),
      edit_supported: AtomicBool::new(false),
      cli_018: OnceLock::new(),
      binding: AsyncMutex::new(()),
      sessions: Mutex::new(BTreeMap::new()),
      session_mutation_gates: Mutex::new(BTreeMap::new()),
      mcp_activations: Mutex::new(BTreeMap::new()),
      subagent_configurations: Mutex::new(BTreeMap::new()),
      model_catalog: Mutex::new(None),
      active_prompts: Mutex::new(HashSet::new()),
      state_observations: Mutex::new(BTreeMap::new()),
      state_observation_clock: AtomicU64::new(1),
      interactions: Mutex::new(interactions::Interactions::default()),
    });
    inner.transport.start_reader(stdout, Arc::downgrade(&inner));
    let startup = tokio::time::timeout(STARTUP_TIMEOUT, async {
      let capabilities = inner
        .transport
        .call(
          "runtime/capabilities",
          json!({"hostCapabilities": {
            "sessionDirectorySource": true, "sessionWorkspaceRouting": true
          }}),
          false,
        )
        .await?;
      if capabilities["sessionLifecycleWorkspace"] != true || capabilities["sessionWorkspaceRouting"] != true {
        return Err(InteractionError::unavailable(
          "ZCode app-server does not support verified workspace activation",
        ));
      }
      // The inspected ZCode releases introduced residentRowsRange after the
      // same-session edit implementation. Older protocols could fork on edit.
      inner
        .edit_supported
        .store(capabilities["residentRowsRange"] == true, Ordering::Release);
      if !*verified
        .wait_for(|value| value.is_some())
        .await
        .map_err(|_| InteractionError::unavailable("ZCode app-server disconnected before database verification"))?
        .as_ref()
        .expect("storage watch predicate")
      {
        return Err(InteractionError::unavailable(
          "ZCode app-server selected a different history database or could not initialize it",
        ));
      }
      if !inner.transport.is_live() {
        return Err(InteractionError::unavailable(
          "ZCode app-server disconnected during startup",
        ));
      }
      Ok(())
    })
    .await
    .unwrap_or_else(|_| {
      Err(InteractionError::unavailable(
        "ZCode app-server did not verify its history database before the startup deadline",
      ))
    });
    if let Err(error) = startup {
      let _ = inner.transport.close().await;
      return Err(error);
    }
    // Node can open the bundle after spawn returns. Recheck the original
    // witness after native readiness and before treating any probe as evidence.
    let version = match launch_files {
      Some((Ok(files), deadline)) if same_launch && files.matches() => match initial_probe {
        Probe::TimedOutReaped => files.probe(&options, deadline).await.verification(),
        Probe::Complete(verification) => verification,
      },
      Some((Err(verification), _)) => verification,
      _ => Verification::Unconfirmed,
    };
    if !inner.transport.is_live() {
      let _ = inner.transport.close().await;
      return Err(InteractionError::unavailable(
        "ZCode app-server disconnected during startup",
      ));
    }
    inner
      .cli_018
      .set(version)
      .expect("CLI verification finishes once before publication");
    Ok(Self { inner })
  }

  /// Create a deferred native session at the durable caller-reserved ID.
  /// ZCode writes its history row at first V4 input admission.
  pub async fn create_session_with_id(
    &self,
    session_id: &str,
    model: Option<ModelIdentity>,
  ) -> Result<CreatedSession, InteractionError> {
    self.create_session_native(session_id, model, None, None).await
  }

  async fn create_session_native(
    &self,
    session_id: &str,
    model: Option<ModelIdentity>,
    configuration: Option<mcp_replace::Configuration>,
    subagents: Option<subagent_config::Prepared>,
  ) -> Result<CreatedSession, InteractionError> {
    validate_id(session_id)?;
    let _guard = self.inner.binding.lock().await;
    self.inner.check_capacity(session_id)?;
    let mut params = json!({
      "sessionId": session_id,
      "workspace": self.inner.workspace(),
      // V4 admission materializes deferred sessions before writing its input
      // ledger; immediate creation is still lazy in native CLI 0.17.1.
      "persistence": "deferred",
    });
    let requested_selection = if let Some(model) = model.as_ref() {
      let (selection, _) = self.inner.catalog_snapshot().await?.input_model(Some(model), false)?;
      if let Some(level) = selection
        .options
        .as_ref()
        .and_then(|options| options.reasoning_level.as_ref())
      {
        // Initial app construction needs the full selection. Native create's
        // later legacy setter drops options, so preserve reasoning in both slots.
        params["thoughtLevel"] = json!(level);
      }
      params["model"] =
        serde_json::to_value(&selection).map_err(|_| InteractionError::invalid("Invalid ZCode model selection"))?;
      Some(selection)
    } else {
      None
    };
    let profile_activation = self.inner.begin_subagent_configuration(session_id, 1, subagents)?;
    if let Some(configuration) = &configuration {
      params["mcpServers"] = configuration.servers.clone();
      self.inner.reserve_mcp_activation(session_id)?;
    } else {
      self.inner.require_inherited_mcp(session_id)?;
    }
    if let Some(activation) = &profile_activation {
      activation.dispatched();
    }
    let result = self.inner.transport.call("session/create", params, true).await;
    let snapshot: Snapshot = wire::decode(
      result.map_err(|error| {
        if configuration.is_some() {
          mcp_replace::unconfirmed_activation()
        } else {
          error
        }
      })?,
      true,
    )?;
    self.inner.verify_snapshot(&snapshot, session_id, true)?;
    if configuration.is_some()
      && requested_selection.as_ref().is_some_and(|expected| {
        snapshot
          .settings
          .model
          .current
          .as_ref()
          .is_none_or(|current| current.provider_id != expected.provider_id || current.model_id != expected.model_id)
      })
    {
      return Err(InteractionError::uncertain(
        "ZCode returned a different model after managed session creation",
      ));
    }
    // A reserved new native ID has its first lifecycle generation at 1.
    let generation = if configuration.is_some() || profile_activation.is_some() {
      BindGeneration::Required(1)
    } else {
      BindGeneration::Optional { expected: Some(1) }
    };
    let created = self.inner.bind(session_id, generation).await.map_err(|_| {
      if configuration.is_some() {
        mcp_replace::unconfirmed_activation()
      } else {
        InteractionError::uncertain("ZCode created a session but its live event subscription could not be verified")
      }
    })?;
    if let Some(activation) = profile_activation {
      activation.confirm()?;
    }
    if let Some(configuration) = &configuration {
      self.inner.finish_mcp_activation(session_id, configuration, 1);
    }
    self.inner.model_catalog.lock().unwrap().replace(wire::CapturedCatalog {
      source_session: session_id.into(),
      models: snapshot.settings.model.available,
    });
    Ok(created)
  }

  pub async fn resume_session(&self, session_id: &str) -> Result<CreatedSession, InteractionError> {
    self.resume_session_native(session_id, None).await
  }

  async fn resume_session_native(
    &self,
    session_id: &str,
    subagents: Option<subagent_config::Prepared>,
  ) -> Result<CreatedSession, InteractionError> {
    validate_id(session_id)?;
    let _guard = self.inner.binding.lock().await;
    self.inner.check_capacity(session_id)?;
    self.inner.require_inherited_mcp(session_id)?;
    self.inner.lookup_session(session_id).await?;
    let existing = self.inner.bound_generation(session_id);
    let mut required_generation = None;
    let mut profile_activation = None;
    if let Some(generation) = existing {
      self.inner.verify_subagent_configuration(
        session_id,
        generation.map(std::num::NonZeroU64::get),
        subagents.as_ref(),
      )?;
    } else if subagents.is_some() {
      use tokn_zcode_protocol::rpc::SessionLifecycleState;
      let before = self.inner.lifecycle(session_id).await?;
      if before.state != SessionLifecycleState::Unloaded {
        return Err(InteractionError::new(
          ErrorKind::Conflict,
          "The selected ZCode session is already activating or resident",
        ));
      }
      let generation = before
        .generation
        .checked_add(1)
        .ok_or_else(|| InteractionError::unavailable("ZCode returned an invalid native session generation"))?;
      required_generation = Some(generation);
      profile_activation = self
        .inner
        .begin_subagent_configuration(session_id, generation, subagents)?;
    } else {
      self.inner.verify_subagent_configuration(session_id, None, None)?;
    }
    if existing.is_none() || !self.inner.verified_cli_is_live() {
      // This RPC avoids returning the entire restored transcript.
      if let Some(activation) = &profile_activation {
        activation.dispatched();
      }
      let result = self
        .inner
        .transport
        .call(
          "session/lifecycle/ensureReady",
          json!({
            "sessionId": session_id, "workspace": self.inner.workspace(),
          }),
          true,
        )
        .await?;
      if result["completed"] != true {
        return Err(InteractionError::uncertain("ZCode did not confirm session activation"));
      }
    }
    let snapshot = self.inner.snapshot(session_id).await?;
    let created = if let Some(generation) = existing {
      if let Some(generation) = generation {
        self
          .inner
          .read_ready_generation(session_id, Some(generation.get()))
          .await?;
      }
      self.inner.existing_session(session_id, generation)?
    } else {
      self
        .inner
        .bind(
          session_id,
          required_generation.map_or(BindGeneration::Optional { expected: None }, BindGeneration::Required),
        )
        .await?
    };
    if let Some(activation) = profile_activation {
      activation.confirm()?;
    }
    self.inner.publish(
      Some(session_id.into()),
      RuntimeEventKind::State(self.inner.session_state(&snapshot)),
    );
    Ok(created)
  }
}

impl Inner {
  fn verified_cli_is_live(&self) -> bool {
    self.cli_018.get() == Some(&Verification::Verified) && self.transport.is_live()
  }

  fn require_verified_cli(&self, feature: &str) -> Result<(), InteractionError> {
    if !self.transport.is_live() {
      return Err(InteractionError::unavailable("ZCode app-server is disconnected"));
    }
    self
      .cli_018
      .get()
      .copied()
      .unwrap_or(Verification::Unconfirmed)
      .require(feature)
  }

  fn workspace(&self) -> Value {
    json!({"workspaceKey": self.directory, "workspacePath": self.directory})
  }

  fn check_capacity(&self, id: &str) -> Result<(), InteractionError> {
    let sessions = self.sessions.lock().unwrap();
    let activations = self.mcp_activations.lock().unwrap();
    let profiles = self.subagent_configurations.lock().unwrap();
    let unbound_activations = activations.keys().filter(|id| !sessions.contains_key(*id)).count();
    let unbound_profiles = profiles
      .keys()
      .filter(|id| !sessions.contains_key(*id) && !activations.contains_key(*id))
      .count();
    if !sessions.contains_key(id)
      && !activations.contains_key(id)
      && !profiles.contains_key(id)
      && sessions.len() + unbound_activations + unbound_profiles >= MAX_SESSIONS
    {
      return Err(InteractionError::unavailable(
        "ZCode app-server has reached its managed-session limit",
      ));
    }
    Ok(())
  }

  fn target(&self, id: &str) -> SessionTarget {
    SessionTarget {
      runtime_id: self.descriptor.runtime_id.clone(),
      instance_id: self.descriptor.instance_id.clone(),
      session_id: Some(id.to_owned()),
    }
  }

  fn verify_session(&self, session: &NativeSession, id: &str) -> Result<(), InteractionError> {
    // Native forks/workflow parents remain independent roots even with a
    // parentSessionId. Auxiliary or future kinds never gain root control.
    if session.session_id != id
      || !same_absolute_path(&self.directory, Path::new(&session.workspace.workspace_path))
      || !same_absolute_path(&self.directory, Path::new(&session.workspace.workspace_key))
      || session
        .workspace
        .workspace_identity
        .as_ref()
        .is_some_and(|value| !same_absolute_path(&self.directory, Path::new(value)))
      || !matches!(
        session.session_kind.as_str(),
        "interactive" | "fork" | "workflow_parent"
      )
    {
      return Err(InteractionError::new(
        ErrorKind::StaleTarget,
        "ZCode returned a different session or a session outside this local working directory",
      ));
    }
    Ok(())
  }

  fn verify_snapshot(&self, snapshot: &Snapshot, id: &str, mutation: bool) -> Result<(), InteractionError> {
    if snapshot.protocol.name != "ZCode Protocol"
      || snapshot.protocol.version != 1
      || !snapshot.projection.matches_session(id)
      || self.verify_session(&snapshot.session, id).is_err()
    {
      return Err(if mutation {
        InteractionError::uncertain("ZCode created a session but reported a different identity or protocol")
      } else {
        InteractionError::new(
          ErrorKind::StaleTarget,
          "ZCode returned a different session identity or protocol",
        )
      });
    }
    Ok(())
  }

  async fn lookup_session(&self, id: &str) -> Result<(), InteractionError> {
    let sessions: SessionDirectory = wire::decode(
      self
        .transport
        .call("session/list", json!({"sessionIds": [id]}), false)
        .await?,
      false,
    )?;
    let [session] = sessions.sessions.as_slice() else {
      return Err(InteractionError::new(
        ErrorKind::StaleTarget,
        "ZCode session is absent from this local history database and working directory",
      ));
    };
    self.verify_session(session, id)
  }

  async fn snapshot(&self, id: &str) -> Result<Snapshot, InteractionError> {
    let mut snapshot: Snapshot = wire::decode(
      self
        .transport
        .call(
          "session/read",
          json!({
            "sessionId": id, "messageLimit": 1, "contentProfile": "index"
          }),
          false,
        )
        .await?,
      false,
    )?;
    self.verify_snapshot(&snapshot, id, false)?;
    self.merge_model_catalog(&mut snapshot);
    Ok(snapshot)
  }

  fn merge_model_catalog(&self, snapshot: &mut Snapshot) {
    let mut cache = self.model_catalog.lock().unwrap();
    let Some(captured) = cache.as_ref() else { return };
    if snapshot.settings.model.available.iter().any(|fresh| {
      captured
        .models
        .iter()
        .find(|known| known.same_identity(fresh))
        .is_some_and(|known| !known.same_configuration(fresh))
    }) {
      // A new active choice or reasoning level does not change the catalog.
      // Changed capability facts for the same identity invalidate older peers.
      cache.take();
      return;
    }
    let mut merged = captured.models.clone();
    for fresh in std::mem::take(&mut snapshot.settings.model.available) {
      if let Some(known) = merged.iter_mut().find(|known| known.same_identity(&fresh)) {
        *known = fresh;
      } else {
        merged.push(fresh);
      }
    }
    snapshot.settings.model.available = merged;
  }

  async fn catalog_snapshot(&self) -> Result<Snapshot, InteractionError> {
    // App-server has no sessionless catalog RPC. Reuse only an already bound
    // resident session in this verified project; inspection never activates one.
    let id = self
      .sessions
      .lock()
      .unwrap()
      .iter()
      .find_map(|(id, subscription)| matches!(subscription, Subscription::Bound(..)).then(|| id.clone()))
      .ok_or_else(|| {
        InteractionError::unsupported("Connect a ZCode session first to read this runtime's model catalog")
      })?;
    self.snapshot(&id).await
  }

  fn session_state(&self, snapshot: &Snapshot) -> SessionState {
    let mut state = snapshot.state();
    if self
      .active_prompts
      .lock()
      .unwrap()
      .contains(&snapshot.session.session_id)
    {
      state.status = ExecutionState::Running;
    }
    state
  }

  fn clear_session_subscription(&self, id: &str) {
    self.sessions.lock().unwrap().remove(id);
    self.active_prompts.lock().unwrap().remove(id);
    self.retire_interactions(id, false);
    let mut catalog = self.model_catalog.lock().unwrap();
    if catalog.as_ref().is_some_and(|catalog| catalog.source_session == id) {
      catalog.take();
    }
    self.state_observations.lock().unwrap().remove(id);
  }

  fn check_target<'a>(&self, target: &'a SessionTarget) -> Result<&'a str, InteractionError> {
    if target.runtime_id != self.descriptor.runtime_id || target.instance_id != self.descriptor.instance_id {
      return Err(InteractionError::new(
        ErrorKind::StaleTarget,
        "The ZCode runtime instance changed",
      ));
    }
    if !self.transport.is_live() {
      return Err(InteractionError::unavailable("ZCode app-server is disconnected"));
    }
    target
      .session_id
      .as_deref()
      .filter(|id| self.bound_generation(id).is_some())
      .ok_or_else(|| InteractionError::new(ErrorKind::StaleTarget, "ZCode is not bound to this native session"))
  }

  fn publish(&self, session_id: Option<String>, kind: RuntimeEventKind) {
    let mut sequence = self.sequence.lock().unwrap();
    if self.disconnected.load(Ordering::Acquire) && !matches!(kind, RuntimeEventKind::Disconnected { .. }) {
      return;
    }
    *sequence += 1;
    let _ = self.events.send(RuntimeEvent {
      runtime_id: self.descriptor.runtime_id.clone(),
      instance_id: self.descriptor.instance_id.clone(),
      session_id,
      sequence: *sequence,
      kind,
    });
  }

  fn disconnect(&self, reason: &str) {
    self.transport.terminate();
    self.sessions.lock().unwrap().clear();
    self.subagent_configurations.lock().unwrap().clear();
    self.active_prompts.lock().unwrap().clear();
    self.state_observations.lock().unwrap().clear();
    self.model_catalog.lock().unwrap().take();
    *self.interactions.lock().unwrap() = interactions::Interactions::default();
    self.storage.send_if_modified(|storage| {
      if storage.is_none() {
        *storage = Some(false);
        true
      } else {
        false
      }
    });
    if !self.disconnected.swap(true, Ordering::AcqRel) {
      self.publish(None, RuntimeEventKind::Disconnected { reason: reason.into() });
    }
  }

  #[cfg(test)]
  async fn receive(self: &Arc<Self>, frame: Value) -> Result<(), InteractionError> {
    self.receive_frame(frame, None).await
  }

  async fn receive_frame(
    self: &Arc<Self>,
    frame: Value,
    mcp_properties: Option<&[String]>,
  ) -> Result<(), InteractionError> {
    let Some(method) = frame["method"].as_str() else {
      if is_response(&frame) {
        let id = frame["id"].clone();
        self.transport.accept_reply(&id, frame);
        return Ok(());
      }
      return Err(InteractionError::unavailable(
        "ZCode returned an invalid app-server envelope",
      ));
    };
    if frame.get("result").is_some() || frame.get("error").is_some() {
      return Err(InteractionError::unavailable(
        "ZCode returned an ambiguous app-server envelope",
      ));
    }
    let params = &frame["params"];
    if let Some(id) = frame.get("id") {
      return self.receive_callback(id, method, params, mcp_properties).await;
    }
    if method == "state.updated"
      && matches!(
        params["reason"].as_str(),
        Some("model_changed" | "thought_level_changed" | "mode_changed")
      )
    {
      self.model_catalog.lock().unwrap().take();
    }
    if method == "startup/storageState" && params["databaseKind"] == "session" {
      if params["phase"] == "ready" {
        let actual = params["databaseId"].as_str();
        let expected = database_hash(&self.history_path);
        let canonical = self
          .history_path
          .canonicalize()
          .ok()
          .and_then(|path| database_hash(&path));
        let matches = actual.is_some() && (actual == expected.as_deref() || actual == canonical.as_deref());
        self.storage.send_replace(Some(matches));
      } else if params["phase"] == "failed" {
        self.storage.send_replace(Some(false));
      }
    }
    if method == "session/lifecycle/changed" {
      self.observe_subagent_configuration_lifecycle(params);
    }
    if let Some(id) = params["sessionId"]
      .as_str()
      .filter(|id| self.sessions.lock().unwrap().contains_key(*id))
    {
      if method == "session/event" {
        self.native_interaction_event(id, params);
        self.observe_subagent_event(id, params);
        if let Some(progress) = turns::native_turn_progress(params) {
          self.publish(Some(id.into()), progress);
        }
      }
      match (method, params["type"].as_str()) {
        ("session/event", Some("turn.started")) => self.publish_state(id, ExecutionState::Running),
        ("session/event", Some("turn.completed" | "turn.failed")) => {
          if !self.active_prompts.lock().unwrap().contains(id) {
            self.refresh_state(id);
          }
        }
        ("state.updated", _) => match params["reason"].as_str() {
          Some("prompt_started") => {
            self.active_prompts.lock().unwrap().insert(id.into());
            self.publish_state(id, ExecutionState::Running);
          }
          // Core completion precedes bootstrap finalization and native queue
          // promotion. The notification carries settings, not an idle fact:
          // a queued/background turn may already have started by this point.
          Some("prompt_completed" | "prompt_failed") => {
            self.active_prompts.lock().unwrap().remove(id);
            self.refresh_state(id);
          }
          _ => self.refresh_state(id),
        },
        ("session/event", Some("session.closed")) => {
          self.clear_session_subscription(id);
          self.retire_subagent_configuration(id);
          if self.require_confirmed_residency(id).is_ok() {
            self.publish_state(id, ExecutionState::Stopped);
            self.state_observations.lock().unwrap().remove(id);
          }
        }
        _ => {}
      }
    }
    Ok(())
  }

  fn publish_state(&self, id: &str, status: ExecutionState) {
    let mut observations = self.state_observations.lock().unwrap();
    let observation = observations.entry(id.into()).or_default();
    observation.generation = self.state_observation_clock.fetch_add(1, Ordering::Relaxed);
    self.publish(
      Some(id.into()),
      RuntimeEventKind::State(SessionState {
        session_id: Some(id.into()),
        status,
        model: None,
        pending_inputs: None,
        revision: None,
      }),
    );
  }

  fn refresh_state(self: &Arc<Self>, id: &str) {
    let mut observations = self.state_observations.lock().unwrap();
    let observation = observations.entry(id.into()).or_default();
    observation.generation = self.state_observation_clock.fetch_add(1, Ordering::Relaxed);
    if observation.refreshing {
      return;
    }
    observation.refreshing = true;
    let id = id.to_owned();
    let weak = Arc::downgrade(self);
    tokio::spawn(async move {
      loop {
        let Some(inner) = weak.upgrade() else { return };
        let Some(generation) = inner
          .state_observations
          .lock()
          .unwrap()
          .get(&id)
          .map(|state| state.generation)
        else {
          return;
        };
        // The reader must remain free to process this read's reply and newer
        // native events. Inspection never reactivates a closed native session.
        let snapshot = inner.snapshot(&id).await;
        let mut observations = inner.state_observations.lock().unwrap();
        let Some(observation) = observations.get_mut(&id) else {
          return;
        };
        if let Ok(snapshot) = snapshot {
          if observation.generation != generation {
            continue;
          }
          observation.refreshing = false;
          // Keep the generation lock through publication: a newer turn event
          // cannot be overwritten by this older idle snapshot after the check.
          inner.publish(
            Some(id.clone()),
            RuntimeEventKind::State(inner.session_state(&snapshot)),
          );
        } else {
          observation.refreshing = false;
        }
        return;
      }
    });
  }

  async fn message(
    &self,
    id: &str,
    request_id: &str,
    input: MessageInput,
    delivery: DeliveryMode,
  ) -> Result<Reply, InteractionError> {
    input.hidden_tools.validate_delivery(Some(delivery))?;
    if !input.hidden_tools.is_empty() {
      self.require_verified_cli("per-input tool visibility")?;
    }
    if (input.text.trim().is_empty() && input.images.is_empty())
      || input.text.chars().count() > tokn_interaction_core::admission::MAX_INPUT_LENGTH
      || input
        .text
        .chars()
        .any(|character| character.is_control() && !matches!(character, '\n' | '\r' | '\t'))
    {
      return Err(InteractionError::invalid("Invalid ZCode message text"));
    }
    if matches!(delivery, DeliveryMode::Guide | DeliveryMode::Queue) {
      return self.deliver_followup(id, request_id, input, delivery).await;
    }
    Err(InteractionError::unsupported(
      "ZCode does not guarantee strict idle-only start, active-turn steering, or start-or-steer admission",
    ))
  }
}

impl InteractionAdapter for ZCodeAdapter {
  fn descriptor(&self) -> RuntimeDescriptor {
    let mut descriptor = self.inner.descriptor.clone();
    if self.inner.edit_supported.load(Ordering::Acquire) {
      descriptor.capabilities = descriptor.capabilities.with(Operation::EditLastMessage);
    }
    let version_verified = self.inner.verified_cli_is_live();
    if version_verified {
      descriptor.capabilities = descriptor
        .capabilities
        .with(Operation::ListSubagents)
        .with(Operation::CancelSubagent);
    }
    descriptor.capabilities.per_input_tool_visibility = version_verified;
    descriptor.capabilities.session_mcp_apply = version_verified;
    descriptor
  }

  fn execute(&self, request: InteractionRequest) -> AdapterFuture<'_, Result<Reply, InteractionError>> {
    Box::pin(async move {
      if request.target.session_id.is_none()
        && request.target.runtime_id == self.inner.descriptor.runtime_id
        && request.target.instance_id == self.inner.descriptor.instance_id
        && self.inner.transport.is_live()
      {
        match request.command {
          Command::Metadata => {
            return Ok(Reply::Metadata(Metadata {
              name: Some("ZCode".into()),
              ..Metadata::default()
            }));
          }
          Command::Models => return Ok(Reply::Models(self.inner.catalog_snapshot().await?.models())),
          _ => {}
        }
      }
      let id = self.inner.check_target(&request.target)?;
      let mutation_gate = matches!(
        &request.command,
        Command::Message { .. }
          | Command::EditLastMessage { .. }
          | Command::CancelTurn { .. }
          | Command::Respond { .. }
          | Command::ListSubagents
          | Command::CancelSubagent { .. }
      )
      .then(|| self.inner.session_mutation_gate(id));
      let _mutation = mutation_gate
        .as_ref()
        .map(|gate| gate.mcp_apply.try_read())
        .transpose()
        .map_err(|_| mcp_apply::mcp_apply_in_progress())?;
      // Native Stop can leave the reverse form callback open. Hold this lane
      // through either the form write or Stop's acknowledgement and retirement.
      let orders_form_control = matches!(
        &request.command,
        Command::CancelTurn { .. }
          | Command::Respond {
            response: InteractionResponse::McpForm { .. },
            ..
          }
      );
      let _form_and_stop = match mutation_gate.as_ref().filter(|_| orders_form_control) {
        Some(gate) => Some(gate.form_and_stop.lock().await),
        None => None,
      };
      if mutation_gate.is_some() {
        self.inner.check_target(&request.target)?;
        self.inner.require_confirmed_residency(id)?;
      }
      match request.command {
        Command::Metadata => {
          let snapshot = self.inner.snapshot(id).await?;
          Ok(Reply::Metadata(Metadata {
            name: Some("ZCode".into()),
            model: snapshot.state().model,
            commands: snapshot.commands.into_iter().map(|command| command.name).collect(),
            ..Metadata::default()
          }))
        }
        Command::State => Ok(Reply::State(self.inner.session_state(&self.inner.snapshot(id).await?))),
        Command::Models => Ok(Reply::Models(self.inner.snapshot(id).await?.models())),
        Command::Message { input, delivery } => self.inner.message(id, &request.request_id, input, delivery).await,
        Command::EditLastMessage {
          text,
          expected_message_id,
        } => {
          self
            .inner
            .edit_last_message(id, &request.request_id, &expected_message_id, &text)
            .await
        }
        Command::ListMcpServers | Command::ReplaceMcpServers { .. } => Err(InteractionError::unsupported(
          "ZCode does not expose live session MCP listing or replacement",
        )),
        Command::PendingChildInteractions | Command::RespondChild { .. } => Err(InteractionError::unsupported(
          "This adapter does not expose native child interactions",
        )),
        Command::ListSubagents => self.inner.list_subagents(&request.target).await.map(Reply::Subagents),
        Command::CancelSubagent {
          subagent_id,
          child_session_id,
          execution_id,
        } => {
          self
            .inner
            .stop_subagent(
              &request.target,
              &request.request_id,
              &subagent_id,
              &child_session_id,
              execution_id.as_deref(),
            )
            .await
        }
        Command::CancelTurn { execution_id: Some(_) } => Err(InteractionError::unsupported(
          "This runtime does not support execution-specific cancellation",
        )),
        Command::CancelTurn { execution_id: None } => self.inner.stop_turn(id, &request.request_id).await,
        Command::PendingInteractions => self.inner.pending_interactions(id).await,
        Command::Respond {
          interaction_id,
          response,
        } => self.inner.respond_interaction(id, &interaction_id, response).await,
      }
    })
  }

  fn subscribe(&self) -> broadcast::Receiver<RuntimeEvent> {
    self.inner.events.subscribe()
  }

  fn close(&self) -> AdapterFuture<'_, Result<(), InteractionError>> {
    Box::pin(async move {
      self.inner.disconnect("The managed ZCode runtime was closed");
      self.inner.transport.close().await
    })
  }
}

fn decline_callback(id: &Value, method: &str) -> Result<Value, InteractionError> {
  if !id.is_string() && !id.is_number() {
    return Err(InteractionError::unavailable("ZCode returned an invalid callback ID"));
  }
  // Unsupported reverse request shapes must not leave an invisible dialog
  // waiting in the native process.
  Ok(match method {
    "interaction/requestPermission" => json!({"id": id, "result": {"decision": "deny"}}),
    "interaction/requestUserInput" => json!({"id": id, "result": {"action": "decline"}}),
    _ => json!({"id": id, "error": {"code": -32601, "message": "Host operation unavailable"}}),
  })
}

fn validate_id(id: &str) -> Result<(), InteractionError> {
  if !id.starts_with("sess_")
    || id.len() == "sess_".len()
    || id.len() > 128
    || !id
      .bytes()
      .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
  {
    return Err(InteractionError::invalid("ZCode requires a valid native session ID"));
  }
  Ok(())
}

fn database_hash(path: &Path) -> Option<String> {
  Some(format!("{:x}", Sha256::digest(path.to_str()?.as_bytes())))
}

fn same_absolute_path(expected: &Path, actual: &Path) -> bool {
  actual.is_absolute()
    && (expected == actual
      || actual
        .canonicalize()
        .ok()
        .zip(expected.canonicalize().ok())
        .is_some_and(|(actual, expected)| actual == expected))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[cfg(unix)]
  fn fixture_options(database_id: Option<&str>) -> LaunchOptions {
    let directory = std::env::current_dir().unwrap();
    let history_path = directory.join("example.sqlite");
    let script = r#"
      [ "$0" = app-server ] && [ "$1" = --stdio ] || exit 2
      printf '{"method":"startup/storageState","params":{"databaseKind":"session","phase":"ready","databaseId":"%s"}}\n' "$FIXTURE_DATABASE_ID"
      IFS= read -r request || exit 3
      case "$request" in *'"method":"runtime/capabilities"'*) ;; *) exit 4 ;; esac
      if [ -n "${FIXTURE_EDIT_ROWS:-}" ]; then
        printf '%s\n' '{"id":1,"result":{"sessionLifecycleWorkspace":true,"sessionWorkspaceRouting":true,"residentRowsRange":true}}'
      else
        printf '%s\n' '{"id":1,"result":{"sessionLifecycleWorkspace":true,"sessionWorkspaceRouting":true}}'
      fi
      while IFS= read -r request; do
        case "$request" in
          *'"method":"session/read"'*)
            id=${request#*\"id\":}; id=${id%%,*}
            if [ -n "${FIXTURE_NEW_SNAPSHOT:-}" ]; then
              printf '%s\n' '{"method":"session/event","params":{"sessionId":"sess_fixture","type":"turn.started","turnId":"turn_new"}}'
              printf '{"id":%s,"result":%s}\n' "$id" "$FIXTURE_SNAPSHOT"
              FIXTURE_SNAPSHOT=$FIXTURE_NEW_SNAPSHOT
              unset FIXTURE_NEW_SNAPSHOT
              continue
            fi
            printf '{"id":%s,"result":%s}\n' "$id" "$FIXTURE_SNAPSHOT"
            ;;
          *'"method":"v4/conversation/rowsRange"'*)
            id=${request#*\"id\":}; id=${id%%,*}
            case "$request" in
              *'"beforeRowId":62,'*'"residency":"resident-only"'*)
                printf '{"id":%s,"result":%s}\n' "$id" "$FIXTURE_EDIT_ROWS" ;;
              *'"beforeRowId"'*) exit 9 ;;
              *'"residency":"resident-only"'*)
                printf '{"id":%s,"result":{"rows":[{"rowId":62,"kind":"assistantText"}],"atRevision":7,"atLogEpoch":"log-epoch","hasMore":true}}\n' "$id" ;;
              *) exit 10 ;;
            esac
            ;;
          *'"method":"v4/command"'*'"type":"editUserQuery"'*)
            id=${request#*\"id\":}; id=${id%%,*}
            case "$request" in
              *'"attachments":'*) exit 11 ;;
              *'"baseLogEpoch":"log-epoch","baseRevision":7,'*'"commandId":"edit-correct"'*'"newText":"replacement","target":{"entityId":"msg_latest","rowId":58},"workspaceMode":"preserve"'*) ;;
              *) exit 12 ;;
            esac
            printf '{"id":%s,"result":{"commandId":"edit-correct","status":"accepted","revisionAtDecision":7,"result":{"type":"editUserQuery","sessionId":"sess_fixture","disposition":"rewind"}}}\n' "$id"
            ;;
          *'"method":"v4/command"'*)
            id=${request#*\"id\":}; id=${id%%,*}
            printf '{"id":%s,"result":{},"error":{"code":-32602,"message":"invalid"}}\n' "$id"
            ;;
        esac
      done
    "#;
    LaunchOptions {
      runtime_id: "fixture-runtime".into(),
      executable: "/bin/sh".into(),
      arguments: vec!["-c".into(), script.into()],
      directory: directory.clone(),
      history_path: history_path.clone(),
      environment: BTreeMap::from([
        (
          "FIXTURE_DATABASE_ID".into(),
          database_id
            .map(str::to_owned)
            .unwrap_or_else(|| database_hash(&history_path).unwrap()),
        ),
        (
          "FIXTURE_SNAPSHOT".into(),
          json!({
            "protocol":{"name":"ZCode Protocol","version":1},
            "session":{"sessionId":"sess_fixture","sessionKind":"interactive",
              "workspace":{"workspacePath":directory,"workspaceKey":directory}},
            "projection":{"sessionId":"sess_fixture","status":"idle","turnCount":1},
            "runtime":{"stateRevision":1},"settings":{"model":{"available":[]}}
          })
          .to_string(),
        ),
      ]),
    }
  }

  #[cfg(unix)]
  #[tokio::test]
  async fn verifies_the_native_storage_identity_before_exposing_the_runtime() {
    let adapter = ZCodeAdapter::launch(fixture_options(None)).await.unwrap();
    assert_eq!(adapter.descriptor().provider, Provider::ZCode);
    assert!(!adapter.descriptor().capabilities.supports(Operation::EditLastMessage));
    adapter.close().await.unwrap();
    let mismatched = ZCodeAdapter::launch(fixture_options(Some("unexpected-native-database"))).await;
    let Err(error) = mismatched else {
      panic!("unexpected database must fail runtime activation");
    };
    assert_eq!(error.kind, ErrorKind::Unavailable);
    assert!(error.message.contains("history database"));
  }

  #[cfg(unix)]
  #[tokio::test]
  async fn edits_the_verified_latest_user_row_with_native_revision_fences() {
    let mut options = fixture_options(None);
    options.environment.insert(
      "FIXTURE_EDIT_ROWS".into(),
      json!({
        "rows":[
          {"kind":"userInput","origin":"realUser","rowId":54,"entityId":"msg_old"},
          {"kind":"userInput","origin":"realUser","rowId":58,"entityId":"msg_latest","actions":{"canEdit":true,"editDisposition":"rewind"}},
          {"kind":"userInput","origin":"synthetic","rowId":61,"entityId":"synthetic"},
        ],
        "atRevision":7,"atLogEpoch":"log-epoch","hasMore":false,
      })
      .to_string(),
    );
    let adapter = ZCodeAdapter::launch(options).await.unwrap();
    assert!(adapter.descriptor().capabilities.supports(Operation::EditLastMessage));
    adapter
      .inner
      .sessions
      .lock()
      .unwrap()
      .insert("sess_fixture".into(), Subscription::Bound(None, None));
    let target = adapter.inner.target("sess_fixture");
    let edit = |request_id: &str, expected_message_id: &str| InteractionRequest {
      request_id: request_id.into(),
      target: target.clone(),
      command: Command::EditLastMessage {
        text: "replacement".into(),
        expected_message_id: expected_message_id.into(),
      },
    };
    assert_eq!(
      adapter.execute(edit("edit-stale", "msg_old")).await.unwrap_err().kind,
      ErrorKind::StaleTarget
    );
    assert!(matches!(
      adapter.execute(edit("edit-correct", "msg_latest")).await.unwrap(),
      Reply::Acknowledged
    ));
    adapter.close().await.unwrap();
  }

  #[cfg(unix)]
  #[tokio::test]
  async fn editing_requires_an_idle_snapshot_without_unresolved_native_requests() {
    for (runtime, expected) in [
      (
        json!({"stateRevision":1,"activeTurnId":"turn-one"}),
        "current ZCode turn",
      ),
      (
        json!({"stateRevision":1,"pendingRequestIds":["other-native-client"]}),
        "pending ZCode interactions",
      ),
    ] {
      let mut options = fixture_options(None);
      let mut snapshot: Value = serde_json::from_str(&options.environment["FIXTURE_SNAPSHOT"]).unwrap();
      snapshot["runtime"] = runtime;
      options
        .environment
        .insert("FIXTURE_SNAPSHOT".into(), snapshot.to_string());
      options.environment.insert("FIXTURE_EDIT_ROWS".into(), json!({
        "rows":[{"kind":"userInput","origin":"realUser","rowId":58,"entityId":"msg_latest","actions":{"canEdit":true,"editDisposition":"rewind"}}],
        "atRevision":7,"atLogEpoch":"log-epoch","hasMore":false
      }).to_string());
      let adapter = ZCodeAdapter::launch(options).await.unwrap();
      adapter
        .inner
        .sessions
        .lock()
        .unwrap()
        .insert("sess_fixture".into(), Subscription::Bound(None, None));
      let failure = adapter
        .execute(InteractionRequest {
          request_id: "must-not-edit".into(),
          target: adapter.inner.target("sess_fixture"),
          command: Command::EditLastMessage {
            text: "replacement".into(),
            expected_message_id: "msg_latest".into(),
          },
        })
        .await
        .unwrap_err();
      assert_eq!(failure.kind, ErrorKind::Conflict);
      assert!(failure.message.contains(expected), "{}", failure.message);
      adapter.close().await.unwrap();
    }
  }

  #[cfg(unix)]
  #[tokio::test]
  async fn only_known_root_kinds_can_bind_even_when_a_fork_has_a_parent() {
    let adapter = ZCodeAdapter::launch(fixture_options(None)).await.unwrap();
    for kind in [
      "interactive",
      "fork",
      "workflow_parent",
      "selection_side_chat",
      "subagent_child",
      "workflow_child",
      "nested_workflow_child",
      "future_kind",
    ] {
      let session: NativeSession = serde_json::from_value(json!({
        "sessionId":"sess_fixture","sessionKind":kind,"parentSessionId":"sess_parent",
        "workspace":{"workspacePath":adapter.inner.directory,"workspaceKey":adapter.inner.directory}
      }))
      .unwrap();
      assert_eq!(
        adapter.inner.verify_session(&session, "sess_fixture").is_ok(),
        matches!(kind, "interactive" | "fork" | "workflow_parent"),
        "{kind}"
      );
    }
    adapter.close().await.unwrap();
  }

  #[cfg(unix)]
  #[tokio::test]
  async fn prior_completion_reads_current_state_without_retiring_a_newer_turns_permission() {
    let mut options = fixture_options(None);
    let mut snapshot: Value = serde_json::from_str(&options.environment["FIXTURE_SNAPSHOT"]).unwrap();
    snapshot["runtime"]["activeTurnId"] = json!("turn_new");
    snapshot["runtime"]["pendingRequestIds"] = json!(["request_new"]);
    snapshot["projection"]["status"] = json!("running");
    options
      .environment
      .insert("FIXTURE_SNAPSHOT".into(), snapshot.to_string());
    let adapter = ZCodeAdapter::launch(options).await.unwrap();
    adapter
      .inner
      .sessions
      .lock()
      .unwrap()
      .insert("sess_fixture".into(), Subscription::Bound(None, None));
    let mut events = adapter.subscribe();
    adapter
      .inner
      .receive(json!({"method":"session/event","params":{
        "sessionId":"sess_fixture","type":"turn.started","turnId":"turn_new"
      }}))
      .await
      .unwrap();
    assert!(matches!(
      events.recv().await.unwrap().kind,
      RuntimeEventKind::State(SessionState {
        status: ExecutionState::Running,
        ..
      })
    ));
    adapter
      .inner
      .receive(
        json!({"id":"envelope_new","method":"interaction/requestPermission","params":{
        "requestId":"request_new","sessionId":"sess_fixture","turnId":"turn_new","toolName":"Bash",
        "riskLevel":"medium","reason":"Review the new turn command",
            "toolCallId":"call_new","input":{"command":"cargo check"},"options":[
              {"kind":"allow_once","response":{"decision":"allow"}},
              {"kind":"deny","response":{"decision":"deny"}}
            ]
          }}),
      )
      .await
      .unwrap();
    assert!(matches!(
      events.recv().await.unwrap().kind,
      RuntimeEventKind::InteractionRequested(_)
    ));
    adapter
      .inner
      .receive(json!({"method":"state.updated","params":{
        "sessionId":"sess_fixture","reason":"prompt_completed"
      }}))
      .await
      .unwrap();
    let state = tokio::time::timeout(Duration::from_secs(2), events.recv())
      .await
      .unwrap()
      .unwrap();
    assert!(matches!(
      state.kind,
      RuntimeEventKind::State(SessionState {
        status: ExecutionState::Running,
        ..
      })
    ));
    let Reply::Interactions(pending) = adapter.inner.pending_interactions("sess_fixture").await.unwrap() else {
      panic!()
    };
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].interaction_id, "request_new");
    adapter.close().await.unwrap();
  }

  #[cfg(unix)]
  #[tokio::test]
  async fn a_new_turn_notification_fences_an_older_inflight_idle_snapshot() {
    let mut options = fixture_options(None);
    let mut current: Value = serde_json::from_str(&options.environment["FIXTURE_SNAPSHOT"]).unwrap();
    current["runtime"]["activeTurnId"] = json!("turn_new");
    current["projection"]["status"] = json!("running");
    options
      .environment
      .insert("FIXTURE_NEW_SNAPSHOT".into(), current.to_string());
    let adapter = ZCodeAdapter::launch(options).await.unwrap();
    adapter
      .inner
      .sessions
      .lock()
      .unwrap()
      .insert("sess_fixture".into(), Subscription::Bound(None, None));
    let mut events = adapter.subscribe();
    adapter
      .inner
      .receive(json!({"method":"state.updated","params":{
        "sessionId":"sess_fixture","reason":"prompt_completed"
      }}))
      .await
      .unwrap();
    for _ in 0..2 {
      let event = tokio::time::timeout(Duration::from_secs(2), events.recv())
        .await
        .unwrap()
        .unwrap();
      assert!(matches!(
        event.kind,
        RuntimeEventKind::State(SessionState {
          status: ExecutionState::Running,
          ..
        })
      ));
    }
    assert!(events.try_recv().is_err());
    adapter.close().await.unwrap();
  }

  #[cfg(unix)]
  #[tokio::test]
  async fn malformed_mutation_reply_is_uncertain_even_if_it_contains_a_native_rejection() {
    let adapter = ZCodeAdapter::launch(fixture_options(None)).await.unwrap();
    let error = adapter
      .inner
      .message(
        "sess_fixture",
        "command_fixture",
        MessageInput {
          text: "hello".into(),
          ..MessageInput::default()
        },
        DeliveryMode::Guide,
      )
      .await
      .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Uncertain);
    assert!(!adapter.inner.transport.is_live());
    adapter.close().await.unwrap();
  }

  #[cfg(unix)]
  #[tokio::test]
  async fn waits_for_the_native_ready_boundary_after_turn_completion_and_failure() {
    let adapter = ZCodeAdapter::launch(fixture_options(None)).await.unwrap();
    adapter
      .inner
      .sessions
      .lock()
      .unwrap()
      .insert("sess_fixture".into(), Subscription::Bound(None, None));
    let snapshot: Snapshot = wire::decode(
      json!({
        "protocol": {"name":"ZCode Protocol","version":1},
        "session": {
          "sessionId":"sess_fixture", "sessionKind":"interactive",
          "workspace":{"workspacePath":"/fixture","workspaceKey":"/fixture"}
        },
        "projection":{"sessionId":"sess_fixture","status":"idle","turnCount":1},
        "runtime":{"stateRevision":1}, "settings":{"model":{"available":[]}}
      }),
      false,
    )
    .unwrap();
    let mut events = adapter.subscribe();
    for terminal in ["turn.completed", "turn.failed"] {
      adapter
        .inner
        .receive(json!({"method":"state.updated","params":{
          "sessionId":"sess_fixture", "reason":"prompt_started"
        }}))
        .await
        .unwrap();
      assert!(matches!(
        events.recv().await.unwrap().kind,
        RuntimeEventKind::State(SessionState {
          status: ExecutionState::Running,
          ..
        })
      ));
      adapter
        .inner
        .receive(json!({"method":"session/event","params":{
          "sessionId":"sess_fixture", "type":terminal
        }}))
        .await
        .unwrap();
      assert!(matches!(events.try_recv(), Err(broadcast::error::TryRecvError::Empty)));
      assert_eq!(adapter.inner.session_state(&snapshot).status, ExecutionState::Running);
      let reason = if terminal == "turn.completed" {
        "prompt_completed"
      } else {
        "prompt_failed"
      };
      adapter
        .inner
        .receive(json!({"method":"state.updated","params":{
          "sessionId":"sess_fixture", "reason":reason
        }}))
        .await
        .unwrap();
      assert!(matches!(
        events.recv().await.unwrap().kind,
        RuntimeEventKind::State(SessionState {
          status: ExecutionState::Idle,
          ..
        })
      ));
      assert_eq!(adapter.inner.session_state(&snapshot).status, ExecutionState::Idle);
    }
    // A bootstrap failure can finish without producing any core terminal event.
    adapter
      .inner
      .receive(json!({"method":"state.updated","params":{
        "sessionId":"sess_fixture", "reason":"prompt_failed"
      }}))
      .await
      .unwrap();
    assert!(matches!(
      events.recv().await.unwrap().kind,
      RuntimeEventKind::State(SessionState {
        status: ExecutionState::Idle,
        ..
      })
    ));
    adapter
      .inner
      .active_prompts
      .lock()
      .unwrap()
      .insert("sess_fixture".into());
    adapter
      .inner
      .receive(json!({"method":"session/event","params":{
        "sessionId":"sess_fixture", "type":"session.closed"
      }}))
      .await
      .unwrap();
    assert!(adapter.inner.active_prompts.lock().unwrap().is_empty());
    adapter.close().await.unwrap();
  }

  #[test]
  fn callback_rejections_keep_native_correlation_without_authorizing_host_actions() {
    let permission = decline_callback(&json!("callback-7"), "interaction/requestPermission").unwrap();
    assert_eq!(permission, json!({"id":"callback-7","result":{"decision":"deny"}}));
    let input = decline_callback(&json!(42), "interaction/requestUserInput").unwrap();
    assert_eq!(input, json!({"id":42,"result":{"action":"decline"}}));
    let browser = decline_callback(&json!("another"), "interaction/browserExecute").unwrap();
    assert_eq!(browser["error"]["code"], -32601);
    assert!(decline_callback(&Value::Null, "interaction/requestUserInput").is_err());
  }

  #[test]
  fn reserves_native_ids_and_rejects_path_like_ids() {
    assert!(validate_id(&new_session_id()).is_ok());
    assert!(validate_id("sess_../../outside").is_err());
    assert!(validate_id("session-1111").is_err());
  }
}
