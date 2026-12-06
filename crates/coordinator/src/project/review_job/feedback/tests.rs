use std::{
  net::Ipv4Addr,
  sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
  },
};

use axum::{
  Json,
  body::{Body, to_bytes},
  extract::{Request, State},
  http::{Method, StatusCode},
  middleware::{self, Next},
  response::{IntoResponse, Response},
};
use serde_json::json;
use tokio::{net::TcpListener, sync::oneshot};

use crate::board::Task;
use crate::project::{
  Credential, SharedTarget, Store,
  reviews::CiState,
  transport::{Client, TlsListener, router},
};

use super::*;

const TASK: &str = "review-export";
const BASE: &str = "1111111111111111111111111111111111111111";
const HEAD: &str = "2222222222222222222222222222222222222222";
const NEXT_HEAD: &str = "3333333333333333333333333333333333333333";
const NOTE: &str = "Synthetic review detail kept out of receipt-only output.";

#[derive(Clone)]
struct QueueFault {
  store: Store,
  owner: Arc<Credential>,
  job: Uuid,
  fail_before_commit: Arc<AtomicBool>,
  queue_posts: Arc<AtomicUsize>,
}

async fn lose_queue_reply(State(fault): State<QueueFault>, request: Request, next: Next) -> Response {
  if request.method() != Method::POST {
    return next.run(request).await;
  }
  let (parts, body) = request.into_parts();
  let body = to_bytes(body, 1024 * 1024).await.unwrap();
  let queue = matches!(
    serde_json::from_slice::<Command>(&body),
    Ok(Command::QueueFeedback { .. })
  );
  if queue {
    fault.queue_posts.fetch_add(1, Ordering::SeqCst);
    if fault.fail_before_commit.load(Ordering::SeqCst) {
      return (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"error":"Fixture failed before committing the queue request"})),
      )
        .into_response();
    }
  }
  let response = next.run(Request::from_parts(parts, Body::from(body))).await;
  if !queue || !response.status().is_success() {
    return response;
  }
  fault.publish(2, NEXT_HEAD);
  (
    StatusCode::SERVICE_UNAVAILABLE,
    Json(json!({"error":"Fixture withheld the committed queue acknowledgement"})),
  )
    .into_response()
}

