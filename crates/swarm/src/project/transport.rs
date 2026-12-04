use std::{
  error::Error,
  io::{self, Write},
  net::{Ipv4Addr, SocketAddr},
  sync::Arc,
  time::Duration,
};

use anyhow::{Context, Result, ensure};
use axum::{
  Extension, Json, RequestExt, Router,
  body::{Body, Bytes},
  extract::{DefaultBodyLimit, Request, State, rejection::JsonRejection},
  http::{HeaderMap, HeaderValue, StatusCode, header},
  middleware::{self, Next},
  response::{IntoResponse, Response},
  routing::{get, post},
};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::{
  net::{TcpListener, TcpStream},
  sync::{Mutex, Semaphore},
  task::JoinSet,
  time::Instant,
};
use tokio_rustls::{TlsAcceptor, server::TlsStream};

use super::timeline::{Activity, TimelineBatch};
use super::{Command, Credential, ProjectError, ProjectSnapshot, Reply, Store};

const COMMAND_PATH: &str = "/v1/command";
const WATCH_PATH: &str = "/v1/watch";
const TIMELINE_WATCH_PATH: &str = "/v1/watch/timeline";
const TIMELINE_ATTENTION_HEADER: &str = "x-tokn-swarm-timeline-attention";
const PREPARED_WORKTREES_HEADER: &str = "x-tokn-swarm-prepared-worktrees";
const REVIEW_DECISIONS_HEADER: &str = "x-tokn-swarm-review-decisions";
const INTEGRATION_COMPLETIONS_HEADER: &str = "x-tokn-swarm-integration-completions";
const PENDING_INTEGRATIONS_HEADER: &str = "x-tokn-swarm-pending-integrations";
const PEER_REVIEW_HANDOFFS_HEADER: &str = "x-tokn-swarm-peer-review-handoffs";
const FEATURE_VERSION: &str = "1";
const CAPABILITIES_PATH: &str = "/v2/capabilities";
const TASK_BLOCKERS_PATH: &str = "/v2/features/task-blockers";
const PREPARED_WORKTREES_PATH: &str = "/v2/features/prepared-worktrees";
const REVIEW_HISTORY_PATH: &str = "/v2/features/review-history";
const REVIEW_DECISIONS_PATH: &str = "/v2/features/review-decisions";
const INTEGRATION_COMPLETIONS_PATH: &str = "/v2/features/integration-completions";
const PEER_REVIEW_HANDOFFS_PATH: &str = "/v2/features/peer-review-handoffs";
const CAPABILITIES_TTL: Duration = Duration::from_secs(5);
const MAX_REQUEST_BYTES: usize = 1024 * 1024;
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const WATCH_WINDOW: Duration = Duration::from_secs(8);
const REPORT_SWEEP_INTERVAL: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_HANDSHAKES: usize = 16;

#[derive(Clone, Copy, Eq, PartialEq)]
enum WireVersion {
  V1,
  V2,
}

#[derive(Clone, Copy, Default)]
struct WireFeatures {
  timeline_attention: bool,
  prepared_worktrees: bool,
  review_decisions: bool,
  integration_completions: bool,
  pending_integrations: bool,
  peer_review_handoffs: bool,
}

impl WireFeatures {
  fn requested(headers: &HeaderMap) -> Self {
    let requested = |name: &'static str| {
      let mut values = headers.get_all(name).iter();
      values.next().is_some_and(|value| value == FEATURE_VERSION) && values.next().is_none()
    };
    Self {
      timeline_attention: requested(TIMELINE_ATTENTION_HEADER),
      prepared_worktrees: requested(PREPARED_WORKTREES_HEADER),
      review_decisions: requested(REVIEW_DECISIONS_HEADER),
      integration_completions: requested(INTEGRATION_COMPLETIONS_HEADER),
      pending_integrations: requested(PENDING_INTEGRATIONS_HEADER),
      peer_review_handoffs: requested(PEER_REVIEW_HANDOFFS_HEADER),
    }
  }
}

impl WireVersion {
  fn routes(self) -> Router<Service> {
    Router::new()
      .route(self.command(), post(project_command))
      .route(self.watch(), post(project_watch))
      .route(self.timeline(), post(timeline_watch))
      .layer(Extension(self))
  }

  fn command(self) -> &'static str {
    match self {
      Self::V1 => COMMAND_PATH,
      Self::V2 => "/v2/command",
    }
  }

  fn watch(self) -> &'static str {
    match self {
      Self::V1 => WATCH_PATH,
      Self::V2 => "/v2/watch",
    }
  }

  fn timeline(self) -> &'static str {
    match self {
      Self::V1 => TIMELINE_WATCH_PATH,
      Self::V2 => "/v2/watch/timeline",
    }
  }

  fn reply(self, mut reply: Reply, features: WireFeatures) -> Reply {
    if let Reply::Timeline(batch) = &mut reply
      && (self == Self::V1 || !features.timeline_attention)
    {
      batch.project_legacy();
    }
    if self == Self::V1 || !features.prepared_worktrees {
      match &mut reply {
        Reply::Snapshot(snapshot) => {
          snapshot.prepared_worktrees.clear();
          for job in &mut snapshot.jobs {
            job.preparation_revision = None;
          }
        }
        Reply::Job(Some(admission)) => admission.job.preparation_revision = None,
        _ => {}
      }
    }
    if self == Self::V1 || !features.review_decisions {
      match &mut reply {
        Reply::Snapshot(snapshot) => {
          for review in &mut snapshot.reviews {
            review.reported_decisions.clear();
          }
        }
        Reply::ReviewHistory(Some(history)) => history.reported_decisions.clear(),
        Reply::Timeline(batch) => batch
          .events
          .retain(|event| !matches!(event.activity, Activity::ReviewDecisionReported { .. })),
        _ => {}
      }
    }
    if self == Self::V1 || !features.integration_completions {
      match &mut reply {
        Reply::Snapshot(snapshot) => snapshot.integration_completions.clear(),
        Reply::Timeline(batch) => {
          for event in &mut batch.events {
            if matches!(event.activity, Activity::TaskIntegrationCompleted { .. }) {
              event.activity = Activity::TaskCompleted;
            }
          }
        }
        _ => {}
      }
    }
    // Older V2 readers do not need the derived candidate pins.
    if let Reply::Snapshot(snapshot) = &mut reply
      && (self == Self::V1 || !features.pending_integrations)
    {
      snapshot.pending_integrations.clear();
    }
    if self == Self::V1 || !features.peer_review_handoffs {
      match &mut reply {
        Reply::PeerInbox(inbox) => {
          inbox.review_states.clear();
          for request in &mut inbox.requests {
            request.pinned_review = None;
          }
        }
        Reply::PeerRequest(Some(request)) => request.pinned_review = None,
        // A legacy coordinator cannot receive the exact pin alongside a
        // routed note. Leave that handoff available to a compatible reader.
        Reply::RoutedPeers(requests) => requests.retain(|request| request.pinned_review.is_none()),
        _ => {}
      }
    }
    if self == Self::V1 {
      match &mut reply {
        Reply::Snapshot(snapshot) => {
          snapshot.blockers.clear();
          snapshot.stale_job_reports.clear();
          snapshot
            .reviews
            .iter_mut()
            .for_each(|review| omit_failure_diagnostics(&mut review.evidence));
        }
        Reply::Review(Some(review)) => omit_failure_diagnostics(&mut review.evidence),
        Reply::Timeline(batch) => {
          for event in &mut batch.events {
            if let Activity::ReviewUpdated { evidence, .. } = &mut event.activity {
              omit_failure_diagnostics(evidence);
            }
          }
        }
        _ => {}
      }
    }
    reply
  }
}

fn omit_failure_diagnostics(evidence: &mut Option<super::ReviewEvidence>) {
  if let Some(evidence) = evidence {
    evidence.failure_diagnostics = None;
  }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Capabilities {
  version: u8,
}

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
  let mut maintenance = JoinSet::new();
  maintenance.spawn(expire_job_reports(store.clone()));
  axum::serve(listener, router(store, port))
    .with_graceful_shutdown(async {
      let _ = tokio::signal::ctrl_c().await;
    })
    .await
    .context("Local project service stopped unexpectedly")
}

