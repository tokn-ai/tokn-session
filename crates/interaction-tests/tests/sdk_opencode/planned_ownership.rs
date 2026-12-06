use super::{SELECTED_MODEL, configure, wait_for_initial_model_requests, wait_ready};
use axum::{
  Json, Router,
  http::{HeaderMap, StatusCode, header::AUTHORIZATION},
  routing::get,
};
use serde_json::{Value, json};
use std::{
  env, fs,
  path::{Path, PathBuf},
  process::Stdio,
  sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
  },
  time::Duration,
};
use tokio::{
  io::{AsyncBufReadExt, BufReader},
  process::{Child, Command},
  sync::Notify,
};
use tokn_interaction_core::session_ownership::SessionOwnership;
use tokn_interaction_tests::{ModelServer, ModelStep, RecordingProxy, TestResult, Trace, WireRecord};
use tokn_session_sdk::{
  Client, CreationPhase, Event, Events, FirstInputState, Provider, RuntimeCredentials, RuntimeMode,
  RuntimeProfileInput, SessionSnapshot, Uuid,
};

const PROFILE: &str = "Offline OpenCode planned ownership fixture";
const USERNAME: &str = "opencode";
const PASSWORD: &str = "offline-planned-ownership-fixture";
const REFUSED: &str = "This fixture message must never be sent.";
const VALID: &str = "Reply after a separate planned session was refused.";
const DEADLINE: Duration = Duration::from_secs(15);

#[tokio::test]
#[ignore = "requires pinned OpenCode in the network-disabled Linux SDK Docker runner"]
async fn sdk_releases_opencode_planned_ownership_after_model_refusal() -> TestResult {
  check_released_ownership(Refusal::StaleModel).await
}

#[tokio::test]
#[ignore = "requires pinned OpenCode in the network-disabled Linux SDK Docker runner"]
async fn sdk_releases_opencode_planned_ownership_after_tool_denials_refusal() -> TestResult {
  check_released_ownership(Refusal::UnsupportedToolDenials).await
}

#[derive(Clone, Copy)]
enum Refusal {
  StaleModel,
  UnsupportedToolDenials,
}

