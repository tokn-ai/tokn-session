use std::{fs, process::Command};

use crate::worktree::{Registration, registration};

use super::*;

fn git(root: &Path, arguments: &[&str]) -> Result<()> {
  let output = Command::new("git").arg("-C").arg(root).args(arguments).output()?;
  ensure!(output.status.success(), "Git fixture failed ({arguments:?})");
  Ok(())
}

#[tokio::test]
async fn pending_git_creation_and_completed_receipt_recover_without_the_host() -> Result<()> {
  let target_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target");
  fs::create_dir_all(&target_dir)?;
  let root = tempfile::tempdir_in(target_dir)?;
  let root = root.path().canonicalize()?;
  let source = root.join("source");
  let destination = root.join("prepared");
  fs::create_dir(&source)?;
  git(&source, &["init", "-q", "-b", "dev"])?;
  git(&source, &["config", "core.hooksPath", "nonexistent-hooks"])?;
  git(
    &source,
    &["remote", "add", "origin", "https://github.com/example/fixture.git"],
  )?;
  let fork = "https://github.com/example-fork/fixture.git";
  git(&source, &["remote", "set-url", "--push", "origin", fork])?;
  git(
    &source,
    &[
      "-c",
      "user.name=Swarm Fixture",
      "-c",
      "user.email=fixture@example.invalid",
      "-c",
      "commit.gpgsign=false",
      "commit",
      "-q",
      "--allow-empty",
      "-m",
      "Fixture base",
    ],
  )?;

  let credential = Credential::generate(Uuid::new_v4(), Uuid::new_v4());
  let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()])?;
  let client = Client::new(1, cert.cert.der().as_ref())?;
  let state = root.join("state");
  let select = || Selection {
    task: "fixture".into(),
    source: source.clone(),
    destination: destination.clone(),
    base: "dev".into(),
    branch: "worker/fixture".into(),
    remote: None,
  };
  let unsupported = Selection {
    branch: "worker/ﬁxture".into(),
    ..select()
  };
  assert!(unsupported.inspect().is_err());
  let selection = select();
  let target = selection.inspect()?;
  let request_id = Uuid::new_v4();
  let fingerprint = selection.fingerprint(&credential, 4, request_id, &target)?;
  let confirm_intent = || Confirmation {
    board_revision: 4,
    request_id,
    target_fingerprint: fingerprint.clone(),
  };
  let path = state
    .join("worktree-preparations")
    .join(credential.project_id.to_string())
    .join(credential.member_id.to_string())
    .join(format!("{request_id}.json"));
  let pending = update_private_json(&path, MAX_PREPARATION_BYTES, |_: Option<Preparation>| {
    Ok(Preparation {
      selection,
      confirmation: confirm_intent(),
      target,
      prepared: None,
    })
  })
  .map_err(anyhow::Error::msg)?;
  // Interrupt after Git creates the worktree but before the receipt is saved.
  pending.target.create(request_id)?;
  assert!(verified_target(&state, &credential, "fixture", request_id).is_err());

  let first = confirm(&client, &credential, &state, select(), confirm_intent()).await?;
  assert_eq!(first.task, "fixture");
  assert_eq!(first.request_id, request_id);
  assert_eq!(first.target.head, pending.target.base_head);
  assert_eq!(registration(&first.target)?, Registration::Linked);
  let verified = verified_target(&state, &credential, "fixture", request_id)?;
  assert_eq!(verified.target, first.target);
  assert_eq!(verified.shared_target().repository.as_deref(), Some("example/fixture"));
  assert!(serde_json::to_value(&first)?.get("repository").is_none());
  let teammate = Credential::generate(credential.project_id, Uuid::new_v4());
  assert!(verified_target(&state, &teammate, "fixture", request_id).is_err());
  assert!(verified_target(&state, &credential, "other-task", request_id).is_err());
  assert!(verified_target(&state, &credential, "fixture", Uuid::new_v4()).is_err());
  let alias = publication_id(&credential, request_id);
  assert_eq!(alias, publication_id(&credential, request_id));
  assert_ne!(alias, request_id);
  assert_ne!(alias, publication_id(&teammate, request_id));

  let destination_arg = destination.to_str().context("Invalid fixture destination")?;
  git(&source, &["worktree", "lock", destination_arg])?;
  assert_eq!(
    verified_target(&state, &credential, "fixture", request_id)?.target,
    first.target
  );
  git(&source, &["worktree", "unlock", destination_arg])?;

  let untracked = destination.join("unfinished.txt");
  fs::write(&untracked, "unfinished work")?;
  assert!(verified_target(&state, &credential, "fixture", request_id).is_err());
  fs::remove_file(untracked)?;
  git(
    &source,
    &[
      "remote",
      "set-url",
      "--push",
      "origin",
      "https://github.com/example/elsewhere.git",
    ],
  )?;
  assert!(verified_target(&state, &credential, "fixture", request_id).is_err());
  git(&source, &["remote", "set-url", "--push", "origin", fork])?;
  git(&source, &["update-ref", "-d", "refs/heads/dev"])?;
  assert!(verified_target(&state, &credential, "fixture", request_id).is_err());
  git(&source, &["update-ref", "refs/heads/dev", &first.target.base_head])?;
  assert_eq!(
    verified_target(&state, &credential, "fixture", request_id)?.target,
    first.target
  );

  let moved = root.join("relocated");
  git(
    &source,
    &[
      "worktree",
      "move",
      destination_arg,
      moved.to_str().context("Invalid fixture destination")?,
    ],
  )?;
  assert!(verified_target(&state, &credential, "fixture", request_id).is_err());

  let replay = confirm(&client, &credential, &state, select(), confirm_intent()).await?;
  assert_eq!(serde_json::to_value(first)?, serde_json::to_value(replay)?);
  assert!(!destination.exists());
  let changed = Selection {
    branch: "another-branch".into(),
    ..select()
  };
  assert!(
    confirm(&client, &credential, &state, changed, confirm_intent())
      .await
      .err()
      .context("Conflicting request succeeded")?
      .to_string()
      .contains("different worktree preparation")
  );
  Ok(())
}
