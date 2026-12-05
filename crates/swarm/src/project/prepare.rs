use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokn_session_storage::{acquire_private_lock, read_private_json, update_private_json};
use uuid::Uuid;

use crate::board::validate_slug;
use crate::worktree::{self, Registration, WorktreeTarget, provision};

use super::cli::snapshot;
use super::local_job::assigned_task;
use super::transport::Client;
use super::{Credential, SharedTarget};

#[cfg(test)]
mod tests;

const MAX_PREPARATION_BYTES: u64 = 64 * 1024;

#[derive(Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Selection {
  pub(super) task: String,
  pub(super) source: PathBuf,
  pub(super) destination: PathBuf,
  pub(super) base: String,
  pub(super) branch: String,
  pub(super) remote: Option<String>,
}

#[derive(Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Confirmation {
  pub(super) board_revision: u64,
  pub(super) request_id: Uuid,
  pub(super) target_fingerprint: String,
}

#[derive(Serialize)]
pub(super) struct Preview {
  pub(super) task: String,
  pub(super) assignee: String,
  pub(super) board_revision: u64,
  pub(super) request_id: Uuid,
  pub(super) target_fingerprint: String,
  pub(super) target: provision::Target,
}

#[derive(Serialize)]
pub(super) struct Receipt {
  pub(super) task: String,
  pub(super) request_id: Uuid,
  pub(super) remote: Option<String>,
  pub(super) target: WorktreeTarget,
  #[serde(skip)]
  pub(super) repository: Option<String>,
}

impl Receipt {
  pub(super) fn shared_target(&self) -> SharedTarget {
    SharedTarget {
      repository: self.repository.clone(),
      branch: self.target.branch.clone(),
      head: self.target.head.clone(),
      base_ref: self.target.base_ref.clone(),
      base_head: self.target.base_head.clone(),
      dirty: self.target.dirty,
    }
  }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Preparation {
  selection: Selection,
  confirmation: Confirmation,
  target: provision::Target,
  prepared: Option<WorktreeTarget>,
}

impl Selection {
  fn absolute(mut self) -> Result<Self> {
    self.source = std::path::absolute(self.source)?;
    self.destination = std::path::absolute(self.destination)?;
    Ok(self)
  }

  fn inspect(&self) -> Result<provision::Target> {
    let target = provision::preview(
      &self.source,
      &self.destination,
      &self.base,
      &self.branch,
      self.remote.as_deref(),
    )?;
    SharedTarget {
      repository: target.repository.clone(),
      branch: Some(target.branch.clone()),
      head: target.base_head.clone(),
      base_ref: target.base_ref.clone(),
      base_head: target.base_head.clone(),
      dirty: false,
    }
    .validate()
    .context("The planned branch or base cannot be used by project dispatch")?;
    Ok(target)
  }

