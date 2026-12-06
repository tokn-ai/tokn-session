use std::{net::Ipv4Addr, path::PathBuf, time::Duration};

use serde_json::json;
use tokio::{net::TcpListener, sync::oneshot, task::JoinHandle, time::timeout};
use tokn_session_storage::update_private_json;

use crate::board::Task;
use crate::project::artifacts::{ArtifactInput, DecisionInput};
use crate::project::cli::Profile;
use crate::project::jobs::REPORT_TIMEOUT_SECONDS;
use crate::project::peer_exchange::{PeerRequestInput, PeerRequestKind};
use crate::project::reviews::{CiFailure, CiFailureConclusion, CiFailureSource, FailureDiagnostics, FeedbackInput};
use crate::project::transport::{TlsListener, router};
use crate::project::{Change, Command, JobObservation, Reply, ReviewEvidence, SharedReviewLink, SharedTarget, Store};

use super::*;

mod coordinator;
mod dispatch;
mod integration;
#[cfg(unix)]
mod review;

const TASK: &str = "review-export";
const BRIEF: &str = "Build and review the export.";
const PROMPT: &str = "Cover existing date ranges.";
const BLOCKER_NOTE: &str = "blocker-note-canary";
const ARTIFACT_BODY: &str = "artifact-content-canary";
const DECISION_REASON: &str = "decision-reason-canary";
const FEEDBACK_NOTE: &str = "review-note-canary";
const PEER_NOTE: &str = "peer-request-canary";

fn certificate() -> rcgen::CertifiedKey {
  rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap()
}

struct Project {
  directory: tempfile::TempDir,
  store: Store,
  owner: Credential,
  reviewer: Credential,
  identity: rcgen::CertifiedKey,
}

impl Project {
  fn new() -> Self {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::new(directory.path().join("project.json"));
    let owner = Credential::generate(Uuid::new_v4(), Uuid::new_v4());
    store
      .init(
        &owner,
        "lead",
        BRIEF.into(),
        vec![Task::new(TASK, "lead", PROMPT).unwrap()],
      )
      .unwrap();
    let invitation = Credential::generate(owner.project_id, Uuid::new_v4());
    let reviewer = Credential::generate(invitation.project_id, invitation.member_id);
    store
      .command(
        Some(&owner),
        Command::Invite {
          name: "reviewer".into(),
          invitation: Credential::from_bearer(&invitation.bearer()).unwrap(),
        },
      )
      .unwrap();
    store
      .command(
        None,
        Command::Join {
          invitation,
          credential: Credential::from_bearer(&reviewer.bearer()).unwrap(),
        },
      )
      .unwrap();
    Self {
      directory,
      store,
      owner,
      reviewer,
      identity: certificate(),
    }
  }

  fn profile(&self, name: &str, credential: &Credential, identity: &rcgen::CertifiedKey) -> PathBuf {
    let directory = self.directory.path().join(name);
    let path = profile_path(Some(&directory)).unwrap();
    update_private_json(&path, 12 * 1024, |_: Option<Profile>| {
      Ok(Profile {
        credential: Credential::from_bearer(&credential.bearer()).unwrap(),
        certificate_der: identity.cert.der().to_vec(),
      })
    })
    .unwrap();
    directory
  }

  async fn serve(&self, port: u16) -> Host {
    let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await.unwrap();
    let port = socket.local_addr().unwrap().port();
    let listener = TlsListener::new(
      socket,
      self.identity.cert.der().to_vec(),
      self.identity.key_pair.serialize_der(),
    )
    .unwrap();
    let app = router(self.store.clone(), port);
    let (stop, cancelled) = oneshot::channel();
    let task = tokio::spawn(async move {
      axum::serve(listener, app)
        .with_graceful_shutdown(async {
          let _ = cancelled.await;
        })
        .await
        .unwrap();
    });
    Host { port, stop, task }
  }

  fn update_brief(&self, revision: u64, brief: &str) {
    self
      .store
      .command(
        Some(&self.owner),
        Command::Update {
          expected_revision: revision,
          change: Change::SetBrief { brief: brief.into() },
        },
      )
      .unwrap();
  }
}

