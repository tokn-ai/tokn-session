use super::dispatch::{checkout, git};
use super::*;

#[tokio::test]
async fn coordinator_conversation_validation_checks_member_profile_and_exact_history_without_daemon() {
  let project = Project::new();
  let checkout = checkout(&project);
  let host = project.serve(0).await;
  let owner_profile = project.profile("owner-profile", &project.owner, &project.identity);
  let reviewer_profile = project.profile("reviewer-profile", &project.reviewer, &project.identity);
  let alias_profile = project.profile("copied-reviewer-profile", &project.reviewer, &project.identity);
  let (owner, _) = WorkspaceConnection::open(&owner_profile, host.port).await.unwrap();
  let (reviewer, initial) = WorkspaceConnection::open(&reviewer_profile, host.port).await.unwrap();
  let (alias, _) = WorkspaceConnection::open(&alias_profile, host.port).await.unwrap();

  let state = project.directory.path().join("local-state");
  let root = workspace_state_root(Some(&state)).await.unwrap();
  let path = crate::project::coordinator::conversation_path(&root, &project.reviewer).unwrap();
  let profile_file = profile_path(Some(&reviewer_profile)).unwrap();
  let profile_pin = load(&profile_file).unwrap().coordinator_pin();
  let plan = crate::project::coordinator::StartupPlan::new(
    WorkspaceCoordinatorStartSelection {
      provider: WorkspaceCoordinatorProvider::Grok,
      checkout_path: checkout.clone(),
      base: "dev".into(),
      remote: None,
      tools_enabled: false,
      board_revision: initial.board_revision,
    },
    profile_file,
    profile_pin,
    root,
  )
  .unwrap();
  let coordinator = plan.request_id();
  let key = "private-coordinator-history-key";
  update_private_json(&path, 256 * 1024, |_: Option<serde_json::Value>| {
    Ok(json!({
      "version": 1,
      "request_id": coordinator,
      "source": "grok",
      "cwd": checkout,
      "first_message_digest": "private-input-digest",
      "shared_brief": "Shared project plan",
      "observed": {
        "project_id": "local-project",
        "session_key_digest": blake3::hash(key.as_bytes()).to_hex().to_string(),
      },
      "workspace_start": plan,
      "workspace_project": "local-project",
    }))
  })
  .unwrap();

  assert_eq!(
    reviewer
      .authorize_coordinator_observation(coordinator, None, Some(&state))
      .await,
    Ok(coordinator)
  );
  assert_eq!(
    reviewer
      .authorize_coordinator_observation(Uuid::new_v4(), None, Some(&state))
      .await,
    Err(WorkspaceError::CoordinatorChanged)
  );
  assert_eq!(
    reviewer
      .validate_coordinator_conversation(coordinator, key, Some(&state))
      .await,
    Ok(coordinator)
  );
  assert_eq!(
    reviewer
      .validate_coordinator_conversation(coordinator, "another-history-key", Some(&state))
      .await,
    Err(WorkspaceError::CoordinatorChanged)
  );
  assert_eq!(
    reviewer
      .coordinator_conversation(Uuid::new_v4(), Some(&state))
      .await
      .err(),
    Some(WorkspaceError::CoordinatorChanged)
  );
  assert_eq!(
    owner.coordinator_conversation(coordinator, Some(&state)).await.err(),
    Some(WorkspaceError::CoordinatorUnavailable)
  );
  assert_eq!(
    alias
      .authorize_coordinator_observation(coordinator, None, Some(&state))
      .await,
    Err(WorkspaceError::InvalidProfile)
  );
  assert_eq!(
    alias
      .validate_coordinator_conversation(coordinator, key, Some(&state))
      .await,
    Err(WorkspaceError::InvalidProfile)
  );

  project
    .store
    .command(
      Some(&project.owner),
      Command::Revoke {
        name: "reviewer".into(),
      },
    )
    .unwrap();
  assert_eq!(
    reviewer
      .authorize_coordinator_observation(coordinator, None, Some(&state))
      .await,
    Err(WorkspaceError::AccessRevoked)
  );
  assert_eq!(
    reviewer
      .validate_coordinator_conversation(coordinator, key, Some(&state))
      .await,
    Err(WorkspaceError::AccessRevoked)
  );
  assert_eq!(
    reviewer.coordinator_conversation(coordinator, Some(&state)).await.err(),
    Some(WorkspaceError::AccessRevoked)
  );
  host.stop().await;
}

