use crate::project::integration_close::IntegrationPin;

use super::*;

#[tokio::test]
async fn integration_attention_retains_each_reviewed_pair_and_completion_is_shared_after_confirmation() {
  let project = Project::new();
  let job = Uuid::new_v4();
  let runner = Uuid::new_v4();
  let base = "a".repeat(40);
  let later_base = "b".repeat(40);
  let head = "c".repeat(40);
  let merge = "d".repeat(40);
  let link = SharedReviewLink {
    repository_id: 9,
    repository: "fixture/export".into(),
    number: 42,
    base_branch: "dev".into(),
    head_branch: TASK.into(),
  };
  project
    .store
    .command(
      Some(&project.owner),
      Command::AdmitJob {
        id: job,
        runner_id: runner,
        task: TASK.into(),
        provider: "grok".into(),
        preparation_revision: None,
        expected_revision: project.store.read().unwrap().board_revision(),
        target: SharedTarget {
          repository: Some(link.repository.clone()),
          branch: Some(TASK.into()),
          head: head.clone(),
          base_ref: "refs/heads/dev".into(),
          base_head: base.clone(),
          dirty: false,
        },
      },
    )
    .unwrap();
  project
    .store
    .command(
      Some(&project.owner),
      Command::LinkReview {
        job,
        link: link.clone(),
      },
    )
    .unwrap();
  let publish = |expected_revision, base_sha: String, merged: bool| {
    let Reply::Review(Some(view)) = project
      .store
      .command(
        Some(&project.reviewer),
        Command::PublishReview {
          job,
          expected_revision,
          evidence: ReviewEvidence {
            base_sha,
            head_sha: head.clone(),
            ci: CiState::Passing,
            failure_diagnostics: None,
            open: !merged,
            draft: false,
            merged,
            merge_commit: merged.then(|| merge.clone()),
          },
        },
      )
      .unwrap()
    else {
      panic!("expected a shared review")
    };
    view
  };
  let selected = publish(1, base.clone(), false);
  let second = publish(selected.revision, later_base.clone(), false);
  let merged = publish(second.revision, "e".repeat(40), true);
  assert!(merged.epoch > second.epoch);

  let host = project.serve(0).await;
  let owner_profile = project.profile("owner-profile", &project.owner, &project.identity);
  let reviewer_profile = project.profile("reviewer-profile", &project.reviewer, &project.identity);
  let (owner, initial) = WorkspaceConnection::open(&owner_profile, host.port).await.unwrap();
  let (reviewer, other) = WorkspaceConnection::open(&reviewer_profile, host.port).await.unwrap();
  let mut candidates: Vec<_> = initial
    .attention
    .iter()
    .filter_map(|item| item.integration.as_ref())
    .collect();
  candidates.sort_by_key(|pin| pin.epoch);
  assert_eq!(candidates.len(), 2);
  assert_eq!(candidates[0].base_sha, base);
  assert_eq!(candidates[1].base_sha, later_base);
  assert!(
    candidates
      .iter()
      .all(|pin| pin.job == job && pin.head_sha == head && pin.merge_commit == merge)
  );
  assert!(other.attention.iter().all(|item| item.integration.is_none()));
  let selection = WorkspaceIntegrationSelection {
    task: TASK.into(),
    board_revision: initial.board_revision,
    pin: candidates[0].clone(),
    link: link.clone().into(),
  };
  let request = WorkspaceIntegrationConfirmRequest {
    request_id: Uuid::new_v4(),
    selection: selection.clone(),
  };
  assert_eq!(
    owner.integration_completion_status(selection.clone()).await.unwrap(),
    None
  );
  assert!(matches!(
    reviewer.preview_integration_completion(selection.clone()).await,
    Err(WorkspaceError::IntegrationNotAssignee)
  ));
  let stale = WorkspaceIntegrationSelection {
    board_revision: initial.board_revision + 1,
    ..selection.clone()
  };
  assert!(matches!(
    owner.preview_integration_completion(stale).await,
    Err(WorkspaceError::IntegrationChanged)
  ));
  assert_eq!(
    owner.confirm_integration_completion(request.clone()).await,
    Err(WorkspaceError::IntegrationUnavailable)
  );
  assert!(!owner.snapshot().await.unwrap().tasks[0].completed);

  // Simulate a prior command that the project accepted before the desktop saw its reply.
  let pin = IntegrationPin {
    job,
    epoch: selected.epoch,
    base_sha: base,
    head_sha: head,
    merge_commit: merge,
  };
  project
    .store
    .command(
      Some(&project.owner),
      Command::CompleteIntegrated {
        task: TASK.into(),
        expected_board_revision: initial.board_revision,
        integration: pin,
      },
    )
    .unwrap();
  let completed = owner.watch(initial.revision).await.unwrap().unwrap();
  assert!(completed.tasks[0].completed);
  assert!(completed.attention.iter().all(|item| item.integration.is_none()));
  let [saved] = completed.integration_completions.as_slice() else {
    panic!("expected a shared completion")
  };
  assert_eq!(saved.integration, selection.pin);
  assert_eq!(saved.completed_by, completed.member_id);
  assert_eq!(serde_json::to_value(saved).unwrap()["link"].get("repository_id"), None);
  assert_eq!(
    owner.confirm_integration_completion(request.clone()).await.unwrap(),
    *saved
  );
  assert_eq!(
    reviewer.integration_completion_status(selection.clone()).await.unwrap(),
    Some(saved.clone())
  );
  assert_eq!(
    reviewer.confirm_integration_completion(request).await,
    Err(WorkspaceError::IntegrationNotAssignee)
  );
  let mut wrong = selection;
  wrong.link.number += 1;
  assert_eq!(
    owner.integration_completion_status(wrong).await,
    Err(WorkspaceError::IntegrationChanged)
  );
  host.stop().await;
}
