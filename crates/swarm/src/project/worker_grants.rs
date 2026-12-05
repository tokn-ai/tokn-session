use std::{
  collections::{BTreeMap, BTreeSet},
  fs::File,
  path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow, ensure};
use clap::Args;
use serde::{Deserialize, Serialize};
use tokn_session_storage::{acquire_private_lock, read_private_json, update_private_json};
use uuid::Uuid;

use crate::board::validate_slug;
use crate::worktree::{self, WorktreeTarget};
use crate::{print_json, print_line, target_text};

use super::local_job::{DispatchGrant, LocalJobs, assigned_task, repository};
use super::transport::Client;
use super::{Credential, SharedJob};

const VERSION: u32 = 1;
const MAX_GRANTS: usize = 32;
const MAX_GRANT_BYTES: u64 = 256 * 1024;

#[derive(Args)]
pub(super) struct GrantArgs {
  /// Task assigned to this profile.
  #[arg(long)]
  task: String,
  #[arg(long, value_parser = ["pi", "opencode", "grok", "codex", "zcode", "qoder", "dsh"])]
  source: String,
  #[arg(long)]
  cwd: PathBuf,
  #[arg(long)]
  base: String,
  /// Named GitHub remote to bind to the worker.
  #[arg(long)]
  remote: Option<String>,
}

#[derive(Serialize)]
pub(super) struct WorkerGrantView {
  pub(super) task: String,
  pub(super) job_id: Uuid,
  pub(super) provider: String,
  pub(super) repository: Option<String>,
  pub(super) branch: Option<String>,
  pub(super) head: String,
  pub(super) base_ref: String,
  pub(super) base_head: String,
  pub(super) board_revision: u64,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Grant {
  task: String,
  job_id: Uuid,
  source: String,
  board_revision: u64,
  target: WorktreeTarget,
  remote: Option<String>,
  repository: Option<String>,
  #[serde(default)]
  revoked: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Grants {
  version: u32,
  project: Uuid,
  member: Uuid,
  grants: BTreeMap<Uuid, Grant>,
}

#[derive(Serialize)]
struct PrivatePreview<'a> {
  grant: WorkerGrantView,
  target: &'a WorktreeTarget,
}

pub(super) async fn authorize(
  path: &Path,
  client: &Client,
  credential: &Credential,
  local: &LocalJobs<'_>,
  args: GrantArgs,
  json: bool,
) -> Result<()> {
  let _task = task_lock(path, &args.task)?;
  let snapshot = super::cli::snapshot(client, credential).await?;
  assigned_task(&snapshot, credential, &args.task)?;
  let target = worktree::inspect(&args.cwd, &args.base)?;
  let repo = repository(&target, args.remote.as_deref())?;
  let grant = Grant {
    task: args.task,
    job_id: Uuid::new_v4(),
    source: args.source,
    board_revision: snapshot.board_revision,
    target,
    remote: args.remote,
    repository: repo,
    revoked: false,
  };
  ensure!(
    local.profile_ids() == (credential.project_id, credential.member_id),
    "The worker runner belongs to a different project profile"
  );
  let mut reusable = BTreeSet::new();
  if let Some(state) = load(path)? {
    state.verify_profile(credential.project_id, credential.member_id)?;
    for prior in state
      .grants
      .values()
      .filter(|prior| prior.revoked && prior.shares_checkout(&grant))
    {
      if local
        .can_release_checkout(prior.job_id, &prior.task, &prior.target)
        .await
        .unwrap_or(false)
      {
        reusable.insert(prior.job_id);
      }
    }
  }
  let state: Grants = update_private_json(&grants_path(path), MAX_GRANT_BYTES, |previous: Option<Grants>| {
    let mut state = previous.unwrap_or_else(|| Grants::new(credential.project_id, credential.member_id));
    state
      .verify_profile(credential.project_id, credential.member_id)
      .map_err(|error| error.to_string())?;
    state.release_retired(&reusable);
    state.insert(grant.clone())?;
    Ok(state)
  })
  .map_err(anyhow::Error::msg)?;
  let grant = state
    .active(&grant.task)
    .context("The worker grant could not be saved")?;
  if json {
    print_json(&PrivatePreview {
      grant: grant.view(),
      target: &grant.target,
    })
  } else {
    print_line(format_args!(
      "Authorized task {} with {} as job {}",
      grant.task, grant.source, grant.job_id
    ))?;
    print_line(format_args!("{}", target_text(&grant.target)))
  }
}

pub(super) async fn dispatch(
  path: &Path,
  local: &LocalJobs<'_>,
  task: &str,
  start_observer: impl AsyncFnOnce(Uuid) -> Result<()>,
) -> Result<SharedJob> {
  let _task = task_lock(path, task)?;
  let state = load(path)?.context("This coordinator has no authorized workers")?;
  let (project, member) = local.profile_ids();
  state.verify_profile(project, member)?;
  let grant = state.active(task).context("This task has no active worker grant")?;
  let record_attempt = || mark_used(path, grant.job_id);
  local
    .dispatch_granted(grant.policy(&record_attempt), start_observer)
    .await
}

pub(super) fn list(path: &Path) -> Result<Vec<WorkerGrantView>> {
  let Some(state) = load(path)? else {
    return Ok(Vec::new());
  };
  Ok(
    state
      .grants
      .values()
      .filter(|grant| !grant.revoked)
      .map(Grant::view)
      .collect(),
  )
}

pub(super) fn revoke(path: &Path, task: &str) -> Result<()> {
  let _task = task_lock(path, task)?;
  update_private_json(&grants_path(path), MAX_GRANT_BYTES, |previous: Option<Grants>| {
    let mut state = previous.ok_or("This coordinator has no authorized workers")?;
    state.validate().map_err(|error| error.to_string())?;
    let grant = state.active(task).ok_or("This task has no active worker grant")?;
    let id = grant.job_id;
    let attempted: Option<Uuid> = read_private_json(&used_path(path, id), MAX_GRANT_BYTES)?;
    if let Some(attempted) = attempted {
      if attempted != id {
        return Err("The worker attempt marker belongs to a different grant".into());
      }
      state
        .grants
        .get_mut(&id)
        .expect("active grant was read from the map")
        .revoked = true;
    } else {
      state.grants.remove(&id);
    }
    Ok(state)
  })
  .map_err(anyhow::Error::msg)?;
  Ok(())
}

impl Grants {
  fn new(project: Uuid, member: Uuid) -> Self {
    Self {
      version: VERSION,
      project,
      member,
      grants: BTreeMap::new(),
    }
  }

