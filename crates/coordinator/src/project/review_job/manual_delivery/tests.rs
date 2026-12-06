use crate::{
  managed::SessionStatus,
  runs::{ManagedRun, Outcome, Run},
  worktree::WorktreeTarget,
};

use super::*;

const NOTE: &str = "Review this synthetic fix.";
const SESSION: &str = "private-fixture-native-session";

fn fixture(root: &Path) -> Result<(AttemptFile, Run, Receipt, SharedReviewLink, FeedbackView)> {
  let scope = Scope {
    project: Uuid::new_v4(),
    owner: Uuid::new_v4(),
    runner: Uuid::new_v4(),
    job: Uuid::new_v4(),
    feedback: Uuid::new_v4(),
  };
  let base = "1".repeat(40);
  let head = "2".repeat(40);
  let checkout = root.join("private-fixture-checkout");
  let target = WorktreeTarget {
    worktree: checkout.clone(),
    git_common_dir: root.join("private-fixture-git-dir"),
    branch: Some("reviewed-work".into()),
    head: head.clone(),
    base_ref: "refs/heads/dev".into(),
    base_head: base.clone(),
    dirty: false,
  };
  let receipt = Receipt {
    revision: 2,
    request_id: Uuid::new_v4(),
    project_id: "private-fixture-daemon-project".into(),
    provider: "grok".into(),
    status: SessionStatus::Idle,
    session_id: Some("private-fixture-native-id".into()),
    session_key: Some(SESSION.into()),
    creation_phase: None,
    creation_input_state: None,
    message: None,
    last_turn_error: None,
  };
  let run = Run {
    task_id: "reviewed-work".into(),
    attempt: 1,
    cwd: checkout,
    started_at_ms: 0,
    outcome: Outcome::Managed,
    session_id: None,
    response: None,
    error: None,
    managed: Some(ManagedRun {
      request_id: scope.job,
      daemon_request_id: receipt.request_id,
      provider: receipt.provider.clone(),
      target,
      prompt_digest: "fixture-starting-input".into(),
      receipt: Some(receipt.clone()),
      review: None,
    }),
  };
  let link = SharedReviewLink {
    repository_id: 42,
    repository: "fixture/reviewed-work".into(),
    number: 7,
    base_branch: "dev".into(),
    head_branch: "reviewed-work".into(),
  };
  let item = FeedbackView {
    id: scope.feedback,
    author: Uuid::new_v4(),
    epoch: 4,
    base_sha: base,
    head_sha: head,
    revision: 1,
    note: NOTE.into(),
    route_to_worker: false,
    delivery: FeedbackDelivery::Pending,
  };
  Ok((AttemptFile::new(root, scope)?, run, receipt, link, item))
}

#[tokio::test]
async fn prepared_claim_reuses_its_action_until_the_project_revision_changes() -> Result<()> {
  let directory = tempfile::tempdir()?;
  let (files, run, receipt, link, mut item) = fixture(directory.path())?;
  let prompt = feedback_prompt(&link, &item);
  let attempt = files.prepare(&run, &receipt, &link, &item, &prompt)?;

  // The next process can still see the original host revision after the first claim request failed.
  let files = AttemptFile::new(directory.path(), files.scope)?;
  let retry = files.prepare(&run, &receipt, &link, &item, &prompt)?;
  assert_eq!(retry.action_id, attempt.action_id);
  assert!(retry == attempt);
  assert!(
    files
      .prepare(&run, &receipt, &link, &item, "Some different prompt")
      .is_err()
  );
  assert!(files.read()?.is_some_and(|saved| saved == attempt));

  // The old claim may commit late. A prepared action can prove no native send was started.
  let mut saved = files.read()?.unwrap();
  item.revision += 1;
  item.delivery = FeedbackDelivery::Claimed {
    action_id: attempt.action_id,
  };
  saved.verify_feedback(&link, &item)?;
  assert_eq!(
    saved
      .recover_outcome(async |_, _| panic!("a prepared action must not query the daemon"))
      .await?,
    Some(DeliveryOutcome::NotSent),
  );
  files.remember(&mut saved, DeliveryOutcome::NotSent)?;
  item.revision += 1;
  item.delivery = FeedbackDelivery::NotSent {
    action_id: attempt.action_id,
  };
  let next = files.prepare(&run, &receipt, &link, &item, &prompt)?;
  assert_ne!(next.action_id, attempt.action_id);
  assert!(files.read()?.is_some_and(|saved| saved == next));
  Ok(())
}

