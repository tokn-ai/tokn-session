use super::{INHERITED_TOOLS, MANAGED_TOOLS, McpFixture, configure, foreground_count, is_foreground};
use crate::wait_for_foreground_tools;
use std::{
  collections::BTreeMap,
  env, fs,
  path::{Path, PathBuf},
  sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
  },
  time::Duration,
};
use tokio::sync::broadcast;
use tokn_interaction_core::{
  AdapterFuture, Command, DeliveryMode, ErrorKind, ExecutionState, InteractionAdapter, InteractionError,
  InteractionRequest, InteractionService, McpServer, MessageInput, Ownership, Provider, Reply, RuntimeDescriptor,
  RuntimeEvent, RuntimeEventKind, SessionTarget,
  runtime::{
    CreateNativeSessionRequest, CreatedNativeSession, NativeCreationError, NativeSessionDescriptor, ProfileDescriptor,
    RuntimeCoordinator, RuntimeHandle, RuntimeHost, SessionBinding,
  },
  session_ownership::SessionOwnership,
};
use tokn_interaction_tests::{ModelServer, ModelStep, SplitEventRings, TestResult};
use tokn_session_sdk::{Client, HistoryProvider, SessionQuery, Uuid};
use tokn_zcode_adapter::{LaunchOptions, TurnProgress, ZCodeAdapter, new_session_id};

