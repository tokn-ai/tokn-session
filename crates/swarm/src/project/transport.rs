use std::{
  error::Error,
  io::{self, Write},
  net::{Ipv4Addr, SocketAddr},
  sync::Arc,
  time::Duration,
};

use anyhow::{Context, Result, ensure};
use axum::{
  Json, Router,
  extract::{DefaultBodyLimit, Request, State, rejection::JsonRejection},
  http::{HeaderMap, HeaderValue, StatusCode, header},
  middleware::{self, Next},
  response::{IntoResponse, Response},
  routing::post,
};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::{
  net::{TcpListener, TcpStream},
  sync::Semaphore,
  task::JoinSet,
  time::Instant,
};
use tokio_rustls::{TlsAcceptor, server::TlsStream};

use super::timeline::TimelineBatch;
use super::{Command, Credential, ProjectError, ProjectSnapshot, Reply, Store};

const COMMAND_PATH: &str = "/v1/command";
const WATCH_PATH: &str = "/v1/watch";
const TIMELINE_WATCH_PATH: &str = "/v1/watch/timeline";
const MAX_REQUEST_BYTES: usize = 1024 * 1024;
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const WATCH_WINDOW: Duration = Duration::from_secs(8);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_HANDSHAKES: usize = 16;

#[derive(Clone)]
struct Service {
  store: Store,
  commands: Arc<Semaphore>,
  watchers: Arc<Semaphore>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct WatchRequest {
  after: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TimelineWatchRequest<T> {
  task: T,
  after: u64,
}

#[derive(Deserialize, Serialize)]
struct Failure {
  error: String,
}

struct ApiError(StatusCode, String);

impl From<ProjectError> for ApiError {
  fn from(error: ProjectError) -> Self {
    match error {
      ProjectError::Unauthorized => Self(
        StatusCode::UNAUTHORIZED,
        "Project credentials are missing or invalid".into(),
      ),
      ProjectError::Forbidden => Self(
        StatusCode::FORBIDDEN,
        "This project action is not available to this member".into(),
      ),
      ProjectError::Invalid(message) => Self(StatusCode::BAD_REQUEST, message),
      ProjectError::Conflict(message) => Self(StatusCode::CONFLICT, message),
      ProjectError::Internal(error) => {
        let _ = writeln!(io::stderr().lock(), "Swarm project storage error: {error:#}");
        Self::internal()
      }
    }
  }
}

impl ApiError {
  fn internal() -> Self {
    Self(
      StatusCode::INTERNAL_SERVER_ERROR,
      "Project service could not complete the request".into(),
    )
  }

  fn busy() -> Self {
    Self(
      StatusCode::TOO_MANY_REQUESTS,
      "Project service is busy; try again shortly".into(),
    )
  }
}

impl IntoResponse for ApiError {
  fn into_response(self) -> Response {
    (self.0, Json(Failure { error: self.1 })).into_response()
  }
}

pub(crate) async fn serve(store: Store, port: u16, certificate_der: Vec<u8>, private_key_der: Vec<u8>) -> Result<()> {
  ensure!(port != 0, "Choose a nonzero local project port");
  let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
    .await
    .context("Could not bind the local project port")?;
  let listener = TlsListener::new(listener, certificate_der, private_key_der)?;
  writeln!(
    io::stdout().lock(),
    "Swarm project listening on https://127.0.0.1:{port}"
  )?;
  axum::serve(listener, router(store, port))
    .with_graceful_shutdown(async {
      let _ = tokio::signal::ctrl_c().await;
    })
    .await
    .context("Local project service stopped unexpectedly")
}

fn tls_acceptor(certificate_der: Vec<u8>, private_key_der: Vec<u8>) -> Result<TlsAcceptor> {
  let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
    .with_safe_default_protocol_versions()?
    .with_no_client_auth()
    .with_single_cert(
      vec![CertificateDer::from(certificate_der)],
      PrivatePkcs8KeyDer::from(private_key_der).into(),
    )
    .context("Invalid local project TLS identity")?;
  config.alpn_protocols = vec![b"http/1.1".to_vec()];
  Ok(TlsAcceptor::from(Arc::new(config)))
}

pub(super) struct TlsListener {
  listener: TcpListener,
  acceptor: TlsAcceptor,
  pending: JoinSet<Option<(TlsStream<TcpStream>, SocketAddr)>>,
}

impl TlsListener {
  pub(super) fn new(listener: TcpListener, certificate_der: Vec<u8>, private_key_der: Vec<u8>) -> Result<Self> {
    Ok(Self {
      listener,
      acceptor: tls_acceptor(certificate_der, private_key_der)?,
      pending: JoinSet::new(),
    })
  }
}

impl axum::serve::Listener for TlsListener {
  type Io = TlsStream<TcpStream>;
  type Addr = SocketAddr;

  async fn accept(&mut self) -> (Self::Io, Self::Addr) {
    loop {
      tokio::select! {
        accepted = self.listener.accept(), if self.pending.len() < MAX_HANDSHAKES => {
          match accepted {
            Ok((socket, address)) => {
              let acceptor = self.acceptor.clone();
              self.pending.spawn(async move {
                let stream = tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(socket)).await.ok()?.ok()?;
                Some((stream, address))
              });
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
          }
        }
        handshake = self.pending.join_next(), if !self.pending.is_empty() => {
          if let Some(Ok(Some(connection))) = handshake {
            return connection;
          }
        }
      }
    }
  }

  fn local_addr(&self) -> io::Result<Self::Addr> {
    self.listener.local_addr()
  }
}

pub(super) fn router(store: Store, port: u16) -> Router {
  let host = HeaderValue::from_str(&format!("127.0.0.1:{port}")).expect("a numeric host is a valid header");
  Router::new()
    .route(COMMAND_PATH, post(project_command))
    .route(WATCH_PATH, post(project_watch))
    .route(TIMELINE_WATCH_PATH, post(timeline_watch))
    .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
    .layer(middleware::from_fn_with_state(host, native_only))
    .with_state(Service {
      store,
      commands: Arc::new(Semaphore::new(16)),
      watchers: Arc::new(Semaphore::new(16)),
    })
}

async fn native_only(State(expected_host): State<HeaderValue>, request: Request, next: Next) -> Response {
  let request_hosts = request.headers().get_all(header::HOST);
  let mut hosts = request_hosts.iter();
  let mut response = if request.headers().contains_key(header::ORIGIN) {
    ApiError(
      StatusCode::FORBIDDEN,
      "The local project accepts native client requests only".into(),
    )
    .into_response()
  } else if hosts.next() != Some(&expected_host) || hosts.next().is_some() {
    ApiError(
      StatusCode::FORBIDDEN,
      "The local project requires its exact loopback host".into(),
    )
    .into_response()
  } else {
    next.run(request).await
  };
  response
    .headers_mut()
    .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
  response
}

fn credential(headers: &HeaderMap) -> Result<Option<Credential>, ApiError> {
  let headers = headers.get_all(header::AUTHORIZATION);
  let mut values = headers.iter();
  let Some(value) = values.next() else {
    return Ok(None);
  };
  if values.next().is_some() {
    return Err(ProjectError::Unauthorized.into());
  }
  let value = value
    .to_str()
    .ok()
    .and_then(|value| value.split_once(' '))
    .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
    .and_then(|(_, token)| Credential::from_bearer(token));
  value.map(Some).ok_or_else(|| ProjectError::Unauthorized.into())
}

fn body<T>(payload: Result<Json<T>, JsonRejection>) -> Result<T, ApiError> {
  payload.map(|Json(value)| value).map_err(|error| {
    if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
      ApiError(
        StatusCode::PAYLOAD_TOO_LARGE,
        "Project request exceeds its size limit".into(),
      )
    } else {
      ApiError(StatusCode::BAD_REQUEST, "Invalid project request body".into())
    }
  })
}

async fn project_command(
  State(state): State<Service>,
  headers: HeaderMap,
  command: Result<Json<Command>, JsonRejection>,
) -> Result<Json<Reply>, ApiError> {
  let credential = credential(&headers)?;
  let command = body(command)?;
  let permit = state.commands.try_acquire_owned().map_err(|_| ApiError::busy())?;
  // Keep both the permit and the operation alive if the HTTP client disconnects.
  tokio::task::spawn_blocking(move || {
    let _permit = permit;
    state
      .store
      .command(credential.as_ref(), command)
      .map(Json)
      .map_err(ApiError::from)
  })
  .await
  .map_err(|_| ApiError::internal())?
}

async fn project_watch(
  State(state): State<Service>,
  headers: HeaderMap,
  request: Result<Json<WatchRequest>, JsonRejection>,
) -> Result<Json<Option<ProjectSnapshot>>, ApiError> {
  let credential = credential(&headers)?.ok_or(ProjectError::Unauthorized)?;
  let WatchRequest { after } = body(request)?;
  watch_revision(
    state,
    credential,
    after,
    || Command::Snapshot,
    |reply| match reply {
      Reply::Snapshot(snapshot) => Ok((snapshot.revision, snapshot)),
      _ => Err(ApiError::internal()),
    },
  )
  .await
  .map(Json)
}

async fn timeline_watch(
  State(state): State<Service>,
  headers: HeaderMap,
  request: Result<Json<TimelineWatchRequest<String>>, JsonRejection>,
) -> Result<Json<Option<TimelineBatch>>, ApiError> {
  let credential = credential(&headers)?.ok_or(ProjectError::Unauthorized)?;
  let TimelineWatchRequest { task, after } = body(request)?;
  watch_revision(
    state,
    credential,
    after,
    || Command::Timeline {
      task: task.clone(),
      after: Some(after),
    },
    |reply| match reply {
      Reply::Timeline(batch) => Ok((batch.through_revision, batch)),
      _ => Err(ApiError::internal()),
    },
  )
  .await
  .map(Json)
}

async fn watch_revision<T>(
  state: Service,
  credential: Credential,
  after: u64,
  command: impl Fn() -> Command,
  take_update: impl Fn(Reply) -> Result<(u64, T), ApiError>,
) -> Result<Option<T>, ApiError> {
  let permit = Arc::new(state.watchers.try_acquire_owned().map_err(|_| ApiError::busy())?);
  let credential = Arc::new(credential);
  let mut changes = state.store.subscribe();
  let deadline = Instant::now() + WATCH_WINDOW;
  loop {
    let store = state.store.clone();
    let credential = credential.clone();
    let read_permit = permit.clone();
    let command = command();
    let response = tokio::task::spawn_blocking(move || {
      let _permit = read_permit;
      store.command(Some(&credential), command)
    })
    .await
    .map_err(|_| ApiError::internal())??;
    let (revision, update) = take_update(response)?;
    if revision > after {
      return Ok(Some(update));
    }
    if revision < after {
      return Err(ApiError(
        StatusCode::CONFLICT,
        "Project revision moved backwards; read the project snapshot again".into(),
      ));
    }
    if Instant::now() >= deadline {
      return Ok(None);
    }
    // Recheck authorization after each committed change. A final read at the
    // deadline also catches writes by a separate server process.
    if matches!(tokio::time::timeout_at(deadline, changes.changed()).await, Ok(Err(_))) {
      tokio::time::sleep_until(deadline).await;
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use axum::body::Body;
  use tower::ServiceExt;
  use uuid::Uuid;

  const PORT: u16 = 44103;

  fn project() -> (tempfile::TempDir, Store, Credential) {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::new(directory.path().join("project.json"));
    let owner = Credential::generate(Uuid::new_v4(), Uuid::new_v4());
    store.init(&owner, "lead", "Shared project".into(), vec![]).unwrap();
    (directory, store, owner)
  }

  fn post<T: Serialize>(path: &str, payload: &T, credential: Option<&Credential>) -> Request {
    let mut request = Request::builder()
      .method("POST")
      .uri(path)
      .header(header::HOST, format!("127.0.0.1:{PORT}"))
      .header(header::CONTENT_TYPE, "application/json");
    if let Some(credential) = credential {
      request = request.header(header::AUTHORIZATION, format!("Bearer {}", credential.bearer()));
    }
    request.body(Body::from(serde_json::to_vec(payload).unwrap())).unwrap()
  }

  #[tokio::test]
  async fn router_rejects_browser_origin_and_wrong_or_duplicate_host() {
    let (_directory, store, owner) = project();
    let app = router(store, PORT);
    let snapshot = || post(COMMAND_PATH, &Command::Snapshot, Some(&owner));
    let response = app.clone().oneshot(snapshot()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");

    for (header, value) in [
      (header::ORIGIN, "null"),
      (header::ORIGIN, "http://127.0.0.1:44103"),
      (header::HOST, "loopback.example.invalid:44103"),
      (header::HOST, "127.0.0.1:44104"),
    ] {
      let mut request = snapshot();
      request.headers_mut().insert(header, HeaderValue::from_static(value));
      assert_eq!(
        app.clone().oneshot(request).await.unwrap().status(),
        StatusCode::FORBIDDEN
      );
    }

    let mut duplicate = snapshot();
    duplicate
      .headers_mut()
      .append(header::HOST, HeaderValue::from_static("127.0.0.1:44103"));
    assert_eq!(
      app.clone().oneshot(duplicate).await.unwrap().status(),
      StatusCode::FORBIDDEN
    );
    let mut missing = snapshot();
    missing.headers_mut().remove(header::HOST);
    assert_eq!(
      app.clone().oneshot(missing).await.unwrap().status(),
      StatusCode::FORBIDDEN
    );
    let anonymous = post(COMMAND_PATH, &Command::Snapshot, None);
    assert_eq!(app.oneshot(anonymous).await.unwrap().status(), StatusCode::UNAUTHORIZED);
  }

  #[tokio::test]
  async fn open_watches_recheck_revoked_members_before_returning_a_new_revision() {
    use super::super::Change;

    let (_directory, store, owner) = project();
    let invitation = Credential::generate(owner.project_id, Uuid::new_v4());
    let member = Credential::generate(invitation.project_id, invitation.member_id);
    let joining = Credential::from_bearer(&member.bearer()).unwrap();
    let ticket = Credential::from_bearer(&invitation.bearer()).unwrap();
    assert!(
      store
        .command(
          Some(&owner),
          Command::Invite {
            name: "reviewer".into(),
            invitation
          }
        )
        .is_ok()
    );
    assert!(
      store
        .command(
          None,
          Command::Join {
            invitation: ticket,
            credential: joining
          }
        )
        .is_ok()
    );
    let revision = store.read().unwrap().board_revision();
    store
      .command(
        Some(&owner),
        Command::Update {
          expected_revision: revision,
          change: Change::Add {
            task: "verification".into(),
            assignee: "lead".into(),
            prompt: "Verify the fixture.".into(),
          },
        },
      )
      .unwrap();
    let Some(Reply::Snapshot(before)) = store.command(Some(&member), Command::Snapshot).ok() else {
      panic!("member could not read the project snapshot");
    };
    let request = post(WATCH_PATH, &WatchRequest { after: before.revision }, Some(&member));
    let timeline = post(
      TIMELINE_WATCH_PATH,
      &TimelineWatchRequest {
        task: "verification",
        after: before.revision,
      },
      Some(&member),
    );
    let app = router(store.clone(), PORT);
    let mut watch = Box::pin(async { tokio::join!(app.clone().oneshot(request), app.oneshot(timeline)) });
    assert!(
      tokio::time::timeout(Duration::from_millis(100), &mut watch)
        .await
        .is_err()
    );
    assert!(
      store
        .command(
          Some(&owner),
          Command::Revoke {
            name: "reviewer".into()
          }
        )
        .is_ok()
    );
    let (snapshot, timeline) = tokio::time::timeout(Duration::from_secs(3), watch).await.unwrap();
    assert_eq!(snapshot.unwrap().status(), StatusCode::UNAUTHORIZED);
    assert_eq!(timeline.unwrap().status(), StatusCode::UNAUTHORIZED);
  }

  #[tokio::test]
  async fn timeline_watch_resumes_after_restart_and_advances_past_unrelated_updates() {
    use super::super::Change;
    use axum::body::to_bytes;

    let (_directory, store, owner) = project();
    for task in ["verification", "other"] {
      store
        .command(
          Some(&owner),
          Command::Update {
            expected_revision: store.read().unwrap().board_revision(),
            change: Change::Add {
              task: task.into(),
              assignee: "lead".into(),
              prompt: "Verify the fixture.".into(),
            },
          },
        )
        .unwrap();
    }
    let after = store.read().unwrap().revision;
    let restarted = Store::new(store.path.clone());
    let app = router(restarted, PORT);
    let update = |after| {
      app.clone().oneshot(post(
        TIMELINE_WATCH_PATH,
        &TimelineWatchRequest {
          task: "verification",
          after,
        },
        Some(&owner),
      ))
    };
    let response = update(after - 2).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let batch: TimelineBatch =
      serde_json::from_slice(&to_bytes(response.into_body(), MAX_RESPONSE_BYTES).await.unwrap()).unwrap();
    assert_eq!(batch.project_id, owner.project_id);
    assert_eq!(batch.task, "verification");
    assert_eq!(batch.through_revision, after);
    assert_eq!(batch.events.len(), 1);

    let response = update(after - 1).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let batch: TimelineBatch =
      serde_json::from_slice(&to_bytes(response.into_body(), MAX_RESPONSE_BYTES).await.unwrap()).unwrap();
    assert_eq!(batch.through_revision, after);
    assert!(batch.events.is_empty());
    assert_eq!(update(after + 1).await.unwrap().status(), StatusCode::CONFLICT);
  }

  #[tokio::test]
  async fn artifact_watch_summarizes_a_reloaded_project_and_revocation_blocks_detail() {
    use super::super::artifacts::{ArtifactInput, DecisionInput, DecisionOutcome};
    use super::super::{Change, MAX_PROJECT_BYTES, STATE_VERSION};
    use axum::body::to_bytes;
    use serde_json::{Value, json};
    use tokn_session_storage::update_private_json;

    async fn payload(response: Response) -> Value {
      assert_eq!(response.status(), StatusCode::OK);
      assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
      serde_json::from_slice(&to_bytes(response.into_body(), 64 * 1024).await.unwrap()).unwrap()
    }

    const BODY: &str = "ARTIFACT_BODY_VISIBLE_ON_EXPLICIT_READ";
    const REASON: &str = "ARTIFACT_REASON_VISIBLE_ON_EXPLICIT_READ";
    let (_directory, store, owner) = project();
    let invitation = Credential::generate(owner.project_id, Uuid::new_v4());
    let member = Credential::generate(owner.project_id, invitation.member_id);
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
          credential: Credential::from_bearer(&member.bearer()).unwrap(),
        },
      )
      .unwrap();
    store
      .command(
        Some(&owner),
        Command::Update {
          expected_revision: 2,
          change: Change::Add {
            task: "verification".into(),
            assignee: "lead".into(),
            prompt: "Verify release notes.".into(),
          },
        },
      )
      .unwrap();
    store
      .command(
        Some(&owner),
        Command::Update {
          expected_revision: 3,
          change: Change::Complete {
            task: "verification".into(),
            note: "Ready for review.".into(),
          },
        },
      )
      .unwrap();
    update_private_json(&store.path, MAX_PROJECT_BYTES, |previous: Option<Value>| {
      let mut state = previous.unwrap();
      state["version"] = json!(STATE_VERSION - 1);
      state.as_object_mut().unwrap().remove("artifacts");
      Ok(state)
    })
    .unwrap();

    let store = Store::new(store.path.clone());
    let app = router(store.clone(), PORT);
    let id = Uuid::new_v4();
    let lookup = |credential| post(COMMAND_PATH, &Command::Artifact { id }, credential);
    let publish = |task: &str| Command::PublishArtifact {
      input: ArtifactInput {
        id,
        task: task.into(),
        title: "Review evidence".into(),
        body: BODY.into(),
      },
    };
    let before = payload(
      app
        .clone()
        .oneshot(post(COMMAND_PATH, &Command::Snapshot, Some(&member)))
        .await
        .unwrap(),
    )
    .await;
    let before = &before["data"];
    let activity = before["revision"].as_u64().unwrap();
    let board = before["board_revision"].clone();
    assert_eq!(before["artifacts"], json!([]));
    let mut legacy = before.clone();
    legacy.as_object_mut().unwrap().remove("artifacts");
    assert!(
      serde_json::from_value::<ProjectSnapshot>(legacy)
        .unwrap()
        .artifacts
        .is_empty()
    );
    assert_eq!(
      app.clone().oneshot(lookup(None)).await.unwrap().status(),
      StatusCode::UNAUTHORIZED
    );
    assert_eq!(
      app
        .clone()
        .oneshot(post(COMMAND_PATH, &publish("missing"), Some(&member)))
        .await
        .unwrap()
        .status(),
      StatusCode::BAD_REQUEST
    );

    let mut watch = Box::pin(
      app
        .clone()
        .oneshot(post(WATCH_PATH, &WatchRequest { after: activity }, Some(&member))),
    );
    assert!(
      tokio::time::timeout(Duration::from_millis(100), &mut watch)
        .await
        .is_err()
    );
    let published = payload(
      app
        .clone()
        .oneshot(post(COMMAND_PATH, &publish("verification"), Some(&member)))
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(published["type"], "artifact");
    assert_eq!(published["data"]["body"], BODY);
    assert_eq!(published["data"]["author"], json!(member.member_id));
    let update = payload(
      tokio::time::timeout(Duration::from_secs(3), watch)
        .await
        .unwrap()
        .unwrap(),
    )
    .await;
    assert_eq!(update["revision"], activity + 1);
    assert_eq!(update["board_revision"], board);
    assert_eq!(update["artifacts"][0]["id"], json!(id));
    assert!(update["artifacts"][0].get("body").is_none());
    assert!(update["artifacts"][0]["body_digest"].is_string());
    assert_eq!(
      payload(
        app
          .clone()
          .oneshot(post(COMMAND_PATH, &publish("verification"), Some(&member)))
          .await
          .unwrap()
      )
      .await,
      published
    );
    assert_eq!(store.read().unwrap().revision, activity + 1);

    let decision = Command::DecideArtifact {
      id,
      expected_revision: published["data"]["revision"].as_u64().unwrap(),
      input: DecisionInput {
        id: Uuid::new_v4(),
        outcome: DecisionOutcome::Accepted,
        reason: REASON.into(),
      },
    };
    let decided = payload(
      app
        .clone()
        .oneshot(post(COMMAND_PATH, &decision, Some(&owner)))
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(decided["data"]["decisions"][0]["reason"], REASON);
    assert_eq!(
      payload(app.oneshot(post(COMMAND_PATH, &decision, Some(&owner))).await.unwrap()).await,
      decided
    );
    assert_eq!(store.read().unwrap().revision, activity + 2);

    let restarted = Store::new(store.path.clone());
    assert_eq!(restarted.read().unwrap().version, STATE_VERSION);
    let app = router(restarted.clone(), PORT);
    assert_eq!(
      payload(app.clone().oneshot(lookup(Some(&member))).await.unwrap()).await,
      decided
    );
    let watch_update = payload(
      app
        .clone()
        .oneshot(post(WATCH_PATH, &WatchRequest { after: activity + 1 }, Some(&member)))
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(watch_update["revision"], activity + 2);
    assert_eq!(watch_update["board_revision"], board);
    assert_eq!(watch_update["brief"], "Shared project");
    assert_eq!(watch_update["tasks"][0]["completion"]["note"], "Ready for review.");
    let summary = &watch_update["artifacts"][0];
    assert_eq!(summary["latest_decision"]["actor"], json!(owner.member_id));
    assert_eq!(summary["latest_decision"]["outcome"], "accepted");
    assert!(summary.get("body").is_none());
    assert!(summary.get("decisions").is_none());
    assert!(summary["latest_decision"].get("reason").is_none());
    let summary_text = summary.to_string();
    assert!(!summary_text.contains(BODY) && !summary_text.contains(REASON));

    let mut watch = Box::pin(app.clone().oneshot(post(
      WATCH_PATH,
      &WatchRequest { after: activity + 2 },
      Some(&member),
    )));
    assert!(
      tokio::time::timeout(Duration::from_millis(100), &mut watch)
        .await
        .is_err()
    );
    restarted
      .command(
        Some(&owner),
        Command::Revoke {
          name: "reviewer".into(),
        },
      )
      .unwrap();
    assert_eq!(
      tokio::time::timeout(Duration::from_secs(3), watch)
        .await
        .unwrap()
        .unwrap()
        .status(),
      StatusCode::UNAUTHORIZED
    );
    for request in [
      lookup(Some(&member)),
      post(COMMAND_PATH, &publish("verification"), Some(&member)),
      post(COMMAND_PATH, &decision, Some(&member)),
    ] {
      assert_eq!(
        app.clone().oneshot(request).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
      );
    }
  }

  #[tokio::test]
  async fn only_the_project_certificate_authenticates_loopback() {
    use rustls::{ClientConfig, RootCertStore, pki_types::ServerName};
    use tokio_rustls::TlsConnector;

    let project = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let replacement = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let mut roots = RootCertStore::empty();
    roots.add(project.cert.der().clone()).unwrap();
    let config = ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
      .with_safe_default_protocol_versions()
      .unwrap()
      .with_root_certificates(roots)
      .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(config));

    for (identity, trusted) in [(project, true), (replacement, false)] {
      let acceptor = tls_acceptor(identity.cert.der().to_vec(), identity.key_pair.serialize_der()).unwrap();
      let (client, server) = tokio::io::duplex(16 * 1024);
      let name = ServerName::try_from("127.0.0.1").unwrap();
      let (client_result, server_result) = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        tokio::join!(connector.connect(name, client), acceptor.accept(server))
      })
      .await
      .unwrap();
      assert_eq!(client_result.is_ok(), trusted);
      if trusted {
        assert!(server_result.is_ok());
      }
    }
  }

  #[tokio::test]
  async fn a_watch_retries_a_disconnected_host_but_not_a_replaced_certificate() {
    let (_directory, store, owner) = project();
    let pinned = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let replacement = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();

    let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = socket.local_addr().unwrap().port();
    let client = Client::new(port, pinned.cert.der()).unwrap();
    let drop_connection = tokio::spawn(async move { drop(socket.accept().await.unwrap()) });
    let disconnected = client.watch(&owner, 0).await.err().unwrap();
    drop_connection.await.unwrap();
    assert!(retryable_project_read(&disconnected));

    let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = socket.local_addr().unwrap().port();
    let client = Client::new(port, pinned.cert.der()).unwrap();
    let listener = TlsListener::new(
      socket,
      replacement.cert.der().to_vec(),
      replacement.key_pair.serialize_der(),
    )
    .unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router(store, port)).await });
    let rejected = client.watch(&owner, 0).await.err().unwrap();
    server.abort();
    assert!(!retryable_project_read(&rejected));
  }

  #[test]
  fn malformed_or_duplicate_authorization_never_falls_back_to_anonymous() {
    let mut headers = HeaderMap::new();
    assert!(matches!(credential(&headers), Ok(None)));
    headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Basic invalid"));
    assert!(matches!(
      credential(&headers),
      Err(ApiError(StatusCode::UNAUTHORIZED, _))
    ));

    headers.append(header::AUTHORIZATION, HeaderValue::from_static("Bearer invalid"));
    assert!(matches!(
      credential(&headers),
      Err(ApiError(StatusCode::UNAUTHORIZED, _))
    ));
  }
}

