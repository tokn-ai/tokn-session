//! Scope ZCode's reverse configuration requests to the exact native activation.
use super::*;
use tokn_interaction_core::runtime::NativeCreationError;
use tokn_zcode_protocol::subagent_config::{
  ZCodeSubagentConfiguration, ZCodeSubagentSource,
  wire::{
    LocalWorkspace, PreferencesScope, READ_RUNTIME_CONFIG, RUNTIME_PREFERENCES, ReadRuntimeConfigRequest,
    RuntimePreferencesRequest,
  },
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ZCodeSubagentConfigurationStatus {
  pub generation: u64,
  pub source: ZCodeSubagentSource,
  pub active_revision: u64,
  /// The last snapshot reply written to this native generation.
  pub delivered_revision: Option<u64>,
  pub requires_cold_activation: bool,
}

#[derive(Clone, PartialEq)]
pub(super) struct Prepared {
  source: ZCodeSubagentSource,
  revision: u64,
  snapshot: Option<Arc<Value>>,
}

impl Prepared {
  fn new(revision: u64, configuration: &ZCodeSubagentConfiguration) -> Result<Self, InteractionError> {
    Ok(Self {
      source: configuration.source(),
      revision,
      snapshot: configuration
        .native_snapshot()
        .map_err(InteractionError::invalid)?
        .map(Arc::new),
    })
  }

  fn tracked(&self) -> bool {
    self.source.is_hosted() || self.revision != 0
  }
}

pub(super) struct Activation {
  marker: Arc<()>,
  generation: u64,
  stage: Stage,
  prepared: Option<Prepared>,
  dispatched: bool,
  preferences_written: bool,
  delivered_revision: Option<u64>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Stage {
  Pending,
  Active,
  Uncertain,
}

pub(super) struct PendingActivation<'a> {
  inner: &'a Inner,
  id: &'a str,
  marker: Arc<()>,
  committed: bool,
}

enum CallbackKind {
  Preferences,
  Snapshot(u64),
}

struct CallbackReply {
  marker: Arc<()>,
  frame: Value,
  kind: CallbackKind,
}

impl PendingActivation<'_> {
  pub(super) fn dispatched(&self) {
    let mut activations = self.inner.subagent_configurations.lock().unwrap();
    if let Some(activation) = activations
      .get_mut(self.id)
      .filter(|activation| Arc::ptr_eq(&activation.marker, &self.marker))
    {
      activation.dispatched = true;
    }
  }

  pub(super) fn confirm(mut self) -> Result<(), InteractionError> {
    let sessions = self.inner.sessions.lock().unwrap();
    let Some(Subscription::Bound(Some(generation), _)) = sessions.get(self.id) else {
      return Err(unconfirmed());
    };
    let mut profiles = self.inner.subagent_configurations.lock().unwrap();
    let activation = profiles.get_mut(self.id).ok_or_else(unconfirmed)?;
    if !Arc::ptr_eq(&activation.marker, &self.marker)
      || activation.stage != Stage::Pending
      || generation.get() != activation.generation
      || !activation.preferences_written
      || activation
        .prepared
        .as_ref()
        .is_none_or(|prepared| prepared.source.is_hosted() && activation.delivered_revision != Some(prepared.revision))
    {
      return Err(unconfirmed());
    }
    activation.stage = Stage::Active;
    self.committed = true;
    Ok(())
  }
}

impl Drop for PendingActivation<'_> {
  fn drop(&mut self) {
    if self.committed {
      return;
    }
    let mut profiles = self.inner.subagent_configurations.lock().unwrap();
    let Some(activation) = profiles
      .get_mut(self.id)
      .filter(|activation| Arc::ptr_eq(&activation.marker, &self.marker))
    else {
      return;
    };
    if activation.dispatched {
      activation.stage = Stage::Uncertain;
      activation.prepared = None;
    } else {
      profiles.remove(self.id);
    }
  }
}

impl ZCodeAdapter {
  pub fn require_session_subagent_configuration(&self) -> Result<(), InteractionError> {
    self.inner.require_verified_cli("session subagent configuration")
  }