struct Host {
  port: u16,
  stop: oneshot::Sender<()>,
  task: JoinHandle<()>,
}

impl Host {
  async fn stop(self) {
    self.stop.send(()).unwrap();
    timeout(Duration::from_secs(4), self.task).await.unwrap().unwrap();
  }
}

#[tokio::test]
async fn two_live_profiles_get_only_shared_workspace_fields() {
  let mut project = Project::new();
  let host = project.serve(0).await;
  let owner_profile = project.profile("owner-profile", &project.owner, &project.identity);
  let (owner, initial) = WorkspaceConnection::open(&owner_profile, host.port).await.unwrap();
  assert!(initial.attention.is_empty());
  let other_task = "initial-task";
  let other_prompt = "Prepare the review inputs.";
  project
    .store
    .command(
      Some(&project.owner),
      Command::Update {
        expected_revision: initial.board_revision,
        change: Change::Add {
          task: other_task.into(),
          assignee: "reviewer".into(),
          prompt: other_prompt.into(),
        },
      },
    )
    .unwrap();
  let after_add = owner.watch(initial.revision).await.unwrap().unwrap();
  let job = Uuid::new_v4();
  let runner = Uuid::new_v4();
  let base = "a".repeat(40);
  let head = "b".repeat(40);
  project
    .store
    .command(
      Some(&project.owner),
      Command::AdmitJob {
        id: job,
        runner_id: runner,
        task: TASK.into(),
        expected_revision: after_add.board_revision,
        provider: "pi".into(),
        preparation_revision: None,
        target: SharedTarget {
          repository: Some("example/export".into()),
          branch: Some("review-export".into()),
          head: head.clone(),
          base_ref: "refs/heads/dev".into(),
          base_head: base.clone(),
          dirty: false,
        },
      },
    )
    .unwrap();
  let head_commit = serde_json::to_value(owner.snapshot().await.unwrap()).unwrap();
  assert!(head_commit["jobs"][0]["observation"].is_null());
  assert!(head_commit["jobs"][0]["observed_at"].is_null());
  project
    .store
    .command(
      Some(&project.owner),
      Command::ObserveJob {
        id: job,
        expected_revision: 1,
        observation: JobObservation {
          status: JobStatus::Running,
          worktree: WorktreeStatus::Dirty,
          needs_input: true,
          has_session: true,
          head: Some(head.clone()),
        },
      },
    )
    .unwrap();
  let observed_at = project.store.read().unwrap().jobs[&job]
    .admission
    .job
    .observed_at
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
          head_branch: "review-export".into(),
        },
      },
    )
    .unwrap();
  let unobserved = serde_json::to_value(owner.snapshot().await.unwrap()).unwrap();
  assert_eq!(
    unobserved["attention"],
    json!([
      {"kind": "worker_needs_input", "task": TASK, "job": job, "blocker": null, "review": null},
      {"kind": "review_unobserved", "task": TASK, "job": job, "blocker": null, "review": null}
    ])
  );
  let Reply::Review(Some(failing_review)) = project
    .store
    .command(
      Some(&project.reviewer),
      Command::PublishReview {
        job,
        expected_revision: 1,
        evidence: ReviewEvidence {
          base_sha: base.clone(),
          head_sha: head.clone(),
          ci: CiState::Failing,
          failure_diagnostics: Some(FailureDiagnostics {
            checks: vec![CiFailure {
              source: CiFailureSource::CheckRun,
              label: "Export checks".into(),
              conclusion: CiFailureConclusion::Failure,
            }],
            omitted_count: 0,
          }),
          open: true,
          draft: false,
          merged: false,
          merge_commit: None,
        },
      },
    )
    .unwrap()
  else {
    panic!("expected current review evidence");
  };
  let feedback_id = Uuid::new_v4();
  project
    .store
    .command(
      Some(&project.reviewer),
      Command::QueueFeedback {
        job,
        input: FeedbackInput {
          id: feedback_id,
          epoch: 1,
          base_sha: base.clone(),
          head_sha: head.clone(),
          note: FEEDBACK_NOTE.into(),
          route_to_worker: false,
        },
      },
    )
    .unwrap();
  let peer_id = Uuid::new_v4();
  project
    .store
    .command(
      Some(&project.owner),
      Command::SendPeer {
        input: PeerRequestInput {
          id: peer_id,
          recipient: project.reviewer.member_id,
          task: TASK.into(),
          kind: PeerRequestKind::Review,
          note: PEER_NOTE.into(),
        },
      },
    )
    .unwrap();
  let blocker = Uuid::new_v4();
  project
    .store
    .command(
      Some(&project.reviewer),
      Command::ReportBlocker {
        task: other_task.into(),
        id: blocker,
        note: BLOCKER_NOTE.into(),
      },
    )
    .unwrap();
  let artifact = Uuid::new_v4();
  project
    .store
    .command(
      Some(&project.owner),
      Command::PublishArtifact {
        input: ArtifactInput {
          id: artifact,
          task: TASK.into(),
          title: "Export evidence".into(),
          body: ARTIFACT_BODY.into(),
        },
      },
    )
    .unwrap();
  project
    .store
    .command(
      Some(&project.reviewer),
      Command::DecideArtifact {
        id: artifact,
        expected_revision: 1,
        input: DecisionInput {
          id: Uuid::new_v4(),
          outcome: DecisionOutcome::Accepted,
          reason: DECISION_REASON.into(),
        },
      },
    )
    .unwrap();
  let review_profile = project.profile("review-profile", &project.reviewer, &project.identity);
  let legacy_shape = project
    .store
    .command(Some(&project.reviewer), Command::Snapshot)
    .unwrap();
  let serialized = serde_json::to_value(legacy_shape).unwrap();
  assert!(serialized["data"].get("prepared_worktrees").is_none());
  assert!(serialized["data"]["jobs"][0].get("preparation_revision").is_none());
  let (reviewer_connection, review_view) = WorkspaceConnection::open(&review_profile, host.port).await.unwrap();
  let review_cursor = review_view.revision;
  let mut reviewer = serde_json::to_value(review_view).unwrap();
  let mut lead = serde_json::to_value(owner.snapshot().await.unwrap()).unwrap();
  let attention = |review_kind: &str| {
    json!([
      {"kind": "worker_needs_input", "task": TASK, "job": job, "blocker": null, "review": null},
      {"kind": "task_blocker", "task": other_task, "job": null, "blocker": blocker, "review": null},
      {"kind": review_kind, "task": TASK, "job": job, "blocker": null,
        "review": {"epoch": failing_review.epoch, "base_sha": base, "head_sha": head}}
    ])
  };
  for view in [&reviewer, &lead] {
    let encoded = view.to_string();
    for private_value in [
      project.owner.secret.as_str(),
      project.reviewer.secret.as_str(),
      project.directory.path().to_str().unwrap(),
      &runner.to_string(),
      &feedback_id.to_string(),
      &peer_id.to_string(),
      BLOCKER_NOTE,
      ARTIFACT_BODY,
      DECISION_REASON,
      FEEDBACK_NOTE,
      PEER_NOTE,
    ] {
      assert!(
        !encoded.contains(private_value),
        "private value crossed the workspace boundary"
      );
    }
    assert!(view.get("peer_pending").is_none());
    assert_eq!(view["attention"], attention("ci_failing"));
    assert_eq!(view["project_id"], json!(project.owner.project_id));
    assert_eq!(view["brief"], BRIEF);
    assert_eq!(
      view["tasks"],
      json!([
        {"id": other_task, "assignee": "reviewer", "prompt": other_prompt, "completed": false},
        {"id": TASK, "assignee": "lead", "prompt": PROMPT, "completed": false}
      ])
    );
    assert_eq!(view["prepared_worktrees"], json!([]));
    assert_eq!(
      view["jobs"][0],
      json!({
        "id": job, "task": TASK, "owner": project.owner.member_id, "provider": "pi",
        "target": {
          "repository": "example/export", "branch": "review-export", "head": head,
          "base_ref": "refs/heads/dev", "base_head": base, "dirty": false
        },
        "preparation_revision": null, "observed_at": observed_at, "report_stale": false,
        "observation": { "status": "running", "worktree": "dirty", "needs_input": true, "has_session": true, "head": head }
      })
    );
    assert_eq!(
      view["reviews"][0],
      json!({
        "job": job, "link": { "repository": "example/export", "number": 42, "base_branch": "dev", "head_branch": "review-export" },
        "epoch": 1, "evidence": {
          "base_sha": base, "head_sha": head, "ci": "failing", "open": true, "draft": false, "merged": false,
          "failure_diagnostics": {
            "checks": [{ "source": "check_run", "label": "Export checks", "conclusion": "failure" }],
            "omitted_count": 0
          }
        },
        "pending_feedback": 1
      })
    );
    assert_eq!(
      view["artifacts"][0],
      json!({
        "id": artifact, "task": TASK, "title": "Export evidence", "author": project.owner.member_id,
        "revision": 2, "latest_decision": {"outcome": "accepted"}
      })
    );
  }
  assert_eq!(lead["member_id"], json!(project.owner.member_id));
  assert_eq!(reviewer["member_id"], json!(project.reviewer.member_id));
  lead.as_object_mut().unwrap().remove("member_id");
  reviewer.as_object_mut().unwrap().remove("member_id");
  assert_eq!(lead, reviewer);

  let wrong_pin = project.profile("wrong-pin", &project.reviewer, &certificate());
  assert!(matches!(
    WorkspaceConnection::open(&wrong_pin, host.port).await,
    Err(WorkspaceError::ProtocolError)
  ));
  let port = host.port;
  host.stop().await;
  assert!(matches!(
    reviewer_connection.watch(review_cursor).await,
    Err(WorkspaceError::Unavailable)
  ));
  project
    .store
    .command(
      Some(&project.owner),
      Command::PublishReview {
        job,
        expected_revision: failing_review.revision,
        evidence: ReviewEvidence {
          ci: CiState::Passing,
          failure_diagnostics: None,
          ..failing_review.evidence.clone().unwrap()
        },
      },
    )
    .unwrap();
  project.store = Store::new(project.store.path.clone());
  let host = project.serve(port).await;
  for connection in [&owner, &reviewer_connection] {
    let resumed = connection.watch(review_cursor).await.unwrap().unwrap();
    assert_eq!(resumed.board_revision, after_add.board_revision);
    assert_eq!(resumed.reviews[0].epoch, failing_review.epoch);
    assert_eq!(
      serde_json::to_value(&resumed.attention).unwrap(),
      attention("open_review")
    );
    let review = serde_json::to_value(&resumed.reviews[0]).unwrap();
    assert_eq!(review["evidence"]["ci"], "passing");
    assert!(review["evidence"].get("failure_diagnostics").is_none());
  }
  host.stop().await;
}