#[derive(Debug)]
pub(super) struct ProjectHttpError {
  pub(super) status: reqwest::StatusCode,
  message: String,
}

impl std::fmt::Display for ProjectHttpError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str(&self.message)
  }
}

impl std::error::Error for ProjectHttpError {}

#[derive(Debug)]
struct ProjectConnectionError(&'static str);

impl std::fmt::Display for ProjectConnectionError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str(self.0)
  }
}

impl Error for ProjectConnectionError {}

pub(super) fn retryable_project_read(error: &anyhow::Error) -> bool {
  error.is::<ProjectConnectionError>()
    || error.downcast_ref::<ProjectHttpError>().is_some_and(|error| {
      error.status.is_server_error()
        || matches!(
          error.status,
          StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
        )
    })
}

fn connection_error(error: reqwest::Error, message: &'static str) -> anyhow::Error {
  let mut cause = error.source();
  while let Some(error) = cause {
    if error.is::<rustls::Error>() {
      return anyhow::anyhow!(message);
    }
    if let Some(io_error) = error.downcast_ref::<io::Error>() {
      if io_error.kind() == io::ErrorKind::InvalidData {
        return anyhow::anyhow!(message);
      }
      if let Some(inner) = io_error.get_ref() {
        cause = Some(inner);
        continue;
      }
    }
    cause = error.source();
  }
  if error.is_timeout() || error.is_connect() || error.is_request() || error.is_body() {
    ProjectConnectionError(message).into()
  } else {
    anyhow::anyhow!(message)
  }
}

