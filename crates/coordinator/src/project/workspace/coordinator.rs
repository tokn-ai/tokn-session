use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tokn_session_sdk::Client as SdkClient;
use tokn_viewer_core::model::SessionSummary;
use uuid::Uuid;

use crate::managed::{ActionStatus, ControlResult, Managed, ReceiptMismatch, is_incompatible_daemon};
use crate::project::cli::Profile;
use crate::project::coordinator::{
  self, BrokerContext, StartupError, StartupPlan, TaskIntakeError, TaskSelection, WorkspaceBroker, WorkspaceCoordinator,
};
use crate::project::follow_up::FollowUps;

use super::{
  WorkspaceConnection, WorkspaceCoordinatorStartPreview, WorkspaceCoordinatorStartRequest,
  WorkspaceCoordinatorStartSelection, WorkspaceCoordinatorStartStatus, WorkspaceError, workspace_state_root,
};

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

  pub(super) async fn verify_saved(&self) -> Result<(), WorkspaceError> {
    let path = self.path.clone();
    let pin = self.pin;
    tokio::task::spawn_blocking(move || {
      coordinator::load_original_profile(&path, pin)
        .map(|_| ())
        .map_err(|_| WorkspaceError::InvalidProfile)
    })
    .await
    .map_err(|_| WorkspaceError::InvalidProfile)?
  }

  pub(super) async fn review_action_scope(&self) -> Result<[u8; 32], WorkspaceError> {
    self.verify_saved().await?;
    let mut scope = blake3::Hasher::new_derive_key("tokn swarm workspace review action profile v1");
    scope.update(self.pin.as_bytes());
    scope.update(self.path.as_os_str().as_encoded_bytes());
    Ok(*scope.finalize().as_bytes())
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

/// The connected owner's exact managed history, for the local Viewer window only.
#[derive(Serialize)]
pub struct WorkspaceCoordinatorConversation {
  pub coordinator_id: Uuid,
  pub request_id: Uuid,
  pub session: SessionSummary,
}

impl WorkspaceConnection {
  /// Preview the exact local Git worktree for this profile's first private coordinator.
  pub async fn preview_coordinator_start(
    &self,
    selection: WorkspaceCoordinatorStartSelection,
    state_dir: Option<&Path>,
  ) -> Result<WorkspaceCoordinatorStartPreview, WorkspaceError> {
    let (state_root, path) = self.coordinator_scope(state_dir).await?;
    if self.snapshot().await?.board_revision != selection.board_revision {
      return Err(WorkspaceError::CoordinatorStartChanged);
    }
    let profile_path = self.coordinator_profile.path.clone();
    let pin = self.coordinator_profile.pin;
    let (plan, preview) = tokio::task::spawn_blocking(move || {
      if coordinator::has_binding(&path).map_err(startup_error)? {
        return Err(WorkspaceError::CoordinatorStartConflict);
      }
      let plan = StartupPlan::new(selection, profile_path, pin, state_root).map_err(startup_error)?;
      let preview = plan.preview().map_err(startup_error)?;
      Ok((plan, preview))
    })
    .await
    .map_err(|_| WorkspaceError::CoordinatorStartTargetUnavailable)??;
    *self
      .coordinator_start_preview
      .lock()
      .map_err(|_| WorkspaceError::ProtocolError)? = Some(plan);
    Ok(preview)
  }

  /// Start the approved coordinator or recover the same confirmed native admission.
  pub async fn confirm_coordinator_start(
    &self,
    request: WorkspaceCoordinatorStartRequest,
    state_dir: Option<&Path>,
    daemon_executable: &Path,
    broker_executable: &Path,
  ) -> Result<WorkspaceCoordinatorStartStatus, WorkspaceError> {
    if request.request_id.is_nil() {
      return Err(WorkspaceError::CoordinatorRequestUnavailable);
    }
    coordinator::validate_message(&request.first_message).map_err(|_| WorkspaceError::InvalidCoordinatorOutcome)?;
    let (state_root, path) = self.coordinator_scope(state_dir).await?;
    let context = self.coordinator_broker(&state_root, daemon_executable, broker_executable)?;
    let preview = {
      let mut preview = self
        .coordinator_start_preview
        .lock()
        .map_err(|_| WorkspaceError::ProtocolError)?;
      // A confirmed preview is single-use. Subsequent attempts use only the saved reservation.
      if preview
        .as_ref()
        .is_some_and(|plan| plan.request_id() == request.request_id)
      {
        preview.take()
      } else {
        None
      }
    };
    coordinator::confirm_workspace_start(&path, &request, preview, &context)
      .await
      .map_err(startup_error)
  }

  /// Inspect a particular startup on its original local profile without starting a daemon or agent.
  pub async fn coordinator_start_status(
    &self,
    request_id: Uuid,
    state_dir: Option<&Path>,
  ) -> Result<Option<WorkspaceCoordinatorStartStatus>, WorkspaceError> {
    if request_id.is_nil() {
      return Err(WorkspaceError::CoordinatorRequestUnavailable);
    }
    let (state_root, path) = self.coordinator_scope(state_dir).await?;
    coordinator::workspace_start_status(
      &path,
      request_id,
      self.coordinator_preview()?,
      &state_root,
      &self.coordinator_profile.path,
      self.coordinator_profile.pin,
    )
    .await
    .map_err(startup_error)
  }

  fn coordinator_preview(&self) -> Result<Option<StartupPlan>, WorkspaceError> {
    self
      .coordinator_start_preview
      .lock()
      .map(|preview| preview.clone())
      .map_err(|_| WorkspaceError::ProtocolError)
  }

  /// Identify the bound coordinator for this teammate and local state directory.
  pub async fn private_coordinator(
    &self,
    state_dir: Option<&Path>,
  ) -> Result<Option<WorkspaceCoordinator>, WorkspaceError> {
    let (_, path) = self.coordinator_scope(state_dir).await?;
    self.snapshot().await?;
    coordinator::inspect(&path).await.map_err(conversation_error)
  }

  /// Resolve the saved coordinator's exact history independently of Viewer list filters.
  pub async fn coordinator_conversation(
    &self,
    coordinator_id: Uuid,
    state_dir: Option<&Path>,
  ) -> Result<Option<WorkspaceCoordinatorConversation>, WorkspaceError> {
    self
      .resolve_coordinator_conversation(coordinator_id, state_dir, None)
      .await
  }

  /// Read the exact private conversation on the daemon already subscribed by the observer.
  pub async fn coordinator_conversation_using(
    &self,
    coordinator_id: Uuid,
    state_dir: Option<&Path>,
    daemon: &SdkClient,
  ) -> Result<Option<WorkspaceCoordinatorConversation>, WorkspaceError> {
    let managed = Managed::from_client(daemon.clone());
    self
      .resolve_coordinator_conversation(coordinator_id, state_dir, Some(&managed))
      .await
  }

  async fn resolve_coordinator_conversation(
    &self,
    coordinator_id: Uuid,
    state_dir: Option<&Path>,
    managed: Option<&Managed>,
  ) -> Result<Option<WorkspaceCoordinatorConversation>, WorkspaceError> {
    let conversation = self.conversation_binding(coordinator_id, state_dir).await?;
    self.snapshot().await?;
    let session = conversation.resolve(managed).await.map_err(conversation_error)?;
    let request_id = self
      .authorize_coordinator_observation(
        coordinator_id,
        session.as_ref().map(|session| session.session_key.as_str()),
        state_dir,
      )
      .await?;
    Ok(session.map(|session| WorkspaceCoordinatorConversation {
      coordinator_id,
      request_id,
      session,
    }))
  }

  /// Authorize an operation on the already opened history without consulting the daemon.
  pub async fn validate_coordinator_conversation(
    &self,
    coordinator_id: Uuid,
    session_key: &str,
    state_dir: Option<&Path>,
  ) -> Result<Uuid, WorkspaceError> {
    self
      .authorize_coordinator_observation(coordinator_id, Some(session_key), state_dir)
      .await
  }

  /// Verify the current project member and exact local coordinator without calling the daemon.
  /// Before history is available, the saved creation request is the only identity to observe.
  pub async fn authorize_coordinator_observation(
    &self,
    coordinator_id: Uuid,
    session_key: Option<&str>,
    state_dir: Option<&Path>,
  ) -> Result<Uuid, WorkspaceError> {
    self.snapshot().await?;
    let binding = self.conversation_binding(coordinator_id, state_dir).await?;
    match session_key {
      Some(session_key) => binding.validate_session_key(session_key),
      None => binding.request_id(),
    }
    .map_err(conversation_error)
  }

  async fn conversation_binding(
    &self,
    coordinator_id: Uuid,
    state_dir: Option<&Path>,
  ) -> Result<coordinator::Conversation, WorkspaceError> {
    if coordinator_id.is_nil() {
      return Err(WorkspaceError::CoordinatorChanged);
    }
    let (state_root, path) = self.coordinator_scope(state_dir).await?;
    Ok(coordinator::Conversation {
      path,
      coordinator_id,
      state_root,
      profile_path: self.coordinator_profile.path.clone(),
      profile_pin: self.coordinator_profile.pin,
    })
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
    coordinator::validate_message(&request.outcome).map_err(|_| WorkspaceError::InvalidCoordinatorOutcome)?;
    let selection = TaskSelection::new(&request.task, request.board_revision).map_err(intake_error)?;
    let (state_root, path) = self.coordinator_scope(state_dir).await?;
    let context = self.coordinator_broker(&state_root, daemon_executable, broker_executable)?;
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
      .map_err(task_status_error)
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

  fn coordinator_broker<'a>(
    &'a self,
    state_root: &'a Path,
    daemon_executable: &'a Path,
    broker_executable: &'a Path,
  ) -> Result<BrokerContext<'a>, WorkspaceError> {
    if !daemon_executable.is_absolute() || !broker_executable.is_absolute() {
      return Err(WorkspaceError::CoordinatorUnavailable);
    }
    let profile = &self.coordinator_profile;
    Ok(BrokerContext {
      client: &self.client,
      credential: &self.credential,
      profile: profile
        .path
        .parent()
        .and_then(Path::parent)
        .ok_or(WorkspaceError::InvalidProfile)?,
      state_root,
      tokn_session: daemon_executable,
      project_port: profile.port,
      workspace: Some(WorkspaceBroker {
        executable: broker_executable,
        profile: &profile.path,
        pin: profile.pin,
      }),
    })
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
  if is_incompatible_daemon(&error) {
    return WorkspaceError::CoordinatorIncompatible;
  }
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

fn task_status_error(error: anyhow::Error) -> WorkspaceError {
  if is_incompatible_daemon(&error) {
    return WorkspaceError::CoordinatorIncompatible;
  }
  match error.downcast_ref::<TaskIntakeError>() {
    Some(TaskIntakeError::Unconfirmed) => WorkspaceError::CoordinatorUnconfirmed,
    _ => WorkspaceError::CoordinatorRequestUnavailable,
  }
}

fn conversation_error(error: anyhow::Error) -> WorkspaceError {
  if is_incompatible_daemon(&error) {
    return WorkspaceError::CoordinatorIncompatible;
  }
  if error.is::<ReceiptMismatch>() {
    return WorkspaceError::CoordinatorChanged;
  }
  match error.downcast_ref::<TaskIntakeError>() {
    Some(TaskIntakeError::CoordinatorChanged) => WorkspaceError::CoordinatorChanged,
    Some(TaskIntakeError::ProfileChanged) => WorkspaceError::InvalidProfile,
    _ => WorkspaceError::CoordinatorUnavailable,
  }
}

fn startup_error(error: anyhow::Error) -> WorkspaceError {
  if is_incompatible_daemon(&error) {
    return WorkspaceError::CoordinatorIncompatible;
  }
  match error.downcast_ref::<StartupError>() {
    Some(StartupError::Conflict) => WorkspaceError::CoordinatorStartConflict,
    Some(StartupError::Changed) => WorkspaceError::CoordinatorStartChanged,
    Some(StartupError::TargetUnavailable) => WorkspaceError::CoordinatorStartTargetUnavailable,
    Some(StartupError::ProfileChanged) => WorkspaceError::InvalidProfile,
    Some(StartupError::AccessRevoked) => WorkspaceError::AccessRevoked,
    Some(StartupError::RequestUnavailable) => WorkspaceError::CoordinatorRequestUnavailable,
    Some(StartupError::Unconfirmed) => WorkspaceError::CoordinatorUnconfirmed,
    None => match WorkspaceError::from_read(error) {
      WorkspaceError::ProtocolError => WorkspaceError::CoordinatorUnconfirmed,
      other => other,
    },
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use tokn_session_sdk::Error as SdkError;

  #[test]
  fn coordinator_errors_identify_an_incompatible_daemon_through_context() {
    let error = || {
      anyhow::Error::new(SdkError::IncompatibleDaemon {
        expected: 36,
        actual: Some(35),
      })
    };
    assert_eq!(
      startup_error(error().context(StartupError::Unconfirmed)),
      WorkspaceError::CoordinatorIncompatible
    );
    assert_eq!(
      intake_error(error().context(TaskIntakeError::CoordinatorUnavailable)),
      WorkspaceError::CoordinatorIncompatible
    );
    assert_eq!(
      task_status_error(error().context(TaskIntakeError::Unconfirmed)),
      WorkspaceError::CoordinatorIncompatible
    );
    assert_eq!(
      conversation_error(error().context("Could not open the conversation")),
      WorkspaceError::CoordinatorIncompatible
    );
    let offline = anyhow::Error::new(SdkError::Startup("Daemon temporarily unreachable".into()));
    assert_eq!(
      startup_error(offline.context(StartupError::Unconfirmed)),
      WorkspaceError::CoordinatorUnconfirmed
    );
  }
}
