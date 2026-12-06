use std::path::Path;

use super::*;
use crate::project::prepare;

pub(super) fn git(worktree: &Path, arguments: &[&str]) {
  let output = std::process::Command::new("git")
    .current_dir(worktree)
    .args([
      "-c",
      "user.name=Fixture",
      "-c",
      "user.email=fixture@example.invalid",
      "-c",
      "commit.gpgSign=false",
    ])
    .args(arguments)
    .output()
    .unwrap();
  assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}

pub(super) fn checkout(project: &Project) -> PathBuf {
  let checkout = project.directory.path().join("checkout");
  std::fs::create_dir(&checkout).unwrap();
  git(&checkout, &["init", "--initial-branch=dev"]);
  git(&checkout, &["commit", "--allow-empty", "-m", "fixture"]);
  checkout.canonicalize().unwrap()
}

fn local_selection(path: &Path, revision: u64) -> WorkspaceDispatchSelection {
  WorkspaceDispatchSelection {
    task: TASK.into(),
    provider: WorkspaceDispatchProvider::Grok,
    board_revision: revision,
    checkout: WorkspaceDispatchCheckout::Local {
      path: path.into(),
      base: "dev".into(),
      remote: None,
    },
  }
}

#[tokio::test]
async fn launch_preview_changes_neither_project_nor_local_state_and_stale_confirmation_recovers() {
  let project = Project::new();
  let checkout = checkout(&project);
  let state_root = project.directory.path().join("worker-state");
  let unused_executable = project.directory.path().join("not-an-executable");
  let host = project.serve(0).await;
  let owner_profile = project.profile("owner-profile", &project.owner, &project.identity);
  let reviewer_profile = project.profile("reviewer-profile", &project.reviewer, &project.identity);
  let (owner, initial) = WorkspaceConnection::open(&owner_profile, host.port).await.unwrap();
  let (reviewer, _) = WorkspaceConnection::open(&reviewer_profile, host.port).await.unwrap();
  let revision = initial.board_revision;
  assert_eq!(
    reviewer
      .preview_dispatch(local_selection(&checkout, revision), Some(&state_root))
      .await
      .err(),
    Some(WorkspaceError::DispatchUnassigned)
  );
  let preview = owner
    .preview_dispatch(local_selection(&checkout, revision), Some(&state_root))
    .await
    .unwrap();
  assert!(!state_root.exists());
  assert!(owner.snapshot().await.unwrap().jobs.is_empty());
  assert_eq!(preview.base_ref, "refs/heads/dev");
  assert_eq!(preview.assignee, "lead");
  assert_eq!(preview.head, preview.base_head);
  assert!(!preview.dirty);
  let displayed = serde_json::to_value(&preview).unwrap();
  assert!(displayed.get("target_fingerprint").is_none());
  assert!(displayed.get("git_common_dir").is_none());
  let request = preview.request_id;
  let before_confirmation = owner.dispatch_status(TASK, request, Some(&state_root)).await.unwrap();
  assert_eq!(
    serde_json::to_value(before_confirmation).unwrap(),
    json!({
      "task": TASK, "request_id": request, "job": null, "project": "not_admitted", "worker": "not_checked",
      "approval_saved": false
    })
  );
  assert!(!state_root.exists());
  std::fs::write(checkout.join("changed"), "new content").unwrap();
  assert_eq!(
    owner
      .confirm_dispatch(TASK, request, Some(&state_root), &unused_executable, &unused_executable)
      .await
      .err(),
    Some(WorkspaceError::DispatchChanged)
  );
  assert!(owner.snapshot().await.unwrap().jobs.is_empty());
  drop(owner);

  let (reopened, _) = WorkspaceConnection::open(&owner_profile, host.port).await.unwrap();
  let status = reopened
    .dispatch_status(TASK, request, Some(&state_root))
    .await
    .unwrap();
  assert_eq!(
    serde_json::to_value(status).unwrap(),
    json!({
      "task": TASK, "request_id": request, "job": null, "project": "not_admitted", "worker": "not_checked",
      "approval_saved": true
    })
  );
  assert!(
    !reviewer
      .dispatch_status(TASK, request, Some(&state_root))
      .await
      .unwrap()
      .approval_saved
  );
  assert_eq!(
    reopened
      .dispatch_status("another-task", request, Some(&state_root))
      .await
      .err(),
    Some(WorkspaceError::DispatchRequestUnavailable)
  );
  assert_eq!(
    reopened
      .confirm_dispatch(TASK, request, Some(&state_root), &unused_executable, &unused_executable)
      .await
      .err(),
    Some(WorkspaceError::DispatchChanged)
  );
  project.update_brief(revision, "Change the board after taking a preview.");
  assert_eq!(
    reopened
      .preview_dispatch(local_selection(&checkout, revision), Some(&state_root))
      .await
      .err(),
    Some(WorkspaceError::DispatchChanged)
  );
  assert!(reopened.snapshot().await.unwrap().jobs.is_empty());

  let file = state_root
    .join("workspace-dispatch")
    .join(project.owner.project_id.to_string())
    .join(project.owner.member_id.to_string())
    .join(format!("{request}.json"));
  std::fs::write(file, "invalid saved approval").unwrap();
  assert_eq!(
    reopened.dispatch_status(TASK, request, Some(&state_root)).await.err(),
    Some(WorkspaceError::DispatchRequestUnavailable)
  );

  let other_request = Uuid::new_v4();
  let fresh = reopened.snapshot().await.unwrap();
  project
    .store
    .command(
      Some(&project.owner),
      Command::AdmitJob {
        id: other_request,
        runner_id: Uuid::new_v4(),
        task: TASK.into(),
        expected_revision: fresh.board_revision,
        provider: "grok".into(),
        target: SharedTarget {
          repository: None,
          branch: preview.branch,
          head: preview.head,
          base_ref: preview.base_ref,
          base_head: preview.base_head,
          dirty: false,
        },
        preparation_revision: None,
      },
    )
    .unwrap();
  for client in [&reopened, &reviewer] {
    assert_eq!(
      client
        .dispatch_status(TASK, other_request, Some(&state_root))
        .await
        .err(),
      Some(WorkspaceError::DispatchRequestUnavailable)
    );
  }
  host.stop().await;
}

