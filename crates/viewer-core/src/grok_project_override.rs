//! Revision-fenced, host-owned definitions for Grok's project-native built-ins.
mod fs;

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokn_grok_protocol::subagents::{GrokBuiltinSubagent, GrokSubagent};
use tokn_interaction_core::{ErrorKind, InteractionError};
use uuid::Uuid;

use self::fs::{Marker, PrivateStore, Project};

#[cfg(test)]
mod tests;

const CLAIM_BYTES: u64 = 2048;
const FORMAT_VERSION: u8 = 1;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GrokProjectSubagentRequest {
  pub project_id: String,
  pub builtin: GrokBuiltinSubagent,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SetGrokProjectSubagentRequest {
  pub project_id: String,
  pub builtin: GrokBuiltinSubagent,
  pub expected_project_instance: String,
  pub expected_revision: u64,
  pub request_id: Uuid,
  #[serde(deserialize_with = "present_definition")]
  pub definition: Option<GrokSubagent>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CompareGrokProjectSubagentRequest {
  pub project_id: String,
  pub builtin: GrokBuiltinSubagent,
  #[serde(deserialize_with = "present_definition")]
  pub definition: Option<GrokSubagent>,
}

fn present_definition<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<GrokSubagent>, D::Error> {
  Option::deserialize(deserializer)
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GrokProjectSubagentState {
  Available,
  Active,
  Cleared,
  External,
  Detached,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct GrokProjectSubagentConfiguration {
  pub project_id: String,
  pub builtin: GrokBuiltinSubagent,
  pub project_instance: String,
  pub revision: u64,
  pub state: GrokProjectSubagentState,
  pub relative_path: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct GrokProjectSubagentConfigurationMatch {
  pub configuration: GrokProjectSubagentConfiguration,
  pub matches_current: bool,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Claim {
  version: u8,
  project_instance: String,
  owner: Uuid,
  marker_claimed: bool,
  revision_floor: u64,
  pending: Option<PendingRevision>,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct PendingRevision {
  revision: u64,
  request_id: Uuid,
  request_digest: [u8; 32],
}

impl PendingRevision {
  fn matches(&self, state: &GenerationState) -> bool {
    self.revision == state.revision
      && self.request_id == state.request_id
      && self.request_digest == state.request_digest
  }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct GenerationState {
  version: u8,
  revision: u64,
  request_id: Uuid,
  request_digest: [u8; 32],
  markdown_digest: Option<[u8; 32]>,
}

struct Generation {
  id: Uuid,
  state: GenerationState,
}

enum DiskGeneration {
  Absent,
  Changed,
  Present(Generation),
}

struct Observation {
  state: GrokProjectSubagentState,
  claim: Option<Claim>,
  generation: Option<Generation>,
}

impl Observation {
  fn revision(&self) -> u64 {
    self.generation.as_ref().map_or_else(
      || self.claim.as_ref().map_or(0, |claim| claim.revision_floor),
      |generation| generation.state.revision,
    )
  }

  fn pristine(&self) -> bool {
    self.state == GrokProjectSubagentState::Available && self.claim.as_ref().is_none_or(|claim| claim.pending.is_none())
  }
}

pub(crate) struct Override {
  project_id: String,
  builtin: GrokBuiltinSubagent,
  project: Project,
  instance: String,
  claim_path: PathBuf,
  lease_path: PathBuf,
}

impl Override {
  pub(crate) fn open(
    control_directory: &Path,
    project_id: String,
    folder: &Path,
    builtin: GrokBuiltinSubagent,
  ) -> Result<Self, InteractionError> {
    let project = Project::open(folder)?;
    let (device, inode) = project.identity();
    let instance = format!(
      "{:x}",
      sha256(&[
        b"tokn:grok-project-instance-v1",
        &device.to_le_bytes(),
        &inode.to_le_bytes(),
        project_id.as_bytes()
      ])
    );
    let base = format!("{instance}-{}", builtin.name());
    Ok(Self {
      project_id,
      builtin,
      project,
      instance,
      claim_path: control_directory.join(format!("{base}.json")),
      lease_path: control_directory.join(format!("{base}.operation.lock")),
    })
  }

  pub(crate) fn inspect(&self) -> Result<GrokProjectSubagentConfiguration, InteractionError> {
    let observed = self.observe()?;
    Ok(self.configuration(&observed))
  }

  pub(crate) fn compare(
    &self,
    definition: Option<&GrokSubagent>,
  ) -> Result<GrokProjectSubagentConfigurationMatch, InteractionError> {
    use GrokProjectSubagentState::*;
    let markdown = render(self.builtin, definition)?;
    let expected = markdown.as_deref().map(markdown_digest);
    let observed = self.observe()?;
    let matches_current = match (&observed.generation, observed.state) {
      (Some(generation), Active | Cleared) => expected == generation.state.markdown_digest,
      (None, Available) => expected.is_none(),
      _ => false,
    };
    Ok(GrokProjectSubagentConfigurationMatch {
      configuration: self.configuration(&observed),
      matches_current,
    })
  }

  pub(crate) fn set(
    &self,
    request: SetGrokProjectSubagentRequest,
  ) -> Result<GrokProjectSubagentConfiguration, InteractionError> {
    use GrokProjectSubagentState::*;
    if request.project_id != self.project_id || request.builtin != self.builtin || request.request_id.is_nil() {
      return Err(InteractionError::invalid(
        "Invalid Grok project override request identity",
      ));
    }
    if request.expected_project_instance != self.instance {
      return Err(conflict(
        "The registered project folder changed. Refresh the project override.",
      ));
    }
    let markdown = render(self.builtin, request.definition.as_ref())?;
    if markdown.is_none() && request.expected_revision == 0 {
      let observed = self.observe()?;
      if observed.pristine() {
        return Ok(self.configuration(&observed));
      }
    }
    let digest = request_digest(&request)?;
    let lease = tokn_session_storage::acquire_private_lock(&self.lease_path)
      .map_err(|_| conflict("The Grok project override is in use or its private claim is unavailable"))?;
    // Explicitly unlock even if a concurrent child inherits the file description.
    let _lease = ClaimLease(lease);
    let observed = self.observe()?;
    if matches!(observed.state, External | Detached) {
      return Err(conflict(
        "The Grok project override is externally managed or was detached",
      ));
    }
    if let Some(generation) = &observed.generation {
      if generation.state.request_id == request.request_id {
        if generation.state.request_digest != digest {
          return Err(conflict(
            "The request ID is already bound to another Grok project override change",
          ));
        }
        if let Some(claim) = &observed.claim {
          self.record_commit(claim, &generation.state)?;
        }
        return Ok(self.configuration(&observed));
      }
    }
    if observed.revision() != request.expected_revision {
      return Err(conflict(
        "The Grok project override revision changed. Refresh and retry.",
      ));
    }
    if observed.pristine() && markdown.is_none() {
      return Ok(self.configuration(&observed));
    }
    let revision = observed
      .revision()
      .checked_add(1)
      .ok_or_else(|| conflict("The Grok project override revision is exhausted"))?;
    let state = GenerationState {
      version: FORMAT_VERSION,
      revision,
      request_id: request.request_id,
      request_digest: digest,
      markdown_digest: markdown.as_deref().map(markdown_digest),
    };
    let bytes = serde_json::to_vec(&state)
      .map_err(|_| InteractionError::unavailable("Could not prepare the Grok project override"))?;
    let mut claim = match (&observed.claim, &observed.generation) {
      (Some(claim), Some(generation)) => self.record_commit(claim, &generation.state)?,
      (Some(claim), _) => claim.clone(),
      (None, _) => {
        let claim = Claim {
          version: FORMAT_VERSION,
          project_instance: self.instance.clone(),
          owner: Uuid::new_v4(),
          marker_claimed: false,
          revision_floor: 0,
          pending: None,
        };
        self.save_claim(None, &claim)?;
        claim
      }
    };
    let intended = PendingRevision {
      revision,
      request_id: request.request_id,
      request_digest: digest,
    };
    if claim.pending.as_ref().is_some_and(|pending| pending != &intended) {
      return Err(conflict(
        "Retry the previously prepared Grok project override request before editing it",
      ));
    }
    let store = if claim.marker_claimed {
      self
        .project
        .open_private(claim.owner)?
        .ok_or_else(|| conflict("The private Grok project override was detached"))?
    } else {
      self.project.recover_private(claim.owner)?
    };
    let expected = observed.generation.as_ref().map(|generation| generation.id);
    let published = store.publish(expected, &bytes, markdown.as_deref(), || {
      self.project.verify_current()?;
      match self.project.inspect(self.builtin)? {
        Marker::Candidate(owner) if owner == claim.owner => {}
        Marker::Absent if !claim.marker_claimed => self.project.install_marker(self.builtin, claim.owner)?,
        _ => return Err(conflict("The Grok project override marker changed during the update")),
      }
      let prepared = Claim {
        marker_claimed: true,
        pending: Some(intended),
        ..claim.clone()
      };
      if prepared != claim {
        self.save_claim(Some(&claim), &prepared).map_err(|_| {
          InteractionError::uncertain("Could not record the prepared Grok override. Inspect before retrying.")
        })?;
        claim = prepared;
      }
      self.project.verify_current()?;
      if !matches!(self.project.inspect(self.builtin)?, Marker::Candidate(owner) if owner == claim.owner) {
        return Err(conflict("The Grok project override marker changed during the update"));
      }
      Ok(())
    })?;
    let uncertain =
      || InteractionError::uncertain("The Grok project override may have changed. Inspect its current revision.");
    self.record_commit(&claim, &state).map_err(|_| uncertain())?;
    let recorded = self.observe().map_err(|_| uncertain())?;
    if !matches!(recorded.state, Active | Cleared)
      || !recorded
        .generation
        .as_ref()
        .is_some_and(|generation| generation.id == published)
    {
      return Err(uncertain());
    }
    Ok(self.configuration(&recorded))
  }

  fn observe(&self) -> Result<Observation, InteractionError> {
    for _ in 0..2 {
      let claim = self.read_claim()?;
      let marker = self.project.inspect(self.builtin)?;
      let observed = self.observe_claim(claim, marker)?;
      if observed.claim == self.read_claim()? && marker == self.project.inspect(self.builtin)? {
        return Ok(observed);
      }
    }
    Err(conflict("The Grok project override changed while reading it"))
  }

  fn observe_claim(&self, claim: Option<Claim>, marker: Marker) -> Result<Observation, InteractionError> {
    use GrokProjectSubagentState::*;
    let Some(owner) = &claim else {
      let state = if matches!(marker, Marker::Absent) {
        Available
      } else {
        External
      };
      return Ok(Observation {
        state,
        claim,
        generation: None,
      });
    };
    if owner.project_instance != self.instance {
      return Ok(Observation {
        state: Detached,
        claim,
        generation: None,
      });
    }
    if !owner.marker_claimed {
      let state = match marker {
        Marker::Absent => Available,
        Marker::Candidate(id) if id == owner.owner => Available,
        _ => External,
      };
      return Ok(Observation {
        state,
        claim,
        generation: None,
      });
    }
    let store = self.project.open_private(owner.owner)?;
    let generation = match store.as_ref().map(read_generation).transpose()? {
      Some(DiskGeneration::Present(generation))
        if generation.state.revision == owner.revision_floor
          || owner
            .pending
            .as_ref()
            .is_some_and(|pending| pending.matches(&generation.state)) =>
      {
        Some(generation)
      }
      Some(DiskGeneration::Absent)
        if owner.revision_floor == 0
          && owner.pending.is_some()
          && matches!(marker, Marker::Candidate(id) if id == owner.owner) =>
      {
        return Ok(Observation {
          state: Available,
          claim,
          generation: None,
        });
      }
      _ => None,
    };
    let state = match (&generation, marker) {
      (Some(generation), Marker::Candidate(id)) if id == owner.owner && generation.state.markdown_digest.is_some() => {
        Active
      }
      (Some(_), Marker::Candidate(id)) if id == owner.owner => Cleared,
      _ => Detached,
    };
    Ok(Observation {
      state,
      claim,
      generation,
    })
  }

  fn configuration(&self, observed: &Observation) -> GrokProjectSubagentConfiguration {
    GrokProjectSubagentConfiguration {
      project_id: self.project_id.clone(),
      builtin: self.builtin,
      project_instance: self.instance.clone(),
      revision: observed.revision(),
      state: observed.state,
      relative_path: fs::marker_path(self.builtin).to_string_lossy().into_owned(),
    }
  }

  fn read_claim(&self) -> Result<Option<Claim>, InteractionError> {
    let claim = tokn_session_storage::read_private_json::<Claim>(&self.claim_path, CLAIM_BYTES)
      .map_err(|_| InteractionError::unavailable("Could not verify the private Grok project override claim"))?;
    if let Some(claim) = &claim {
      if claim.version != FORMAT_VERSION
        || claim.owner.is_nil()
        || (!claim.marker_claimed && (claim.revision_floor != 0 || claim.pending.is_some()))
        || claim.pending.as_ref().is_some_and(|pending| {
          pending.request_id.is_nil() || Some(pending.revision) != claim.revision_floor.checked_add(1)
        })
      {
        return Err(InteractionError::unavailable(
          "Invalid private Grok project override claim",
        ));
      }
    }
    Ok(claim)
  }

  fn save_claim(&self, expected: Option<&Claim>, claim: &Claim) -> Result<(), InteractionError> {
    tokn_session_storage::update_private_json(&self.claim_path, CLAIM_BYTES, |current: Option<Claim>| {
      if current.as_ref() != expected {
        return Err("The private Grok project override claim changed".into());
      }
      Ok(claim.clone())
    })
    .map_err(|_| InteractionError::unavailable("Could not save the private Grok project override claim"))?;
    Ok(())
  }

  fn record_commit(&self, claim: &Claim, state: &GenerationState) -> Result<Claim, InteractionError> {
    if claim.revision_floor == state.revision {
      return Ok(claim.clone());
    }
    if !claim.pending.as_ref().is_some_and(|pending| pending.matches(state)) {
      return Err(conflict("The prepared Grok project override changed"));
    }
    let committed = Claim {
      revision_floor: state.revision,
      pending: None,
      ..claim.clone()
    };
    self.save_claim(Some(claim), &committed)?;
    Ok(committed)
  }
}

struct ClaimLease(std::fs::File);

impl Drop for ClaimLease {
  fn drop(&mut self) {
    let _ = self.0.unlock();
  }
}

fn read_generation(store: &PrivateStore<'_>) -> Result<DiskGeneration, InteractionError> {
  let Some(current) = store.read_current()? else {
    return Ok(DiskGeneration::Absent);
  };
  let Ok(state) = serde_json::from_slice::<GenerationState>(&current.state) else {
    return Ok(DiskGeneration::Changed);
  };
  if state.version != FORMAT_VERSION
    || state.revision == 0
    || state.request_id.is_nil()
    || state.markdown_digest != current.markdown.as_deref().map(markdown_digest)
  {
    return Ok(DiskGeneration::Changed);
  }
  Ok(DiskGeneration::Present(Generation { id: current.id, state }))
}

fn render(
  builtin: GrokBuiltinSubagent,
  definition: Option<&GrokSubagent>,
) -> Result<Option<Vec<u8>>, InteractionError> {
  let Some(definition) = definition else {
    return Ok(None);
  };
  if definition.name() != builtin.name() {
    return Err(InteractionError::invalid(
      "The Grok definition name must match the selected built-in",
    ));
  }
  let artifact = definition
    .render()
    .map_err(|error| InteractionError::invalid(error.to_string()))?;
  Ok(Some(artifact.markdown().as_bytes().to_vec()))
}

fn request_digest(request: &SetGrokProjectSubagentRequest) -> Result<[u8; 32], InteractionError> {
  let encoded = serde_json::to_vec(request).map_err(|_| InteractionError::invalid("Invalid Grok project override"))?;
  Ok(sha256(&[b"tokn:grok-project-override-request-v1", &encoded]).into())
}

fn markdown_digest(markdown: &[u8]) -> [u8; 32] {
  sha256(&[b"tokn:grok-project-override-markdown-v1", markdown]).into()
}

fn sha256(parts: &[&[u8]]) -> sha2::digest::Output<Sha256> {
  let mut hasher = Sha256::new();
  for part in parts {
    hasher.update(part);
  }
  hasher.finalize()
}

fn conflict(message: &str) -> InteractionError {
  InteractionError::new(ErrorKind::Conflict, message)
}