  pub async fn create_session_with_id_and_extensions(
    &self,
    id: &str,
    model: Option<ModelIdentity>,
    servers: &[McpServer],
    revision: u64,
    subagents: &ZCodeSubagentConfiguration,
  ) -> Result<CreatedSession, NativeCreationError> {
    let subagents = self
      .prepare_subagent_configuration(revision, subagents)
      .map_err(NativeCreationError::NotDispatched)?;
    let mcp = (!servers.is_empty())
      .then(|| mcp_replace::Configuration::for_activation(self, servers))
      .transpose()
      .map_err(NativeCreationError::NotDispatched)?;
    self
      .create_session_native(id, model, mcp, subagents)
      .await
      .map_err(NativeCreationError::MayHaveDispatched)
  }

  pub async fn resume_session_with_extensions(
    &self,
    id: &str,
    servers: &[McpServer],
    revision: u64,
    subagents: &ZCodeSubagentConfiguration,
  ) -> Result<CreatedSession, InteractionError> {
    let subagents = self.prepare_subagent_configuration(revision, subagents)?;
    if servers.is_empty() {
      self.resume_session_native(id, subagents).await
    } else {
      self
        .resume_session_with_mcp_native(
          id,
          mcp_replace::Configuration::for_activation(self, servers)?,
          subagents,
        )
        .await
    }
  }

  pub fn inspect_session_subagent_configuration(
    &self,
    target: &SessionTarget,
  ) -> Result<ZCodeSubagentConfigurationStatus, InteractionError> {
    self.require_session_subagent_configuration()?;
    let inner = &self.inner;
    let id = inner.check_target(target)?;
    let gate = inner.session_mutation_gate(id);
    let _lane = gate.mcp_apply.try_read().map_err(|_| session_changing())?;
    let generation = inner.recovery_generation(target)?.get();
    let sessions = inner.sessions.lock().unwrap();
    require_bound_generation(&sessions, id, generation)?;
    let activations = inner.subagent_configurations.lock().unwrap();
    if let Some(activation) = activations.get(id) {
      return activation.status(generation);
    }
    Ok(inherited_status(generation))
  }

  /// Update the snapshot read by an opted-in generation on its next native configuration request.
  pub fn publish_session_subagent_configuration(
    &self,
    target: &SessionTarget,
    revision: u64,
    configuration: &ZCodeSubagentConfiguration,
  ) -> Result<ZCodeSubagentConfigurationStatus, InteractionError> {
    self.require_session_subagent_configuration()?;
    let desired = Prepared::new(revision, configuration)?;
    let inner = &self.inner;
    let id = inner.check_target(target)?;
    let gate = inner.session_mutation_gate(id);
    let _lane = gate.mcp_apply.try_read().map_err(|_| session_changing())?;
    let generation = inner.recovery_generation(target)?.get();
    let sessions = inner.sessions.lock().unwrap();
    require_bound_generation(&sessions, id, generation)?;
    let mut activations = inner.subagent_configurations.lock().unwrap();
    let mut status = activations
      .get(id)
      .map_or_else(|| Ok(inherited_status(generation)), |entry| entry.status(generation))?;
    if revision < status.active_revision {
      return Err(revision_conflict());
    }
    if status.source.is_hosted() != desired.source.is_hosted() {
      if revision == status.active_revision && activations.contains_key(id) {
        return Err(revision_conflict());
      }
      status.requires_cold_activation = true;
      return Ok(status);
    }
    if let Some(entry) = activations.get_mut(id) {
      if revision == status.active_revision && entry.prepared.as_ref() != Some(&desired) {
        return Err(revision_conflict());
      }
      entry.prepared = Some(desired);
      return entry.status(generation);
    }
    if desired.tracked() {
      activations.insert(
        id.into(),
        Activation {
          marker: Arc::new(()),
          stage: Stage::Active,
          generation,
          prepared: Some(desired),
          dispatched: false,
          preferences_written: false,
          delivered_revision: None,
        },
      );
    }
    status.active_revision = revision;
    Ok(status)
  }

  fn prepare_subagent_configuration(
    &self,
    revision: u64,
    configuration: &ZCodeSubagentConfiguration,
  ) -> Result<Option<Prepared>, InteractionError> {
    let prepared = Prepared::new(revision, configuration)?;
    if prepared.source.is_hosted() {
      self.require_session_subagent_configuration()?;
    } else if !prepared.tracked() || !self.inner.verified_cli_is_live() {
      // Saved inheritance uses ordinary native activation on compatible older
      // servers. Only a verified pinned server can track the saved revision.
      return Ok(None);
    }
    Ok(Some(prepared))
  }
}

