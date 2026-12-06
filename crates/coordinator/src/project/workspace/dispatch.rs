use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tokn_session_storage::{read_private_json, update_private_json};
use uuid::Uuid;

use crate::board::validate_slug;
use crate::managed::DispatchTargetChanged;
use crate::project::local_job::{
  DispatchArgs, DispatchProjectStatus, DispatchRejection, DispatchWorkerStatus, LocalJobReader, LocalJobs,
  NotLocalRunner, assigned_task,
};
use crate::project::transport::{ProjectHttpError, retryable_project_read};
use crate::project::{Command, Credential, ProjectSnapshot, Reply, cli::snapshot, prepare};
use crate::runs::{Run, Runs};

use super::{WorkspaceConnection, WorkspaceError, workspace_state_root};

const MAX_APPROVAL_BYTES: u64 = 32 * 1024;

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkspaceDispatchProvider {
  Pi,
  OpenCode,
  Grok,
  Codex,
  ZCode,
  Qoder,
  Dsh,
}

impl WorkspaceDispatchProvider {
  fn as_str(self) -> &'static str {
    match self {
      Self::Pi => "pi",
      Self::OpenCode => "opencode",
      Self::Grok => "grok",
      Self::Codex => "codex",
      Self::ZCode => "zcode",
      Self::Qoder => "qoder",
      Self::Dsh => "dsh",
    }
  }
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkspaceDispatchCheckout {
  Local {
    path: PathBuf,
    base: String,
    remote: Option<String>,
  },
  Prepared {
    revision: u64,
  },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceDispatchSelection {
  pub task: String,
  pub provider: WorkspaceDispatchProvider,
  pub board_revision: u64,
  pub checkout: WorkspaceDispatchCheckout,
}

/// Checkout facts from a read-only local preview. The launch proof stays native.
#[derive(Serialize)]
pub struct WorkspaceDispatchPreview {
  pub task: String,
  pub assignee: String,
  pub provider: WorkspaceDispatchProvider,
  pub board_revision: u64,
  pub request_id: Uuid,
  pub preparation_revision: Option<u64>,
  pub repository: Option<String>,
  pub checkout_path: String,
  pub branch: Option<String>,
  pub head: String,
  pub base_ref: String,
  pub base_head: String,
  pub dirty: bool,
}

/// The scoped status of one launch request, without runner or native session identifiers.
#[derive(Serialize)]
pub struct WorkspaceDispatchStatus {
  pub task: String,
  pub request_id: Uuid,
  pub job: Option<Uuid>,
  pub approval_saved: bool,
  pub project: WorkspaceDispatchProject,
  pub worker: WorkspaceDispatchWorker,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceDispatchProject {
  NotAdmitted,
  Admitted,
  Unavailable,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceDispatchWorker {
  NotChecked,
  NotFound,
  Unavailable,
  Confirmed,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Approval {
  args: DispatchArgs,
  seal: [u8; 32],
}

#[derive(Clone)]
pub(super) struct PendingDispatch {
  state_root: PathBuf,
  approval: Approval,
}

enum LocalDispatch {
  MissingApproval,
  Approved,
  SavedRun(Runs, Run),
}

impl WorkspaceConnection {
  pub async fn preview_dispatch(
    &self,
    selection: WorkspaceDispatchSelection,
    state_dir: Option<&Path>,
  ) -> Result<WorkspaceDispatchPreview, WorkspaceError> {
    let state_root = workspace_state_root(state_dir).await?;
    let current = snapshot(&self.client, &self.credential)
      .await
      .map_err(WorkspaceError::from_read)?;
    assigned_task(&current, &self.credential, &selection.task).map_err(preview_error)?;
    if current.board_revision != selection.board_revision {
      return Err(WorkspaceError::DispatchChanged);
    }
    let credential = self.credential.clone();
    let (pending, preview) =
      tokio::task::spawn_blocking(move || build_preview(selection, state_root, &credential, &current))
        .await
        .map_err(|_| WorkspaceError::DispatchTargetUnavailable)??;
    *self
      .dispatch_preview
      .lock()
      .map_err(|_| WorkspaceError::ProtocolError)? = Some(pending);
    Ok(preview)
  }

  /// Start the exact preview or recover a previously confirmed request on the same runner.
  pub async fn confirm_dispatch(
    &self,
    task: &str,
    request_id: Uuid,
    state_dir: Option<&Path>,
    daemon_executable: &Path,
    observer_executable: &Path,
  ) -> Result<WorkspaceDispatchStatus, WorkspaceError> {
    let state_root = workspace_state_root(state_dir).await?;
    validate_request(task, request_id)?;
    let preview = self
      .dispatch_preview
      .lock()
      .map_err(|_| WorkspaceError::ProtocolError)?
      .clone()
      .filter(|pending| {
        pending.state_root == state_root
          && pending
            .approval
            .matches(&self.credential, &state_root, task, request_id)
      });
    let path = approval_path(&state_root, &self.credential, request_id);
    let credential = self.credential.clone();
    let saved_root = state_root.clone();
    let saved_task = task.to_owned();
    let args = tokio::task::spawn_blocking(move || {
      let approval = if let Some(pending) = preview {
        // Persist the approval before admission. Cancellation after this point is recoverable.
        update_private_json(&path, MAX_APPROVAL_BYTES, |saved: Option<Approval>| match saved {
          Some(saved) if saved != pending.approval => Err("Dispatch request already has a different approval".into()),
          Some(saved) => Ok(saved),
          None => Ok(pending.approval),
        })
        .map_err(|_| WorkspaceError::DispatchRequestUnavailable)?
      } else {
        read_approval(&path)?.ok_or(WorkspaceError::DispatchRequestUnavailable)?
      };
      if !approval.matches(&credential, &saved_root, &saved_task, request_id) {
        return Err(WorkspaceError::DispatchRequestUnavailable);
      }
      Ok(approval.args)
    })
    .await
    .map_err(|_| WorkspaceError::DispatchRequestUnavailable)??;
    let workers = state_root.join("project-workers");
    if workspace_state_root(Some(&workers)).await? != workers {
      return Err(WorkspaceError::DispatchRequestUnavailable);
    }
    let local = LocalJobs::new(&self.client, &self.credential, daemon_executable, &workers)
      .map_err(|_| WorkspaceError::DispatchRequestUnavailable)?;
    let job = local
      .dispatch_workspace(args, &state_root, async |id| {
        self
          .observer
          .start(observer_executable, &state_root, &local.runs, id)
          .await
      })
      .await
      .map_err(confirm_error)?;
    if job.id != request_id || job.task != task || job.owner != self.credential.member_id {
      return Err(WorkspaceError::ProtocolError);
    }
    Ok(status(
      task,
      request_id,
      WorkspaceDispatchProject::Admitted,
      WorkspaceDispatchWorker::Confirmed,
      true,
    ))
  }

  /// Inspect only the original approval, shared admission and saved local daemon receipt.
  pub async fn dispatch_status(
    &self,
    task: &str,
    request_id: Uuid,
    state_dir: Option<&Path>,
  ) -> Result<WorkspaceDispatchStatus, WorkspaceError> {
    let state_root = workspace_state_root(state_dir).await?;
    validate_request(task, request_id)?;
    let credential = self.credential.clone();
    let saved_task = task.to_owned();
    let existing = tokio::task::spawn_blocking(move || find_local(credential, &state_root, &saved_task, request_id))
      .await
      .map_err(|_| WorkspaceError::DispatchRequestUnavailable)??;
    let (runs, run) = match existing {
      LocalDispatch::MissingApproval => return self.status_before_local_run(task, request_id, false).await,
      LocalDispatch::Approved => return self.status_before_local_run(task, request_id, true).await,
      LocalDispatch::SavedRun(runs, run) => (runs, run),
    };
    let (saved, _) = LocalJobReader::new(&self.client, &self.credential, &runs)
      .read_dispatch_status(task, request_id, run)
      .await
      .map_err(status_error)?;
    Ok(status(
      task,
      request_id,
      saved.project.into(),
      saved.worker.into(),
      true,
    ))
  }

  async fn status_before_local_run(
    &self,
    task: &str,
    request_id: Uuid,
    approval_saved: bool,
  ) -> Result<WorkspaceDispatchStatus, WorkspaceError> {
    let project = match self
      .client
      .command(Some(&self.credential), Command::Job { id: request_id })
      .await
    {
      Ok(Reply::Job(None)) => WorkspaceDispatchProject::NotAdmitted,
      Ok(Reply::Job(Some(_))) => return Err(WorkspaceError::DispatchRequestUnavailable),
      Ok(_) => return Err(WorkspaceError::ProtocolError),
      Err(error)
        if error
          .downcast_ref::<ProjectHttpError>()
          .is_some_and(|reply| reply.status == reqwest::StatusCode::FORBIDDEN) =>
      {
        return Err(WorkspaceError::DispatchRequestUnavailable);
      }
      Err(error) if retryable_project_read(&error) => WorkspaceDispatchProject::Unavailable,
      Err(error) => return Err(WorkspaceError::from_read(error)),
    };
    Ok(status(
      task,
      request_id,
      project,
      WorkspaceDispatchWorker::NotChecked,
      approval_saved,
    ))
  }
}

fn build_preview(
  selection: WorkspaceDispatchSelection,
  state_root: PathBuf,
  credential: &Credential,
  snapshot: &ProjectSnapshot,
) -> Result<(PendingDispatch, WorkspaceDispatchPreview), WorkspaceError> {
  let WorkspaceDispatchSelection {
    task,
    provider,
    board_revision,
    checkout,
  } = selection;
  let (cwd, base, remote, prepared) = match checkout {
    WorkspaceDispatchCheckout::Local { path, base, remote } if path.is_absolute() => (path, base, remote, None),
    WorkspaceDispatchCheckout::Local { .. } => return Err(WorkspaceError::DispatchTargetUnavailable),
    WorkspaceDispatchCheckout::Prepared { revision } => {
      let item = snapshot
        .prepared_worktrees
        .iter()
        .find(|item| {
          item.task == task
            && item.owner == credential.member_id
            && item.revision == revision
            && item.linked_job.is_none()
        })
        .ok_or(WorkspaceError::DispatchChanged)?;
      let receipt = prepare::receipt_for_publication(&state_root, credential, &task, item.publication_id)
        .map_err(|_| WorkspaceError::DispatchTargetUnavailable)?;
      (
        receipt.target.worktree,
        receipt.target.base_ref,
        receipt.remote,
        Some(receipt.request_id),
      )
    }
  };
  let request_id = Uuid::new_v4();
  let args = DispatchArgs {
    task,
    source: provider.as_str().into(),
    cwd,
    base,
    expect_head: None,
    at: Some(board_revision),
    remote,
    request_id: Some(request_id),
    preview: true,
    expect_target: None,
    prepared,
  };
  let preview = args
    .inspect_preview(credential, snapshot, Some(&state_root))
    .map_err(preview_error)?;
  let target = preview.target;
  let checkout_path = target
    .worktree
    .into_os_string()
    .into_string()
    .map_err(|_| WorkspaceError::DispatchTargetUnavailable)?;
  let view = WorkspaceDispatchPreview {
    task: preview.task.into(),
    assignee: preview.assignee.into(),
    provider,
    board_revision,
    request_id,
    preparation_revision: preview.preparation_revision,
    repository: preview.repository,
    checkout_path,
    branch: target.branch,
    head: target.head,
    base_ref: target.base_ref,
    base_head: target.base_head,
    dirty: target.dirty,
  };
  let args = DispatchArgs {
    cwd: PathBuf::from(&view.checkout_path),
    base: view.base_ref.clone(),
    expect_head: Some(view.head.clone()),
    expect_target: Some(preview.target_fingerprint),
    preview: false,
    ..args
  };
  let seal = approval_seal(credential, &state_root, &args)?;
  Ok((
    PendingDispatch {
      state_root,
      approval: Approval { args, seal },
    },
    view,
  ))
}

impl Approval {
  fn matches(&self, credential: &Credential, root: &Path, task: &str, request: Uuid) -> bool {
    self.args.task == task
      && self.args.request_id == Some(request)
      && approval_seal(credential, root, &self.args).is_ok_and(|seal| seal == self.seal)
  }
}

fn approval_seal(credential: &Credential, root: &Path, args: &DispatchArgs) -> Result<[u8; 32], WorkspaceError> {
  let key = blake3::derive_key(
    "tokn swarm workspace dispatch approval v1",
    credential.digest().as_bytes(),
  );
  // Normalize the encoded scope so a trailing separator after directory creation cannot change its seal.
  let root: PathBuf = root.components().collect();
  let intent = serde_json::to_vec(&(root, args)).map_err(|_| WorkspaceError::ProtocolError)?;
  Ok(*blake3::keyed_hash(&key, &intent).as_bytes())
}

fn approval_path(root: &Path, credential: &Credential, request_id: Uuid) -> PathBuf {
  root
    .join("workspace-dispatch")
    .join(credential.project_id.to_string())
    .join(credential.member_id.to_string())
    .join(format!("{request_id}.json"))
}

fn read_approval(path: &Path) -> Result<Option<Approval>, WorkspaceError> {
  read_private_json(path, MAX_APPROVAL_BYTES).map_err(|_| WorkspaceError::DispatchRequestUnavailable)
}

fn find_local(credential: Credential, root: &Path, task: &str, request: Uuid) -> Result<LocalDispatch, WorkspaceError> {
  let Some(approval) = read_approval(&approval_path(root, &credential, request))? else {
    return Ok(LocalDispatch::MissingApproval);
  };
  if !approval.matches(&credential, root, task, request) {
    return Err(WorkspaceError::DispatchRequestUnavailable);
  }
  let Some(runs) = Runs::open_existing_project(
    &root.join("project-workers"),
    credential.project_id,
    credential.member_id,
  )
  .map_err(|_| WorkspaceError::DispatchRequestUnavailable)?
  else {
    return Ok(LocalDispatch::Approved);
  };
  let run = runs
    .inspect_managed(task, request)
    .map_err(|_| WorkspaceError::DispatchRequestUnavailable)?;
  Ok(match run {
    Some(run) => LocalDispatch::SavedRun(runs, run),
    None => LocalDispatch::Approved,
  })
}

fn validate_request(task: &str, request: Uuid) -> Result<(), WorkspaceError> {
  if request.is_nil() || validate_slug(task).is_err() {
    return Err(WorkspaceError::DispatchRequestUnavailable);
  }
  Ok(())
}

fn status(
  task: &str,
  id: Uuid,
  project: WorkspaceDispatchProject,
  worker: WorkspaceDispatchWorker,
  approval_saved: bool,
) -> WorkspaceDispatchStatus {
  WorkspaceDispatchStatus {
    task: task.into(),
    request_id: id,
    job: (project == WorkspaceDispatchProject::Admitted).then_some(id),
    approval_saved,
    project,
    worker,
  }
}

fn preview_error(error: anyhow::Error) -> WorkspaceError {
  match error.downcast_ref::<DispatchRejection>() {
    Some(DispatchRejection::Unassigned(_)) => WorkspaceError::DispatchUnassigned,
    Some(DispatchRejection::Changed(_)) => WorkspaceError::DispatchChanged,
    _ => WorkspaceError::DispatchTargetUnavailable,
  }
}

fn confirm_error(error: anyhow::Error) -> WorkspaceError {
  use reqwest::StatusCode;

  match error.downcast_ref::<DispatchRejection>() {
    Some(DispatchRejection::Changed(_)) => return WorkspaceError::DispatchChanged,
    Some(DispatchRejection::Unassigned(_)) => return WorkspaceError::DispatchUnassigned,
    Some(DispatchRejection::ObserverUnavailable) => return WorkspaceError::DispatchObserverUnavailable,
    None => {}
  }
  if error.is::<NotLocalRunner>() {
    return WorkspaceError::NotLocalRunner;
  }
  if error.is::<DispatchTargetChanged>() {
    return WorkspaceError::DispatchChanged;
  }
  match error.downcast_ref::<ProjectHttpError>().map(|response| response.status) {
    Some(StatusCode::UNAUTHORIZED) => WorkspaceError::AccessRevoked,
    Some(StatusCode::FORBIDDEN) => WorkspaceError::DispatchUnassigned,
    Some(StatusCode::CONFLICT) => WorkspaceError::DispatchChanged,
    _ => WorkspaceError::DispatchUnconfirmed,
  }
}

fn status_error(error: anyhow::Error) -> WorkspaceError {
  if error.is::<NotLocalRunner>() {
    WorkspaceError::NotLocalRunner
  } else {
    WorkspaceError::from_read(error)
  }
}

impl From<DispatchProjectStatus> for WorkspaceDispatchProject {
  fn from(status: DispatchProjectStatus) -> Self {
    match status {
      DispatchProjectStatus::NotAdmitted => Self::NotAdmitted,
      DispatchProjectStatus::Admitted => Self::Admitted,
      DispatchProjectStatus::Unavailable => Self::Unavailable,
    }
  }
}

impl From<DispatchWorkerStatus> for WorkspaceDispatchWorker {
  fn from(status: DispatchWorkerStatus) -> Self {
    match status {
      DispatchWorkerStatus::NotChecked => Self::NotChecked,
      DispatchWorkerStatus::Unavailable => Self::Unavailable,
      DispatchWorkerStatus::NotFound => Self::NotFound,
      DispatchWorkerStatus::Confirmed { .. } => Self::Confirmed,
    }
  }
}