async fn expire_job_reports(store: Store) {
  let mut interval = tokio::time::interval(REPORT_SWEEP_INTERVAL);
  interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
  loop {
    interval.tick().await;
    let store = store.clone();
    let outcome = tokio::task::spawn_blocking(move || -> Result<()> {
      let now = super::unix_time().map_err(|_| anyhow::anyhow!("The project host clock is unavailable"))?;
      store.expire_job_reports(now)
    })
    .await;
    match outcome {
      Ok(Ok(())) => {}
      Ok(Err(error)) => {
        let _ = writeln!(
          io::stderr().lock(),
          "Could not update Swarm worker report freshness: {error:#}"
        );
      }
      Err(error) => {
        let _ = writeln!(
          io::stderr().lock(),
          "Swarm worker report freshness check stopped unexpectedly: {error}"
        );
      }
    }
  }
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
  let routes = WireVersion::V1
    .routes()
    .merge(WireVersion::V2.routes())
    .route(CAPABILITIES_PATH, get(|| async { Json(Capabilities { version: 2 }) }))
    .route(TASK_BLOCKERS_PATH, get(|| async { Json(Capabilities { version: 1 }) }))
    .route(
      PREPARED_WORKTREES_PATH,
      get(|| async { Json(Capabilities { version: 1 }) }),
    )
    .route(REVIEW_HISTORY_PATH, get(|| async { Json(Capabilities { version: 1 }) }))
    .route(
      REVIEW_DECISIONS_PATH,
      get(|| async { Json(Capabilities { version: 1 }) }),
    )
    .route(
      INTEGRATION_COMPLETIONS_PATH,
      get(|| async { Json(Capabilities { version: 1 }) }),
    )
    .route(
      PEER_REVIEW_HANDOFFS_PATH,
      get(|| async { Json(Capabilities { version: 1 }) }),
    );
  project_router(routes, store, port)
}

fn project_router(routes: Router<Service>, store: Store, port: u16) -> Router {
  let host = HeaderValue::from_str(&format!("127.0.0.1:{port}")).expect("a numeric host is a valid header");
  routes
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
  payload
    .map(|Json(value)| value)
    .map_err(|error| invalid_body(error.status()))
}

fn invalid_body(status: StatusCode) -> ApiError {
  if status == StatusCode::PAYLOAD_TOO_LARGE {
    ApiError(
      StatusCode::PAYLOAD_TOO_LARGE,
      "Project request exceeds its size limit".into(),
    )
  } else {
    ApiError(StatusCode::BAD_REQUEST, "Invalid project request body".into())
  }
}

async fn read_command(version: WireVersion, request: Request) -> Result<Command, ApiError> {
  if version == WireVersion::V2 {
    return body(request.extract().await);
  }
  // Run the same strict JSON decoder for the old route, including duplicate
  // keys. Also reject a v2-only evidence field when its value is null.
  let headers = request.headers().clone();
  let bytes: Bytes = request
    .extract()
    .await
    .map_err(|error: axum::extract::rejection::BytesRejection| invalid_body(error.status()))?;
  let mut json = Request::new(Body::from(bytes.clone()));
  *json.headers_mut() = headers;
  let command = body(json.extract().await)?;
  if is_blocker_command(&command)
    || is_prepared_worktree_write(&command)
    || is_review_decision_write(&command)
    || is_integration_completion_write(&command)
    || is_peer_review_handoff_write(&command)
    || matches!(command, Command::ReviewHistory { .. })
  {
    return Err(invalid_body(StatusCode::BAD_REQUEST));
  }
  if matches!(&command, Command::PublishReview { .. } | Command::AdmitJob { .. }) {
    let raw: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| invalid_body(StatusCode::BAD_REQUEST))?;
    if raw["evidence"].get("failure_diagnostics").is_some() || raw.get("preparation_revision").is_some() {
      return Err(invalid_body(StatusCode::BAD_REQUEST));
    }
  }
  Ok(command)
}

fn is_blocker_command(command: &Command) -> bool {
  matches!(command, Command::ReportBlocker { .. } | Command::ResolveBlocker { .. })
}

fn is_prepared_worktree_write(command: &Command) -> bool {
  matches!(
    command,
    Command::PublishPreparedWorktree { .. }
      | Command::AdmitJob {
        preparation_revision: Some(_),
        ..
      }
  )
}

fn is_review_decision_write(command: &Command) -> bool {
  matches!(command, Command::ReportReviewDecision { .. })
}

fn is_integration_completion_write(command: &Command) -> bool {
  matches!(command, Command::CompleteIntegrated { .. })
}

fn is_peer_review_handoff_write(command: &Command) -> bool {
  matches!(command, Command::SendPeerReview { .. })
}

async fn project_command(
  State(state): State<Service>,
  Extension(version): Extension<WireVersion>,
  request: Request,
) -> Result<Json<Reply>, ApiError> {
  let credential = credential(request.headers())?;
  let features = WireFeatures::requested(request.headers());
  let command = read_command(version, request).await?;
  if (is_prepared_worktree_write(&command) && !features.prepared_worktrees)
    || (is_review_decision_write(&command) && !features.review_decisions)
    || (is_integration_completion_write(&command) && !features.integration_completions)
    || (is_peer_review_handoff_write(&command) && !features.peer_review_handoffs)
  {
    return Err(invalid_body(StatusCode::BAD_REQUEST));
  }
  let permit = state.commands.try_acquire_owned().map_err(|_| ApiError::busy())?;
  // Keep both the permit and the operation alive if the HTTP client disconnects.
  tokio::task::spawn_blocking(move || {
    let _permit = permit;
    state
      .store
      .command(credential.as_ref(), command)
      .map(|reply| Json(version.reply(reply, features)))
      .map_err(ApiError::from)
  })
  .await
  .map_err(|_| ApiError::internal())?
}

async fn project_watch(
  State(state): State<Service>,
  Extension(version): Extension<WireVersion>,
  headers: HeaderMap,
  request: Result<Json<WatchRequest>, JsonRejection>,
) -> Result<Json<Option<ProjectSnapshot>>, ApiError> {
  let credential = credential(&headers)?.ok_or(ProjectError::Unauthorized)?;
  let features = WireFeatures::requested(&headers);
  let WatchRequest { after } = body(request)?;
  watch_revision(
    state,
    credential,
    after,
    || Command::Snapshot,
    |reply| match version.reply(reply, features) {
      Reply::Snapshot(snapshot) => Ok((snapshot.revision, snapshot)),
      _ => Err(ApiError::internal()),
    },
  )
  .await
  .map(Json)
}