impl Inner {
  pub(super) fn begin_subagent_configuration<'a>(
    &'a self,
    id: &'a str,
    generation: u64,
    prepared: Option<Prepared>,
  ) -> Result<Option<PendingActivation<'a>>, InteractionError> {
    let mut activations = self.subagent_configurations.lock().unwrap();
    if let Some(existing) = activations.get(id) {
      return Err(if existing.stage == Stage::Active {
        configuration_conflict()
      } else {
        unconfirmed()
      });
    }
    let Some(prepared) = prepared else { return Ok(None) };
    let marker = Arc::new(());
    activations.insert(
      id.into(),
      Activation {
        marker: marker.clone(),
        stage: Stage::Pending,
        generation,
        prepared: Some(prepared),
        dispatched: false,
        preferences_written: false,
        delivered_revision: None,
      },
    );
    Ok(Some(PendingActivation {
      inner: self,
      id,
      marker,
      committed: false,
    }))
  }

  pub(super) fn active_subagent_configuration(
    &self,
    id: &str,
    generation: u64,
  ) -> Result<Option<Prepared>, InteractionError> {
    let activations = self.subagent_configurations.lock().unwrap();
    let Some(entry) = activations.get(id) else {
      return Ok(None);
    };
    entry.status(generation)?;
    Ok(entry.prepared.clone())
  }

  pub(super) fn verify_subagent_configuration(
    &self,
    id: &str,
    generation: Option<u64>,
    desired: Option<&Prepared>,
  ) -> Result<(), InteractionError> {
    let existing = match generation {
      Some(generation) => self.active_subagent_configuration(id, generation)?,
      None if desired.is_none() => return self.require_confirmed_subagent_configuration(id),
      None => return Err(unconfirmed()),
    };
    if existing.as_ref() != desired {
      return Err(configuration_conflict());
    }
    Ok(())
  }

  pub(super) fn require_confirmed_subagent_configuration(&self, id: &str) -> Result<(), InteractionError> {
    if self
      .subagent_configurations
      .lock()
      .unwrap()
      .get(id)
      .is_some_and(|entry| entry.stage != Stage::Active)
    {
      return Err(unconfirmed());
    }
    Ok(())
  }

  pub(super) fn retire_subagent_configuration(&self, id: &str) {
    let mut activations = self.subagent_configurations.lock().unwrap();
    if activations.get(id).is_some_and(|entry| entry.stage == Stage::Active) {
      activations.remove(id);
    }
  }

  pub(super) fn observe_subagent_configuration_lifecycle(&self, params: &Value) {
    let Some(id) = params["sessionId"].as_str() else { return };
    let Some(generation) = params["generation"].as_u64() else {
      return;
    };
    let state = params["state"].as_str();
    let marker = {
      let mut activations = self.subagent_configurations.lock().unwrap();
      let Some(entry) = activations.get_mut(id) else { return };
      if generation < entry.generation
        || !(matches!(state, Some("stopping" | "unloaded" | "faulted"))
          || generation > entry.generation && matches!(state, Some("starting" | "ready")))
      {
        return;
      }
      entry.stage = Stage::Uncertain;
      entry.prepared = None;
      entry.marker.clone()
    };
    self.clear_session_subscription(id);
    if state == Some("unloaded") {
      let mut activations = self.subagent_configurations.lock().unwrap();
      if activations
        .get(id)
        .is_some_and(|entry| Arc::ptr_eq(&entry.marker, &marker))
      {
        activations.remove(id);
      }
    }
  }

  pub(super) async fn receive_subagent_configuration_callback(
    &self,
    id: &Value,
    method: &str,
    params: &Value,
  ) -> Result<(), InteractionError> {
    let Some((session, reply)) = self.subagent_configuration_reply(id, method, params) else {
      return self.transport.send(decline_callback(id, method)?, false).await;
    };
    self.transport.send(reply.frame, false).await?;
    let mut activations = self.subagent_configurations.lock().unwrap();
    if let Some(entry) = activations
      .get_mut(&session)
      .filter(|entry| Arc::ptr_eq(&entry.marker, &reply.marker))
    {
      match reply.kind {
        CallbackKind::Preferences => entry.preferences_written = true,
        CallbackKind::Snapshot(revision) => entry.delivered_revision = Some(revision),
      }
    }
    Ok(())
  }

  fn subagent_configuration_reply(&self, id: &Value, method: &str, params: &Value) -> Option<(String, CallbackReply)> {
    if !self.verified_cli_is_live() {
      return None;
    }
    let (session, workspace) = match method {
      RUNTIME_PREFERENCES => {
        let request: RuntimePreferencesRequest = serde_json::from_value(params.clone()).ok()?;
        if request.scope != PreferencesScope::RuntimeMaterialization {
          return None;
        }
        // The optional directory-source lineage is a separate preference input.
        // It never authorizes reading another native session's profile snapshot.
        (request.session_id, request.workspace?)
      }
      READ_RUNTIME_CONFIG => {
        let request: ReadRuntimeConfigRequest = serde_json::from_value(params.clone()).ok()?;
        (request.session_id, request.workspace?)
      }
      _ => return None,
    };
    if validate_id(&session).is_err() || !self.exact_subagent_workspace(&workspace) {
      return None;
    }
    let activations = self.subagent_configurations.lock().unwrap();
    let entry = activations.get(&session)?;
    let prepared = entry.prepared.as_ref()?;
    let (frame, kind) = if method == RUNTIME_PREFERENCES && entry.stage == Stage::Pending && entry.dispatched {
      let frame = if prepared.source.is_hosted() {
        json!({"id": id, "result": {"nativeSearchEnhancementsEnabled": true, "subagentRuntimeConfigEnabled": true}})
      } else {
        decline_callback(id, method).ok()?
      };
      (frame, CallbackKind::Preferences)
    } else if method == READ_RUNTIME_CONFIG && entry.preferences_written && entry.stage != Stage::Uncertain {
      let snapshot = prepared.snapshot.as_deref()?;
      (
        json!({"id": id, "result": snapshot}),
        CallbackKind::Snapshot(prepared.revision),
      )
    } else {
      return None;
    };
    Some((
      session,
      CallbackReply {
        marker: entry.marker.clone(),
        frame,
        kind,
      },
    ))
  }

  fn exact_subagent_workspace(&self, workspace: &LocalWorkspace) -> bool {
    workspace.remote_session_id.is_none()
      && self.exact_local_workspace_path(&workspace.workspace_key)
      && self.exact_local_workspace_path(&workspace.workspace_path)
      && workspace
        .workspace_identity
        .as_deref()
        .is_none_or(|identity| self.exact_local_workspace_path(identity))
  }

  fn exact_local_workspace_path(&self, path: &str) -> bool {
    path.len() <= 4096 && same_absolute_path(&self.directory, Path::new(path))
  }
}