#[tokio::test]
async fn prepared_worktree_and_linked_job_are_visible_after_reconnect_without_private_identifiers() {
  let mut project = Project::new();
  let host = project.serve(0).await;
  let owner_profile = project.profile("owner-worktree-profile", &project.owner, &project.identity);
  let reviewer_profile = project.profile("reviewer-worktree-profile", &project.reviewer, &project.identity);
  let (owner, before) = WorkspaceConnection::open(&owner_profile, host.port).await.unwrap();
  let (reviewer, reviewer_before) = WorkspaceConnection::open(&reviewer_profile, host.port).await.unwrap();
  assert!(before.prepared_worktrees.is_empty() && before.jobs.is_empty());
  assert_eq!(before.revision, reviewer_before.revision);

  let publication_id = Uuid::new_v4();
  let base = "a".repeat(40);
  let target = SharedTarget {
    repository: Some("example/export".into()),
    branch: Some("review-export".into()),
    head: base.clone(),
    base_ref: "refs/heads/dev".into(),
    base_head: base.clone(),
    dirty: false,
  };
  let Reply::PreparedWorktree(prepared) = project
    .store
    .command(
      Some(&project.owner),
      Command::PublishPreparedWorktree {
        task: TASK.into(),
        publication_id,
        expected_board_revision: before.board_revision,
        expected_preparation_revision: None,
        target: target.clone(),
      },
    )
    .unwrap()
  else {
    panic!("expected prepared worktree publication");
  };
  let expected = |linked_job| {
    json!({
      "task": TASK, "owner": project.owner.member_id, "target": target,
      "revision": prepared.revision, "verified_at": prepared.verified_at, "linked_job": linked_job
    })
  };
  let ready = reviewer.watch(before.revision).await.unwrap().unwrap();
  assert_eq!(ready.board_revision, before.board_revision);
  assert_eq!(ready.revision, prepared.revision);
  assert!(ready.jobs.is_empty());
  let owner_ready = owner.snapshot().await.unwrap();
  for view in [&ready, &owner_ready] {
    assert_eq!(
      serde_json::to_value(&view.prepared_worktrees).unwrap(),
      json!([expected(None)])
    );
  }

  let port = host.port;
  host.stop().await;
  assert!(matches!(
    reviewer.watch(ready.revision).await,
    Err(WorkspaceError::Unavailable)
  ));
  let job = Uuid::new_v4();
  let runner_id = Uuid::new_v4();
  project
    .store
    .command(
      Some(&project.owner),
      Command::AdmitJob {
        id: job,
        runner_id,
        task: TASK.into(),
        expected_revision: ready.board_revision,
        preparation_revision: Some(prepared.revision),
        provider: "grok".into(),
        target: target.clone(),
      },
    )
    .unwrap();
  let observation = JobObservation {
    status: JobStatus::Running,
    worktree: WorktreeStatus::Clean,
    needs_input: false,
    has_session: true,
    head: Some(base),
  };
  let report = |expected_revision| Command::ObserveJob {
    id: job,
    expected_revision,
    observation: observation.clone(),
  };
  project.store.command(Some(&project.owner), report(1)).unwrap();
  let reported_at = project.store.read().unwrap().jobs[&job]
    .admission
    .job
    .observed_at
    .unwrap();
  project.store = Store::new(project.store.path.clone());
  let host = project.serve(port).await;
  let active = reviewer.watch(ready.revision).await.unwrap().unwrap();
  assert_eq!(active.member_id, project.reviewer.member_id);
  assert_eq!(active.jobs[0].id, job);
  assert_eq!(active.jobs[0].preparation_revision, Some(prepared.revision));
  assert_eq!(active.jobs[0].observed_at, Some(reported_at));
  assert!(!active.jobs[0].report_stale);
  let workspace = serde_json::to_value(&active).unwrap();
  assert_eq!(workspace["prepared_worktrees"], json!([expected(Some(job))]));
  project
    .store
    .expire_job_reports(reported_at + REPORT_TIMEOUT_SECONDS)
    .unwrap();
  let stale = reviewer.watch(active.revision).await.unwrap().unwrap();
  let expected_observation = &workspace["jobs"][0]["observation"];
  assert!(stale.jobs[0].report_stale);
  assert_eq!(stale.jobs[0].observed_at, Some(reported_at));
  let stale = serde_json::to_value(&stale).unwrap();
  assert_eq!(&stale["jobs"][0]["observation"], expected_observation);
  assert_eq!(
    stale["attention"],
    json!([{"kind": "job_report_stale", "task": TASK, "job": job, "blocker": null, "review": null}])
  );
  project.store.command(Some(&project.owner), report(2)).unwrap();
  let recovered = reviewer
    .watch(stale["revision"].as_u64().unwrap())
    .await
    .unwrap()
    .unwrap();
  assert!(!recovered.jobs[0].report_stale);
  assert!(recovered.attention.is_empty());
  assert_eq!(
    serde_json::to_value(&recovered.jobs[0].observation).unwrap(),
    *expected_observation
  );

  for view in [
    workspace,
    stale,
    serde_json::to_value(ready).unwrap(),
    serde_json::to_value(recovered).unwrap(),
  ] {
    let encoded = view.to_string();
    for private in [
      project.owner.secret.as_str(),
      project.reviewer.secret.as_str(),
      project.directory.path().to_str().unwrap(),
      &runner_id.to_string(),
      &publication_id.to_string(),
    ] {
      assert!(
        !encoded.contains(private),
        "private value crossed the workspace boundary"
      );
    }
  }
  host.stop().await;
}