pub(crate) struct Client {
  base: String,
  http: reqwest::Client,
}

impl Client {
  pub(crate) fn new(port: u16, certificate_der: &[u8]) -> Result<Self> {
    ensure!(port != 0, "Choose a nonzero local project port");
    let host = format!("127.0.0.1:{port}");
    let mut headers = HeaderMap::new();
    headers.insert(
      header::HOST,
      HeaderValue::from_str(&host).expect("a numeric host is a valid header"),
    );
    let certificate = reqwest::Certificate::from_der(certificate_der).context("Invalid local project certificate")?;
    let http = reqwest::Client::builder()
      .use_rustls_tls()
      .tls_built_in_root_certs(false)
      .add_root_certificate(certificate)
      .https_only(true)
      .http1_only()
      .default_headers(headers)
      .no_proxy()
      .redirect(reqwest::redirect::Policy::none())
      .retry(reqwest::retry::never())
      .connect_timeout(Duration::from_secs(2))
      .timeout(REQUEST_TIMEOUT)
      .build()
      .context("Could not configure the local project client")?;
    Ok(Self {
      base: format!("https://{host}"),
      http,
    })
  }

  pub(crate) async fn command(&self, credential: Option<&Credential>, command: Command) -> Result<Reply> {
    self.post(COMMAND_PATH, credential, &command).await
  }