async fn timeline_watch(
  State(state): State<Service>,
  Extension(version): Extension<WireVersion>,
  headers: HeaderMap,
  request: Result<Json<TimelineWatchRequest<String>>, JsonRejection>,
) -> Result<Json<Option<TimelineBatch>>, ApiError> {
  let credential = credential(&headers)?.ok_or(ProjectError::Unauthorized)?;
  let features = WireFeatures::requested(&headers);
  let TimelineWatchRequest { task, after } = body(request)?;
  watch_revision(
    state,
    credential,
    after,
    || Command::Timeline {
      task: task.clone(),
      after: Some(after),
    },
    |reply| match version.reply(reply, features) {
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
  use super::super::integration_close::IntegrationPin;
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

  fn ci_publication(store: &Store, owner: &Credential) -> (Uuid, Command) {
    use super::super::{
      Change, ReviewEvidence, SharedReviewLink, SharedTarget,
      reviews::{CiFailure, CiFailureConclusion, CiFailureSource, CiState, FailureDiagnostics},
    };
    let Reply::Snapshot(initial) = store.command(Some(owner), Command::Snapshot).unwrap() else {
      panic!("expected a project snapshot");
    };
    store
      .command(
        Some(owner),
        Command::Update {
          expected_revision: initial.board_revision,
          change: Change::Add {
            task: "build".into(),
            assignee: "lead".into(),
            prompt: "Build export".into(),
          },
        },
      )
      .unwrap();
    let job = Uuid::new_v4();
    store
      .command(
        Some(owner),
        Command::AdmitJob {
          id: job,
          runner_id: Uuid::new_v4(),
          task: "build".into(),
          provider: "grok".into(),
          expected_revision: initial.board_revision + 1,
          preparation_revision: None,
          target: SharedTarget {
            repository: Some("example/export".into()),
            branch: Some("export".into()),
            head: "b".repeat(40),
            base_ref: "refs/heads/dev".into(),
            base_head: "a".repeat(40),
            dirty: false,
          },
        },
      )
      .unwrap();
    let Reply::Review(Some(review)) = store
      .command(
        Some(owner),
        Command::LinkReview {
          job,
          link: SharedReviewLink {
            repository_id: 1,
            repository: "example/export".into(),
            number: 2,
            base_branch: "dev".into(),
            head_branch: "export".into(),
          },
        },
      )
      .unwrap()
    else {
      panic!("expected a linked review");
    };
    (
      job,
      Command::PublishReview {
        job,
        expected_revision: review.revision,
        evidence: ReviewEvidence {
          base_sha: "a".repeat(40),
          head_sha: "b".repeat(40),
          ci: CiState::Failing,
          open: true,
          draft: false,
          merged: false,
          merge_commit: None,
          failure_diagnostics: Some(FailureDiagnostics {
            checks: vec![CiFailure {
              source: CiFailureSource::CheckRun,
              label: "Build export".into(),
              conclusion: CiFailureConclusion::Failure,
            }],
            omitted_count: 0,
          }),
        },
      },
    )
  }

  #[tokio::test]
  async fn pinned_review_handoffs_are_private_and_keep_the_legacy_peer_wire_shape() {
    use super::super::peer_exchange::PeerReviewInput;

    let (_directory, store, owner) = project();
    let (job, publication) = ci_publication(&store, &owner);
    store.command(Some(&owner), publication).unwrap();
    let invite = |name: &str| {
      let invitation = Credential::generate(owner.project_id, Uuid::new_v4());
      let member = Credential::generate(owner.project_id, invitation.member_id);
      store
        .command(
          Some(&owner),
          Command::Invite {
            name: name.into(),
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
      member
    };
    let reviewer = invite("reviewer");
    let witness = invite("witness");
    let id = Uuid::new_v4();
    let command = Command::SendPeerReview {
      input: PeerReviewInput {
        id,
        recipient: reviewer.member_id,
        job,
        epoch: 1,
        base_sha: "a".repeat(40),
        head_sha: "b".repeat(40),
        note: "Private fixture review handoff".into(),
      },
    };
    let app = router(store.clone(), PORT);
    let opted_in = |mut request: Request| {
      request
        .headers_mut()
        .insert(PEER_REVIEW_HANDOFFS_HEADER, HeaderValue::from_static(FEATURE_VERSION));
      request
    };
    let v2 = WireVersion::V2.command();
    for request in [
      opted_in(post(COMMAND_PATH, &command, Some(&owner))),
      post(v2, &command, Some(&owner)),
    ] {
      assert_eq!(
        app.clone().oneshot(request).await.unwrap().status(),
        StatusCode::BAD_REQUEST
      );
    }
    assert!(matches!(
      store.command(Some(&reviewer), Command::PeerRequest { id }).unwrap(),
      Reply::PeerRequest(None)
    ));
    let response = app
      .clone()
      .oneshot(opted_in(post(v2, &command, Some(&owner))))
      .await
      .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), MAX_RESPONSE_BYTES)
      .await
      .unwrap();
    let Reply::PeerRequest(Some(request)) = serde_json::from_slice(&body).unwrap() else {
      panic!("expected a pinned peer request");
    };
    assert_eq!(request.pinned_review.unwrap().job, job);
    for (path, member, opted) in [
      (COMMAND_PATH, &reviewer, true),
      (v2, &reviewer, false),
      (v2, &reviewer, true),
      (v2, &witness, true),
    ] {
      let request = post(path, &Command::PeerInbox, Some(member));
      let request = if opted { opted_in(request) } else { request };
      let response = app.clone().oneshot(request).await.unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      let body = axum::body::to_bytes(response.into_body(), MAX_RESPONSE_BYTES)
        .await
        .unwrap();
      let Reply::PeerInbox(inbox) = serde_json::from_slice(&body).unwrap() else {
        panic!("expected peer inbox");
      };
      let visible = member.member_id == reviewer.member_id;
      let upgraded = visible && path == v2 && opted;
      assert_eq!(inbox.requests.len(), usize::from(visible));
      assert_eq!(inbox.review_states.len(), usize::from(upgraded));
      if visible {
        assert_eq!(inbox.requests[0].id, id);
        assert_eq!(inbox.requests[0].pinned_review.is_some(), upgraded);
      }
    }
  }

  #[tokio::test]
  async fn worker_report_expiry_wakes_existing_snapshot_watches_without_changing_the_sample() {
    use super::super::{JobObservation, JobStatus, WorktreeStatus, jobs::REPORT_TIMEOUT_SECONDS};

    let (_directory, store, owner) = project();
    let (job, _) = ci_publication(&store, &owner);
    let Reply::Job(Some(admission)) = store.command(Some(&owner), Command::Job { id: job }).unwrap() else {
      panic!("expected an admitted job");
    };
    store
      .command(
        Some(&owner),
        Command::ObserveJob {
          id: job,
          expected_revision: admission.job.revision,
          observation: JobObservation {
            status: JobStatus::Running,
            worktree: WorktreeStatus::Clean,
            needs_input: true,
            has_session: true,
            head: None,
          },
        },
      )
      .unwrap();
    let Reply::Snapshot(before) = store.command(Some(&owner), Command::Snapshot).unwrap() else {
      panic!("expected a snapshot");
    };
    let app = router(store.clone(), PORT);
    let watch = |version: WireVersion| {
      app.clone().oneshot(post(
        version.watch(),
        &WatchRequest { after: before.revision },
        Some(&owner),
      ))
    };
    let mut watches = Box::pin(async { tokio::join!(watch(WireVersion::V1), watch(WireVersion::V2)) });
    assert!(
      tokio::time::timeout(Duration::from_millis(50), &mut watches)
        .await
        .is_err()
    );
    assert_eq!(store.changes.receiver_count(), 2);
    store
      .expire_job_reports(before.jobs[0].observed_at.unwrap() + REPORT_TIMEOUT_SECONDS)
      .unwrap();
    let (v1, v2) = tokio::time::timeout(Duration::from_secs(2), watches).await.unwrap();
    for (response, should_report_stale) in [(v1.unwrap(), false), (v2.unwrap(), true)] {
      assert_eq!(response.status(), StatusCode::OK);
      let body = axum::body::to_bytes(response.into_body(), MAX_RESPONSE_BYTES)
        .await
        .unwrap();
      let update: ProjectSnapshot = serde_json::from_slice(&body).unwrap();
      assert_eq!(update.revision, before.revision + 1);
      assert_eq!(update.board_revision, before.board_revision);
      assert_eq!(update.jobs, before.jobs);
      assert_eq!(update.stale_job_reports.contains(&job), should_report_stale);
    }
  }

  #[tokio::test]
  async fn v1_rejects_enriched_writes_and_projects_every_review_read() {
    let (_directory, store, owner) = project();
    let (job, publication) = ci_publication(&store, &owner);
    let app = router(store, PORT);
    let mut null_diagnostics = serde_json::to_value(&publication).unwrap();
    null_diagnostics["evidence"]["failure_diagnostics"] = serde_json::Value::Null;
    for request in [
      post(COMMAND_PATH, &publication, Some(&owner)),
      post(COMMAND_PATH, &null_diagnostics, Some(&owner)),
    ] {
      let response = app.clone().oneshot(request).await.unwrap();
      assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    let response = app
      .clone()
      .oneshot(post(WireVersion::V2.command(), &publication, Some(&owner)))
      .await
      .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    for version in [WireVersion::V1, WireVersion::V2] {
      for request in [
        post(version.command(), &Command::Snapshot, Some(&owner)),
        post(version.command(), &Command::Review { job }, Some(&owner)),
        post(
          version.command(),
          &Command::Timeline {
            task: "build".into(),
            after: None,
          },
          Some(&owner),
        ),
        post(version.watch(), &WatchRequest { after: 0 }, Some(&owner)),
        post(
          version.timeline(),
          &TimelineWatchRequest {
            task: "build",
            after: 0,
          },
          Some(&owner),
        ),
      ] {
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), MAX_RESPONSE_BYTES)
          .await
          .unwrap();
        let json = std::str::from_utf8(&bytes).unwrap();
        assert!(json.contains("\"ci\":\"failing\""));
        assert_eq!(json.contains("\"failure_diagnostics\":"), version == WireVersion::V2);
      }
    }
  }

  #[tokio::test]
  async fn blockers_use_v2_mutations_and_snapshots_without_changing_v1_reads() {
    let (_directory, store, owner) = project();
    store
      .command(
        Some(&owner),
        Command::Update {
          expected_revision: 1,
          change: super::super::Change::Add {
            task: "build".into(),
            assignee: "lead".into(),
            prompt: "Build the export".into(),
          },
        },
      )
      .unwrap();
    let command = Command::ReportBlocker {
      task: "build".into(),
      id: Uuid::new_v4(),
      note: "Choose a release date".into(),
    };
    let app = router(store, PORT);
    let response = app
      .clone()
      .oneshot(post(COMMAND_PATH, &command, Some(&owner)))
      .await
      .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let response = app
      .clone()
      .oneshot(post(WireVersion::V2.command(), &command, Some(&owner)))
      .await
      .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    for version in [WireVersion::V1, WireVersion::V2] {
      let request = post(version.command(), &Command::Snapshot, Some(&owner));
      let watched = post(version.watch(), &WatchRequest { after: 0 }, Some(&owner));
      for (request, envelope) in [(request, true), (watched, false)] {
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), MAX_RESPONSE_BYTES)
          .await
          .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let snapshot = if envelope { &json["data"] } else { &json };
        if version == WireVersion::V2 {
          assert_eq!(snapshot["blockers"][0]["note"], "Choose a release date");
        } else {
          assert!(snapshot.get("blockers").is_none());
        }
      }
    }
  }

  #[tokio::test]
  async fn prepared_worktree_fields_require_an_upgraded_wire_reader() {
    let (_directory, store, owner) = project();
    let (_old_job, _) = ci_publication(&store, &owner);
    let state = store.read().unwrap();
    let target = super::super::SharedTarget {
      repository: Some("example/export".into()),
      branch: Some("prepared".into()),
      head: "a".repeat(40),
      base_ref: "refs/heads/dev".into(),
      base_head: "a".repeat(40),
      dirty: false,
    };
    let publication = Command::PublishPreparedWorktree {
      task: "build".into(),
      publication_id: Uuid::new_v4(),
      expected_board_revision: state.board_revision(),
      expected_preparation_revision: None,
      target: target.clone(),
    };
    let app = router(store, PORT);
    for (version, advertise, visible) in [
      (WireVersion::V1, false, false),
      (WireVersion::V1, true, false),
      (WireVersion::V2, false, false),
      (WireVersion::V2, true, true),
    ] {
      let mut request = post(version.command(), &publication, Some(&owner));
      if advertise {
        request
          .headers_mut()
          .insert(PREPARED_WORKTREES_HEADER, HeaderValue::from_static(FEATURE_VERSION));
      }
      let response = app.clone().oneshot(request).await.unwrap();
      assert_eq!(
        response.status(),
        if visible {
          StatusCode::OK
        } else {
          StatusCode::BAD_REQUEST
        }
      );
    }
    let job = Uuid::new_v4();
    let revision = state.revision + 1;
    let mut request = post(
      WireVersion::V2.command(),
      &Command::AdmitJob {
        id: job,
        runner_id: Uuid::new_v4(),
        task: "build".into(),
        expected_revision: state.board_revision(),
        provider: "grok".into(),
        target,
        preparation_revision: Some(revision),
      },
      Some(&owner),
    );
    request
      .headers_mut()
      .insert(PREPARED_WORKTREES_HEADER, HeaderValue::from_static(FEATURE_VERSION));
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    for (version, feature, visible) in [
      (WireVersion::V1, Some(FEATURE_VERSION), false),
      (WireVersion::V2, None, false),
      (WireVersion::V2, Some("2"), false),
      (WireVersion::V2, Some(FEATURE_VERSION), true),
    ] {
      for (mut request, envelope, snapshot) in [
        (post(version.command(), &Command::Snapshot, Some(&owner)), true, true),
        (
          post(version.watch(), &WatchRequest { after: 0 }, Some(&owner)),
          false,
          true,
        ),
        (
          post(version.command(), &Command::Job { id: job }, Some(&owner)),
          true,
          false,
        ),
      ] {
        if let Some(value) = feature {
          request
            .headers_mut()
            .insert(PREPARED_WORKTREES_HEADER, HeaderValue::from_static(value));
        }
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), MAX_RESPONSE_BYTES)
          .await
          .unwrap();
        let reply: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let data = if envelope { &reply["data"] } else { &reply };
        if snapshot {
          assert_eq!(
            data["prepared_worktrees"][0]["revision"].as_u64(),
            visible.then_some(revision)
          );
        }
        let row = if snapshot {
          data["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == job.to_string())
            .unwrap()
        } else {
          &data["job"]
        };
        assert_eq!(row["preparation_revision"].as_u64(), visible.then_some(revision));
      }
    }
  }

  #[tokio::test]
  async fn client_checks_v2_feature_support_before_sending_commands() {
    use super::super::reviews::{ReviewDecision, ReviewDecisionInput};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let (_directory, store, owner) = project();
    let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = socket.local_addr().unwrap().port();
    let identity = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let client = Client::new(port, identity.cert.der()).unwrap();
    let listener = TlsListener::new(socket, identity.cert.der().to_vec(), identity.key_pair.serialize_der()).unwrap();
    let posts = Arc::new(AtomicUsize::new(0));
    let attempts = posts.clone();
    let routes = Router::new()
      .route(CAPABILITIES_PATH, get(|| async { Json(Capabilities { version: 2 }) }))
      .route(
        WireVersion::V2.command(),
        axum::routing::post(move || async move {
          attempts.fetch_add(1, Ordering::Relaxed);
          StatusCode::BAD_REQUEST
        }),
      );
    let server = tokio::spawn(async move { axum::serve(listener, project_router(routes, store, port)).await });
    for command in [
      Command::ReportBlocker {
        task: "build".into(),
        id: Uuid::new_v4(),
        note: "Choose a release date".into(),
      },
      Command::PublishPreparedWorktree {
        task: "build".into(),
        publication_id: Uuid::new_v4(),
        expected_board_revision: 1,
        expected_preparation_revision: None,
        target: super::super::SharedTarget {
          repository: None,
          branch: Some("prepared".into()),
          head: "a".repeat(40),
          base_ref: "refs/heads/dev".into(),
          base_head: "a".repeat(40),
          dirty: false,
        },
      },
      Command::ReviewHistory { job: Uuid::new_v4() },
      Command::ReportReviewDecision {
        job: Uuid::new_v4(),
        input: ReviewDecisionInput {
          id: Uuid::new_v4(),
          epoch: 1,
          base_sha: "a".repeat(40),
          head_sha: "b".repeat(40),
          decision: ReviewDecision::Approved,
        },
      },
      Command::CompleteIntegrated {
        task: "build".into(),
        expected_board_revision: 1,
        integration: IntegrationPin {
          job: Uuid::new_v4(),
          epoch: 1,
          base_sha: "a".repeat(40),
          head_sha: "b".repeat(40),
          merge_commit: "c".repeat(40),
        },
      },
    ] {
      let result = client.command(Some(&owner), command).await;
      assert!(
        result
          .err()
          .unwrap()
          .to_string()
          .contains("Update the Swarm project host")
      );
    }
    assert_eq!(posts.load(Ordering::Relaxed), 0);
    server.abort();
  }

  #[tokio::test]
  async fn review_history_uses_an_authenticated_v2_read() {
    let (_directory, store, owner) = project();
    let (job, publication) = ci_publication(&store, &owner);
    store.command(Some(&owner), publication).unwrap();
    let app = router(store, PORT);
    let command = Command::ReviewHistory { job };
    for (version, credential, expected) in [
      (WireVersion::V1, Some(&owner), StatusCode::BAD_REQUEST),
      (WireVersion::V2, None, StatusCode::UNAUTHORIZED),
      (WireVersion::V2, Some(&owner), StatusCode::OK),
    ] {
      let response = app
        .clone()
        .oneshot(post(version.command(), &command, credential))
        .await
        .unwrap();
      assert_eq!(response.status(), expected);
      if expected == StatusCode::OK {
        let bytes = axum::body::to_bytes(response.into_body(), MAX_RESPONSE_BYTES)
          .await
          .unwrap();
        let Reply::ReviewHistory(Some(history)) = serde_json::from_slice(&bytes).unwrap() else {
          panic!("expected review history");
        };
        assert_eq!(history.current_epoch, 1);
        assert_eq!(history.revisions.len(), 1);
        assert!(history.revisions[0].evidence.failure_diagnostics.is_some());
      }
    }
  }

  #[tokio::test]
  async fn pending_integrations_require_an_explicit_v2_opt_in_on_snapshot_and_watch() {
    use axum::body::to_bytes;
    use serde_json::{Value, json};

    let (_directory, store, owner) = project();
    let (job, publication) = ci_publication(&store, &owner);
    let Command::PublishReview { evidence, .. } = &publication else {
      panic!("expected a review publication");
    };
    let merge_commit = "c".repeat(40);
    let pin = IntegrationPin {
      job,
      epoch: 1,
      base_sha: evidence.base_sha.clone(),
      head_sha: evidence.head_sha.clone(),
      merge_commit: merge_commit.clone(),
    };
    let merged = super::super::ReviewEvidence {
      open: false,
      merged: true,
      merge_commit: Some(merge_commit),
      ..evidence.clone()
    };
    let Reply::Review(Some(review)) = store.command(Some(&owner), publication).unwrap() else {
      panic!("expected the published review");
    };
    let after = store.read().unwrap().revision;
    store
      .command(
        Some(&owner),
        Command::PublishReview {
          job,
          expected_revision: review.revision,
          evidence: merged,
        },
      )
      .unwrap();

    let app = router(store, PORT);
    let read_json = async |request: Request| {
      let response = app.clone().oneshot(request).await.unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      let bytes = to_bytes(response.into_body(), MAX_RESPONSE_BYTES).await.unwrap();
      serde_json::from_slice::<Value>(&bytes).unwrap()
    };
    for (version, headers, visible) in [
      (WireVersion::V1, &[FEATURE_VERSION][..], false),
      (WireVersion::V2, &[][..], false),
      (WireVersion::V2, &["2"][..], false),
      (WireVersion::V2, &[FEATURE_VERSION, FEATURE_VERSION][..], false),
      (WireVersion::V2, &[FEATURE_VERSION][..], true),
    ] {
      let opt_in = |mut request: Request| {
        for &value in headers {
          request
            .headers_mut()
            .append(PENDING_INTEGRATIONS_HEADER, HeaderValue::from_static(value));
        }
        request
      };
      let snapshot = read_json(opt_in(post(version.command(), &Command::Snapshot, Some(&owner)))).await;
      let watch = read_json(opt_in(post(version.watch(), &WatchRequest { after }, Some(&owner)))).await;
      let expected = visible.then(|| json!([pin]));
      assert_eq!(snapshot["data"].get("pending_integrations"), expected.as_ref());
      assert_eq!(watch.get("pending_integrations"), expected.as_ref());
    }
  }

  #[tokio::test]
  async fn integration_completions_preserve_the_legacy_task_and_timeline() {
    use super::super::reviews::CiState;
    use axum::body::to_bytes;
    use serde_json::{Value, json};

    let (_directory, store, owner) = project();
    let (job, mut publication) = ci_publication(&store, &owner);
    let Command::PublishReview { evidence, .. } = &mut publication else {
      panic!("expected a review publication");
    };
    let integration = IntegrationPin {
      job,
      epoch: 1,
      base_sha: evidence.base_sha.clone(),
      head_sha: evidence.head_sha.clone(),
      merge_commit: "c".repeat(40),
    };
    evidence.ci = CiState::Passing;
    evidence.failure_diagnostics = None;
    evidence.open = false;
    evidence.merged = true;
    evidence.merge_commit = Some(integration.merge_commit.clone());
    store.command(Some(&owner), publication).unwrap();

    let before = store.read().unwrap();
    let task = "build".to_owned();
    let complete = || Command::CompleteIntegrated {
      task: task.clone(),
      expected_board_revision: before.board_revision(),
      integration: integration.clone(),
    };
    let app = router(store.clone(), PORT);
    let opt_in = |mut request: Request, versions: &[&'static str]| {
      for &version in versions {
        request
          .headers_mut()
          .append(INTEGRATION_COMPLETIONS_HEADER, HeaderValue::from_static(version));
      }
      request
    };
    for (version, headers) in [
      (WireVersion::V1, &[FEATURE_VERSION][..]),
      (WireVersion::V2, &[][..]),
      (WireVersion::V2, &["2"][..]),
      (WireVersion::V2, &[FEATURE_VERSION, FEATURE_VERSION][..]),
    ] {
      let request = opt_in(post(version.command(), &complete(), Some(&owner)), headers);
      let response = app.clone().oneshot(request).await.unwrap();
      assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    assert_eq!(store.read().unwrap().revision, before.revision);

    let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = socket.local_addr().unwrap().port();
    let identity = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let client = Client::new(port, identity.cert.der()).unwrap();
    let listener = TlsListener::new(socket, identity.cert.der().to_vec(), identity.key_pair.serialize_der()).unwrap();
    let server = tokio::spawn({
      let store = store.clone();
      async move { axum::serve(listener, router(store, port)).await }
    });
    assert!(client.wire_version().await.unwrap() == WireVersion::V2);
    let mut watches = Box::pin(async {
      tokio::join!(
        client.watch(&owner, before.revision),
        client.watch_timeline(&owner, &task, before.revision),
      )
    });
    assert!(
      tokio::time::timeout(Duration::from_millis(50), &mut watches)
        .await
        .is_err()
    );
    let Reply::IntegratedCompletion(saved) = client.command(Some(&owner), complete()).await.unwrap() else {
      panic!("expected an integrated completion");
    };
    assert_eq!(saved.task, task);
    assert_eq!(saved.completed_by, owner.member_id);
    assert_eq!(saved.completed_by_name, "lead");
    assert_eq!(saved.integration, integration);
    let Reply::IntegratedCompletion(replayed) = client.command(Some(&owner), complete()).await.unwrap() else {
      panic!("expected the original integrated completion");
    };
    assert_eq!(replayed, saved);
    let through = before.revision + 1;
    assert_eq!(store.read().unwrap().revision, through);
    let (snapshot_watch, timeline_watch) = tokio::time::timeout(Duration::from_secs(5), watches).await.unwrap();
    let watched = snapshot_watch.unwrap().unwrap();
    assert_eq!(watched.revision, through);
    assert_eq!(watched.board_revision, before.board_revision() + 1);
    assert_eq!(watched.integration_completions.as_slice(), std::slice::from_ref(&saved));
    let completed_task = json!(watched.tasks[0].completion);
    assert_eq!(completed_task["by"], "lead");
    let watched = timeline_watch.unwrap().unwrap();
    assert_eq!(watched.events.len(), 1);
    assert_eq!(watched.events[0].reported_by, Some(owner.member_id));
    assert_eq!(
      watched.events[0].activity,
      Activity::TaskIntegrationCompleted {
        completion: saved.clone()
      }
    );

    let read_json = async |request: Request| {
      let response = app.clone().oneshot(request).await.unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      let bytes = to_bytes(response.into_body(), MAX_RESPONSE_BYTES).await.unwrap();
      serde_json::from_slice::<Value>(&bytes).unwrap()
    };
    for (version, headers, rich) in [
      (WireVersion::V1, &[FEATURE_VERSION][..], false),
      (WireVersion::V2, &[][..], false),
      (WireVersion::V2, &["2"][..], false),
      (WireVersion::V2, &[FEATURE_VERSION, FEATURE_VERSION][..], false),
      (WireVersion::V2, &[FEATURE_VERSION][..], true),
    ] {
      let prepare = |request| {
        let mut request = opt_in(request, headers);
        if !rich {
          request
            .headers_mut()
            .insert(TIMELINE_ATTENTION_HEADER, HeaderValue::from_static(FEATURE_VERSION));
        }
        request
      };
      let snapshot = read_json(prepare(post(version.command(), &Command::Snapshot, Some(&owner)))).await;
      let watch_request = WatchRequest { after: before.revision };
      let watch = read_json(prepare(post(version.watch(), &watch_request, Some(&owner)))).await;
      let reports = rich.then(|| json!([saved]));
      assert_eq!(snapshot["data"], watch);
      assert_eq!(watch.get("integration_completions"), reports.as_ref());
      assert_eq!(watch["tasks"][0]["completion"], completed_task);

      let timeline_request = Command::Timeline {
        task: task.clone(),
        after: Some(before.revision),
      };
      let timeline = read_json(prepare(post(version.command(), &timeline_request, Some(&owner)))).await;
      let watch_request = TimelineWatchRequest {
        task: &task,
        after: before.revision,
      };
      let watched = read_json(prepare(post(version.timeline(), &watch_request, Some(&owner)))).await;
      assert_eq!(timeline["data"], watched);
      assert_eq!(watched["through_revision"], through);
      let events = watched["events"].as_array().unwrap();
      assert_eq!(events.len(), 1);
      assert_eq!(events[0]["revision"], through);
      assert_eq!(events[0]["task"], "build");
      assert_eq!(events[0]["reported_by"], json!(owner.member_id));
      let (kind, completion) = if rich {
        ("task_integration_completed", Some(json!(saved)))
      } else {
        ("task_completed", None)
      };
      assert_eq!(events[0]["kind"], kind);
      assert_eq!(events[0].get("completion"), completion.as_ref());
    }
    server.abort();
  }

  #[tokio::test]
  async fn review_decisions_are_independently_opt_in_on_writes_reads_and_watches() {
    use super::super::reviews::{ReviewDecision, ReviewDecisionInput};
    use axum::body::to_bytes;
    use serde_json::{Value, json};

    let (_directory, store, owner) = project();
    let (job, publication) = ci_publication(&store, &owner);
    store.command(Some(&owner), publication).unwrap();
    let invitation = Credential::generate(owner.project_id, Uuid::new_v4());
    let reviewer = Credential::generate(invitation.project_id, invitation.member_id);
    let joining = Credential::from_bearer(&reviewer.bearer()).unwrap();
    let ticket = Credential::from_bearer(&invitation.bearer()).unwrap();
    store
      .command(
        Some(&owner),
        Command::Invite {
          name: "reviewer".into(),
          invitation,
        },
      )
      .unwrap();
    store
      .command(
        None,
        Command::Join {
          invitation: ticket,
          credential: joining,
        },
      )
      .unwrap();

    let after = store.read().unwrap().revision;
    store
      .command(
        Some(&owner),
        Command::ReportBlocker {
          task: "build".into(),
          id: Uuid::new_v4(),
          note: "Fixture blocker".into(),
        },
      )
      .unwrap();
    let before_decision = store.read().unwrap().revision;
    let input = ReviewDecisionInput {
      id: Uuid::new_v4(),
      epoch: 1,
      base_sha: "a".repeat(40),
      head_sha: "b".repeat(40),
      decision: ReviewDecision::ChangesRequested,
    };
    let report = || Command::ReportReviewDecision {
      job,
      input: input.clone(),
    };
    let app = router(store.clone(), PORT);
    let with_decisions = |mut request: Request, versions: &[&'static str]| {
      for &version in versions {
        request
          .headers_mut()
          .append(REVIEW_DECISIONS_HEADER, HeaderValue::from_static(version));
      }
      request
    };
    for (version, headers) in [
      (WireVersion::V1, &[FEATURE_VERSION][..]),
      (WireVersion::V2, &[][..]),
      (WireVersion::V2, &["2"][..]),
      (WireVersion::V2, &[FEATURE_VERSION, FEATURE_VERSION][..]),
    ] {
      let request = post(version.command(), &report(), Some(&reviewer));
      let response = app.clone().oneshot(with_decisions(request, headers)).await.unwrap();
      assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    assert_eq!(store.read().unwrap().revision, before_decision);

    let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = socket.local_addr().unwrap().port();
    let identity = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let client = Client::new(port, identity.cert.der()).unwrap();
    let listener = TlsListener::new(socket, identity.cert.der().to_vec(), identity.key_pair.serialize_der()).unwrap();
    let server = tokio::spawn({
      let store = store.clone();
      async move { axum::serve(listener, router(store, port)).await }
    });
    assert!(client.wire_version().await.unwrap() == WireVersion::V2);
    let mut watches = Box::pin(async {
      tokio::join!(
        client.watch(&owner, before_decision),
        client.watch_timeline(&owner, "build", before_decision),
      )
    });
    assert!(
      tokio::time::timeout(Duration::from_millis(50), &mut watches)
        .await
        .is_err()
    );
    let Reply::ReportedReviewDecision(saved) = client.command(Some(&reviewer), report()).await.unwrap() else {
      panic!("expected a reported review decision");
    };
    assert_eq!(saved.reported_by, reviewer.member_id);
    assert_eq!(saved.reported_by_name, "reviewer");
    assert_eq!(saved.id, input.id);
    assert_eq!(saved.decision, input.decision);
    let Reply::ReportedReviewDecision(replayed) = client.command(Some(&reviewer), report()).await.unwrap() else {
      panic!("expected the original report");
    };
    assert_eq!(replayed, saved);
    let through = before_decision + 1;
    assert_eq!(store.read().unwrap().revision, through);
    let (snapshot_watch, timeline_watch) = tokio::time::timeout(Duration::from_secs(5), watches).await.unwrap();
    let watched = snapshot_watch.unwrap().unwrap();
    assert_eq!(watched.revision, through);
    assert_eq!(
      watched.reviews[0].reported_decisions.as_slice(),
      std::slice::from_ref(&saved)
    );
    let Reply::ReviewHistory(Some(history)) = client
      .command(Some(&owner), Command::ReviewHistory { job })
      .await
      .unwrap()
    else {
      panic!("expected review history");
    };
    assert_eq!(history.reported_decisions.as_slice(), std::slice::from_ref(&saved));
    let watched = timeline_watch.unwrap().unwrap();
    assert_eq!(watched.events.len(), 1);
    assert_eq!(watched.events[0].reported_by, Some(reviewer.member_id));
    assert_eq!(
      watched.events[0].activity,
      Activity::ReviewDecisionReported { report: saved.clone() }
    );

    let read_json = async |request: Request| {
      let response = app.clone().oneshot(request).await.unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      let bytes = to_bytes(response.into_body(), MAX_RESPONSE_BYTES).await.unwrap();
      serde_json::from_slice::<Value>(&bytes).unwrap()
    };
    for (version, decision_headers, attention, decisions) in [
      (WireVersion::V1, &[FEATURE_VERSION][..], true, false),
      (WireVersion::V2, &[][..], true, false),
      (WireVersion::V2, &["2"][..], false, false),
      (WireVersion::V2, &[FEATURE_VERSION, FEATURE_VERSION][..], false, false),
      (WireVersion::V2, &[FEATURE_VERSION][..], false, true),
      (WireVersion::V2, &[FEATURE_VERSION][..], true, true),
    ] {
      let prepare = |request| {
        let mut request = with_decisions(request, decision_headers);
        if attention {
          request
            .headers_mut()
            .insert(TIMELINE_ATTENTION_HEADER, HeaderValue::from_static(FEATURE_VERSION));
        }
        request
      };
      let snapshot = read_json(prepare(post(version.command(), &Command::Snapshot, Some(&owner)))).await;
      let watch = read_json(prepare(post(version.watch(), &WatchRequest { after }, Some(&owner)))).await;
      let reports = decisions.then(|| json!([saved]));
      assert_eq!(
        snapshot["data"]["reviews"][0].get("reported_decisions"),
        reports.as_ref()
      );
      assert_eq!(watch["reviews"][0].get("reported_decisions"), reports.as_ref());
      assert_eq!(watch["revision"], through);
      if version == WireVersion::V2 {
        let history = read_json(prepare(post(
          version.command(),
          &Command::ReviewHistory { job },
          Some(&owner),
        )))
        .await;
        assert_eq!(history["data"].get("reported_decisions"), reports.as_ref());
      }
      let history_request = Command::Timeline {
        task: "build".into(),
        after: Some(after),
      };
      let watch_request = TimelineWatchRequest { task: "build", after };
      let timeline = read_json(prepare(post(version.command(), &history_request, Some(&owner)))).await;
      let watched = read_json(prepare(post(version.timeline(), &watch_request, Some(&owner)))).await;
      assert_eq!(timeline["data"], watched);
      assert_eq!(watched["through_revision"], through);
      let kinds: Vec<_> = watched["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["kind"].as_str().unwrap())
        .collect();
      let expected: Vec<_> = [
        (version == WireVersion::V2 && attention).then_some("blocker_reported"),
        decisions.then_some("review_decision_reported"),
      ]
      .into_iter()
      .flatten()
      .collect();
      assert_eq!(kinds, expected);
    }
    server.abort();
  }

  #[tokio::test]
  async fn client_negotiates_v1_and_strips_diagnostics_before_its_single_post() {
    let (_directory, store, owner) = project();
    let (_job, publication) = ci_publication(&store, &owner);
    let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = socket.local_addr().unwrap().port();
    let identity = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let client = Client::new(port, identity.cert.der()).unwrap();
    let listener = TlsListener::new(socket, identity.cert.der().to_vec(), identity.key_pair.serialize_der()).unwrap();
    let app = project_router(WireVersion::V1.routes(), store, port);
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    assert!(!client.supports_failure_diagnostics().await.unwrap());
    let Reply::Review(Some(review)) = client.command(Some(&owner), publication).await.unwrap() else {
      panic!("expected updated v1 review");
    };
    assert!(review.evidence.unwrap().failure_diagnostics.is_none());
    server.abort();
  }

  #[tokio::test]
  async fn client_renegotiates_a_changed_host_without_replaying_the_current_post() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let (_directory, store, owner) = project();
    let (job, publication) = ci_publication(&store, &owner);
    let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = socket.local_addr().unwrap().port();
    let identity = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let client = Client::new(port, identity.cert.der()).unwrap();
    let listener = TlsListener::new(socket, identity.cert.der().to_vec(), identity.key_pair.serialize_der()).unwrap();
    let supports_v2 = Arc::new(AtomicBool::new(true));
    let probe = supports_v2.clone();
    let routes = WireVersion::V1.routes().route(
      CAPABILITIES_PATH,
      get(move || async move {
        if probe.load(Ordering::Relaxed) {
          Json(Capabilities { version: 2 }).into_response()
        } else {
          StatusCode::NOT_FOUND.into_response()
        }
      }),
    );
    let app = project_router(routes, store.clone(), port);
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    assert!(client.supports_failure_diagnostics().await.unwrap());
    supports_v2.store(false, Ordering::Relaxed);
    let result = client.command(Some(&owner), publication).await;
    assert!(retryable_project_read(
      &result.err().expect("the selected v2 command route is absent")
    ));
    let Reply::Review(Some(recent)) = store.command(Some(&owner), Command::Review { job }).unwrap() else {
      panic!("expected unchanged v1 review");
    };
    assert!(recent.evidence.is_none(), "the POST was unexpectedly replayed on v1");
    assert!(!client.supports_failure_diagnostics().await.unwrap());
    server.abort();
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
  async fn timeline_attention_is_opt_in_on_v2_reads_and_watches() {
    use super::super::{JobObservation, JobStatus, WorktreeStatus};
    use axum::body::to_bytes;
    use serde_json::{Value, json};

    let (_directory, store, owner) = project();
    let (job, _) = ci_publication(&store, &owner);
    let initial = store.read().unwrap();
    let after = initial.revision;
    let job_revision = initial.jobs[&job].admission.job.revision;
    let blocker = Uuid::new_v4();
    for command in [
      Command::ReportBlocker {
        task: "build".into(),
        id: blocker,
        note: "Fixture blocker detail".into(),
      },
      Command::ResolveBlocker {
        id: blocker,
        note: "Fixture resolution detail".into(),
      },
    ] {
      store.command(Some(&owner), command).unwrap();
    }
    let sample = JobObservation {
      status: JobStatus::Running,
      worktree: WorktreeStatus::Clean,
      needs_input: false,
      has_session: true,
      head: Some("b".repeat(40)),
    };
    let observe = |expected_revision, observation| {
      store
        .command(
          Some(&owner),
          Command::ObserveJob {
            id: job,
            expected_revision,
            observation,
          },
        )
        .unwrap();
    };
    observe(job_revision, sample.clone());
    store.expire_job_reports(u64::MAX).unwrap();
    observe(job_revision + 1, sample.clone());
    store.expire_job_reports(u64::MAX).unwrap();
    let fresh_head = "c".repeat(40);
    observe(
      job_revision + 2,
      JobObservation {
        status: JobStatus::Idle,
        head: Some(fresh_head.clone()),
        ..sample
      },
    );
    let through = store.read().unwrap().revision;
    let upgraded = [
      "blocker_reported",
      "blocker_resolved",
      "job_observed",
      "job_reports_stale",
      "job_report_recovered",
      "job_reports_stale",
      "job_report_recovered",
    ];
    let legacy = ["job_observed", "job_observed"];
    let app = router(store.clone(), PORT);
    for (version, header_values, rich) in [
      (WireVersion::V1, &[][..], false),
      (WireVersion::V1, &[FEATURE_VERSION][..], false),
      (WireVersion::V2, &[][..], false),
      (WireVersion::V2, &["2"][..], false),
      (WireVersion::V2, &[FEATURE_VERSION, FEATURE_VERSION][..], false),
      (WireVersion::V2, &[FEATURE_VERSION][..], true),
    ] {
      let read = post(
        version.command(),
        &Command::Timeline {
          task: "build".into(),
          after: Some(after),
        },
        Some(&owner),
      );
      let watch = post(
        version.timeline(),
        &TimelineWatchRequest { task: "build", after },
        Some(&owner),
      );
      for (mut request, envelope) in [(read, true), (watch, false)] {
        for &value in header_values {
          request
            .headers_mut()
            .append(TIMELINE_ATTENTION_HEADER, HeaderValue::from_static(value));
        }
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), MAX_RESPONSE_BYTES).await.unwrap();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        let batch = if envelope { &json["data"] } else { &json };
        assert_eq!(batch["through_revision"], through);
        assert_eq!(batch["history_gap"], false);
        let text = std::str::from_utf8(&bytes).unwrap();
        assert!(!text.contains("Fixture blocker detail"));
        assert!(!text.contains("Fixture resolution detail"));
        let events = batch["events"].as_array().unwrap();
        let kinds = events
          .iter()
          .map(|event| event["kind"].as_str().unwrap())
          .collect::<Vec<_>>();
        let expected: &[&str] = if rich { &upgraded } else { &legacy };
        assert_eq!(kinds.as_slice(), expected);
        assert_eq!(events.last().unwrap()["observation"]["head"], fresh_head);
        assert_eq!(events.last().unwrap()["reported_by"], json!(owner.member_id));
        if rich {
          assert_eq!(events[0]["blocker"], json!(blocker));
          assert_eq!(events[1]["blocker"], json!(blocker));
          assert_eq!(events[3].get("reported_by"), Some(&Value::Null));
          assert_eq!(events[3]["jobs"], json!([job]));
          assert!(events[4]["observation"].is_null());
        }
      }
    }

    // The real client opts in for both paths without changing the request bodies.
    let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = socket.local_addr().unwrap().port();
    let identity = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let client = Client::new(port, identity.cert.der()).unwrap();
    let listener = TlsListener::new(socket, identity.cert.der().to_vec(), identity.key_pair.serialize_der()).unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router(store, port)).await });
    let Reply::Timeline(read) = client
      .command(
        Some(&owner),
        Command::Timeline {
          task: "build".into(),
          after: Some(after),
        },
      )
      .await
      .unwrap()
    else {
      panic!("expected a timeline");
    };
    let watched = client.watch_timeline(&owner, "build", after).await.unwrap().unwrap();
    assert_eq!(watched, read);
    assert_eq!(read.events.len(), upgraded.len());
    let error = client.watch_timeline(&owner, "build", through + 1).await.unwrap_err();
    assert_eq!(
      error.downcast_ref::<ProjectHttpError>().unwrap().status,
      StatusCode::CONFLICT
    );
    server.abort();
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
pub(super) struct ProjectFeatureUnavailable(&'static str);

impl std::fmt::Display for ProjectFeatureUnavailable {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    formatter.write_str(self.0)
  }
}