async fn check_released_ownership(refusal: Refusal) -> TestResult {
  let root = PathBuf::from(env::var_os("TOKN_SDK_TEST_ROOT").ok_or("Missing fixture home")?);
  let cli = PathBuf::from(env::var_os("TOKN_SDK_TEST_CLI").ok_or("Missing fixture CLI")?);
  let home = PathBuf::from(env::var_os("HOME").ok_or("Missing fixture user home")?);
  let project_dir = root.join("opencode-planned-ownership");
  fs::create_dir(&project_dir)?;
  let project_dir = project_dir.canonicalize()?;
  let model = ModelServer::start(vec![
    ModelStep::text("Local fixture title"),
    ModelStep::text("Local fixture result"),
  ])
  .await?;
  configure(&root, &model, json!({"*":"deny"}))?;
  let (_native, endpoint) = start_opencode(&project_dir).await?;
  let http = reqwest::Client::builder()
    .no_proxy()
    .timeout(DEADLINE)
    .redirect(reqwest::redirect::Policy::none())
    .build()?;
  let prefetch = http
    .get(format!("{endpoint}/api/model"))
    .query(&[("location[directory]", &project_dir)])
    .basic_auth(USERNAME, Some(PASSWORD))
    .build()?;
  let authorization = prefetch
    .headers()
    .get(AUTHORIZATION)
    .ok_or("Missing fixture authorization")?
    .clone();
  let native_models = http
    .execute(prefetch)
    .await?
    .error_for_status()?
    .json::<Value>()
    .await?;
  let gate = Arc::new(ModelReadGate::default());
  let mut routes = Router::new().route(
    "/api/model",
    get({
      let gate = gate.clone();
      let authorization = authorization.clone();
      move |headers: HeaderMap| {
        let authorized = headers.get(AUTHORIZATION) == Some(&authorization);
        let gate = gate.clone();
        let mut models = native_models.clone();
        async move {
          if !authorized {
            return Err(StatusCode::UNAUTHORIZED);
          }
          // Discovery and admission receive the original picker result. The
          // runtime's next read occurs with the planned session lease held.
          if gate.reads.fetch_add(1, Ordering::SeqCst) == 2 {
            gate.held.notify_one();
            gate.release.notified().await;
            if matches!(refusal, Refusal::StaleModel) {
              models["data"] = json!([]);
            }
          }
          Ok(Json(models))
        }
      }
    }),
  );
  if matches!(refusal, Refusal::UnsupportedToolDenials) {
    // Keep the real native server and its routes. Advertise an API schema
    // whose creation contract does not accept session-level permissions.
    let mut schema = http
      .get(format!("{endpoint}/openapi.json"))
      .basic_auth(USERNAME, Some(PASSWORD))
      .send()
      .await?
      .error_for_status()?
      .json::<Value>()
      .await?;
    let properties = schema
      .pointer_mut("/paths/~1api~1session/post/requestBody/content/application~1json/schema/properties")
      .and_then(Value::as_object_mut)
      .ok_or("Missing pinned OpenCode creation schema")?;
    properties
      .remove("permissions")
      .ok_or("Missing pinned OpenCode permissions schema")?;
    routes = routes.route(
      "/openapi.json",
      get(move |headers: HeaderMap| {
        let authorized = headers.get(AUTHORIZATION) == Some(&authorization);
        let schema = schema.clone();
        async move { authorized.then_some(Json(schema)).ok_or(StatusCode::UNAUTHORIZED) }
      }),
    );
  }
  let trace = Trace::default();
  let proxy = RecordingProxy::start_with_routes(&endpoint, trace.clone(), routes).await?;

  assert!(Client::connect().await?.is_none());
  let client = Client::connect_or_start(&cli).await?;
  let project = client.register_project(&project_dir).await?;
  let profiles = client
    .save_runtime_profile(
      client.runtime_profiles().await?.revision,
      RuntimeProfileInput {
        profile_id: None,
        name: PROFILE.into(),
        provider: Provider::OpenCode,
        mode: RuntimeMode::Attached,
        executable: None,
        arguments: Vec::new(),
        working_directory: Some(project.folder_path.clone()),
        endpoint: Some(proxy.url()),
        environment: None,
        credentials: Some(RuntimeCredentials::Basic {
          username: USERNAME.into(),
          password: PASSWORD.into(),
        }),
        is_default: true,
      },
    )
    .await?;
  let profile = profiles
    .profiles
    .iter()
    .find(|profile| profile.name == PROFILE)
    .ok_or("Missing OpenCode ownership profile")?;
  let runtime = client
    .start_runtime(Uuid::new_v4(), &profile.profile_id, profiles.revision)
    .await?;
  let draft = client.prepare_session(&project, Provider::OpenCode, REFUSED).await?;
  let models = client.creation_models(&draft).await?;
  let selection = models
    .models()
    .iter()
    .find(|choice| choice.model.model_id == SELECTED_MODEL && choice.model.model_provider.as_deref() == Some("local"))
    .ok_or("Missing the requested native model")?;
  let draft = draft.with_model(&models, selection)?;
  let draft = match refusal {
    Refusal::StaleModel => draft,
    Refusal::UnsupportedToolDenials => draft.with_opencode_tool_denials(["webfetch"])?,
  };
  let mut events = client.events().await?;
  assert!(matches!(
    tokio::time::timeout(DEADLINE, events.next()).await??,
    Some(Event::Ready)
  ));
  client.create_session(&draft).await?;
  tokio::time::timeout(DEADLINE, gate.held.notified()).await?;
  let during = wait_phase(&mut events, draft.request_id, CreationPhase::NativeCreateUncertain).await?;
  let planned = during
    .session_id
    .as_deref()
    .ok_or("Missing planned native session ID")?;
  let ownership = SessionOwnership::new(Some(home.join(".tokn/sessions/viewer/session-leases")))?;
  let held = ownership.acquire(Provider::OpenCode, planned);
  gate.release.notify_one();
  assert!(
    held.is_err(),
    "The runtime model read did not hold the planned native session lease"
  );

  let failed = wait_phase(&mut events, draft.request_id, CreationPhase::Failed).await?;
  assert_eq!(failed.session_id.as_deref(), Some(planned));
  assert_eq!(failed.creation_input_state, Some(FirstInputState::NotAttempted));
  assert!(failed.session_key.is_none());
  let reason = match refusal {
    Refusal::StaleModel => "no longer available",
    Refusal::UnsupportedToolDenials => "creation and read-back of session tool permissions are required",
  };
  assert!(
    failed
      .message
      .as_deref()
      .is_some_and(|message| message.contains(reason)),
    "{failed:?}"
  );
  let _released = ownership.acquire(Provider::OpenCode, planned)?;
  assert!(
    native_writes(&trace).is_empty(),
    "The failed launch dispatched a native write"
  );
  assert!(model.requests().is_empty());
  let inventory = client.runtime_inventory().await?;
  let [connected] = inventory.runtimes.as_slice() else {
    return Err("The expected OpenCode runtime was unavailable after the refusal".into());
  };
  assert_eq!(connected.instance_id, runtime.instance_id);
  assert_eq!(connected.status, "connected");

  let valid = client
    .prepare_session(&project, Provider::OpenCode, VALID)
    .await?
    .with_model(&models, selection)?;
  let session = client.create_session(&valid).await?;
  wait_for_initial_model_requests(&session, &model).await?;
  let ready = wait_ready(&session).await?;
  let actual = ready
    .session_id
    .as_deref()
    .ok_or("Missing successful native session ID")?;
  assert_ne!(actual, planned);
  assert_eq!(ready.creation_input_state, Some(FirstInputState::Accepted));
  assert_eq!(
    session.control_status().await?.instance_id.as_deref(),
    Some(runtime.instance_id.as_str())
  );
  assert_eq!(
    native_writes(&trace),
    ["/api/session".to_owned(), format!("/api/session/{actual}/prompt")]
  );
  let requests = model.requests();
  assert!(
    requests
      .iter()
      .any(|request| request["messages"].to_string().contains(VALID))
  );
  assert!(
    requests
      .iter()
      .all(|request| !request["messages"].to_string().contains(REFUSED))
  );
  drop(events);
  client.shutdown().await?;
  Ok(())
}

