use super::*;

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
