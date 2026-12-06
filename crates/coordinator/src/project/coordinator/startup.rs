use std::{
  fmt,
  path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::managed::{Managed, Receipt};
use crate::project::{ProjectSnapshot, cli, local_job::repository};
use crate::worktree::{self, WorktreeTarget};

use super::{
  Binding, BrokerContext, Operation, WorkspaceCoordinatorStatus, digest, load_original_profile, read_binding,
  reserve_start, start_reserved, tool_broker, workspace_readiness,
};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkspaceCoordinatorProvider {
  Grok,
  OpenCode,
}

impl WorkspaceCoordinatorProvider {
  fn as_str(self) -> &'static str {
    match self {
      Self::Grok => "grok",
      Self::OpenCode => "opencode",
    }
  }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceCoordinatorStartSelection {
  pub provider: WorkspaceCoordinatorProvider,
  pub checkout_path: PathBuf,
  pub base: String,
  pub remote: Option<String>,
  pub tools_enabled: bool,
  pub board_revision: u64,
}

/// Display facts for one native preview. Internal Git locations and the profile stay private.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct WorkspaceCoordinatorStartPreview {
  pub request_id: Uuid,
  pub provider: WorkspaceCoordinatorProvider,
  pub tools_enabled: bool,
  pub board_revision: u64,
  pub repository: Option<String>,
  pub checkout_path: String,
  pub branch: Option<String>,
  pub head: String,
  pub base_ref: String,
  pub base_head: String,
  pub dirty: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceCoordinatorStartRequest {
  pub request_id: Uuid,
  pub first_message: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct WorkspaceCoordinatorStartStatus {
  pub request_id: Uuid,
  pub provider: String,
  pub tools_enabled: bool,
  pub status: WorkspaceCoordinatorLaunchState,
  pub preview: WorkspaceCoordinatorStartPreview,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceCoordinatorLaunchState {
  Previewed,
  Reserved,
  Pending,
  Ready,
  Unavailable,
}

impl From<WorkspaceCoordinatorStatus> for WorkspaceCoordinatorLaunchState {
  fn from(status: WorkspaceCoordinatorStatus) -> Self {
    match status {
      WorkspaceCoordinatorStatus::Pending => Self::Pending,
      WorkspaceCoordinatorStatus::Ready => Self::Ready,
      WorkspaceCoordinatorStatus::Unavailable => Self::Unavailable,
    }
  }
}

#[derive(Debug)]
pub(in crate::project) enum StartupError {
  Conflict,
  Changed,
  TargetUnavailable,
  ProfileChanged,
  AccessRevoked,
  RequestUnavailable,
  Unconfirmed,
}

impl fmt::Display for StartupError {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter.write_str(match self {
      Self::Conflict => "The private coordinator already has a different start request",
      Self::Changed => "The selected checkout or project board changed since preview",
      Self::TargetUnavailable => "Could not inspect the selected local Git worktree and base",
      Self::ProfileChanged => "The original project profile changed",
      Self::AccessRevoked => "The project host could not confirm the original teammate's access",
      Self::RequestUnavailable => "No matching preview or confirmed coordinator start is available",
      Self::Unconfirmed => "The original coordinator start could not be confirmed",
    })
  }
}

impl std::error::Error for StartupError {}

/// The confirmed launch stays in the same binding as CLI coordinator starts.
#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::project) struct StartupPlan {
  request_id: Uuid,
  profile_path: PathBuf,
  profile_pin: [u8; 32],
  state_root: PathBuf,
  target: WorktreeTarget,
  remote: Option<String>,
  repository: Option<String>,
  provider: WorkspaceCoordinatorProvider,
  tools_enabled: bool,
  board_revision: u64,
}

impl StartupPlan {
  pub(in crate::project) fn new(
    selection: WorkspaceCoordinatorStartSelection,
    profile_path: PathBuf,
    profile_pin: blake3::Hash,
    state_root: PathBuf,
  ) -> Result<Self> {
    ensure!(selection.checkout_path.is_absolute(), StartupError::TargetUnavailable);
    let target =
      worktree::inspect(&selection.checkout_path, &selection.base).context(StartupError::TargetUnavailable)?;
    ensure!(target.worktree.to_str().is_some(), StartupError::TargetUnavailable);
    let repository = repository(&target, selection.remote.as_deref()).context(StartupError::TargetUnavailable)?;
    Ok(Self {
      request_id: Uuid::new_v4(),
      profile_path,
      profile_pin: *profile_pin.as_bytes(),
      state_root,
      target,
      remote: selection.remote,
      repository,
      provider: selection.provider,
      tools_enabled: selection.tools_enabled,
      board_revision: selection.board_revision,
    })
  }

  pub(in crate::project) fn request_id(&self) -> Uuid {
    self.request_id
  }

  pub(in crate::project) fn preview(&self) -> Result<WorkspaceCoordinatorStartPreview> {
    Ok(WorkspaceCoordinatorStartPreview {
      request_id: self.request_id,
      provider: self.provider,
      tools_enabled: self.tools_enabled,
      board_revision: self.board_revision,
      repository: self.repository.clone(),
      checkout_path: self
        .target
        .worktree
        .to_str()
        .context(StartupError::TargetUnavailable)?
        .into(),
      branch: self.target.branch.clone(),
      head: self.target.head.clone(),
      base_ref: self.target.base_ref.clone(),
      base_head: self.target.base_head.clone(),
      dirty: self.target.dirty,
    })
  }

  fn status(
    &self,
    status: WorkspaceCoordinatorLaunchState,
    tools_enabled: bool,
  ) -> Result<WorkspaceCoordinatorStartStatus> {
    Ok(WorkspaceCoordinatorStartStatus {
      request_id: self.request_id,
      provider: self.provider.as_str().into(),
      tools_enabled,
      status,
      preview: self.preview()?,
    })
  }

  pub(in crate::project) fn matches_scope(&self, state_root: &Path, profile_path: &Path, pin: blake3::Hash) -> bool {
    self.state_root == state_root && self.profile_path == profile_path && self.profile_pin == *pin.as_bytes()
  }

  pub(super) fn matches_binding(&self, binding: &Binding) -> bool {
    self.request_id == binding.request_id
      && self.provider.as_str() == binding.source
      && self.target.worktree == binding.cwd
      && self.tools_enabled == binding.tools
  }

  pub(super) fn check_scope(&self, context: &BrokerContext<'_>) -> Result<()> {
    let profile_path = cli::profile_path(Some(context.profile)).context(StartupError::ProfileChanged)?;
    let pin = blake3::Hash::from_bytes(self.profile_pin);
    ensure!(
      self.matches_scope(context.state_root, &profile_path, pin),
      StartupError::ProfileChanged
    );
    if let Some(workspace) = &context.workspace {
      ensure!(
        workspace.profile == profile_path && workspace.pin == pin,
        StartupError::ProfileChanged
      );
    }
    load_original_profile(&profile_path, pin).context(StartupError::ProfileChanged)?;
    Ok(())
  }

  pub(super) async fn check_current(&self, context: &BrokerContext<'_>) -> Result<ProjectSnapshot> {
    let plan = self.clone();
    tokio::task::spawn_blocking(move || {
      let current = worktree::inspect(&plan.target.worktree, &plan.target.base_ref).context(StartupError::Changed)?;
      let repository = repository(&current, plan.remote.as_deref()).context(StartupError::Changed)?;
      ensure!(
        plan.target == current && plan.repository == repository,
        StartupError::Changed
      );
      Ok::<_, anyhow::Error>(())
    })
    .await
    .context(StartupError::TargetUnavailable)??;
    self.check_scope(context)?;
    let current = cli::snapshot(context.client, context.credential).await?;
    ensure!(
      current.project_id == context.credential.project_id
        && current
          .members
          .iter()
          .any(|member| member.id == context.credential.member_id),
      StartupError::AccessRevoked
    );
    ensure!(current.board_revision == self.board_revision, StartupError::Changed);
    Ok(current)
  }
}

pub(in crate::project) fn has_binding(path: &Path) -> Result<bool> {
  Ok(read_binding(path)?.is_some())
}

pub(in crate::project) async fn confirm_workspace_start(
  path: &Path,
  request: &WorkspaceCoordinatorStartRequest,
  preview: Option<StartupPlan>,
  context: &BrokerContext<'_>,
) -> Result<WorkspaceCoordinatorStartStatus> {
  let owned_path = path.to_owned();
  let _operation = tokio::task::spawn_blocking(move || Operation::acquire(&owned_path))
    .await
    .context(StartupError::Unconfirmed)?
    .context(StartupError::Unconfirmed)?;
  let binding = match read_binding(path).context(StartupError::Unconfirmed)? {
    Some(binding) => {
      ensure!(
        binding.request_id == request.request_id && binding.workspace_start.is_some(),
        StartupError::Conflict
      );
      ensure!(
        binding.first_message_digest == digest(&request.first_message),
        StartupError::Conflict
      );
      binding
    }
    None => {
      let plan = preview
        .filter(|plan| plan.request_id == request.request_id)
        .context(StartupError::RequestUnavailable)?;
      let current = plan.check_current(context).await?;
      let folder = plan.target.worktree.clone();
      reserve_start(
        path,
        plan.provider.as_str(),
        &folder,
        &request.first_message,
        &current.brief,
        plan.tools_enabled,
        Some(plan),
      )
      .context(StartupError::Unconfirmed)?
    }
  };
  let (receipt, _) = start_reserved(path, &binding, &request.first_message, context, &_operation).await?;
  summarize(path, &binding, workspace_readiness(&receipt).into())
}

pub(in crate::project) async fn workspace_start_status(
  path: &Path,
  request_id: Uuid,
  preview: Option<StartupPlan>,
  state_root: &Path,
  profile_path: &Path,
  pin: blake3::Hash,
) -> Result<Option<WorkspaceCoordinatorStartStatus>> {
  let Some(binding) = read_binding(path).context(StartupError::Unconfirmed)? else {
    return preview
      .filter(|plan| plan.request_id == request_id && plan.matches_scope(state_root, profile_path, pin))
      .map(|plan| plan.status(WorkspaceCoordinatorLaunchState::Previewed, plan.tools_enabled))
      .transpose();
  };
  let Some(plan) = binding
    .workspace_start
    .as_ref()
    .filter(|plan| plan.request_id == request_id)
  else {
    return Ok(None);
  };
  ensure!(
    plan.matches_scope(state_root, profile_path, pin),
    StartupError::ProfileChanged
  );
  load_original_profile(profile_path, pin).context(StartupError::ProfileChanged)?;
  let status = match local_receipt(&binding).await? {
    Some(receipt) => workspace_readiness(&receipt).into(),
    None if binding.observed.is_some() => WorkspaceCoordinatorLaunchState::Unavailable,
    None => WorkspaceCoordinatorLaunchState::Reserved,
  };
  summarize(path, &binding, status).map(Some)
}

fn summarize(
  path: &Path,
  binding: &Binding,
  status: WorkspaceCoordinatorLaunchState,
) -> Result<WorkspaceCoordinatorStartStatus> {
  let plan = binding
    .workspace_start
    .as_ref()
    .context(StartupError::RequestUnavailable)?;
  let enabled = binding.tools && !tool_broker::revoked(path, binding).context(StartupError::Unconfirmed)?;
  plan.status(status, enabled)
}

pub(super) async fn local_receipt(binding: &Binding) -> Result<Option<Receipt>> {
  let Some(managed) = Managed::existing().await.context(StartupError::Unconfirmed)? else {
    return Ok(None);
  };
  read_receipt(&managed, binding).await
}

pub(super) async fn read_receipt(managed: &Managed, binding: &Binding) -> Result<Option<Receipt>> {
  let receipt = managed
    .status(binding.request_id)
    .await
    .context(StartupError::Unconfirmed)?;
  if let Some(receipt) = &receipt {
    binding
      .verify_receipt(receipt)
      .map_err(anyhow::Error::msg)
      .context(StartupError::Unconfirmed)?;
  }
  Ok(receipt)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::managed::{CreationPhase, FirstInputState, SessionStatus};
  use crate::project::coordinator::{abandon_unadmitted_start, conversation_path, pin_start_project, remember_receipt};
  use crate::project::{Credential, transport::Client};
  use tokn_session_storage::update_private_json;

  #[tokio::test]
  async fn stale_reserved_start_releases_the_binding_and_broker_but_preserves_a_pinned_request() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let credential = Credential::generate(Uuid::new_v4(), Uuid::new_v4());
    let certificate = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let certificate_der = certificate.cert.der().to_vec();
    let profile_dir = root.join("teammate");
    let profile_path = cli::profile_path(Some(&profile_dir)).unwrap();
    let profile = cli::Profile {
      credential: credential.clone(),
      certificate_der: certificate_der.clone(),
    };
    let pin = profile.coordinator_pin();
    update_private_json(&profile_path, 12 * 1024, |_: Option<cli::Profile>| Ok(profile)).unwrap();
    let client = Client::new(7668, &certificate_der).unwrap();
    let executable = root.join("must-not-execute");
    let context = BrokerContext {
      client: &client,
      credential: &credential,
      profile: &profile_dir,
      state_root: &root,
      tokn_session: &executable,
      project_port: 7668,
      workspace: None,
    };
    let path = conversation_path(&root, &credential).unwrap();
    let tools = path.with_file_name("tools.json");
    let checkout = root.join("removed-checkout");
    let request = WorkspaceCoordinatorStartRequest {
      request_id: Uuid::new_v4(),
      first_message: "Original coordinator message".into(),
    };
    let mut plan = StartupPlan {
      request_id: request.request_id,
      profile_path: profile_path.clone(),
      profile_pin: *pin.as_bytes(),
      state_root: root.clone(),
      target: WorktreeTarget {
        worktree: checkout.clone(),
        git_common_dir: checkout.join(".git"),
        branch: Some("dev".into()),
        head: "a".repeat(40),
        base_ref: "refs/heads/dev".into(),
        base_head: "a".repeat(40),
        dirty: false,
      },
      remote: None,
      repository: None,
      provider: WorkspaceCoordinatorProvider::Grok,
      tools_enabled: true,
      board_revision: 1,
    };
    {
      let _operation = Operation::acquire(&path).unwrap();
      reserve_start(
        &path,
        "grok",
        &checkout,
        &request.first_message,
        "Shared brief",
        true,
        Some(plan.clone()),
      )
      .unwrap();
      update_private_json(&tools, 12 * 1024, |_: Option<serde_json::Value>| {
        Ok(serde_json::json!({
          "request_id": request.request_id, "token": "a".repeat(64), "port": null,
          "certificate_der": [1], "private_key_der": [2], "revoked": false,
        }))
      })
      .unwrap();
    }

    let changed = confirm_workspace_start(&path, &request, None, &context)
      .await
      .unwrap_err();
    assert!(matches!(
      changed.downcast_ref::<StartupError>(),
      Some(StartupError::Changed)
    ));
    assert!(!has_binding(&path).unwrap());
    assert!(!tools.exists());
    assert!(
      workspace_start_status(&path, request.request_id, None, &root, &profile_path, pin)
        .await
        .unwrap()
        .is_none()
    );
    let old = confirm_workspace_start(&path, &request, None, &context)
      .await
      .unwrap_err();
    assert!(matches!(
      old.downcast_ref::<StartupError>(),
      Some(StartupError::RequestUnavailable)
    ));

    plan.request_id = Uuid::new_v4();
    let replacement = plan.request_id;
    let _operation = Operation::acquire(&path).unwrap();
    reserve_start(
      &path,
      "grok",
      &checkout,
      "A new message",
      "Shared brief",
      true,
      Some(plan),
    )
    .unwrap();
    pin_start_project(&path, replacement, "original-native-project").unwrap();
    abandon_unadmitted_start(&path, replacement).unwrap();
    let retained = read_binding(&path).unwrap().unwrap();
    assert_eq!(retained.request_id, replacement);
    assert_eq!(retained.workspace_project.as_deref(), Some("original-native-project"));
  }

  #[test]
  fn confirmed_preview_retains_only_the_message_digest_and_pins_the_original_native_project() {
    let temporary = tempfile::tempdir().unwrap();
    let state_root = temporary.path().canonicalize().unwrap();
    let checkout = state_root.join("checkout");
    let path = state_root.join("conversation.json");
    let private_message = "private coordinator startup canary\n";
    let request_id = Uuid::new_v4();
    let plan = StartupPlan {
      request_id,
      profile_path: state_root.join("profile.json"),
      profile_pin: [1; 32],
      state_root: state_root.clone(),
      target: WorktreeTarget {
        worktree: checkout.clone(),
        git_common_dir: checkout.join(".git"),
        branch: Some("dev".into()),
        head: "a".repeat(40),
        base_ref: "refs/heads/dev".into(),
        base_head: "a".repeat(40),
        dirty: false,
      },
      remote: None,
      repository: None,
      provider: WorkspaceCoordinatorProvider::Grok,
      tools_enabled: false,
      board_revision: 1,
    };
    let expected = plan.preview().unwrap();
    reserve_start(
      &path,
      "grok",
      &checkout,
      private_message,
      "Shared brief",
      false,
      Some(plan),
    )
    .unwrap();
    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(!saved.contains(private_message.trim()));
    let binding = read_binding(&path).unwrap().unwrap();
    assert_eq!(binding.first_message_digest, digest(private_message));
    assert_eq!(binding.workspace_start.as_ref().unwrap().preview().unwrap(), expected);

    let mut receipt = Receipt {
      revision: 1,
      request_id,
      project_id: "native-project".into(),
      provider: "grok".into(),
      status: SessionStatus::Idle,
      session_id: Some("native-session".into()),
      session_key: Some("native-history".into()),
      creation_phase: Some(CreationPhase::Ready),
      creation_input_state: Some(FirstInputState::Accepted),
      message: None,
      last_turn_error: None,
    };
    assert!(binding.verify_receipt(&receipt).is_err());
    pin_start_project(&path, request_id, "native-project").unwrap();
    assert!(pin_start_project(&path, request_id, "foreign-project").is_err());
    remember_receipt(&path, &receipt).unwrap();
    let binding = read_binding(&path).unwrap().unwrap();
    receipt.project_id = "foreign-project".into();
    assert!(binding.verify_receipt(&receipt).is_err());
    receipt.project_id = "native-project".into();
    let recovered = summarize(&path, &binding, workspace_readiness(&receipt).into()).unwrap();
    let recovered_json = serde_json::to_string(&recovered).unwrap();
    assert_eq!(recovered.preview, expected);
    assert_eq!(recovered.status, WorkspaceCoordinatorLaunchState::Ready);
    assert!(!recovered_json.contains("native-history"));
    assert!(!recovered_json.contains("native-project"));
    assert!(!recovered_json.contains("profile_pin"));
  }
}
