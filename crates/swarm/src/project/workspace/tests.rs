use std::{net::Ipv4Addr, path::PathBuf, time::Duration};

use serde_json::json;
use tokio::{net::TcpListener, sync::oneshot, task::JoinHandle, time::timeout};
use tokn_session_storage::update_private_json;

use crate::board::Task;
use crate::project::artifacts::{ArtifactInput, DecisionInput};
use crate::project::cli::Profile;
use crate::project::peer_exchange::{PeerRequestInput, PeerRequestKind};
use crate::project::reviews::{CiFailure, CiFailureConclusion, CiFailureSource, FailureDiagnostics, FeedbackInput};
use crate::project::transport::{TlsListener, router};
use crate::project::{Change, Command, JobObservation, ReviewEvidence, SharedReviewLink, SharedTarget, Store};

use super::*;

const TASK: &str = "review-export";
const BRIEF: &str = "Build and review the export.";
const PROMPT: &str = "Cover existing date ranges.";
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
  let project = Project::new();
  let host = project.serve(0).await;
  let owner_profile = project.profile("owner-profile", &project.owner, &project.identity);
  let (owner, initial) = WorkspaceConnection::open(&owner_profile, host.port).await.unwrap();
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
        expected_revision: initial.board_revision,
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
  project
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
    .unwrap();
  project
    .store
    .command(
      Some(&project.reviewer),
      Command::QueueFeedback {
        job,
        input: FeedbackInput {
          id: Uuid::new_v4(),
          epoch: 1,
          base_sha: base.clone(),
          head_sha: head.clone(),
          note: FEEDBACK_NOTE.into(),
          route_to_worker: false,
        },
      },
    )
    .unwrap();
  project
    .store
    .command(
      Some(&project.owner),
      Command::SendPeer {
        input: PeerRequestInput {
          id: Uuid::new_v4(),
          recipient: project.reviewer.member_id,
          task: TASK.into(),
          kind: PeerRequestKind::Review,
          note: PEER_NOTE.into(),
        },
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
  let (_, review_view) = WorkspaceConnection::open(&review_profile, host.port).await.unwrap();
  let mut reviewer = serde_json::to_value(review_view).unwrap();
  let mut lead = serde_json::to_value(owner.snapshot().await.unwrap()).unwrap();
  for view in [&reviewer, &lead] {
    let encoded = view.to_string();
    for private_value in [
      project.owner.secret.as_str(),
      project.reviewer.secret.as_str(),
      project.directory.path().to_str().unwrap(),
      &runner.to_string(),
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
    assert_eq!(view["project_id"], json!(project.owner.project_id));
    assert_eq!(view["brief"], BRIEF);
    assert_eq!(
      view["tasks"],
      json!([{ "id": TASK, "assignee": "lead", "prompt": PROMPT, "completed": false }])
    );
    assert_eq!(
      view["jobs"][0],
      json!({
        "id": job, "task": TASK, "owner": project.owner.member_id, "provider": "pi",
        "target": {
          "repository": "example/export", "branch": "review-export", "head": head,
          "base_ref": "refs/heads/dev", "base_head": base, "dirty": false
        },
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
  host.stop().await;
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
