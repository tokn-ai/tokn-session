use super::*;

fn args() -> DispatchArgs {
  DispatchArgs {
    task: "fixture".into(),
    source: "grok".into(),
    cwd: "checkout".into(),
    base: "dev".into(),
    expect_head: None,
    at: None,
    remote: Some("origin".into()),
    request_id: None,
    preview: true,
    expect_target: None,
    prepared: None,
  }
}

fn target() -> WorktreeTarget {
  WorktreeTarget {
    worktree: "fixture/checkout".into(),
    git_common_dir: "fixture/repo/.git".into(),
    branch: Some("feature".into()),
    head: "1".repeat(40),
    base_ref: "refs/heads/dev".into(),
    base_head: "2".repeat(40),
    dirty: false,
  }
}

#[test]
fn preview_fingerprint_binds_the_request_profile_board_and_repository() -> Result<()> {
  let preview = args();
  let target = target();
  let credential = Credential::generate(Uuid::from_u128(1), Uuid::from_u128(2));
  let request = Uuid::from_u128(3);
  let revision = 4;
  let repository = Some("fixture-org/fixture-repo");
  let baseline = preview.fingerprint(&credential, revision, request, &target, repository, None)?;

  for (name, changed) in [
    (
      "task",
      DispatchArgs {
        task: "different-task".into(),
        ..args()
      },
    ),
    (
      "provider",
      DispatchArgs {
        source: "pi".into(),
        ..args()
      },
    ),
    (
      "remote",
      DispatchArgs {
        remote: Some("upstream".into()),
        ..args()
      },
    ),
  ] {
    assert_ne!(
      baseline,
      changed.fingerprint(&credential, revision, request, &target, repository, None)?,
      "{name}"
    );
  }
  for (name, changed) in [
    (
      "project",
      Credential::generate(Uuid::from_u128(5), credential.member_id),
    ),
    (
      "member",
      Credential::generate(credential.project_id, Uuid::from_u128(6)),
    ),
  ] {
    assert_ne!(
      baseline,
      preview.fingerprint(&changed, revision, request, &target, repository, None)?,
      "{name}"
    );
  }
  assert_ne!(
    baseline,
    preview.fingerprint(&credential, revision + 1, request, &target, repository, None)?
  );
  assert_ne!(
    baseline,
    preview.fingerprint(&credential, revision, Uuid::from_u128(7), &target, repository, None)?
  );
  assert_ne!(
    baseline,
    preview.fingerprint(
      &credential,
      revision,
      request,
      &target,
      Some("fixture-org/another-repo"),
      None,
    )?
  );

  let launch = DispatchArgs {
    at: Some(revision),
    request_id: Some(request),
    preview: false,
    expect_target: Some(baseline.clone()),
    ..preview
  };
  let refreshed = Credential::generate(credential.project_id, credential.member_id);
  assert_eq!(
    baseline,
    launch.fingerprint(&refreshed, revision, request, &target, repository, None)?
  );
  Ok(())
}

#[test]
fn preview_fingerprint_binds_all_resolved_checkout_fields() -> Result<()> {
  let args = args();
  let target = target();
  let credential = Credential::generate(Uuid::from_u128(1), Uuid::from_u128(2));
  let request = Uuid::from_u128(3);
  let baseline = args.fingerprint(&credential, 4, request, &target, None, None)?;

  for (name, changed) in [
    (
      "worktree",
      WorktreeTarget {
        worktree: "fixture/other-checkout".into(),
        ..target.clone()
      },
    ),
    (
      "common Git directory",
      WorktreeTarget {
        git_common_dir: "fixture/other-repo/.git".into(),
        ..target.clone()
      },
    ),
    (
      "branch",
      WorktreeTarget {
        branch: None,
        ..target.clone()
      },
    ),
    (
      "head commit",
      WorktreeTarget {
        head: "3".repeat(40),
        ..target.clone()
      },
    ),
    (
      "base ref",
      WorktreeTarget {
        base_ref: "refs/remotes/origin/dev".into(),
        ..target.clone()
      },
    ),
    (
      "base commit",
      WorktreeTarget {
        base_head: "4".repeat(40),
        ..target.clone()
      },
    ),
    ("dirty state", WorktreeTarget { dirty: true, ..target }),
  ] {
    assert_ne!(
      baseline,
      args.fingerprint(&credential, 4, request, &changed, None, None)?,
      "{name}"
    );
  }
  Ok(())
}

#[test]
fn preview_fingerprint_pins_the_private_receipt_and_publication_revision() -> Result<()> {
  let mut launch = args();
  let target = target();
  let credential = Credential::generate(Uuid::from_u128(1), Uuid::from_u128(2));
  let request = Uuid::from_u128(3);
  let plain = launch.fingerprint(&credential, 4, request, &target, None, None)?;
  launch.prepared = Some(Uuid::from_u128(5));
  let prepared = launch.fingerprint(&credential, 4, request, &target, None, Some(6))?;
  assert_ne!(plain, prepared);
  assert_ne!(
    prepared,
    launch.fingerprint(&credential, 4, request, &target, None, Some(7))?
  );
  launch.prepared = Some(Uuid::from_u128(8));
  assert_ne!(
    prepared,
    launch.fingerprint(&credential, 4, request, &target, None, Some(6))?
  );
  Ok(())
}

#[test]
fn checkout_confirmation_rejects_changed_cleanliness_or_repository() -> Result<()> {
  let checkout = tempfile::tempdir()?;
  let git = checkout.path().join(".git");
  std::fs::create_dir_all(git.join("objects"))?;
  std::fs::create_dir_all(git.join("refs"))?;
  std::fs::write(git.join("HEAD"), "ref: refs/heads/feature\n")?;
  std::fs::write(
    git.join("config"),
    concat!(
      "[core]\nrepositoryformatversion = 0\n",
      "[remote \"origin\"]\nurl = https://github.com/fixture-org/fixture-repo.git\n",
      "[remote \"review\"]\nurl = git@github.com:fixture-org/review-repo.git\n",
    ),
  )?;
  let target = WorktreeTarget {
    worktree: checkout.path().to_owned(),
    git_common_dir: git,
    ..target()
  };
  let accepted = Some("fixture-org/review-repo");
  verify_preview_checkout(&target, false, Some("review"), accepted)?;
  assert!(
    verify_preview_checkout(&target, true, Some("review"), accepted)
      .unwrap_err()
      .to_string()
      .contains("cleanliness changed")
  );
  assert!(
    verify_preview_checkout(&target, false, Some("origin"), accepted)
      .unwrap_err()
      .to_string()
      .contains("repository changed")
  );
  Ok(())
}