#[derive(Default)]
struct ModelReadGate {
  reads: AtomicUsize,
  held: Notify,
  release: Notify,
}

async fn wait_phase(events: &mut Events, request_id: Uuid, phase: CreationPhase) -> TestResult<SessionSnapshot> {
  tokio::time::timeout(DEADLINE, async {
    while let Some(event) = events.next().await? {
      if let Event::ManagedSessionChanged(snapshot) = event
        && snapshot.request_id == request_id
        && snapshot.creation_phase == Some(phase)
      {
        return Ok(snapshot);
      }
    }
    Err(format!("The SDK stream ended before the creation reached {phase:?}").into())
  })
  .await
  .map_err(|_| format!("The SDK stream did not report creation phase {phase:?}"))?
}

fn native_writes(trace: &Trace) -> Vec<String> {
  trace
    .records()
    .into_iter()
    .filter_map(|record| match record {
      WireRecord::Http { method, path, .. } if method == "POST" => {
        Some(path.split_once('?').map_or(path.as_str(), |(path, _)| path).to_owned())
      }
      _ => None,
    })
    .collect()
}

async fn start_opencode(cwd: &Path) -> TestResult<(Child, String)> {
  let executable = env::var_os("TOKN_SESSION_OPENCODE_EXECUTABLE").ok_or("Missing pinned OpenCode executable")?;
  let mut child = Command::new(executable)
    .args(["serve", "--hostname", "127.0.0.1", "--port", "0"])
    .current_dir(cwd)
    .env("OPENCODE_SERVER_USERNAME", USERNAME)
    .env("OPENCODE_SERVER_PASSWORD", PASSWORD)
    .env("OPENCODE_PASSWORD", PASSWORD)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .kill_on_drop(true)
    .spawn()?;
  let mut stdout = BufReader::new(child.stdout.take().ok_or("Missing OpenCode stdout")?).lines();
  let endpoint = tokio::time::timeout(Duration::from_secs(45), async {
    while let Some(line) = stdout.next_line().await? {
      if let Some(url) = line
        .strip_prefix("opencode server listening on ")
        .or_else(|| line.strip_prefix("server listening on "))
      {
        return Ok::<_, std::io::Error>(url.trim_end_matches('/').to_owned());
      }
    }
    Err(std::io::Error::other(
      "OpenCode exited before it published its loopback endpoint",
    ))
  })
  .await??;
  let url = reqwest::Url::parse(&endpoint)?;
  if url.scheme() != "http" || url.host_str() != Some("127.0.0.1") || url.port().is_none() {
    return Err("OpenCode did not publish a loopback HTTP endpoint".into());
  }
  tokio::spawn(async move { while matches!(stdout.next_line().await, Ok(Some(_))) {} });
  Ok((child, endpoint))
}