impl Error for ProjectFeatureUnavailable {}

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
  protocol: Mutex<Option<(WireVersion, Instant)>>,
}

struct WireResponse {
  status: reqwest::StatusCode,
  empty_router_response: bool,
  body: Vec<u8>,
}

impl WireResponse {
  fn route_absent(&self) -> bool {
    self.status == StatusCode::NOT_FOUND && self.empty_router_response && self.body.is_empty()
  }

  fn json<T: DeserializeOwned>(self) -> Result<T> {
    if !self.status.is_success() {
      let status = self.status;
      let message = match serde_json::from_slice::<Failure>(&self.body) {
        Ok(body) if status.is_client_error() => body.error,
        _ => format!("Local project service rejected the request ({status})"),
      };
      return Err(ProjectHttpError { status, message }.into());
    }
    serde_json::from_slice(&self.body).map_err(|_| anyhow::anyhow!("Invalid response from the local project service"))
  }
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
      protocol: Mutex::new(None),
    })
  }

  pub(super) async fn supports_failure_diagnostics(&self) -> Result<bool> {
    Ok(self.wire_version().await? == WireVersion::V2)
  }

  async fn wire_version(&self) -> Result<WireVersion> {
    let mut cached = self.protocol.lock().await;
    if let Some((version, expires)) = *cached
      && Instant::now() < expires
    {
      return Ok(version);
    }
    // Negotiate with a read before sending any command. Only the pinned
    // server's empty default route miss attests that this is a v1 host.
    let response = receive(self.http.get(format!("{}{CAPABILITIES_PATH}", self.base))).await?;
    let version = if response.route_absent() {
      WireVersion::V1
    } else {
      let capabilities: Capabilities = response.json()?;
      ensure!(capabilities.version == 2, "Unrecognized Swarm project protocol version");
      WireVersion::V2
    };
    *cached = Some((version, Instant::now() + CAPABILITIES_TTL));
    Ok(version)
  }

  pub(crate) async fn command(&self, credential: Option<&Credential>, mut command: Command) -> Result<Reply> {
    let version = self.wire_version().await?;
    if is_blocker_command(&command) {
      self
        .require_feature(
          version,
          TASK_BLOCKERS_PATH,
          "Update the Swarm project host before reporting or resolving task blockers",
        )
        .await?;
    }
    if is_prepared_worktree_write(&command) {
      self
        .require_feature(
          version,
          PREPARED_WORKTREES_PATH,
          "Update the Swarm project host before sharing or dispatching a prepared worktree",
        )
        .await?;
    }
    if matches!(command, Command::ReviewHistory { .. }) {
      self
        .require_feature(
          version,
          REVIEW_HISTORY_PATH,
          "Update the Swarm project host before opening review history",
        )
        .await?;
    }
    if is_review_decision_write(&command) {
      self
        .require_feature(
          version,
          REVIEW_DECISIONS_PATH,
          "Update the Swarm project host before reporting review decisions",
        )
        .await?;
    }
    if is_integration_completion_write(&command) {
      self
        .require_feature(
          version,
          INTEGRATION_COMPLETIONS_PATH,
          "Update the Swarm project host before completing tasks with integration evidence",
        )
        .await?;
    }
    if is_peer_review_handoff_write(&command) {
      self
        .require_feature(
          version,
          PEER_REVIEW_HANDOFFS_PATH,
          "Update the Swarm project host before requesting review of an exact revision",
        )
        .await?;
    }
    if version == WireVersion::V1
      && let Command::PublishReview { evidence, .. } = &mut command
    {
      evidence.failure_diagnostics = None;
    }
    let features = WireFeatures {
      timeline_attention: matches!(&command, Command::Timeline { .. }),
      prepared_worktrees: true,
      review_decisions: true,
      integration_completions: true,
      pending_integrations: true,
      peer_review_handoffs: true,
    };
    self
      .post(version, version.command(), credential, &command, features)
      .await
  }

  async fn require_feature(&self, version: WireVersion, path: &str, upgrade: &'static str) -> Result<()> {
    ensure!(version == WireVersion::V2, ProjectFeatureUnavailable(upgrade));
    // Older v2 replicas accept ordinary reads but lack this command. Probe
    // the pinned host before submitting, and never retry a mutation here.
    let response = receive(self.http.get(format!("{}{path}", self.base))).await?;
    ensure!(!response.route_absent(), ProjectFeatureUnavailable(upgrade));
    let capability: Capabilities = response.json()?;
    ensure!(capability.version == 1, "Unrecognized Swarm feature version for {path}");
    Ok(())
  }

  pub(crate) async fn watch(&self, credential: &Credential, after: u64) -> Result<Option<ProjectSnapshot>> {
    let version = self.wire_version().await?;
    self
      .post(
        version,
        version.watch(),
        Some(credential),
        &WatchRequest { after },
        WireFeatures {
          prepared_worktrees: true,
          review_decisions: true,
          integration_completions: true,
          pending_integrations: true,
          ..WireFeatures::default()
        },
      )
      .await
  }

  pub(super) async fn watch_timeline(
    &self,
    credential: &Credential,
    task: &str,
    after: u64,
  ) -> Result<Option<TimelineBatch>> {
    let version = self.wire_version().await?;
    self
      .post(
        version,
        version.timeline(),
        Some(credential),
        &TimelineWatchRequest { task, after },
        WireFeatures {
          timeline_attention: true,
          review_decisions: true,
          integration_completions: true,
          ..WireFeatures::default()
        },
      )
      .await
  }

  async fn post<T: Serialize, R: DeserializeOwned>(
    &self,
    version: WireVersion,
    path: &str,
    credential: Option<&Credential>,
    payload: &T,
    features: WireFeatures,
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
    // Older v2 hosts ignore feature headers and return their original shape.
    if version == WireVersion::V2 {
      if features.timeline_attention {
        request = request.header(TIMELINE_ATTENTION_HEADER, FEATURE_VERSION);
      }
      if features.prepared_worktrees {
        request = request.header(PREPARED_WORKTREES_HEADER, FEATURE_VERSION);
      }
      if features.review_decisions {
        request = request.header(REVIEW_DECISIONS_HEADER, FEATURE_VERSION);
      }
      if features.integration_completions {
        request = request.header(INTEGRATION_COMPLETIONS_HEADER, FEATURE_VERSION);
      }
      if features.pending_integrations {
        request = request.header(PENDING_INTEGRATIONS_HEADER, FEATURE_VERSION);
      }
      if features.peer_review_handoffs {
        request = request.header(PEER_REVIEW_HANDOFFS_HEADER, FEATURE_VERSION);
      }
    }
    if let Some(credential) = credential {
      request = request.bearer_auth(credential.bearer());
    }
    let response = receive(request).await?;
    if version == WireVersion::V2 && response.route_absent() {
      // The host may have restarted with a different version since discovery.
      // A later read can renegotiate, but never replay this command here.
      let mut cached = self.protocol.lock().await;
      if cached.is_some_and(|(known, _)| known == version) {
        *cached = None;
      }
      return Err(ProjectConnectionError("The Swarm project protocol changed; read the current project state").into());
    }
    response.json()
  }
}

async fn receive(request: reqwest::RequestBuilder) -> Result<WireResponse> {
  let mut response = request
    .send()
    .await
    .map_err(|error| connection_error(error, "Could not confirm the local project request"))?;
  let status = response.status();
  let headers = response.headers();
  let empty_router_response = headers
    .get(header::CACHE_CONTROL)
    .is_some_and(|value| value == "no-store")
    && !headers.contains_key(header::CONTENT_TYPE);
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
  Ok(WireResponse {
    status,
    empty_router_response,
    body,
  })
}