  fn validate(&self) -> Result<()> {
    ensure!(
      self.version == VERSION && !self.project.is_nil() && !self.member.is_nil(),
      "Invalid private worker grant state"
    );
    Ok(())
  }

  fn verify_profile(&self, project: Uuid, member: Uuid) -> Result<()> {
    self.validate()?;
    ensure!(
      self.project == project && self.member == member,
      "Worker grants belong to a different project profile"
    );
    Ok(())
  }

  fn active(&self, task: &str) -> Option<&Grant> {
    self.grants.values().find(|grant| !grant.revoked && grant.task == task)
  }

  fn release_retired(&mut self, confirmed: &BTreeSet<Uuid>) {
    self
      .grants
      .retain(|id, grant| !grant.revoked || !confirmed.contains(id));
  }

  fn insert(&mut self, grant: Grant) -> Result<(), String> {
    if let Some(existing) = self.active(&grant.task) {
      if existing.same_intent(&grant) {
        return Ok(());
      }
      return Err("This task already has an authorization. Revoke it before changing the worker target".into());
    }
    if self.grants.values().any(|other| other.shares_checkout(&grant)) {
      return Err("This checkout or repository branch is reserved by a worker grant".into());
    }
    if self.grants.len() >= MAX_GRANTS {
      return Err("This coordinator reached its worker grant limit".into());
    }
    self.grants.insert(grant.job_id, grant);
    Ok(())
  }
}

impl Grant {
  fn view(&self) -> WorkerGrantView {
    WorkerGrantView {
      task: self.task.clone(),
      job_id: self.job_id,
      provider: self.source.clone(),
      repository: self.repository.clone(),
      branch: self.target.branch.clone(),
      head: self.target.head.clone(),
      base_ref: self.target.base_ref.clone(),
      base_head: self.target.base_head.clone(),
      board_revision: self.board_revision,
    }
  }

  fn policy<'a>(&'a self, record_attempt: &'a (dyn Fn() -> Result<()> + Sync)) -> DispatchGrant<'a> {
    DispatchGrant {
      task: &self.task,
      source: &self.source,
      id: self.job_id,
      revision: self.board_revision,
      target: &self.target,
      remote: self.remote.as_deref(),
      repository: self.repository.as_deref(),
      record_attempt,
    }
  }

  fn same_intent(&self, other: &Grant) -> bool {
    self.board_revision == other.board_revision
      && self.target == other.target
      && self.source == other.source
      && self.remote == other.remote
      && self.repository == other.repository
  }