#[tokio::test]
async fn coordinator_start_preview_is_private_and_confirmation_checks_the_exact_checkout_and_board() {
  let project = Project::new();
  let checkout = checkout(&project);
  git(
    &checkout,
    &[
      "remote",
      "add",
      "origin",
      "https://github.com/fixture/private-start.git",
    ],
  );
  let host = project.serve(0).await;
  let owner_profile = project.profile("owner-profile", &project.owner, &project.identity);
  let reviewer_profile = project.profile("reviewer-profile", &project.reviewer, &project.identity);
  let (owner, initial) = WorkspaceConnection::open(&owner_profile, host.port).await.unwrap();
  let (reviewer, _) = WorkspaceConnection::open(&reviewer_profile, host.port).await.unwrap();
  let state = project.directory.path().join("local-state");
  let unused_executable = project.directory.path().join("not-an-executable");
  let select = || WorkspaceCoordinatorStartSelection {
    provider: WorkspaceCoordinatorProvider::OpenCode,
    checkout_path: checkout.clone(),
    base: "dev".into(),
    remote: None,
    tools_enabled: true,
    board_revision: initial.board_revision,
  };
  let start = |request_id| WorkspaceCoordinatorStartRequest {
    request_id,
    first_message: "A private coordinator canary.\n".into(),
  };

  let unavailable = owner
    .preview_coordinator_start(
      WorkspaceCoordinatorStartSelection {
        checkout_path: "relative".into(),
        ..select()
      },
      Some(&state),
    )
    .await;
  assert_eq!(unavailable, Err(WorkspaceError::CoordinatorStartTargetUnavailable));
  let preview = owner.preview_coordinator_start(select(), Some(&state)).await.unwrap();
  assert!(!state.exists());
  assert_eq!(preview.repository.as_deref(), Some("fixture/private-start"));
  assert_eq!(preview.branch.as_deref(), Some("dev"));
  assert_eq!(preview.base_ref, "refs/heads/dev");
  assert_eq!(preview.head, preview.base_head);
  assert_eq!(preview.provider, WorkspaceCoordinatorProvider::OpenCode);
  assert!(preview.tools_enabled);
  assert!(!preview.dirty);
  let visible = serde_json::to_value(&preview).unwrap();
  assert!(visible.get("profile_pin").is_none());
  assert!(visible.get("git_common_dir").is_none());
  let status = owner
    .coordinator_start_status(preview.request_id, Some(&state))
    .await
    .unwrap()
    .unwrap();
  assert_eq!(status.status, WorkspaceCoordinatorLaunchState::Previewed);
  assert_eq!(status.preview, preview);
  assert_eq!(
    reviewer
      .coordinator_start_status(preview.request_id, Some(&state))
      .await
      .unwrap(),
    None
  );
  assert_eq!(owner.snapshot().await.unwrap().revision, initial.revision);
  assert_eq!(owner.private_coordinator(Some(&state)).await.unwrap(), None);

  assert_eq!(
    reviewer
      .confirm_coordinator_start(
        start(preview.request_id),
        Some(&state),
        &unused_executable,
        &unused_executable
      )
      .await,
    Err(WorkspaceError::CoordinatorRequestUnavailable)
  );
  std::fs::write(checkout.join("changed"), "new local file").unwrap();
  assert_eq!(
    owner
      .confirm_coordinator_start(
        start(preview.request_id),
        Some(&state),
        &unused_executable,
        &unused_executable
      )
      .await,
    Err(WorkspaceError::CoordinatorStartChanged)
  );
  assert_eq!(owner.private_coordinator(Some(&state)).await.unwrap(), None);
  std::fs::remove_file(checkout.join("changed")).unwrap();
  assert_eq!(
    owner
      .coordinator_start_status(preview.request_id, Some(&state))
      .await
      .unwrap(),
    None
  );
  assert_eq!(
    owner
      .confirm_coordinator_start(
        start(preview.request_id),
        Some(&state),
        &unused_executable,
        &unused_executable
      )
      .await,
    Err(WorkspaceError::CoordinatorRequestUnavailable)
  );
  let refreshed = owner.preview_coordinator_start(select(), Some(&state)).await.unwrap();
  assert_ne!(refreshed.request_id, preview.request_id);
  project.update_brief(initial.board_revision, "Change the shared project before launch.");
  assert_eq!(
    owner
      .confirm_coordinator_start(
        start(refreshed.request_id),
        Some(&state),
        &unused_executable,
        &unused_executable
      )
      .await,
    Err(WorkspaceError::CoordinatorStartChanged)
  );
  assert_eq!(owner.private_coordinator(Some(&state)).await.unwrap(), None);
  assert!(owner.snapshot().await.unwrap().jobs.is_empty());
  host.stop().await;
}

