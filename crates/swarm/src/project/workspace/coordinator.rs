use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::managed::{ActionStatus, ControlResult};
use crate::project::cli::Profile;
use crate::project::coordinator::{
  self, BrokerContext, TaskIntakeError, TaskSelection, WorkspaceBroker, WorkspaceCoordinator,
};
use crate::project::follow_up::FollowUps;

use super::{WorkspaceConnection, WorkspaceError, workspace_state_root};

pub(super) struct CoordinatorProfile {
  path: PathBuf,
  pin: blake3::Hash,
  port: u16,
}

impl CoordinatorProfile {
  pub(super) fn new(path: PathBuf, port: u16, profile: &Profile) -> Self {
    Self {
      path,
      pin: profile.coordinator_pin(),
      port,
    }
  }
}

/// Send this private outcome with the exact chosen task and board revision.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceCoordinatorTaskRequest {
  pub coordinator_id: Uuid,
  pub task: String,
  pub board_revision: u64,
  pub request_id: Uuid,
  pub outcome: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct WorkspaceCoordinatorTaskReceipt {
  pub coordinator_id: Uuid,
  pub request_id: Uuid,
  pub status: WorkspaceCoordinatorDelivery,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceCoordinatorDelivery {
  Accepted,
  NotSent,
  Pending,
  Unknown,
}

impl WorkspaceConnection {
  /// Identify the bound coordinator for this teammate and local Swarm state directory.
  pub async fn private_coordinator(
    &self,
    state_dir: Option<&Path>,
  ) -> Result<Option<WorkspaceCoordinator>, WorkspaceError> {
    let (_, path) = self.coordinator_scope(state_dir).await?;
    self.snapshot().await?;
    coordinator::inspect(&path)
      .await
      .map_err(|_| WorkspaceError::CoordinatorUnavailable)
  }

  /// Admit a new private outcome or check its exact original delivery. Both executables must be trusted local binaries.
  pub async fn send_coordinator_task(
    &self,
    request: WorkspaceCoordinatorTaskRequest,
    state_dir: Option<&Path>,
    daemon_executable: &Path,
    broker_executable: &Path,
  ) -> Result<WorkspaceCoordinatorTaskReceipt, WorkspaceError> {
    if request.coordinator_id.is_nil() {
      return Err(WorkspaceError::CoordinatorChanged);
    }
    if request.request_id.is_nil() {
      return Err(WorkspaceError::CoordinatorRequestUnavailable);
    }
    if !daemon_executable.is_absolute() || !broker_executable.is_absolute() {
      return Err(WorkspaceError::CoordinatorUnavailable);
    }
    coordinator::validate_message(&request.outcome).map_err(|_| WorkspaceError::InvalidCoordinatorOutcome)?;
    let selection = TaskSelection::new(&request.task, request.board_revision).map_err(intake_error)?;
    let (state_root, path) = self.coordinator_scope(state_dir).await?;
    let profile = &self.coordinator_profile;
    let context = BrokerContext {
      client: &self.client,
      credential: &self.credential,
      profile: profile
        .path
        .parent()
        .and_then(Path::parent)
        .ok_or(WorkspaceError::InvalidProfile)?,
      state_root: &state_root,
      tokn_session: daemon_executable,
      project_port: profile.port,
      workspace: Some(WorkspaceBroker {
        executable: broker_executable,
        profile: &profile.path,
        pin: profile.pin,
      }),
    };
    let result = coordinator::send_task(
      &path,
      request.coordinator_id,
      Some(request.request_id),
      &selection,
      &request.outcome,
      &context,
    )
    .await
    .map_err(intake_error)?;
    Ok(task_receipt(request.coordinator_id, result))
  }

  /// Recover only this original profile's private task intake, including while the project host is disconnected.
  pub async fn coordinator_task_status(
    &self,
    coordinator_id: Uuid,
    request_id: Uuid,
    state_dir: Option<&Path>,
  ) -> Result<Option<WorkspaceCoordinatorTaskReceipt>, WorkspaceError> {
    if coordinator_id.is_nil() || request_id.is_nil() {
      return Err(WorkspaceError::CoordinatorRequestUnavailable);
    }
    let (state_root, path) = self.coordinator_scope(state_dir).await?;
    coordinator::task_status(&path, &state_root, &self.credential, coordinator_id, request_id)
      .await
      .map(|value| value.map(|result| task_receipt(coordinator_id, result)))
      .map_err(|error| match error.downcast_ref::<TaskIntakeError>() {
        Some(TaskIntakeError::Unconfirmed) => WorkspaceError::CoordinatorUnconfirmed,
        _ => WorkspaceError::CoordinatorRequestUnavailable,
      })
  }

  async fn coordinator_scope(&self, state_dir: Option<&Path>) -> Result<(PathBuf, PathBuf), WorkspaceError> {
    let state_root = workspace_state_root(state_dir).await?;
    let profile_path = self.coordinator_profile.path.clone();
    let pin = self.coordinator_profile.pin;
    tokio::task::spawn_blocking(move || {
      let profile =
        coordinator::load_original_profile(&profile_path, pin).map_err(|_| WorkspaceError::InvalidProfile)?;
      let path = coordinator::conversation_path(&state_root, &profile.credential)
        .map_err(|_| WorkspaceError::InvalidStateDir)?;
      FollowUps::new(&state_root, &profile.credential)
        .verify_scope()
        .map_err(|_| WorkspaceError::InvalidStateDir)?;
      Ok((state_root, path))
    })
    .await
    .map_err(|_| WorkspaceError::InvalidStateDir)?
  }
}

fn task_receipt(coordinator_id: Uuid, result: ControlResult) -> WorkspaceCoordinatorTaskReceipt {
  WorkspaceCoordinatorTaskReceipt {
    coordinator_id,
    request_id: result.request_id,
    status: match result.status {
      ActionStatus::Accepted => WorkspaceCoordinatorDelivery::Accepted,
      ActionStatus::NotSent => WorkspaceCoordinatorDelivery::NotSent,
      ActionStatus::Pending => WorkspaceCoordinatorDelivery::Pending,
      ActionStatus::Unknown => WorkspaceCoordinatorDelivery::Unknown,
    },
  }
}

fn intake_error(error: anyhow::Error) -> WorkspaceError {
  match error.downcast_ref::<TaskIntakeError>() {
    Some(TaskIntakeError::CoordinatorUnavailable) => WorkspaceError::CoordinatorUnavailable,
    Some(TaskIntakeError::CoordinatorChanged) => WorkspaceError::CoordinatorChanged,
    Some(TaskIntakeError::TaskChanged) => WorkspaceError::CoordinatorTaskChanged,
    Some(TaskIntakeError::OutcomeTooLong) => WorkspaceError::InvalidCoordinatorOutcome,
    Some(TaskIntakeError::ProfileChanged) => WorkspaceError::InvalidProfile,
    Some(TaskIntakeError::RequestUnavailable | TaskIntakeError::IntentChanged) => {
      WorkspaceError::CoordinatorRequestUnavailable
    }
    Some(TaskIntakeError::Unconfirmed) => WorkspaceError::CoordinatorUnconfirmed,
    None => WorkspaceError::from_read(error),
  }
}