const SIBLING_BOOT: &str = "Initialize the unrelated resident ZCode session.";
const TARGET_BOOT: &str = "Initialize the resident ZCode MCP replacement.";
const MANAGED_AFTER: &str = "Inspect the original resident MCP catalog after recovery.";
const INHERITED_AFTER: &str = "Inspect the inherited MCP catalog after its recovery.";

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires pinned ZCode CLI 0.18.0 in the network-disabled SDK Docker runner"]
async fn recovers_zcode_mcp_generations_after_coordinator_overflow() -> TestResult {
  let root = PathBuf::from(env::var("TOKN_SDK_TEST_ROOT")?);
  let cli = PathBuf::from(env::var("TOKN_SDK_TEST_CLI")?);
  let history_path = PathBuf::from(env::var("ZCODE_SESSION_DB_PATH")?);
  let project = root.join("zcode-mcp-overflow");
  fs::create_dir(&project)?;
  let model = ModelServer::start_with_request_override(
    (0..4)
      .map(|_| ModelStep::text("Local ZCode recovery response."))
      .collect(),
    |request| (!is_foreground(request)).then(|| ModelStep::text("ZCode recovery fixture")),
  )
  .await?;
  let profile = configure(&root, &project, &model)?;
  let mcp = McpFixture::new(&root)?;
  let native_configs = mcp.configure_inherited_mcp(&project)?;
  let probes = Arc::new(Probes::default());
  let interactions = InteractionService::default();
  let runtime = RuntimeCoordinator::new(
    ZCodeHost {
      profile: ProfileDescriptor {
        profile_id: Uuid::new_v4().to_string(),
        revision: 0,
        name: "Offline ZCode recovery fixture".into(),
        provider: Provider::ZCode,
        ownership: Ownership::Managed,
      },
      executable: PathBuf::from(profile.executable.ok_or("Missing pinned ZCode launcher")?),
      arguments: profile.arguments,
      directory: project.clone(),
      history_path,
      environment: profile
        .environment
        .ok_or("Missing offline ZCode provider configuration")?,
      probes: probes.clone(),
    },
    interactions.clone(),
    None,
    SessionOwnership::new(None),
  );
  let inherited = create(&runtime, &project, Vec::new()).await?;
  boot(&runtime, &inherited, &model, 1, SIBLING_BOOT).await?;
  mcp.wait_for_catalog(0, &["baseline", "additional"]).await?;
  let replacement = vec![mcp.managed_stdio("custom")];
  let before_replacement = mcp.trace()?.len();
  let managed = create(&runtime, &project, replacement.clone()).await?;
  let first_witness = boot(&runtime, &managed, &model, 2, TARGET_BOOT).await?;
  mcp.wait_for_catalog(before_replacement, &["custom"]).await?;

  // The daemon owns only saved settings. The two exact native histories were
  // created by the pinned adapter above and are discovered through the SDK.
  assert!(Client::connect().await?.is_none());
  let client = Client::connect_or_start(&cli).await?;
  client.register_project(&project).await?;
  let target_key = session_key(&client, &managed.native.native_id).await?;
  let sibling_key = session_key(&client, &inherited.native.native_id).await?;
  let target = runtime.adopt_created(&managed, target_key.clone()).await?;
  let sibling = runtime.adopt_created(&inherited, sibling_key).await?;
  assert_eq!(target.target.runtime_id, sibling.target.runtime_id);
  assert_eq!(target.target.instance_id, sibling.target.instance_id);
  let generations = [
    runtime.inspect_zcode_mcp_activation(&target).await?,
    runtime.inspect_zcode_mcp_activation(&sibling).await?,
  ];
  assert!(generations.iter().all(|generation| *generation > 0));
  let saved = client.session_by_key(target_key);
  let before_save = (model.requests().len(), mcp.trace()?.len());
  let unconfigured = saved.mcp_configuration().await?;
  let original = saved.set_mcp_configuration(&unconfigured, replacement.clone()).await?;
  let different = vec![mcp.managed_stdio("changed")];
  let newer = saved.set_mcp_configuration(&original, different.clone()).await?;
  assert_eq!(newer.revision, original.revision + 1);
  assert!(saved.compare_mcp_configuration(&different).await?.matches_current);
  assert!(!saved.compare_mcp_configuration(&replacement).await?.matches_current);
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  assert_eq!((model.requests().len(), mcp.trace()?.len()), before_save);

  recover_both(
    &runtime,
    &interactions,
    &probes,
    &target,
    &sibling,
    &first_witness,
    generations,
  )
  .await
  .map_err(|error| format!("Could not recover the original MCP generation: {error}"))?;
  assert_eq!((model.requests().len(), mcp.trace()?.len()), before_save);
  assert_eq!(saved.mcp_configuration().await?, newer);
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  expect_catalog(&runtime, &target, &model, 3, MANAGED_AFTER, &MANAGED_TOOLS).await?;

  let before_clear = (model.requests().len(), mcp.trace()?.len());
  let cleared = saved.set_mcp_configuration(&newer, Vec::new()).await?;
  assert_eq!((cleared.revision, cleared.server_count), (newer.revision + 1, 0));
  assert!(saved.compare_mcp_configuration(&[]).await?.matches_current);
  assert_eq!((model.requests().len(), mcp.trace()?.len()), before_clear);
  let mut events = runtime.subscribe_events();
  let inherited_generation = runtime
    .apply_zcode_mcp_configuration(&target, generations[0], &[])
    .await?;
  assert_eq!(inherited_generation, generations[0] + 1);
  mcp
    .wait_for_catalog(before_clear.1, &["baseline", "additional"])
    .await?;
  assert_eq!(foreground_count(&model), 3);
  let second_witness = native_state_event(&mut events, &target.target, None, "clearing MCP settings").await?;
  let before_second_loss = (model.requests().len(), mcp.trace()?.len());
  recover_both(
    &runtime,
    &interactions,
    &probes,
    &target,
    &sibling,
    &second_witness,
    [inherited_generation, generations[1]],
  )
  .await
  .map_err(|error| format!("Could not recover the inherited MCP generation: {error}"))?;
  assert_eq!((model.requests().len(), mcp.trace()?.len()), before_second_loss);
  assert_eq!(saved.mcp_configuration().await?, cleared);
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  expect_catalog(&runtime, &target, &model, 4, INHERITED_AFTER, &INHERITED_TOOLS).await?;
  assert_eq!(foreground_count(&model), 4);
  assert_eq!(
    *probes.resident_checks.lock().unwrap(),
    [
      target.target.clone(),
      sibling.target.clone(),
      target.target,
      sibling.target
    ]
  );
  assert_eq!(probes.launches.load(Ordering::Relaxed), 1);
  assert_eq!(probes.creations.load(Ordering::Relaxed), 2);
  assert_eq!(probes.resumes.load(Ordering::Relaxed), 0);
  assert_eq!(probes.applies.load(Ordering::Relaxed), 1);
  assert!(mcp.trace()?.iter().all(|event| event.name != "changed"));
  mcp.verify_unchanged(&native_configs)?;
  client.shutdown().await?;
  runtime.shutdown().await;
  Ok(())
}