#[tokio::test]
async fn coordinator_start_refuses_a_revoked_profile_before_native_admission() {
  let project = Project::new();
  let checkout = checkout(&project);
  let host = project.serve(0).await;
  let profile = project.profile("reviewer-profile", &project.reviewer, &project.identity);
  let (reviewer, initial) = WorkspaceConnection::open(&profile, host.port).await.unwrap();
  let state = project.directory.path().join("local-state");
  let executable = project.directory.path().join("not-an-executable");
  let preview = reviewer
    .preview_coordinator_start(
      WorkspaceCoordinatorStartSelection {
        provider: WorkspaceCoordinatorProvider::Grok,
        checkout_path: checkout,
        base: "dev".into(),
        remote: None,
        tools_enabled: false,
        board_revision: initial.board_revision,
      },
      Some(&state),
    )
    .await
    .unwrap();
  project
    .store
    .command(
      Some(&project.owner),
      Command::Revoke {
        name: "reviewer".into(),
      },
    )
    .unwrap();
  assert_eq!(
    reviewer
      .confirm_coordinator_start(
        WorkspaceCoordinatorStartRequest {
          request_id: preview.request_id,
          first_message: "Start a private conversation.".into(),
        },
        Some(&state),
        &executable,
        &executable
      )
      .await,
    Err(WorkspaceError::AccessRevoked)
  );
  assert_eq!(
    reviewer
      .coordinator_start_status(preview.request_id, Some(&state))
      .await
      .unwrap(),
    None
  );
  host.stop().await;
}

#[tokio::test]
async fn coordinator_intake_rejects_a_stale_board_and_a_revoked_member_without_a_native_session() {
  let project = Project::new();
  let host = project.serve(0).await;
  let profile = project.profile("reviewer-profile", &project.reviewer, &project.identity);
  let (reviewer, initial) = WorkspaceConnection::open(&profile, host.port).await.unwrap();
  let state = project.directory.path().join("local-state");
  let executable = std::env::current_exe().unwrap();
  let coordinator_id = Uuid::new_v4();
  let make_request = |board_revision| WorkspaceCoordinatorTaskRequest {
    coordinator_id,
    task: TASK.into(),
    board_revision,
    request_id: Uuid::new_v4(),
    outcome: "private coordination canary".into(),
  };
  assert_eq!(reviewer.private_coordinator(Some(&state)).await.unwrap(), None);

  project.update_brief(initial.board_revision, "Changed shared brief.");
  let stale = make_request(initial.board_revision);
  let stale_id = stale.request_id;
  assert_eq!(
    reviewer
      .send_coordinator_task(stale, Some(&state), &executable, &executable)
      .await,
    Err(WorkspaceError::CoordinatorTaskChanged),
  );
  assert_eq!(
    reviewer
      .coordinator_task_status(coordinator_id, stale_id, Some(&state))
      .await
      .unwrap(),
    None
  );

  let current = reviewer.snapshot().await.unwrap();
  project
    .store
    .command(
      Some(&project.owner),
      Command::Revoke {
        name: "reviewer".into(),
      },
    )
    .unwrap();
  assert_eq!(
    reviewer
      .send_coordinator_task(
        make_request(current.board_revision),
        Some(&state),
        &executable,
        &executable
      )
      .await,
    Err(WorkspaceError::AccessRevoked),
  );
  assert_eq!(
    reviewer.private_coordinator(Some(&state)).await,
    Err(WorkspaceError::AccessRevoked)
  );
  host.stop().await;
}

#[tokio::test]
async fn coordinator_reads_require_the_original_saved_profile_and_pin() {
  let project = Project::new();
  let host = project.serve(0).await;
  let profile = project.profile("original-profile", &project.owner, &project.identity);
  let (owner, _) = WorkspaceConnection::open(&profile, host.port).await.unwrap();
  let state = project.directory.path().join("local-state");

  project.profile("original-profile", &project.owner, &certificate());
  assert_eq!(
    owner.private_coordinator(Some(&state)).await,
    Err(WorkspaceError::InvalidProfile)
  );
  assert_eq!(
    owner
      .coordinator_task_status(Uuid::new_v4(), Uuid::new_v4(), Some(&state))
      .await,
    Err(WorkspaceError::InvalidProfile),
  );
  host.stop().await;
}

#[cfg(unix)]
#[tokio::test]
async fn coordinator_operations_reject_another_members_directory_alias() {
  let project = Project::new();
  let host = project.serve(0).await;
  let profile = project.profile("reviewer-profile", &project.reviewer, &project.identity);
  let (reviewer, _) = WorkspaceConnection::open(&profile, host.port).await.unwrap();
  let state = project.directory.path().join("local-state");

  for scope in ["coordinators", "follow-ups"] {
    let directory = state.join(scope).join(project.owner.project_id.to_string());
    let owner = directory.join(project.owner.member_id.to_string());
    let reviewer_alias = directory.join(project.reviewer.member_id.to_string());
    std::fs::create_dir_all(&owner).unwrap();
    std::os::unix::fs::symlink(&owner, &reviewer_alias).unwrap();
    assert_eq!(
      reviewer
        .coordinator_task_status(Uuid::new_v4(), Uuid::new_v4(), Some(&state))
        .await,
      Err(WorkspaceError::InvalidStateDir),
    );
    std::fs::remove_file(reviewer_alias).unwrap();
  }
  host.stop().await;
}