#[tokio::test]
async fn lost_native_reply_recovers_the_exact_default_mode_and_retains_settlement() -> Result<()> {
  let directory = tempfile::tempdir()?;
  let (files, run, receipt, link, item) = fixture(directory.path())?;
  let prompt = feedback_prompt(&link, &item);
  let mut attempt = files.prepare(&run, &receipt, &link, &item, &prompt)?;
  files.set_phase(&mut attempt, Phase::MayHaveSubmitted)?;

  let files = AttemptFile::new(directory.path(), files.scope)?;
  let mut attempt = files.read()?.unwrap();
  let native_fingerprint = follow_up_fingerprints(attempt.action_id, &prompt, None)?.daemon;
  let automatic_fingerprint = follow_up_fingerprints(attempt.action_id, &prompt, Some(Delivery::Prompt))?.daemon;
  assert_ne!(native_fingerprint, automatic_fingerprint);
  for status in [ActionStatus::Unknown, ActionStatus::Pending] {
    assert_eq!(
      attempt
        .recover_outcome(async |request, input| {
          assert_eq!(request, attempt.action_id);
          assert_eq!(input, native_fingerprint);
          Ok(status)
        })
        .await?,
      None,
    );
  }
  assert!(
    files
      .read()?
      .is_some_and(|saved| saved.phase == Phase::MayHaveSubmitted)
  );
  assert_eq!(
    attempt.recover_outcome(async |_, _| Ok(ActionStatus::NotSent)).await?,
    Some(DeliveryOutcome::NotSent),
  );
  let outcome = attempt
    .recover_outcome(async |_, _| Ok(ActionStatus::Accepted))
    .await?
    .unwrap();
  files.remember(&mut attempt, outcome)?;

  // The confirmed daemon result survived a second process loss before reporting to the host.
  let files = AttemptFile::new(directory.path(), files.scope)?;
  let mut saved = files.read()?.unwrap();
  assert_eq!(
    saved
      .recover_outcome(async |_, _| panic!("a saved acceptance must work while the daemon is offline"))
      .await?,
    Some(DeliveryOutcome::Delivered),
  );
  assert!(files.remember(&mut saved, DeliveryOutcome::NotSent).is_err());
  let json = std::fs::read_to_string(&files.path)?;
  for private in [
    NOTE,
    SESSION,
    "private-fixture-daemon-project",
    "private-fixture-checkout",
    "private-fixture-git-dir",
  ] {
    assert!(!json.contains(private));
  }
  Ok(())
}

#[test]
fn recovery_binding_rejects_another_runner_checkout_session_or_review() -> Result<()> {
  let directory = tempfile::tempdir()?;
  let (files, mut run, mut receipt, mut link, mut item) = fixture(directory.path())?;
  let attempt = files.prepare(&run, &receipt, &link, &item, &feedback_prompt(&link, &item))?;

  attempt.verify_worker(files.scope, &run)?;
  let other = Scope {
    runner: Uuid::new_v4(),
    ..files.scope
  };
  assert!(AttemptFile::new(directory.path(), other)?.read().is_err());
  assert!(attempt.verify_worker(other, &run).is_err());

  attempt.verify_session(&receipt)?;
  receipt.revision += 1;
  receipt.status = SessionStatus::Running;
  attempt.verify_session(&receipt)?;
  receipt.session_key = Some("unrelated native worker".into());
  assert!(attempt.verify_session(&receipt).is_err());

  // Shared status can change while the exact original note remains recoverable.
  item.revision += 1;
  item.delivery = FeedbackDelivery::Uncertain {
    action_id: attempt.action_id,
  };
  attempt.verify_feedback(&link, &item)?;
  link.number += 1;
  assert!(attempt.verify_feedback(&link, &item).is_err());
  link.number -= 1;
  item.epoch += 1;
  assert!(attempt.verify_feedback(&link, &item).is_err());

  run.managed.as_mut().unwrap().target.worktree.push("other");
  assert!(attempt.verify_worker(files.scope, &run).is_err());
  Ok(())
}

#[test]
fn contradictory_shared_result_cannot_reopen_a_confirmed_delivery() -> Result<()> {
  let directory = tempfile::tempdir()?;
  let (files, run, receipt, link, mut item) = fixture(directory.path())?;
  let prompt = feedback_prompt(&link, &item);
  let mut attempt = files.prepare(&run, &receipt, &link, &item, &prompt)?;
  files.set_phase(&mut attempt, Phase::MayHaveSubmitted)?;

  item.revision += 2;
  let sent = FeedbackDelivery::Delivered {
    action_id: attempt.action_id,
  };
  item.delivery = FeedbackDelivery::NotSent {
    action_id: attempt.action_id,
  };
  attempt.confirm_shared_outcome(sent)?;
  attempt.confirm_shared_outcome(item.delivery)?;

  files.remember(&mut attempt, DeliveryOutcome::Delivered)?;
  let saved = files.read()?.unwrap();
  saved.confirm_shared_outcome(sent)?;
  assert!(saved.confirm_shared_outcome(item.delivery).is_err());
  assert!(files.prepare(&run, &receipt, &link, &item, &prompt).is_err());
  assert!(files.read()?.is_some_and(|saved| saved == attempt));
  Ok(())
}

#[cfg(unix)]
#[test]
fn private_record_refuses_a_redirected_directory_or_file() -> Result<()> {
  let directory = tempfile::tempdir()?;
  let (files, _, _, _, _) = fixture(directory.path())?;
  let target = tempfile::tempdir()?;
  std::os::unix::fs::symlink(target.path(), directory.path().join("feedback-delivery"))?;
  assert!(AttemptFile::new(directory.path(), files.scope).is_err());

  std::fs::remove_file(directory.path().join("feedback-delivery"))?;
  std::fs::create_dir_all(files.path.parent().unwrap())?;
  let target_file = target.path().join("existing.json");
  std::fs::write(&target_file, "{}")?;
  std::os::unix::fs::symlink(target_file, &files.path)?;
  assert!(AttemptFile::new(directory.path(), files.scope)?.read().is_err());
  Ok(())
}