impl Activation {
  fn status(&self, generation: u64) -> Result<ZCodeSubagentConfigurationStatus, InteractionError> {
    let prepared = self
      .prepared
      .as_ref()
      .filter(|_| self.stage == Stage::Active && self.generation == generation)
      .ok_or_else(unconfirmed)?;
    Ok(ZCodeSubagentConfigurationStatus {
      generation,
      source: prepared.source,
      active_revision: prepared.revision,
      delivered_revision: self.delivered_revision,
      requires_cold_activation: false,
    })
  }
}

fn inherited_status(generation: u64) -> ZCodeSubagentConfigurationStatus {
  ZCodeSubagentConfigurationStatus {
    generation,
    source: ZCodeSubagentSource::Inherit,
    active_revision: 0,
    delivered_revision: None,
    requires_cold_activation: false,
  }
}

fn require_bound_generation(
  sessions: &BTreeMap<String, Subscription>,
  id: &str,
  generation: u64,
) -> Result<(), InteractionError> {
  if matches!(sessions.get(id), Some(Subscription::Bound(Some(current), _)) if current.get() == generation) {
    Ok(())
  } else {
    Err(InteractionError::new(
      ErrorKind::StaleTarget,
      "The selected ZCode session generation changed",
    ))
  }
}

fn unconfirmed() -> InteractionError {
  InteractionError::uncertain("ZCode did not confirm the subagent configuration for this session generation")
}

fn configuration_conflict() -> InteractionError {
  InteractionError::new(
    ErrorKind::Conflict,
    "The selected ZCode session must be activated with its saved subagent configuration",
  )
}

fn revision_conflict() -> InteractionError {
  InteractionError::new(
    ErrorKind::Conflict,
    "The active ZCode subagent configuration revision changed",
  )
}

fn session_changing() -> InteractionError {
  InteractionError::new(
    ErrorKind::Conflict,
    "The selected ZCode session is processing another mutation",
  )
}