  fn fingerprint(
    &self,
    credential: &Credential,
    board_revision: u64,
    request_id: Uuid,
    target: &provision::Target,
  ) -> Result<String> {
    let mut hasher = blake3::Hasher::new_derive_key("tokn swarm worktree preparation preview v1");
    hasher.update(&serde_json::to_vec(&(
      credential.project_id,
      credential.member_id,
      board_revision,
      request_id,
      self,
      target,
    ))?);
    Ok(hasher.finalize().to_hex().to_string())
  }
}

pub(super) async fn preview(client: &Client, credential: &Credential, selection: Selection) -> Result<Preview> {
  let selection = selection.absolute()?;
  let project = snapshot(client, credential).await?;
  let task = assigned_task(&project, credential, &selection.task)?;
  let target = selection.inspect()?;
  let request_id = Uuid::new_v4();
  let target_fingerprint = selection.fingerprint(credential, project.board_revision, request_id, &target)?;
  Ok(Preview {
    task: task.id.clone(),
    assignee: task.assignee.clone(),
    board_revision: project.board_revision,
    request_id,
    target_fingerprint,
    target,
  })
}

pub(super) fn publication_id(credential: &Credential, request_id: Uuid) -> Uuid {
  let mut key = blake3::Hasher::new_derive_key("tokn swarm public worktree preparation alias v1");
  key.update(credential.digest().as_bytes());
  key.update(request_id.as_bytes());
  let mut id = [0; 16];
  id.copy_from_slice(&key.finalize().as_bytes()[..16]);
  uuid::Builder::from_custom_bytes(id).into_uuid()
}

pub(super) fn verified_target(
  state_root: &Path,
  credential: &Credential,
  task: &str,
  request_id: Uuid,
) -> Result<Receipt> {
  validate_slug(task).context("Invalid task ID")?;
  ensure!(!request_id.is_nil(), "A worktree preparation request ID cannot be nil");
  let path = preparation_path(state_root, credential, request_id);
  let saved: Option<Preparation> = read_private_json(&path, MAX_PREPARATION_BYTES).map_err(anyhow::Error::msg)?;
  let saved = saved
    .filter(|saved| saved.selection.task == task && saved.confirmation.request_id == request_id)
    .context("No finalized worktree preparation matches this task and request ID for this profile")?;
  let prepared = saved
    .prepared
    .as_ref()
    .context("Confirm the private worktree preparation before using its receipt")?;
  let plan = &saved.target;
  ensure!(
    saved.confirmation.board_revision > 0
      && saved
        .selection
        .fingerprint(credential, saved.confirmation.board_revision, request_id, plan)?
        == saved.confirmation.target_fingerprint
      && prepared.worktree == plan.destination
      && prepared.git_common_dir == plan.git_common_dir
      && prepared.branch.as_deref() == Some(plan.branch.as_str())
      && prepared.head == plan.base_head
      && prepared.base_ref == plan.base_ref
      && prepared.base_head == plan.base_head
      && !prepared.dirty,
    "The finalized worktree receipt does not match its saved preview"
  );
  let current =
    worktree::inspect(&prepared.worktree, &prepared.base_ref).context("Could not verify the prepared Git worktree")?;
  ensure!(
    current == *prepared,
    "The prepared worktree no longer matches its saved clean Git checkout"
  );
  ensure!(
    matches!(
      worktree::registration(&current)?,
      Registration::Linked | Registration::Locked
    ),
    "The prepared checkout must still be a linked Git worktree"
  );
  plan.verify_remote(&current.worktree)?;
  Ok(saved.binding(current))
}

fn preparation_path(state_root: &Path, credential: &Credential, request_id: Uuid) -> PathBuf {
  preparation_directory(state_root, credential).join(format!("{request_id}.json"))
}

fn preparation_directory(state_root: &Path, credential: &Credential) -> PathBuf {
  state_root
    .join("worktree-preparations")
    .join(credential.project_id.to_string())
    .join(credential.member_id.to_string())
}

pub(super) fn receipt_for_publication(
  state_root: &Path,
  credential: &Credential,
  task: &str,
  id: Uuid,
) -> Result<Receipt> {
  for entry in std::fs::read_dir(preparation_directory(state_root, credential))? {
    let entry = entry?;
    let name = entry.file_name();
    let request = name
      .to_str()
      .and_then(|name| name.strip_suffix(".json"))
      .and_then(|name| Uuid::parse_str(name).ok());
    if let Some(request) = request.filter(|request| publication_id(credential, *request) == id) {
      return verified_target(state_root, credential, task, request);
    }
  }
  anyhow::bail!("The selected worktree publication has no private preparation on this runner")
}

pub(super) async fn confirm(
  client: &Client,
  credential: &Credential,
  state_root: &Path,
  selection: Selection,
  confirmation: Confirmation,
) -> Result<Receipt> {
  ensure!(
    !confirmation.request_id.is_nil()
      && confirmation.board_revision > 0
      && blake3::Hash::from_hex(&confirmation.target_fingerprint).is_ok(),
    "Use the request ID, board revision, and target fingerprint from a worktree preview"
  );
  let selection = selection.absolute()?;
  let records = state_root.join("worktree-preparations");
  let path = preparation_path(state_root, credential, confirmation.request_id);
  // Serialize confirmations using this runner state across all profiles.
  // The private Git marker settles an interruption after Git created the checkout.
  let _operation = acquire_private_lock(&records.join("prepare.lock")).map_err(anyhow::Error::msg)?;
  let existing: Option<Preparation> = read_private_json(&path, MAX_PREPARATION_BYTES).map_err(anyhow::Error::msg)?;
  if let Some(existing) = &existing {
    ensure!(
      existing.selection == selection && existing.confirmation == confirmation,
      "This request ID is bound to a different worktree preparation"
    );
    if let Some(prepared) = &existing.prepared {
      return existing.receipt(prepared.clone());
    }
    if let Some(prepared) = existing.target.recover_locked(confirmation.request_id)? {
      return existing.finish(&path, prepared);
    }
  }

  let project = snapshot(client, credential).await?;
  assigned_task(&project, credential, &selection.task)?;
  ensure!(
    project.board_revision == confirmation.board_revision,
    "Project board changed since the worktree preview; preview it again"
  );
  let target = selection.inspect()?;
  ensure!(
    selection.fingerprint(credential, project.board_revision, confirmation.request_id, &target)?
      == confirmation.target_fingerprint,
    "Worktree target changed since preview; preview it again"
  );
  let preparation = if let Some(existing) = existing {
    ensure!(
      existing.target == target,
      "The saved worktree target no longer matches the preview"
    );
    existing
  } else {
    update_private_json(&path, MAX_PREPARATION_BYTES, |existing: Option<Preparation>| {
      if existing.is_some() {
        return Err("A worktree preparation already owns this request ID".into());
      }
      Ok(Preparation {
        selection,
        confirmation,
        target,
        prepared: None,
      })
    })
    .map_err(anyhow::Error::msg)?
  };

  let request_id = preparation.confirmation.request_id;
  preparation.target.create(request_id)?;
  let prepared = preparation
    .target
    .recover_locked(request_id)?
    .context("Git did not register the confirmed worktree; retry the same request")?;
  preparation.finish(&path, prepared)
}

impl Preparation {
  fn finish(&self, path: &Path, prepared: WorktreeTarget) -> Result<Receipt> {
    let preparation = update_private_json(path, MAX_PREPARATION_BYTES, |existing: Option<Self>| {
      let mut existing = existing.ok_or("The worktree preparation record is missing")?;
      if existing.confirmation != self.confirmation || existing.target != self.target || existing.prepared.is_some() {
        return Err("The saved worktree preparation changed during confirmation".into());
      }
      existing.prepared = Some(prepared);
      Ok(existing)
    })
    .map_err(anyhow::Error::msg)?;
    preparation.receipt(preparation.prepared.clone().context("Missing prepared worktree")?)
  }

  fn receipt(&self, prepared: WorktreeTarget) -> Result<Receipt> {
    self.target.release(self.confirmation.request_id)?;
    Ok(self.binding(prepared))
  }

  fn binding(&self, prepared: WorktreeTarget) -> Receipt {
    Receipt {
      task: self.selection.task.clone(),
      request_id: self.confirmation.request_id,
      remote: self.target.remote.clone(),
      target: prepared,
      repository: self.target.repository.clone(),
    }
  }
}