async fn recover_both(
  runtime: &RuntimeCoordinator<ZCodeHost>,
  interactions: &InteractionService,
  probes: &Probes,
  target: &SessionBinding,
  sibling: &SessionBinding,
  witness: &RuntimeEvent,
  generations: [u64; 2],
) -> TestResult {
  assert_eq!(witness.instance_id, target.target.instance_id);
  let mut changes = runtime.subscribe();
  probes.rings.overflow_coordinator(witness)?;
  tokio::time::timeout(Duration::from_secs(20), async {
    while runtime.binding(&target.session_key).is_some() || runtime.binding(&sibling.session_key).is_some() {
      match changes.recv().await {
        Ok(()) | Err(broadcast::error::RecvError::Lagged(_)) => {}
        Err(error) => return Err(error),
      }
    }
    Ok(())
  })
  .await
  .map_err(|_| "Coordinator overflow did not suspend the native ZCode bindings")??;
  assert_eq!(runtime.inventory().runtimes[0].status, "recovery_required");
  let fenced = interactions
    .snapshot(&target.target.runtime_id)
    .ok_or("ZCode runtime disappeared on overflow")?;
  assert!(fenced.connected && fenced.recovery_required);
  let error = runtime
    .execute_binding(
      target,
      Uuid::new_v4().to_string(),
      Command::CancelTurn { execution_id: None },
    )
    .await
    .expect_err("Suspended ZCode binding accepted cancellation");
  assert_eq!(error.kind, ErrorKind::StaleTarget);

  let recovered = recover_one(runtime, target).await?;
  assert!(runtime.binding(&sibling.session_key).is_none());
  assert_eq!(runtime.inventory().runtimes[0].status, "recovery_required");
  let native = probes
    .native
    .lock()
    .unwrap()
    .clone()
    .ok_or("Missing original ZCode adapter")?;
  assert_eq!(
    native.inspect_session_mcp_activation(&recovered.target).await?,
    generations[0]
  );
  recover_one(runtime, sibling).await?;
  let inventory = runtime.inventory();
  let [same] = inventory.runtimes.as_slice() else {
    return Err("Expected one recovered ZCode runtime".into());
  };
  assert_eq!(same.status, "connected");
  assert_eq!(same.instance_id, target.target.instance_id);
  assert_eq!(same.session_count, 2);
  assert_eq!(runtime.inspect_zcode_mcp_activation(target).await?, generations[0]);
  assert_eq!(runtime.inspect_zcode_mcp_activation(sibling).await?, generations[1]);
  Ok(())
}

async fn recover_one(runtime: &RuntimeCoordinator<ZCodeHost>, binding: &SessionBinding) -> TestResult<SessionBinding> {
  let id = binding
    .target
    .session_id
    .as_deref()
    .ok_or("Missing exact native ZCode ID")?;
  let recovered = runtime
    .recover_suspended_session(&binding.session_key, Provider::ZCode, id)
    .await?
    .ok_or("Missing exact recovered ZCode binding")?;
  assert_eq!(recovered.session_key, binding.session_key);
  assert_eq!(recovered.profile_id, binding.profile_id);
  assert_eq!(recovered.target, binding.target);
  Ok(recovered)
}

async fn native_state_event(
  events: &mut broadcast::Receiver<RuntimeEvent>,
  target: &SessionTarget,
  command_id: Option<&str>,
  phase: &str,
) -> TestResult<RuntimeEvent> {
  // The first idle event after subscription can belong to creation or the
  // preceding turn. An admitted input must have started before its idle witness.
  let mut started = command_id.is_none();
  tokio::time::timeout(Duration::from_secs(25), async {
    loop {
      let event = events
        .recv()
        .await
        .map_err(|error| format!("Lost native state events while {phase}: {error}"))?;
      if event.runtime_id != target.runtime_id || event.instance_id != target.instance_id {
        continue;
      }
      if matches!(&event.kind, RuntimeEventKind::Disconnected { .. }) {
        return Err(format!("Native ZCode runtime disconnected while {phase}"));
      }
      if event.session_id != target.session_id {
        continue;
      }
      if matches!(TurnProgress::from_runtime_event(&event.kind), Some(TurnProgress::Started { input_id, .. })
        if command_id == Some(input_id.as_str()))
      {
        started = true;
      }
      if started && matches!(&event.kind, RuntimeEventKind::State(state) if state.status == ExecutionState::Idle) {
        return Ok(event);
      }
    }
  })
  .await
  .map_err(|_| format!("No idle-state event from the exact ZCode session while {phase}"))?
  .map_err(Into::into)
}

async fn session_key(client: &Client, native: &str) -> TestResult<String> {
  let query = SessionQuery {
    providers: vec![HistoryProvider::ZCode],
    search: Some(native.into()),
    ..Default::default()
  };
  tokio::time::timeout(Duration::from_secs(35), async {
    loop {
      let page = client.list_sessions(&query, None, 10).await?;
      if let Some(session) = page.sessions.into_iter().find(|session| session.session_id == native) {
        return Ok(session.session_key);
      }
      tokio::time::sleep(Duration::from_millis(100)).await;
    }
  })
  .await
  .map_err(|_| "The SDK did not index the exact ZCode history")?
}

