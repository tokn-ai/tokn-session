use std::{fs, os::unix::fs::PermissionsExt};

use crate::forge::ReviewAuth;

use super::*;

const BASE: &str = "1111111111111111111111111111111111111111";
const PREVIOUS: &str = "2222222222222222222222222222222222222222";
const CURRENT: &str = "3333333333333333333333333333333333333333";
const PRIVATE_TOKEN: &str = "fixture-review-account-token";
const PRIVATE_COMMENT: &str = "fixture-private-comment-body";

fn publish_review_history(project: &Project) -> Uuid {
  let job = Uuid::new_v4();
  project
    .store
    .command(
      Some(&project.owner),
      Command::AdmitJob {
        id: job,
        runner_id: Uuid::new_v4(),
        task: TASK.into(),
        expected_revision: project.store.read().unwrap().board_revision(),
        provider: "grok".into(),
        target: SharedTarget {
          repository: Some("example/export".into()),
          branch: Some(TASK.into()),
          head: BASE.into(),
          base_ref: "refs/heads/dev".into(),
          base_head: BASE.into(),
          dirty: false,
        },
        preparation_revision: None,
      },
    )
    .unwrap();
  project
    .store
    .command(
      Some(&project.owner),
      Command::LinkReview {
        job,
        link: SharedReviewLink {
          repository_id: 9,
          repository: "example/export".into(),
          number: 42,
          base_branch: "dev".into(),
          head_branch: TASK.into(),
        },
      },
    )
    .unwrap();
  for (expected_revision, head, ci) in [(1, PREVIOUS, CiState::Failing), (2, CURRENT, CiState::Passing)] {
    project
      .store
      .command(
        Some(&project.reviewer),
        Command::PublishReview {
          job,
          expected_revision,
          evidence: ReviewEvidence {
            base_sha: BASE.into(),
            head_sha: head.into(),
            ci,
            failure_diagnostics: None,
            open: true,
            draft: false,
            merged: false,
            merge_commit: None,
          },
        },
      )
      .unwrap();
  }
  job
}

fn pin(epoch: u64, head: &str) -> WorkspaceReviewPin {
  WorkspaceReviewPin {
    epoch,
    base_sha: BASE.into(),
    head_sha: head.into(),
  }
}