#[tokio::test]
async fn only_the_original_runner_can_inspect_a_local_worktree() -> anyhow::Result<()> {
  use crate::runs::{ManagedRun, Runs};

  let project = Project::new();
  let host = project.serve(0).await;
  let owner_profile = project.profile("inspect-owner", &project.owner, &project.identity);
  let reviewer_profile = project.profile("inspect-reviewer", &project.reviewer, &project.identity);
  let (owner, initial) = WorkspaceConnection::open(&owner_profile, host.port).await?;
  let (reviewer, _) = WorkspaceConnection::open(&reviewer_profile, host.port).await?;
  let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target");
  std::fs::create_dir_all(&root)?;
  let git_fixture = tempfile::tempdir_in(&root)?;
  let source = git_fixture.path().join("source");
  let checkout = git_fixture.path().join("owner-only-checkout");
  std::fs::create_dir(&source)?;
  let git = |path: &Path, args: &[&str]| -> anyhow::Result<()> {
    let output = std::process::Command::new("git")
      .arg("-C")
      .arg(path)
      .args(args)
      .output()?;
    anyhow::ensure!(output.status.success(), "Git fixture failed: {args:?}");
    Ok(())
  };
  git(&source, &["init", "-q", "-b", "dev"])?;
  git(
    &source,
    &[
      "-c",
      "user.name=Fixture",
      "-c",
      "user.email=fixture@example.invalid",
      "-c",
      "commit.gpgsign=false",
      "-c",
      "core.hooksPath=/dev/null",
      "commit",
      "-qm",
      "Test base",
      "--allow-empty",
    ],
  )?;
  let path = checkout.to_str().expect("UTF-8 fixture path");
  git(&source, &["worktree", "add", "-qb", "review-export", path, "dev"])?;
  let target = crate::worktree::inspect(&checkout, "refs/heads/dev")?;
  let state_root = project.directory.path().join("local-state");
  let runs = Runs::open_project(
    &state_root.join("project-workers"),
    project.owner.project_id,
    project.owner.member_id,
  )?;
  let job = Uuid::new_v4();
  let runner_id = runs.runner_id()?;
  runs.lock(TASK)?.begin_managed(
    TASK,
    None,
    ManagedRun {
      request_id: job,
      daemon_request_id: Uuid::new_v4(),
      provider: "grok".into(),
      target: target.clone(),
      prompt_digest: blake3::hash(PROMPT.as_bytes()).to_hex().to_string(),
      receipt: None,
      review: None,
    },
  )?;
  project
    .store
    .command(
      Some(&project.owner),
      Command::AdmitJob {
        id: job,
        runner_id,
        task: TASK.into(),
        provider: "grok".into(),
        expected_revision: initial.board_revision,
        target: SharedTarget {
          repository: None,
          branch: target.branch.clone(),
          head: target.head.clone(),
          base_ref: target.base_ref.clone(),
          base_head: target.base_head.clone(),
          dirty: false,
        },
        preparation_revision: None,
      },
    )
    .unwrap();

  let absent_state = project.directory.path().join("no-runner-state");
  assert!(matches!(
    owner.inspect_worktree(job, Some(&absent_state)).await,
    Err(WorkspaceError::NotLocalRunner)
  ));
  assert!(!absent_state.exists());
  assert!(matches!(
    reviewer.inspect_worktree(job, Some(&state_root)).await,
    Err(WorkspaceError::NotLocalRunner)
  ));
  assert!(
    !state_root
      .join("project-workers")
      .join(project.owner.project_id.to_string())
      .join(project.reviewer.member_id.to_string())
      .exists()
  );
  assert!(matches!(
    owner.inspect_worktree(job, Some(&checkout)).await,
    Err(WorkspaceError::InvalidStateDir)
  ));
  for profile in [&owner, &reviewer] {
    let shared = serde_json::to_string(&profile.snapshot().await?)?;
    assert!(!shared.contains("owner-only-checkout") && !shared.contains(&runner_id.to_string()));
  }

  let ready = owner.inspect_worktree(job, Some(&state_root)).await?;
  assert_eq!(ready.job, job);
  assert_eq!(ready.task, TASK);
  assert_eq!(Path::new(&ready.checkout_path), target.worktree);
  assert_eq!(ready.checkout_head.as_deref(), Some(target.head.as_str()));
  assert!(matches!(ready.status, WorkspaceInspectionStatus::Ready));
  assert_eq!(ready.cleanup_reason, "The project task is open");
  assert!(!ready.safe_to_clean_up);

  let local_edit = checkout.join("unfinished.txt");
  std::fs::write(&local_edit, "Pending local edit")?;
  let dirty = owner.inspect_worktree(job, Some(&state_root)).await?;
  assert!(matches!(dirty.status, WorkspaceInspectionStatus::Dirty));
  assert!(!dirty.safe_to_clean_up);
  assert_eq!(std::fs::read_to_string(&local_edit)?, "Pending local edit");
  std::fs::remove_file(local_edit)?;

  git(&checkout, &["switch", "-q", "--detach"])?;
  let detached = owner.inspect_worktree(job, Some(&state_root)).await?;
  assert!(matches!(detached.status, WorkspaceInspectionStatus::Detached));
  assert!(detached.checkout_branch.is_none() && !detached.safe_to_clean_up);
  git(&source, &["worktree", "remove", path])?;
  let missing = owner.inspect_worktree(job, Some(&state_root)).await?;
  assert!(matches!(missing.status, WorkspaceInspectionStatus::Missing));
  assert!(!missing.safe_to_clean_up);
  host.stop().await;
  Ok(())
}