async fn create(
  runtime: &RuntimeCoordinator<ZCodeHost>,
  project: &Path,
  servers: Vec<McpServer>,
) -> TestResult<CreatedNativeSession> {
  Ok(
    runtime
      .create_native_with_options(
        Provider::ZCode,
        None,
        CreateNativeSessionRequest {
          working_directory: project.to_path_buf(),
          native_id: Some(new_session_id()),
          model: None,
          initial_mcp_servers: servers,
          provider_options: None,
          requires_per_input_tool_visibility: false,
        },
      )
      .await?,
  )
}

fn input(prompt: &str) -> Command {
  Command::Message {
    input: MessageInput {
      text: prompt.into(),
      images: Vec::new(),
      model: None,
      expected_revision: None,
      hidden_tools: Default::default(),
    },
    delivery: DeliveryMode::Queue,
  }
}

async fn boot(
  runtime: &RuntimeCoordinator<ZCodeHost>,
  created: &CreatedNativeSession,
  model: &ModelServer,
  phase: usize,
  prompt: &str,
) -> TestResult<RuntimeEvent> {
  let mut events = runtime.subscribe_events();
  let request_id = Uuid::new_v4().to_string();
  let reply = runtime
    .execute_created(created, request_id.clone(), input(prompt))
    .await
    .map_err(|error| format!("Could not send fixture boot input {prompt}: {error}"))?;
  assert!(
    matches!(reply, Reply::Admission(_)),
    "ZCode rejected the exact fixture input: {reply:?}"
  );
  wait_for_foreground_tools(model, phase, prompt).await?;
  native_state_event(&mut events, &created.target, Some(&request_id), prompt).await
}

async fn expect_catalog(
  runtime: &RuntimeCoordinator<ZCodeHost>,
  binding: &SessionBinding,
  model: &ModelServer,
  phase: usize,
  prompt: &str,
  expected: &[&str],
) -> TestResult {
  let mut events = runtime.subscribe_events();
  let request_id = Uuid::new_v4().to_string();
  let reply = runtime
    .execute_binding(binding, request_id.clone(), input(prompt))
    .await
    .map_err(|error| format!("Could not send fixture catalog input {prompt}: {error}"))?;
  assert!(
    matches!(reply, Reply::Admission(_)),
    "ZCode rejected the exact catalog input: {reply:?}"
  );
  let tools = wait_for_foreground_tools(model, phase, prompt).await?;
  assert!(tools.contains("Read") && tools.contains("WebFetch"));
  let mcp: Vec<_> = tools
    .iter()
    .filter(|name| name.starts_with("mcp__"))
    .map(String::as_str)
    .collect();
  assert_eq!(mcp, expected, "Unexpected MCP catalog for {prompt:?}");
  native_state_event(&mut events, &binding.target, Some(&request_id), prompt).await?;
  Ok(())
}

#[derive(Default)]
struct Probes {
  rings: SplitEventRings,
  native: Mutex<Option<ZCodeAdapter>>,
  resident_checks: Mutex<Vec<SessionTarget>>,
  launches: AtomicUsize,
  creations: AtomicUsize,
  resumes: AtomicUsize,
  applies: AtomicUsize,
}

struct ZCodeHost {
  profile: ProfileDescriptor,
  executable: PathBuf,
  arguments: Vec<String>,
  directory: PathBuf,
  history_path: PathBuf,
  environment: BTreeMap<String, String>,
  probes: Arc<Probes>,
}

impl RuntimeHost for ZCodeHost {
  type Profile = ProfileDescriptor;

  fn resolve_profile(&self, id: &str, revision: u64) -> Result<Self::Profile, String> {
    if id != self.profile.profile_id || revision != self.profile.revision {
      return Err("Unexpected ZCode fixture profile".into());
    }
    Ok(self.profile.clone())
  }

  fn describe(&self, profile: &Self::Profile) -> ProfileDescriptor {
    profile.clone()
  }

  fn validate_launch_ready(&self, _profile: &Self::Profile) -> Result<(), String> {
    Ok(())
  }