fn forge_executable(directory: &Path) -> anyhow::Result<PathBuf> {
  let gh = directory.join("gh-fixture");
  fs::write(
    &gh,
    r#"#!/bin/sh
set -eu
fixture=${0%/*}
if [ "$*" = 'auth token --hostname github.com' ]; then
  cat "$fixture/token"
  exit
fi
test "$GH_TOKEN" = "$(cat "$fixture/token")"
test "$1" = api
shift
media=
for arg do
  case "$arg" in
    'Accept: '*) media=${arg#Accept: } ;;
  esac
  route=$arg
done
case "$route" in
  user) printf '%s\n' '{"id":987654}' ;;
  repos/example/export) printf '%s\n' '{"id":9,"full_name":"example/export"}' ;;
  repos/example/export/pulls/42)
    if [ "$media" = application/vnd.github.diff ]; then
      if [ -f "$fixture/pull_patch_moved" ]; then
        printf '%s\n' 'transient other pull request patch'
      else
        printf '%s\n' 'current pull request patch'
      fi
    elif [ -f "$fixture/comments_seen" ] && [ -f "$fixture/pull_moved.json" ]; then
      cat "$fixture/pull_moved.json"
    else
      cat "$fixture/pull.json"
    fi
    ;;
  'repos/example/export/pulls/42/comments?per_page=100')
    : >"$fixture/comments_seen"
    cat "$fixture/comments.json"
    ;;
  repos/example/export/compare/*)
    if [ "$route" = "$(cat "$fixture/compare_route")" ]; then
      printf '%s\n' 'retained commit comparison patch'
    else
      test "$route" = "$(cat "$fixture/current_compare_route")"
      printf '%s\n' 'current pull request patch'
    fi
    ;;
  *) exit 1 ;;
esac
"#,
  )?;
  fs::set_permissions(&gh, fs::Permissions::from_mode(0o700))?;
  fs::write(directory.join("token"), PRIVATE_TOKEN)?;
  let repository = json!({"id":9, "full_name":"example/export"});
  fs::write(
    directory.join("pull.json"),
    serde_json::to_vec(&json!({
      "number":42, "title":"Fixture review", "html_url":"https://example.invalid/pr", "state":"open",
      "draft":false, "merged":false,
      "base":{"ref":"dev", "sha":BASE, "repo":repository},
      "head":{"ref":TASK, "sha":CURRENT, "repo":repository},
    }))?,
  )?;
  fs::write(
    directory.join("comments.json"),
    serde_json::to_vec(&json!([[
      {
        "id":9_007_199_254_740_993_u64, "path":"export.rs", "body":PRIVATE_COMMENT, "user":{"login":"fixture"},
        "html_url":"https://example.invalid/private-comment", "pull_request_review_id":126,
        "commit_id":CURRENT, "original_commit_id":PREVIOUS, "original_line":7, "original_start_line":5,
        "line":null, "side":"RIGHT",
      },
      {
        "id":9_007_199_254_740_995_u64, "in_reply_to_id":9_007_199_254_740_993_u64,
        "path":"export.rs", "body":"Please handle the failure.", "user":null,
        "commit_id":CURRENT, "original_commit_id":CURRENT, "side":"LEFT", "line":4, "start_side":"LEFT", "start_line":2,
        "original_line":4, "original_start_line":2,
      },
    ]]))?,
  )?;
  fs::write(
    directory.join("compare_route"),
    format!("repos/example/export/compare/{BASE}...{PREVIOUS}"),
  )?;
  fs::write(
    directory.join("current_compare_route"),
    format!("repos/example/export/compare/{BASE}...{CURRENT}"),
  )?;
  Ok(gh)
}

#[tokio::test]
async fn review_history_and_documents_preserve_the_selected_revision_without_sharing_forge_data() -> anyhow::Result<()>
{
  let project = Project::new();
  let job = publish_review_history(&project);
  let profile = project.profile("reviewer", &project.reviewer, &project.identity);
  let host = project.serve(0).await;
  let (reviewer, snapshot) = WorkspaceConnection::open(&profile, host.port).await?;
  let project_before = fs::read(&project.store.path)?;
  let history = reviewer.review_history(job).await?;
  assert_eq!(history.job, job);
  assert_eq!(history.current_epoch, 2);
  assert_eq!(history.link.repository, "example/export");
  assert_eq!(history.revisions.len(), 2);
  assert_eq!(history.revisions[0].evidence.head_sha, CURRENT);
  assert_eq!(history.revisions[1].evidence.head_sha, PREVIOUS);
  assert_eq!(history.revisions[1].evidence.base_sha, BASE);
  assert_eq!(
    reviewer.review_history(Uuid::new_v4()).await.err(),
    Some(WorkspaceError::ReviewUnavailable)
  );
  for value in [serde_json::to_value(&history)?, serde_json::to_value(&snapshot)?] {
    let encoded = value.to_string();
    assert!(!encoded.contains(PRIVATE_COMMENT));
    assert!(!encoded.contains("repository_id"));
  }

  let wrong_pair = reviewer
    .inspect_review_with_auth(job, pin(1, CURRENT), async {
      panic!("Changed pins cannot start forge access")
    })
    .await;
  assert_eq!(wrong_pair.err(), Some(WorkspaceError::ReviewChanged));
  let missing_epoch = reviewer
    .inspect_review_with_auth(job, pin(3, CURRENT), async {
      panic!("Evicted pins cannot start forge access")
    })
    .await;
  assert_eq!(missing_epoch.err(), Some(WorkspaceError::ReviewChanged));

  let gh = forge_executable(project.directory.path())?;
  let old = reviewer
    .inspect_review_with_auth(job, pin(1, PREVIOUS), ReviewAuth::connect_using(gh.as_os_str()))
    .await?;
  let old = serde_json::to_value(old)?;
  assert_eq!(old["diff"], "retained commit comparison patch\n");
  assert_eq!(old["revision"]["epoch"], 1);
  assert_eq!(old["discussion"]["diff_source"], "compare");
  assert_eq!(old["discussion"]["observed_head_sha"], CURRENT);
  assert_eq!(
    old["discussion"]["comments"][0],
    json!({
      "id":"9007199254740993", "path":"export.rs", "author":"fixture", "body":PRIVATE_COMMENT,
      "reply_to":null, "anchor":{"kind":"historical", "line":7, "start_line":5},
    })
  );
  assert_eq!(
    old["discussion"]["comments"][1]["anchor"],
    json!({"kind":"unavailable"})
  );

  let live = reviewer
    .inspect_review_with_auth(job, pin(2, CURRENT), ReviewAuth::connect_using(gh.as_os_str()))
    .await?;
  let live = serde_json::to_value(live)?;
  assert_eq!(live["diff"], "current pull request patch\n");
  assert_eq!(live["revision"]["epoch"], 2);
  assert_eq!(live["discussion"]["diff_source"], "pull_request");
  assert_eq!(
    live["discussion"]["comments"][1],
    json!({
      "id":"9007199254740995", "path":"export.rs", "author":null, "body":"Please handle the failure.",
      "reply_to":"9007199254740993",
      "anchor":{"kind":"current", "side":"left", "line":4, "start_side":"left", "start_line":2},
    })
  );
  for value in [old, live] {
    let encoded = value.to_string();
    assert!(!encoded.contains(PRIVATE_TOKEN));
    assert!(!encoded.contains("html_url"));
    assert!(!encoded.contains("987654"));
    assert!(!encoded.contains("repository_id"));
    assert!(!encoded.contains(&project.reviewer.secret));
  }

  let fixture = project.directory.path();
  let patch_switch = fixture.join("pull_patch_moved");
  fs::write(&patch_switch, "")?;
  let transient_patch = reviewer
    .inspect_review_with_auth(job, pin(2, CURRENT), ReviewAuth::connect_using(gh.as_os_str()))
    .await?;
  let transient_patch = serde_json::to_value(transient_patch)?;
  assert_eq!(transient_patch["diff"], "current pull request patch\n");
  assert_eq!(transient_patch["discussion"]["diff_source"], "compare");
  assert_eq!(transient_patch["discussion"]["observed_base_sha"], BASE);
  assert_eq!(transient_patch["discussion"]["observed_head_sha"], CURRENT);
  assert_eq!(
    transient_patch["discussion"]["comments"][1]["anchor"],
    json!({"kind":"historical", "line":4, "start_line":2})
  );
  fs::remove_file(patch_switch)?;
  fs::remove_file(fixture.join("comments_seen"))?;
  let mut moved: serde_json::Value = serde_json::from_slice(&fs::read(fixture.join("pull.json"))?)?;
  moved["head"]["sha"] = json!(PREVIOUS);
  fs::write(fixture.join("pull_moved.json"), serde_json::to_vec(&moved)?)?;
  let moved = reviewer
    .inspect_review_with_auth(job, pin(2, CURRENT), ReviewAuth::connect_using(gh.as_os_str()))
    .await;
  assert_eq!(moved.err(), Some(WorkspaceError::ReviewChanged));
  assert!(fixture.join("comments_seen").is_file());

  assert_eq!(fs::read(&project.store.path)?, project_before);
  host.stop().await;
  Ok(())
}

#[tokio::test]
async fn workspace_feedback_recovers_only_the_exact_author_receipt() -> anyhow::Result<()> {
  let project = Project::new();
  let job = publish_review_history(&project);
  let reviewer_profile = project.profile("reviewer", &project.reviewer, &project.identity);
  let owner_profile = project.profile("lead", &project.owner, &project.identity);
  let host = project.serve(0).await;
  let (reviewer, _) = WorkspaceConnection::open(&reviewer_profile, host.port).await?;
  let (owner, _) = WorkspaceConnection::open(&owner_profile, host.port).await?;
  let note = "Address the named check before requesting review again.";
  let id = Uuid::new_v4();

  let stale = reviewer
    .send_review_feedback_with_auth(job, id, pin(1, PREVIOUS), note.into(), true, async {
      panic!("Retained reviews cannot send new feedback")
    })
    .await;
  assert_eq!(stale.err(), Some(WorkspaceError::ReviewChanged));
  let malformed = reviewer
    .send_review_feedback_with_auth(job, id, pin(2, CURRENT), "  ".into(), true, async {
      panic!("Invalid notes cannot open the forge")
    })
    .await;
  assert_eq!(malformed.err(), Some(WorkspaceError::InvalidFeedback));

  let gh = forge_executable(project.directory.path())?;
  let receipt = reviewer
    .send_review_feedback_with_auth(
      job,
      id,
      pin(2, CURRENT),
      note.into(),
      true,
      ReviewAuth::connect_using(gh.as_os_str()),
    )
    .await?;
  let receipt = serde_json::to_value(receipt)?;
  assert_eq!(
    receipt,
    json!({
      "job":job, "id":id, "epoch":2, "base_sha":BASE, "head_sha":CURRENT,
      "route_to_worker":true, "historical":false, "delivery":"pending",
    })
  );
  assert!(owner.review_feedback_status(job, id, pin(2, CURRENT)).await?.is_none());
  assert!(
    reviewer
      .review_feedback_status(job, id, pin(1, PREVIOUS))
      .await?
      .is_none()
  );
  let conflicting = reviewer
    .send_review_feedback_with_auth(job, id, pin(2, CURRENT), note.into(), false, async {
      panic!("A conflicting request ID cannot open the forge")
    })
    .await;
  assert_eq!(conflicting.err(), Some(WorkspaceError::FeedbackRejected));

  project
    .store
    .command(
      Some(&project.reviewer),
      Command::PublishReview {
        job,
        expected_revision: 3,
        evidence: ReviewEvidence {
          base_sha: BASE.into(),
          head_sha: PREVIOUS.into(),
          ci: CiState::Passing,
          failure_diagnostics: None,
          open: true,
          draft: false,
          merged: false,
          merge_commit: None,
        },
      },
    )
    .unwrap();
  let recovered = reviewer
    .send_review_feedback_with_auth(job, id, pin(2, CURRENT), note.into(), true, async {
      panic!("An exact existing request must recover without the forge")
    })
    .await?;
  let mut expected = receipt;
  expected["historical"] = json!(true);
  assert_eq!(serde_json::to_value(recovered)?, expected);
  assert_eq!(
    serde_json::to_value(reviewer.review_feedback_status(job, id, pin(2, CURRENT)).await?)?,
    expected
  );
  let pull_path = project.directory.path().join("pull.json");
  let mut pull: serde_json::Value = serde_json::from_slice(&fs::read(&pull_path)?)?;
  pull["head"]["sha"] = json!(PREVIOUS);
  fs::write(pull_path, serde_json::to_vec(&pull)?)?;
  let revoked = reviewer
    .send_review_feedback_with_auth(job, Uuid::new_v4(), pin(3, PREVIOUS), note.into(), true, async {
      project
        .store
        .command(
          Some(&project.owner),
          Command::Revoke {
            name: "reviewer".into(),
          },
        )
        .unwrap();
      ReviewAuth::connect_using(gh.as_os_str()).await
    })
    .await;
  assert_eq!(revoked.err(), Some(WorkspaceError::AccessRevoked));
  let Reply::Review(Some(review)) = project
    .store
    .command(Some(&project.owner), Command::Review { job })
    .unwrap()
  else {
    panic!("expected the linked review");
  };
  assert_eq!(review.feedback.len(), 1);
  assert_eq!(review.feedback[0].id, id);
  host.stop().await;
  Ok(())
}

#[tokio::test]
async fn review_rechecks_project_access_after_the_forge_read() -> anyhow::Result<()> {
  let project = Project::new();
  let job = publish_review_history(&project);
  let profile = project.profile("reviewer", &project.reviewer, &project.identity);
  let host = project.serve(0).await;
  let (reviewer, _) = WorkspaceConnection::open(&profile, host.port).await?;
  let gh = forge_executable(project.directory.path())?;
  let (started, wait_for_start) = oneshot::channel();
  let (continue_read, wait_to_resume) = oneshot::channel();
  let read = reviewer.inspect_review_with_auth(job, pin(2, CURRENT), async {
    started.send(()).unwrap();
    wait_to_resume.await?;
    ReviewAuth::connect_using(gh.as_os_str()).await
  });
  tokio::pin!(read);
  tokio::select! {
    _ = &mut read => panic!("Review completed without crossing its forge gate"),
    started = timeout(Duration::from_secs(5), wait_for_start) => started??,
  }
  project
    .store
    .command(
      Some(&project.owner),
      Command::Revoke {
        name: "reviewer".into(),
      },
    )
    .unwrap();
  continue_read.send(()).unwrap();
  assert_eq!(read.await.err(), Some(WorkspaceError::AccessRevoked));
  assert!(project.directory.path().join("comments_seen").is_file());
  assert_eq!(
    reviewer.review_history(job).await.err(),
    Some(WorkspaceError::AccessRevoked)
  );
  host.stop().await;
  Ok(())
}

#[test]
fn workspace_github_cli_lookup_prefers_path_and_checks_executable_fallbacks() -> anyhow::Result<()> {
  use crate::project::workspace::review::workspace_gh_executable;

  let fixture = tempfile::tempdir()?;
  let path = fixture.path().join("bin");
  fs::create_dir(&path)?;
  let installed = path.join("gh");
  let disabled = fixture.path().join("inactive-gh");
  let fallback = fixture.path().join("fallback-gh");
  for executable in [&installed, &fallback] {
    fs::write(executable, "fixture")?;
    fs::set_permissions(executable, fs::Permissions::from_mode(0o700))?;
  }
  fs::write(&disabled, "fixture")?;
  fs::set_permissions(&disabled, fs::Permissions::from_mode(0o600))?;
  let fallbacks = [disabled.as_path(), fallback.as_path()];
  assert_eq!(
    workspace_gh_executable(Some(path.as_os_str()), &fallbacks),
    Some(installed.clone())
  );
  fs::remove_file(installed)?;
  assert_eq!(
    workspace_gh_executable(Some(path.as_os_str()), &fallbacks),
    Some(fallback)
  );
  assert_eq!(workspace_gh_executable(None, &[disabled.as_path()]), None);
  Ok(())
}