#[tokio::test]
async fn prepared_preview_resolves_only_the_exact_published_checkout_on_the_original_runner() {
  let project = Project::new();
  let checkout = checkout(&project);
  let root = project.directory.path().canonicalize().unwrap();
  let state_root = root.join("worker-state");
  let destination = root.join("prepared-checkout");
  let host = project.serve(0).await;
  let owner_profile = project.profile("owner-profile", &project.owner, &project.identity);
  let (owner, initial) = WorkspaceConnection::open(&owner_profile, host.port).await.unwrap();
  let selection = || prepare::Selection {
    task: TASK.into(),
    source: checkout.clone(),
    destination: destination.clone(),
    base: "dev".into(),
    branch: "review-export".into(),
    remote: None,
  };
  let preview = prepare::preview(&owner.client, &owner.credential, selection())
    .await
    .unwrap();
  let prepared = prepare::confirm(
    &owner.client,
    &owner.credential,
    &state_root,
    selection(),
    prepare::Confirmation {
      board_revision: preview.board_revision,
      request_id: preview.request_id,
      target_fingerprint: preview.target_fingerprint,
    },
  )
  .await
  .unwrap();
  project
    .store
    .command(
      Some(&project.owner),
      Command::PublishPreparedWorktree {
        task: TASK.into(),
        publication_id: prepare::publication_id(&project.owner, prepared.request_id),
        expected_board_revision: initial.board_revision,
        expected_preparation_revision: None,
        target: prepared.shared_target(),
      },
    )
    .unwrap();
  let shared = owner.snapshot().await.unwrap();
  let revision = shared.prepared_worktrees[0].revision;
  let choose = |revision| WorkspaceDispatchSelection {
    task: TASK.into(),
    provider: WorkspaceDispatchProvider::OpenCode,
    board_revision: shared.board_revision,
    checkout: WorkspaceDispatchCheckout::Prepared { revision },
  };
  let preview = owner
    .preview_dispatch(choose(revision), Some(&state_root))
    .await
    .unwrap();
  assert_eq!(preview.preparation_revision, Some(revision));
  assert_eq!(Path::new(&preview.checkout_path), destination);
  assert_eq!(preview.branch.as_deref(), Some("review-export"));
  assert_eq!(serde_json::to_value(preview).unwrap()["provider"], "opencode");
  assert_eq!(
    owner
      .preview_dispatch(choose(revision + 1), Some(&state_root))
      .await
      .err(),
    Some(WorkspaceError::DispatchChanged)
  );
  assert_eq!(
    owner
      .preview_dispatch(choose(revision), Some(&root.join("other-runner")))
      .await
      .err(),
    Some(WorkspaceError::DispatchTargetUnavailable)
  );
  assert!(owner.snapshot().await.unwrap().jobs.is_empty());
  host.stop().await;
}