  fn select_profile<'a>(
    &'a self,
    provider: Provider,
    cwd: &'a Path,
  ) -> AdapterFuture<'a, Result<(String, u64), String>> {
    Box::pin(async move {
      if provider != Provider::ZCode || cwd != self.directory {
        return Err("Unexpected fixture profile selection".into());
      }
      Ok((self.profile.profile_id.clone(), self.profile.revision))
    })
  }

  fn open<'a>(
    &'a self,
    runtime_id: &'a str,
    _profile: &'a Self::Profile,
  ) -> AdapterFuture<'a, Result<Arc<dyn RuntimeHandle>, String>> {
    Box::pin(async move {
      if self.probes.launches.fetch_add(1, Ordering::Relaxed) != 0 {
        return Err("Unexpected ZCode fixture relaunch".into());
      }
      let native = ZCodeAdapter::launch(LaunchOptions {
        runtime_id: runtime_id.into(),
        executable: self.executable.clone(),
        arguments: self.arguments.clone(),
        directory: self.directory.clone(),
        history_path: self.history_path.clone(),
        environment: self.environment.clone(),
      })
      .await
      .map_err(|error| error.to_string())?;
      *self.probes.native.lock().unwrap() = Some(native.clone());
      let mut source = native.subscribe();
      let probes = self.probes.clone();
      tokio::spawn(async move {
        while let Ok(event) = source.recv().await {
          probes.rings.forward(event);
        }
      });
      let adapter = Arc::new(FixtureAdapter {
        native,
        probes: self.probes.clone(),
      });
      Ok(Arc::new(FixtureHandle {
        adapter,
        history_path: self.history_path.clone(),
      }) as Arc<dyn RuntimeHandle>)
    })
  }

  fn redact_error(&self, error: &str, _profile: &Self::Profile) -> String {
    error.into()
  }
}

struct FixtureHandle {
  adapter: Arc<FixtureAdapter>,
  history_path: PathBuf,
}

impl RuntimeHandle for FixtureHandle {
  fn adapter(&self) -> Arc<dyn InteractionAdapter> {
    self.adapter.clone()
  }

  fn bind_native<'a>(&'a self, _native_id: &'a str) -> AdapterFuture<'a, Result<(), String>> {
    self.adapter.probes.resumes.fetch_add(1, Ordering::Relaxed);
    Box::pin(async { Err("The fixture does not permit ordinary native resume".into()) })
  }

  fn verify_resident_session<'a>(
    &'a self,
    target: &'a SessionTarget,
  ) -> AdapterFuture<'a, Result<(), InteractionError>> {
    Box::pin(async move {
      self.adapter.native.verify_resident_session(target).await?;
      self.adapter.probes.resident_checks.lock().unwrap().push(target.clone());
      Ok(())
    })
  }

  fn inspect_zcode_mcp_activation<'a>(
    &'a self,
    target: &'a SessionTarget,
  ) -> AdapterFuture<'a, Result<u64, InteractionError>> {
    Box::pin(self.adapter.native.inspect_session_mcp_activation(target))
  }

  fn apply_zcode_mcp_configuration<'a>(
    &'a self,
    target: &'a SessionTarget,
    expected_generation: u64,
    servers: &'a [McpServer],
  ) -> AdapterFuture<'a, Result<u64, InteractionError>> {
    self.adapter.probes.applies.fetch_add(1, Ordering::Relaxed);
    Box::pin(
      self
        .adapter
        .native
        .apply_session_mcp_configuration(target, expected_generation, servers),
    )
  }

  fn create_native<'a>(
    &'a self,
    request: &'a CreateNativeSessionRequest,
  ) -> AdapterFuture<'a, Result<NativeSessionDescriptor, NativeCreationError>> {
    Box::pin(async move {
      self.adapter.probes.creations.fetch_add(1, Ordering::Relaxed);
      let id = request
        .native_id
        .as_deref()
        .ok_or_else(|| InteractionError::invalid("Missing prepared fixture session ID"))?;
      let native = &self.adapter.native;
      let created = if request.initial_mcp_servers.is_empty() {
        native.create_session_with_id(id, request.model.clone()).await?
      } else {
        native
          .create_session_with_id_and_mcp(id, request.model.clone(), &request.initial_mcp_servers)
          .await?
      };
      Ok(NativeSessionDescriptor {
        native_id: created
          .target
          .session_id
          .ok_or_else(|| InteractionError::unavailable("Missing native fixture session ID"))?,
        working_directory: created.working_directory,
        history_path: Some(self.history_path.clone()),
      })
    })
  }
}

struct FixtureAdapter {
  native: ZCodeAdapter,
  probes: Arc<Probes>,
}

impl InteractionAdapter for FixtureAdapter {
  fn descriptor(&self) -> RuntimeDescriptor {
    self.native.descriptor()
  }

  fn execute(&self, request: InteractionRequest) -> AdapterFuture<'_, Result<Reply, InteractionError>> {
    self.native.execute(request)
  }

  fn subscribe(&self) -> broadcast::Receiver<RuntimeEvent> {
    self.probes.rings.subscribe()
  }

  fn close(&self) -> AdapterFuture<'_, Result<(), InteractionError>> {
    self.native.close()
  }
}
