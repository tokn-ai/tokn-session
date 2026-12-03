use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokn_session_storage::{acquire_private_lock, read_private_json, update_private_json};
use uuid::Uuid;

use crate::worktree::{WorktreeTarget, provision};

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
  let path = records
    .join(credential.project_id.to_string())
    .join(credential.member_id.to_string())
    .join(format!("{}.json", confirmation.request_id));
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
    let request_id = self.confirmation.request_id;
    self.target.release(request_id)?;
    Ok(Receipt {
      task: self.selection.task.clone(),
      request_id,
      remote: self.target.remote.clone(),
      target: prepared,
    })
  }
}