#[tokio::test]
async fn same_cursor_recovers_after_restart_and_open_watches_recheck_access() {
  let project = Project::new();
  let host = project.serve(0).await;
  let profile = project.profile("review-profile", &project.reviewer, &project.identity);
  let (reviewer, initial) = WorkspaceConnection::open(&profile, host.port).await.unwrap();
  assert!(matches!(
    reviewer.watch(initial.revision + 1).await,
    Err(WorkspaceError::CursorReset)
  ));
  let port = host.port;
  host.stop().await;
  assert!(matches!(
    reviewer.watch(initial.revision).await,
    Err(WorkspaceError::Unavailable)
  ));
  project.update_brief(initial.board_revision, "Review the revised export.");
  let host = project.serve(port).await;
  let newer = reviewer.watch(initial.revision).await.unwrap().unwrap();
  assert!(newer.revision > initial.revision);
  assert_eq!(newer.brief, "Review the revised export.");
  assert_eq!(newer.member_id, project.reviewer.member_id);

  let watch = reviewer.watch(newer.revision);
  tokio::pin!(watch);
  assert!(timeout(Duration::from_millis(100), &mut watch).await.is_err());
  project
    .store
    .command(
      Some(&project.owner),
      Command::Revoke {
        name: "reviewer".into(),
      },
    )
    .unwrap();
  assert!(matches!(
    timeout(Duration::from_secs(3), watch).await.unwrap(),
    Err(WorkspaceError::AccessRevoked)
  ));
  assert!(matches!(reviewer.snapshot().await, Err(WorkspaceError::AccessRevoked)));
  let path = project.profile("owner-profile", &project.owner, &project.identity);
  let (_, owner) = WorkspaceConnection::open(&path, host.port).await.unwrap();
  assert_eq!(owner.members.len(), 1);
  assert_eq!(owner.brief, "Review the revised export.");
  host.stop().await;
}