  fn shares_checkout(&self, other: &Grant) -> bool {
    self.target.worktree == other.target.worktree
      || (self.target.branch.is_some()
        && self.target.branch == other.target.branch
        && (self.target.git_common_dir == other.target.git_common_dir
          || self
            .repository
            .as_ref()
            .zip(other.repository.as_ref())
            .is_some_and(|(left, right)| left.eq_ignore_ascii_case(right))))
  }
}

fn load(path: &Path) -> Result<Option<Grants>> {
  let state: Option<Grants> = read_private_json(&grants_path(path), MAX_GRANT_BYTES)
    .map_err(|_| anyhow!("The private worker grants could not be read"))?;
  if let Some(state) = &state {
    state.validate()?;
  }
  Ok(state)
}

struct TaskLock(File);

impl Drop for TaskLock {
  fn drop(&mut self) {
    let _ = self.0.unlock();
  }
}

fn task_lock(path: &Path, task: &str) -> Result<TaskLock> {
  validate_slug(task)?;
  acquire_private_lock(&path.with_file_name(format!("worker-grant-{task}.lock")))
    .map(TaskLock)
    .map_err(|_| anyhow!("The worker grant is busy or unavailable"))
}

fn mark_used(path: &Path, id: Uuid) -> Result<()> {
  // A per-grant marker lets unrelated authorized checkouts launch concurrently.
  update_private_json(&used_path(path, id), MAX_GRANT_BYTES, |previous: Option<Uuid>| {
    if previous.is_some_and(|previous| previous != id) {
      return Err("The worker attempt marker belongs to a different grant".into());
    }
    Ok(id)
  })
  .map_err(|_| anyhow!("The private worker attempt could not be recorded"))?;
  Ok(())
}

fn used_path(path: &Path, id: Uuid) -> PathBuf {
  path.with_file_name(format!("worker-grant-{id}.used.json"))
}

fn grants_path(conversation: &Path) -> PathBuf {
  conversation.with_file_name("worker-grants.json")
}

#[cfg(test)]
mod tests {
  use super::*;

  fn grant(task: &str, checkout: &str, branch: &str) -> Grant {
    Grant {
      task: task.into(),
      source: "grok".into(),
      job_id: Uuid::new_v4(),
      board_revision: 1,
      target: WorktreeTarget {
        worktree: PathBuf::from(checkout),
        git_common_dir: PathBuf::from("/fixture/checkout.git"),
        branch: Some(branch.into()),
        head: "a".repeat(40),
        base_ref: "refs/remotes/origin/dev".into(),
        base_head: "b".repeat(40),
        dirty: false,
      },
      remote: Some("origin".into()),
      repository: Some("example/repo".into()),
      revoked: false,
    }
  }

  #[test]
  fn exact_reauthorization_preserves_job_and_parallel_checkouts_stay_disjoint() -> Result<()> {
    let mut state = Grants::new(Uuid::new_v4(), Uuid::new_v4());
    let first = grant("first", "/fixture/one", "feature/one");
    let retry = grant("first", "/fixture/one", "feature/one");
    state.insert(first.clone()).map_err(anyhow::Error::msg)?;
    state.insert(retry).map_err(anyhow::Error::msg)?;
    assert_eq!(state.active("first").unwrap().job_id, first.job_id);
    assert!(state.insert(grant("next", "/fixture/one", "feature/other")).is_err());
    let mut same_branch = grant("next", "/fixture/another-clone", "feature/one");
    same_branch.target.git_common_dir = PathBuf::from("/fixture/another.git");
    same_branch.repository = Some("Example/Repo".into());
    assert!(state.insert(same_branch).is_err());
    state
      .insert(grant("next", "/fixture/two", "feature/two"))
      .map_err(anyhow::Error::msg)?;
    let mut drifted = first;
    drifted.target.base_head = "c".repeat(40);
    assert!(state.insert(drifted).is_err());
    Ok(())
  }

  #[test]
  fn model_listing_omits_paths_and_revoked_attempt_preserves_reservation() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let conversation = directory.path().join("conversation.json");
    let original = "private conversation fixture";
    update_private_json(&conversation, MAX_GRANT_BYTES, |_: Option<String>| {
      Ok(original.to_owned())
    })
    .map_err(anyhow::Error::msg)?;
    let first = grant("first", "/fixture/private-worktree", "feature/one");
    let second = grant("second", "/fixture/second-target", "feature/two");
    update_private_json(&grants_path(&conversation), MAX_GRANT_BYTES, |_: Option<Grants>| {
      let mut state = Grants::new(Uuid::new_v4(), Uuid::new_v4());
      state.insert(first.clone())?;
      state.insert(second.clone())?;
      Ok(state)
    })
    .map_err(anyhow::Error::msg)?;
    let visible = serde_json::to_string(&list(&conversation)?)?;
    assert!(!visible.contains("/fixture/") && !visible.contains("git_common_dir"));
    mark_used(&conversation, first.job_id)?;
    revoke(&conversation, "first")?;
    revoke(&conversation, "second")?;
    assert!(list(&conversation)?.is_empty());
    let mut state = load(&conversation)?.unwrap();
    assert!(state.grants.contains_key(&first.job_id));
    assert!(!state.grants.contains_key(&second.job_id));
    let same_checkout = grant("reassigned", "/fixture/private-worktree", "feature/one");
    state.release_retired(&BTreeSet::new());
    assert!(state.insert(same_checkout.clone()).is_err());
    state.release_retired(&BTreeSet::from([first.job_id]));
    state.insert(same_checkout.clone()).map_err(anyhow::Error::msg)?;
    assert_eq!(state.active("reassigned").unwrap().job_id, same_checkout.job_id);
    state
      .insert(grant("other", "/fixture/second-target", "feature/two"))
      .map_err(anyhow::Error::msg)?;
    let binding: Option<String> = read_private_json(&conversation, MAX_GRANT_BYTES).map_err(anyhow::Error::msg)?;
    assert_eq!(binding.as_deref(), Some(original));
    Ok(())
  }
}