impl QueueFault {
  fn publish(&self, expected_revision: u64, head_sha: &str) {
    self
      .store
      .command(
        Some(&self.owner),
        Command::PublishReview {
          job: self.job,
          expected_revision,
          evidence: ReviewEvidence {
            base_sha: BASE.into(),
            head_sha: head_sha.into(),
            ci: CiState::Pending,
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
}

fn project(store: Store) -> (QueueFault, Credential) {
  let owner = Credential::generate(Uuid::new_v4(), Uuid::new_v4());
  store
    .init(
      &owner,
      "pilot",
      "Review the export fixture.".into(),
      vec![Task::new(TASK, "pilot", "Verify the output.").unwrap()],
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
  let job = Uuid::new_v4();
  store
    .command(
      Some(&owner),
      Command::AdmitJob {
        id: job,
        runner_id: Uuid::new_v4(),
        task: TASK.into(),
        expected_revision: store.read().unwrap().board_revision(),
        provider: "grok".into(),
        target: SharedTarget {
          repository: Some("fixture/export".into()),
          branch: Some(TASK.into()),
          head: HEAD.into(),
          base_ref: "refs/heads/dev".into(),
          base_head: BASE.into(),
          dirty: false,
        },
        preparation_revision: None,
      },
    )
    .unwrap();
  store
    .command(
      Some(&owner),
      Command::LinkReview {
        job,
        link: crate::project::reviews::SharedReviewLink {
          repository_id: 42,
          repository: "fixture/export".into(),
          number: 7,
          base_branch: "dev".into(),
          head_branch: TASK.into(),
        },
      },
    )
    .unwrap();
  let fault = QueueFault {
    store,
    owner: Arc::new(owner),
    job,
    fail_before_commit: Arc::default(),
    queue_posts: Arc::default(),
  };
  fault.publish(1, HEAD);
  (fault, reviewer)
}

fn request(id: Uuid, epoch: Option<u64>) -> FeedbackRequest {
  FeedbackRequest {
    id,
    expected_epoch: epoch,
    base_sha: BASE.into(),
    head_sha: HEAD.into(),
    note: NOTE.into(),
    route_to_worker: true,
  }
}

#[tokio::test]
async fn queue_feedback_recovers_a_committed_old_epoch_without_reposting_or_contacting_the_forge() -> Result<()> {
  let directory = tempfile::tempdir()?;
  let stored = directory.path().join("feedback-project.json");
  let (fault, reviewer) = project(Store::new(stored.clone()));
  let job = fault.job;
  let rcgen::CertifiedKey { cert, key_pair } = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()])?;
  let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
  let port = socket.local_addr()?.port();
  let listener = TlsListener::new(socket, cert.der().to_vec(), key_pair.serialize_der())?;
  let app = router(fault.store.clone(), port).layer(middleware::from_fn_with_state(fault.clone(), lose_queue_reply));
  let (stop, stopped) = oneshot::channel();
  let host = tokio::spawn(async move {
    axum::serve(listener, app)
      .with_graceful_shutdown(async {
        let _ = stopped.await;
      })
      .await
  });
  let client = Client::new(port, cert.der().as_ref())?;
  let reviews = ReviewJobs::new(&client, &reviewer);
  let owner_reviews = ReviewJobs::new(&client, &fault.owner);
  let id = Uuid::new_v4();

  // The true project command commits, the server changes PR epoch, and the
  // client receives only the error from the response shim.
  let queued = reviews
    .submit_feedback(job, request(id, None), async |link, evidence| {
      assert_eq!(link.number, 7);
      assert_eq!(evidence.base_sha, BASE);
      assert_eq!(evidence.head_sha, HEAD);
      Ok(())
    })
    .await?;
  assert_eq!(queued.id, id);
  assert_eq!(queued.epoch, 1);
  assert_eq!(queued.author, reviewer.member_id);
  assert_eq!(queued.note, NOTE);
  assert_eq!(reviews.current(job).await?.epoch, 2);

  let stored_after_commit = std::fs::read(&stored)?;
  let repeated = reviews
    .submit_feedback(job, request(id, Some(1)), async |_, _| {
      panic!("Recovering a saved queue request cannot use the forge")
    })
    .await?;
  assert_eq!(repeated, queued);
  let receipt = reviews.feedback_status(job, id).await?.unwrap();
  assert_eq!(receipt.delivery.as_str(), "pending");
  assert_eq!(
    serde_json::to_value(receipt)?,
    json!({"job":job, "id":id, "epoch":1, "base_sha":BASE, "head_sha":HEAD,
      "route_to_worker":true, "historical":true, "delivery":"pending"})
  );
  assert!(owner_reviews.feedback_status(job, id).await?.is_none());
  assert!(reviews.feedback_status(job, Uuid::new_v4()).await?.is_none());

  for conflicting in [
    FeedbackRequest {
      note: "A different note".into(),
      ..request(id, Some(1))
    },
    FeedbackRequest {
      route_to_worker: false,
      ..request(id, Some(1))
    },
    FeedbackRequest {
      head_sha: NEXT_HEAD.into(),
      ..request(id, Some(1))
    },
  ] {
    let error = reviews.feedback(job, conflicting).await.unwrap_err();
    assert_eq!(error.to_string(), "Feedback ID already belongs to another note");
  }
  let other_author = owner_reviews.feedback(job, request(id, Some(1))).await.unwrap_err();
  assert_eq!(other_author.to_string(), "Feedback ID already belongs to another note");
  let stale = reviews
    .submit_feedback(job, request(Uuid::new_v4(), None), async |_, _| {
      panic!("A fresh request for the old pair cannot use the forge")
    })
    .await
    .unwrap_err();
  assert!(stale.to_string().contains("shared PR base or head changed"));
  assert_eq!(std::fs::read(&stored)?, stored_after_commit);
  assert_eq!(fault.queue_posts.load(Ordering::SeqCst), 1);

  fault.publish(3, HEAD);
  let returned_pair = reviews.current(job).await?;
  assert_eq!(returned_pair.epoch, 3);
  let stale_epoch = reviews
    .submit_feedback(job, request(Uuid::new_v4(), Some(1)), async |_, _| {
      panic!("The selected epoch changed even though the commit pair returned")
    })
    .await
    .unwrap_err();
  assert!(stale_epoch.to_string().contains("selected review epoch changed"));
  assert_eq!(reviews.feedback(job, request(id, Some(1))).await?, queued);
  assert!(reviews.feedback(job, request(id, Some(3))).await.is_err());

  fault.fail_before_commit.store(true, Ordering::SeqCst);
  let uncommitted = Uuid::new_v4();
  let error = reviews
    .submit_feedback(job, request(uncommitted, Some(3)), async |_, _| Ok(()))
    .await
    .unwrap_err();
  assert_eq!(
    error.downcast_ref::<ProjectHttpError>().map(|error| error.status),
    Some(StatusCode::SERVICE_UNAVAILABLE)
  );
  assert_eq!(
    error.to_string(),
    "Local project service rejected the request (503 Service Unavailable)"
  );
  assert!(reviews.feedback_status(job, uncommitted).await?.is_none());
  assert_eq!(fault.queue_posts.load(Ordering::SeqCst), 2);
  assert_eq!(reviews.current(job).await?.feedback, vec![queued]);

  fault
    .store
    .command(
      Some(&fault.owner),
      Command::Revoke {
        name: "reviewer".into(),
      },
    )
    .unwrap();
  let revoked = reviews.feedback_status(job, id).await.err().unwrap();
  assert_eq!(
    revoked.downcast_ref::<ProjectHttpError>().map(|error| error.status),
    Some(StatusCode::UNAUTHORIZED)
  );
  stop.send(()).unwrap();
  host.await??;
  Ok(())
}
