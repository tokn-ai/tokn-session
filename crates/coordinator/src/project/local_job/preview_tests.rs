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

#[tokio::test]
async fn unpinned_dispatch_after_handoff_requires_an_existing_receipt() -> Result<()> {
  use std::net::Ipv4Addr;
  use tokio::net::TcpListener;

  use crate::board::Task;
  use crate::project::transport::{TlsListener, router};
  use crate::project::{Change, Store};

  let directory = tempfile::tempdir()?;
  let root = directory.path().canonicalize()?;
  let store = Store::new(root.join("project.json"));
  let owner = Credential::generate(Uuid::new_v4(), Uuid::new_v4());
  let invitation = Credential::generate(owner.project_id, Uuid::new_v4());
  let recipient = Credential::generate(invitation.project_id, invitation.member_id);
  let task = Task::new("fixture", "owner", "Run the isolated task.")?;
  let brief = "Isolated dispatch fixture.";
  store.init(&owner, "owner", brief.into(), vec![task.clone()])?;
  store
    .command(
      Some(&owner),
      Command::Invite {
        name: "recipient".into(),
        invitation: Credential::from_bearer(&invitation.bearer()).unwrap(),
      },
    )
    .unwrap();
  store
    .command(
      None,
      Command::Join {
        invitation,
        credential: recipient,
      },
    )
    .unwrap();

  let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
  let port = socket.local_addr()?.port();
  let identity = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()])?;
  let client = Client::new(port, identity.cert.der())?;
  let listener = TlsListener::new(socket, identity.cert.der().to_vec(), identity.key_pair.serialize_der())?;
  let app = router(store.clone(), port);
  let server = tokio::spawn(async move { axum::serve(listener, app).await });
  let never_launch = root.join("unused-tokn-session");
  let local = LocalJobs::new(&client, &owner, &never_launch, &root.join("workers"))?;

  // Reproduce a launch interrupted after admission without starting a daemon.
  let target = WorktreeTarget {
    worktree: root.join("checkout"),
    git_common_dir: root.join("checkout/.git"),
    dirty: true,
    ..target()
  };
  std::fs::create_dir(&target.worktree)?;
  let job = Uuid::new_v4();
  let initial_run = dispatch::prepare(
    &local.runs.lock(&task.id)?,
    &Submission {
      task: &task.id,
      request_id: job,
      provider: "grok",
      target: target.clone(),
      prompt: &crate::compose_prompt(brief, &task, None)?,
    },
  )?;
  let daemon_request = initial_run
    .managed
    .context("fixture needs an exact dispatch binding")?
    .daemon_request_id;
  store
    .command(
      Some(&owner),
      Command::AdmitJob {
        id: job,
        runner_id: local.runs.runner_id()?,
        task: task.id.clone(),
        expected_revision: store.read()?.board_revision(),
        provider: "grok".into(),
        target: shared_target(&target, None),
        preparation_revision: None,
      },
    )
    .unwrap();
  store
    .command(
      Some(&owner),
      Command::Update {
        expected_revision: store.read()?.board_revision(),
        change: Change::Handoff {
          task: task.id.clone(),
          to: "recipient".into(),
          note: "Continue on the recipient's runner.".into(),
        },
      },
    )
    .unwrap();

  let retry = || DispatchArgs {
    cwd: target.worktree.clone(),
    request_id: Some(job),
    preview: false,
    ..args()
  };
  let rejected = local
    .dispatch_with_grant(
      retry(),
      None,
      None,
      true,
      async |run| {
        assert_eq!(run.managed.as_ref().unwrap().daemon_request_id, daemon_request);
        Ok(false)
      },
      async |_| panic!("an unfinished dispatch must not start observing after handoff"),
    )
    .await
    .unwrap_err();
  assert_eq!(rejected.to_string(), "Task fixture is assigned to recipient");

  let recovered = local
    .dispatch_with_grant(
      retry(),
      None,
      None,
      true,
      async |run| {
        assert_eq!(run.managed.as_ref().unwrap().daemon_request_id, daemon_request);
        Ok(true)
      },
      async |id| {
        assert_eq!(id, job);
        Ok(())
      },
    )
    .await?;
  assert_eq!(recovered.id, job);
  assert_eq!(recovered.target, shared_target(&target, None));
  server.abort();
  Ok(())
}