  pub(crate) async fn watch(&self, credential: &Credential, after: u64) -> Result<Option<ProjectSnapshot>> {
    self.post(WATCH_PATH, Some(credential), &WatchRequest { after }).await
  }

  pub(super) async fn watch_timeline(
    &self,
    credential: &Credential,
    task: &str,
    after: u64,
  ) -> Result<Option<TimelineBatch>> {
    self
      .post(
        TIMELINE_WATCH_PATH,
        Some(credential),
        &TimelineWatchRequest { task, after },
      )
      .await
  }

  async fn post<T: Serialize, R: DeserializeOwned>(
    &self,
    path: &str,
    credential: Option<&Credential>,
    payload: &T,
  ) -> Result<R> {
    let body = serde_json::to_vec(payload).map_err(|_| anyhow::anyhow!("Could not encode the project request"))?;
    ensure!(
      body.len() <= MAX_REQUEST_BYTES,
      "Project request exceeds its size limit"
    );
    let mut request = self
      .http
      .post(format!("{}{path}", self.base))
      .header(reqwest::header::CONTENT_TYPE, "application/json")
      .body(body);
    if let Some(credential) = credential {
      request = request.bearer_auth(credential.bearer());
    }
    let mut response = request
      .send()
      .await
      .map_err(|error| connection_error(error, "Could not confirm the local project request"))?;
    let status = response.status();
    ensure!(
      response
        .content_length()
        .is_none_or(|bytes| bytes <= MAX_RESPONSE_BYTES as u64),
      "Project response exceeds its size limit"
    );
    let mut body = Vec::new();
    while let Some(bytes) = response
      .chunk()
      .await
      .map_err(|error| connection_error(error, "Lost the local project response"))?
    {
      ensure!(
        body.len().saturating_add(bytes.len()) <= MAX_RESPONSE_BYTES,
        "Project response exceeds its size limit"
      );
      body.extend_from_slice(&bytes);
    }
    if !status.is_success() {
      let message = match serde_json::from_slice::<Failure>(&body) {
        Ok(body) if status.is_client_error() => body.error,
        _ => format!("Local project service rejected the request ({status})"),
      };
      return Err(ProjectHttpError { status, message }.into());
    }
    serde_json::from_slice(&body).map_err(|_| anyhow::anyhow!("Invalid response from the local project service"))
  }
}
