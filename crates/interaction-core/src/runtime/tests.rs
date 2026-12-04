use super::*;
use std::sync::atomic::AtomicUsize;
use tokio::sync::oneshot;

const BASELINE_ADVANCED_MESSAGE: &str = "Live state advanced during the query; refresh its baseline";

fn test_model() -> ModelIdentity {
  ModelIdentity {
    model_provider: Some("provider".into()),
    model_id: "model".into(),
    display_name: Some("Model label".into()),
  }
}

#[tokio::test]
async fn draft_catalog_closes_temporary_runtime_without_creating_resuming_or_sending() {
  let (runtime, shared) = fixture();
  let models = runtime
    .creation_models(Provider::Codex, std::env::temp_dir(), None)
    .await
    .unwrap();
  assert_eq!(models[0].model, test_model());
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  assert_eq!(adapter.model_queries.load(Ordering::SeqCst), 1);
  assert_eq!(adapter.closes.load(Ordering::SeqCst), 1);
  assert_eq!(adapter.creates.load(Ordering::SeqCst), 0);
  assert_eq!(adapter.resumes.load(Ordering::SeqCst), 0);
  assert_eq!(adapter.sends.load(Ordering::SeqCst), 0);
  assert!(runtime.inventory().runtimes.is_empty());
  assert!(runtime.0.state.lock().unwrap().bindings.is_empty());
}

#[tokio::test]
async fn draft_catalog_reuses_live_runtime_and_never_closes_it_on_query_failure() {
  let (runtime, shared) = fixture();
  runtime
    .start(StartRuntimeRequest {
      request_id: uuid::Uuid::new_v4().to_string(),
      profile_id: runtime.0.host.profile.profile_id.clone(),
      expected_revision: 1,
    })
    .await
    .unwrap();
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  runtime
    .creation_models(Provider::Codex, std::env::temp_dir(), None)
    .await
    .unwrap();
  adapter.fail_models.store(true, Ordering::SeqCst);
  assert!(
    runtime
      .creation_models(Provider::Codex, std::env::temp_dir(), None)
      .await
      .is_err()
  );
  assert_eq!(shared.opens.load(Ordering::SeqCst), 1);
  assert_eq!(adapter.closes.load(Ordering::SeqCst), 0);
  assert_eq!(runtime.inventory().runtimes.len(), 1);
  runtime.shutdown().await;
}

#[tokio::test]
async fn draft_catalog_failed_cleanup_reserves_profile_without_starting_a_second_probe() {
  let (runtime, shared) = fixture();
  shared.fail_close.store(true, Ordering::SeqCst);
  let error = runtime
    .creation_models(Provider::Codex, std::env::temp_dir(), None)
    .await
    .unwrap_err();
  assert!(error.message.contains("cleanup was not confirmed"));
  assert_eq!(runtime.inventory().runtimes[0].status, "cleanup_failed");
  assert!(
    runtime
      .creation_models(Provider::Codex, std::env::temp_dir(), None)
      .await
      .is_err()
  );
  assert_eq!(shared.opens.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn canceled_catalog_caller_still_cleans_up_and_shutdown_waits() {
  let (runtime, shared) = fixture();
  let (release, wait) = oneshot::channel();
  *shared.open_wait.lock().unwrap() = Some(wait);
  let probe = tokio::spawn({
    let runtime = runtime.clone();
    async move {
      runtime
        .creation_models(Provider::Codex, std::env::temp_dir(), None)
        .await
    }
  });
  shared.open_started.notified().await;
  probe.abort();
  let shutdown = tokio::spawn({
    let runtime = runtime.clone();
    async move { runtime.shutdown().await }
  });
  tokio::task::yield_now().await;
  assert!(!shutdown.is_finished());
  release.send(()).unwrap();
  shutdown.await.unwrap();
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  assert_eq!(adapter.closes.load(Ordering::SeqCst), 1);
  assert_eq!(adapter.creates.load(Ordering::SeqCst), 0);
  assert!(runtime.inventory().runtimes.is_empty());
}

#[tokio::test]
async fn creation_revalidates_catalog_and_passes_only_selected_model_identity() {
  let (runtime, shared) = fixture();
  let created = runtime
    .create_native(Provider::Codex, std::env::temp_dir(), None, None, Some(test_model()))
    .await
    .unwrap();
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  assert_eq!(adapter.model_queries.load(Ordering::SeqCst), 1);
  assert_eq!(
    adapter.created_models.lock().unwrap()[0],
    Some(creation_model_identity(&test_model()))
  );
  assert!(!created.capabilities.atomic_model_on_send);
  let mut removed = test_model();
  removed.model_id = "no-longer-listed".into();
  assert_eq!(
    runtime
      .create_native(Provider::Codex, std::env::temp_dir(), None, None, Some(removed))
      .await
      .unwrap_err()
      .kind,
    ErrorKind::InvalidRequest
  );
  adapter.fail_models.store(true, Ordering::SeqCst);
  assert!(
    runtime
      .create_native(Provider::Codex, std::env::temp_dir(), None, None, Some(test_model()))
      .await
      .is_err()
  );
  assert_eq!(adapter.creates.load(Ordering::SeqCst), 1);
  assert_eq!(adapter.sends.load(Ordering::SeqCst), 0);
  runtime.shutdown().await;
}

#[tokio::test]
async fn unsupported_creation_model_is_rejected_before_runtime_start() {
  let (mut runtime, shared) = fixture();
  Arc::get_mut(&mut runtime.0).unwrap().host.profile.provider = Provider::Dsh;
  assert_eq!(
    runtime
      .create_native(Provider::Dsh, std::env::temp_dir(), None, None, Some(test_model()))
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Unsupported
  );
  assert_eq!(shared.opens.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn verified_planned_creation_recovers_its_owner_without_repeating_native_writes() {
  let (runtime, shared) = fixture();
  let info = runtime
    .start(StartRuntimeRequest {
      request_id: uuid::Uuid::new_v4().to_string(),
      profile_id: runtime.0.host.profile.profile_id.clone(),
      expected_revision: 1,
    })
    .await
    .unwrap();
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  adapter.uncertain_create.store(true, Ordering::SeqCst);
  let cwd = std::env::temp_dir();
  assert_eq!(
    runtime
      .create_native(Provider::Codex, cwd.clone(), None, Some("planned-created".into()), None)
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Uncertain
  );
  assert!(runtime.binding("verified-created").is_none());
  let recovered = runtime
    .adopt_verified_creation(
      Provider::Codex,
      "planned-created",
      cwd.clone(),
      "verified-created".into(),
    )
    .await
    .unwrap()
    .unwrap();
  assert_eq!(runtime.binding("verified-created").unwrap().target, recovered.target);
  assert_eq!(recovered.target.runtime_id, info.runtime_id);
  assert_eq!(recovered.target.instance_id, info.instance_id);
  assert_eq!(recovered.native.working_directory, cwd);
  assert!(
    runtime
      .adopt_verified_creation(
        Provider::Codex,
        "unknown-created",
        cwd.clone(),
        "unknown-history".into()
      )
      .await
      .unwrap()
      .is_none()
  );
  assert_eq!(shared.opens.load(Ordering::SeqCst), 1);
  assert_eq!(adapter.creates.load(Ordering::SeqCst), 1);
  assert_eq!(adapter.resumes.load(Ordering::SeqCst), 0);
  assert_eq!(adapter.sends.load(Ordering::SeqCst), 0);
  assert_eq!(adapter.closes.load(Ordering::SeqCst), 0);
  adapter.unavailable_state.store(true, Ordering::SeqCst);
  assert!(
    runtime
      .adopt_verified_creation(
        Provider::Codex,
        "planned-created",
        cwd.clone(),
        "unrecovered-history".into()
      )
      .await
      .is_err()
  );
  assert!(runtime.binding("unrecovered-history").is_none());
  adapter.unavailable_state.store(false, Ordering::SeqCst);
  runtime
    .close(CloseRuntimeRequest {
      request_id: uuid::Uuid::new_v4().to_string(),
      runtime_id: info.runtime_id,
      expected_instance_id: info.instance_id,
    })
    .await
    .unwrap();
  assert!(
    runtime
      .adopt_verified_creation(Provider::Codex, "planned-created", cwd, "restart-history".into())
      .await
      .unwrap()
      .is_none()
  );
}

#[tokio::test]
async fn created_sessions_share_a_runtime_and_adoption_never_resumes_or_stops_it() {
  let (runtime, shared) = fixture();
  let first = runtime
    .create_native(
      Provider::Codex,
      std::env::temp_dir(),
      None,
      Some("created-one".into()),
      None,
    )
    .await
    .unwrap();
  let second = runtime
    .create_native(
      Provider::Codex,
      std::env::temp_dir(),
      None,
      Some("created-two".into()),
      None,
    )
    .await
    .unwrap();
  assert_eq!(first.target.runtime_id, second.target.runtime_id);
  assert_eq!(shared.opens.load(Ordering::SeqCst), 1);
  runtime
    .execute_created(
      &first,
      uuid::Uuid::new_v4().to_string(),
      Command::Message {
        input: MessageInput {
          text: "first prompt".into(),
          ..Default::default()
        },
        delivery: DeliveryMode::StartOrSteer,
      },
    )
    .await
    .unwrap();
  let binding = runtime.adopt_created(&first, "verified-one".into()).await.unwrap();
  runtime.adopt_created(&second, "verified-two".into()).await.unwrap();
  assert_eq!(binding.target, first.target);
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  assert_eq!(adapter.resumes.load(Ordering::SeqCst), 0);
  assert_eq!(adapter.sends.load(Ordering::SeqCst), 1);
  runtime.release_binding("verified-one").await.unwrap();
  assert!(runtime.binding("verified-two").is_some());
  assert_eq!(adapter.closes.load(Ordering::SeqCst), 0);
  runtime.shutdown().await;
  assert_eq!(adapter.closes.load(Ordering::SeqCst), 1);
  assert_eq!(
    runtime
      .execute_created(&second, uuid::Uuid::new_v4().to_string(), Command::State)
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Unavailable
  );
}

#[tokio::test]
async fn creation_reserves_native_identity_across_hosts_until_exact_runtime_cleanup() {
  let directory = tempfile::tempdir().unwrap();
  let (mut first, _) = fixture();
  let (mut second, _) = fixture();
  first
    .with_session_ownership(SessionOwnership::new(Some(directory.path().to_path_buf())).unwrap())
    .unwrap();
  second
    .with_session_ownership(SessionOwnership::new(Some(directory.path().to_path_buf())).unwrap())
    .unwrap();
  let created = first
    .create_native(
      Provider::Codex,
      std::env::temp_dir(),
      None,
      Some("exclusive-created".into()),
      None,
    )
    .await
    .unwrap();
  assert!(
    second
      .create_native(
        Provider::Codex,
        std::env::temp_dir(),
        None,
        Some("exclusive-created".into()),
        None,
      )
      .await
      .is_err()
  );
  assert_eq!(
    first.inventory().runtimes[0].session_count,
    0,
    "ownership precedes a public history binding"
  );
  first
    .close(CloseRuntimeRequest {
      request_id: uuid::Uuid::new_v4().to_string(),
      runtime_id: created.target.runtime_id,
      expected_instance_id: created.target.instance_id,
    })
    .await
    .unwrap();
  second
    .create_native(
      Provider::Codex,
      std::env::temp_dir(),
      None,
      Some("exclusive-created".into()),
      None,
    )
    .await
    .unwrap();
  second.shutdown().await;
}

struct FakeHost {
  profile: ProfileDescriptor,
  shared: Arc<FakeHostState>,
}

struct FakeHostState {
  opens: AtomicUsize,
  selections: AtomicUsize,
  profile_override: Mutex<Option<ProfileDescriptor>>,
  fail_close: AtomicBool,
  adapter: Mutex<Option<Arc<FakeAdapter>>>,
  open_wait: Mutex<Option<oneshot::Receiver<()>>>,
  open_started: Notify,
}

impl RuntimeHost for FakeHost {
  type Profile = ProfileDescriptor;

  fn resolve_profile(&self, id: &str, revision: u64) -> Result<Self::Profile, String> {
    let profile = self
      .shared
      .profile_override
      .lock()
      .unwrap()
      .clone()
      .unwrap_or_else(|| self.profile.clone());
    if id != profile.profile_id || revision != profile.revision {
      return Err("Profile changed".into());
    }
    Ok(profile)
  }

  fn describe(&self, profile: &Self::Profile) -> ProfileDescriptor {
    profile.clone()
  }

  fn validate_launch_ready(&self, _profile: &Self::Profile) -> Result<(), String> {
    Ok(())
  }

  fn validate_creation_model(&self, profile: &Self::Profile, _model: &ModelIdentity) -> Result<(), InteractionError> {
    if profile.provider == Provider::Dsh {
      Err(InteractionError::unsupported("No creation model override"))
    } else {
      Ok(())
    }
  }

  fn select_profile<'a>(
    &'a self,
    _provider: Provider,
    _cwd: &'a Path,
  ) -> AdapterFuture<'a, Result<(String, u64), String>> {
    Box::pin(async {
      self.shared.selections.fetch_add(1, Ordering::SeqCst);
      let profile = self
        .shared
        .profile_override
        .lock()
        .unwrap()
        .clone()
        .unwrap_or_else(|| self.profile.clone());
      Ok((profile.profile_id, profile.revision))
    })
  }

  fn open<'a>(
    &'a self,
    id: &'a str,
    _profile: &'a Self::Profile,
  ) -> AdapterFuture<'a, Result<Arc<dyn RuntimeHandle>, String>> {
    Box::pin(async move {
      self.shared.opens.fetch_add(1, Ordering::SeqCst);
      let wait = self.shared.open_wait.lock().unwrap().take();
      self.shared.open_started.notify_one();
      if let Some(wait) = wait {
        let _ = wait.await;
      }
      let adapter = Arc::new(FakeAdapter {
        descriptor: RuntimeDescriptor {
          runtime_id: id.into(),
          instance_id: uuid::Uuid::new_v4().to_string(),
          provider: self.profile.provider,
          ownership: self.profile.ownership,
          capabilities: Capabilities::default()
            .with(Operation::Metadata)
            .with(Operation::Models)
            .with(Operation::State)
            .with(Operation::PendingInteractions)
            .with(Operation::Message),
        },
        events: broadcast::channel(8).0,
        creates: AtomicUsize::new(0),
        created_models: Mutex::new(Vec::new()),
        model_queries: AtomicUsize::new(0),
        fail_models: AtomicBool::new(false),
        fail_close: AtomicBool::new(self.shared.fail_close.load(Ordering::SeqCst)),
        uncertain_create: AtomicBool::new(false),
        unavailable_state: AtomicBool::new(false),
        baseline_reads: Mutex::new(Vec::new()),
        baseline_wait: Mutex::new(None),
        resumes: AtomicUsize::new(0),
        sends: AtomicUsize::new(0),
        sent_messages: Mutex::new(Vec::new()),
        closes: AtomicUsize::new(0),
      });
      *self.shared.adapter.lock().unwrap() = Some(adapter.clone());
      Ok(Arc::new(FakeHandle(adapter)) as Arc<dyn RuntimeHandle>)
    })
  }

  fn redact_error(&self, _error: &str, _profile: &Self::Profile) -> String {
    "The host rejected this connection".into()
  }
}

struct FakeHandle(Arc<FakeAdapter>);
impl RuntimeHandle for FakeHandle {
  fn adapter(&self) -> Arc<dyn InteractionAdapter> {
    self.0.clone()
  }

  fn bind_native<'a>(&'a self, _id: &'a str) -> AdapterFuture<'a, Result<(), String>> {
    Box::pin(async {
      self.0.resumes.fetch_add(1, Ordering::SeqCst);
      Ok(())
    })
  }

  fn create_native<'a>(
    &'a self,
    request: &'a CreateNativeSessionRequest,
  ) -> AdapterFuture<'a, Result<NativeSessionDescriptor, InteractionError>> {
    Box::pin(async move {
      self.0.creates.fetch_add(1, Ordering::SeqCst);
      self.0.created_models.lock().unwrap().push(request.model.clone());
      if self.0.uncertain_create.load(Ordering::SeqCst) {
        return Err(InteractionError::uncertain("Native create acknowledgement was lost"));
      }
      Ok(NativeSessionDescriptor {
        native_id: request
          .native_id
          .clone()
          .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
        working_directory: request.working_directory.clone(),
        history_path: None,
      })
    })
  }
}

struct FakeAdapter {
  descriptor: RuntimeDescriptor,
  events: broadcast::Sender<RuntimeEvent>,
  creates: AtomicUsize,
  created_models: Mutex<Vec<Option<ModelIdentity>>>,
  model_queries: AtomicUsize,
  fail_models: AtomicBool,
  fail_close: AtomicBool,
  uncertain_create: AtomicBool,
  unavailable_state: AtomicBool,
  baseline_reads: Mutex<Vec<InteractionRequest>>,
  baseline_wait: Mutex<Option<(Operation, oneshot::Receiver<()>)>>,
  resumes: AtomicUsize,
  sends: AtomicUsize,
  sent_messages: Mutex<Vec<InteractionRequest>>,
  closes: AtomicUsize,
}

impl InteractionAdapter for FakeAdapter {
  fn descriptor(&self) -> RuntimeDescriptor {
    self.descriptor.clone()
  }

  fn execute(&self, request: InteractionRequest) -> AdapterFuture<'_, Result<Reply, InteractionError>> {
    Box::pin(async move {
      if matches!(request.command, Command::State | Command::PendingInteractions) {
        self.baseline_reads.lock().unwrap().push(request.clone());
        let wait = {
          let mut wait = self.baseline_wait.lock().unwrap();
          if wait
            .as_ref()
            .is_some_and(|(operation, _)| *operation == request.command.operation())
          {
            wait.take()
          } else {
            None
          }
        };
        if let Some((_, wait)) = wait {
          let _ = wait.await;
        }
      }
      if matches!(request.command, Command::State) && self.unavailable_state.load(Ordering::SeqCst) {
        return Err(InteractionError::unavailable(BASELINE_ADVANCED_MESSAGE));
      }
      if matches!(request.command, Command::Message { .. }) {
        self.sent_messages.lock().unwrap().push(request.clone());
      }
      Ok(match request.command {
        Command::Metadata => Reply::Metadata(Metadata::default()),
        Command::Models => {
          assert!(
            request.target.session_id.is_none(),
            "draft catalogs must never bind a native session"
          );
          self.model_queries.fetch_add(1, Ordering::SeqCst);
          if self.fail_models.load(Ordering::SeqCst) {
            return Err(InteractionError::unavailable("Catalog unavailable"));
          }
          Reply::Models(vec![ModelChoice {
            model: test_model(),
            supports_images: true,
          }])
        }
        Command::State => Reply::State(SessionState {
          session_id: request.target.session_id,
          status: ExecutionState::Idle,
          model: None,
          pending_inputs: Some(0),
          revision: None,
        }),
        Command::PendingInteractions => Reply::Interactions(Vec::new()),
        Command::Message { .. } => {
          self.sends.fetch_add(1, Ordering::SeqCst);
          Reply::Admission(InputReceipt {
            disposition: InputDisposition::Accepted,
            model: None,
            model_ignored: false,
            native_id: None,
          })
        }
        _ => Reply::Acknowledged,
      })
    })
  }

  fn subscribe(&self) -> broadcast::Receiver<RuntimeEvent> {
    self.events.subscribe()
  }

  fn close(&self) -> AdapterFuture<'_, Result<(), InteractionError>> {
    Box::pin(async {
      self.closes.fetch_add(1, Ordering::SeqCst);
      if self.fail_close.load(Ordering::SeqCst) {
        return Err(InteractionError::unavailable("Cleanup not confirmed"));
      }
      Ok(())
    })
  }
}

fn fixture() -> (RuntimeCoordinator<FakeHost>, Arc<FakeHostState>) {
  let shared = Arc::new(FakeHostState {
    opens: AtomicUsize::new(0),
    selections: AtomicUsize::new(0),
    profile_override: Mutex::new(None),
    fail_close: AtomicBool::new(false),
    adapter: Mutex::new(None),
    open_wait: Mutex::new(None),
    open_started: Notify::new(),
  });
  let host = FakeHost {
    profile: ProfileDescriptor {
      profile_id: uuid::Uuid::new_v4().to_string(),
      revision: 1,
      name: "Scripted runtime".into(),
      provider: Provider::Codex,
      ownership: Ownership::Attached,
    },
    shared: shared.clone(),
  };
  let runtime = RuntimeCoordinator::new(host, InteractionService::default(), None, SessionOwnership::new(None));
  (runtime, shared)
}

async fn wait_until(mut condition: impl FnMut() -> bool) {
  tokio::time::timeout(std::time::Duration::from_secs(2), async {
    while !condition() {
      tokio::task::yield_now().await;
    }
  })
  .await
  .unwrap();
}

async fn create_baseline_fixture(runtime: &RuntimeCoordinator<FakeHost>, native_id: &str) -> CreatedNativeSession {
  runtime
    .create_native(
      Provider::Codex,
      std::env::temp_dir(),
      None,
      Some(native_id.into()),
      None,
    )
    .await
    .unwrap()
}

fn hold_baseline_read(adapter: &FakeAdapter, operation: Operation) -> oneshot::Sender<()> {
  let (release, wait) = oneshot::channel();
  assert!(
    adapter
      .baseline_wait
      .lock()
      .unwrap()
      .replace((operation, wait))
      .is_none()
  );
  release
}

async fn observe_baseline_race(
  runtime: &RuntimeCoordinator<FakeHost>,
  adapter: &FakeAdapter,
  target: &SessionTarget,
  operation: Operation,
  read_count: usize,
  sequence: u64,
) {
  wait_until(|| {
    adapter
      .baseline_reads
      .lock()
      .unwrap()
      .iter()
      .filter(|request| request.command.operation() == operation)
      .count()
      >= read_count
  })
  .await;
  publish_created_state(runtime, adapter, target, sequence).await;
  assert_eq!(adapter.sends.load(Ordering::SeqCst), 0);
}

async fn publish_created_state(
  runtime: &RuntimeCoordinator<FakeHost>,
  adapter: &FakeAdapter,
  target: &SessionTarget,
  sequence: u64,
) {
  adapter
    .events
    .send(RuntimeEvent {
      runtime_id: target.runtime_id.clone(),
      instance_id: target.instance_id.clone(),
      session_id: target.session_id.clone(),
      sequence,
      kind: RuntimeEventKind::State(SessionState {
        session_id: target.session_id.clone(),
        status: ExecutionState::Idle,
        model: None,
        pending_inputs: Some(0),
        revision: None,
      }),
    })
    .unwrap();
  wait_until(|| {
    runtime
      .0
      .interactions
      .snapshot(&target.runtime_id)
      .is_some_and(|snapshot| snapshot.connected && snapshot.last_sequence == Some(sequence))
  })
  .await;
}

fn created_first_message() -> Command {
  Command::Message {
    input: MessageInput {
      text: "first prompt for this created session".into(),
      ..Default::default()
    },
    delivery: DeliveryMode::StartOrSteer,
  }
}

#[tokio::test]
async fn created_session_recovers_both_racing_baselines_and_sends_first_input_once() {
  let (runtime, shared) = fixture();
  let created = create_baseline_fixture(&runtime, "created-race").await;
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  let release_state = hold_baseline_read(&adapter, Operation::State);
  let request_id = uuid::Uuid::new_v4().to_string();
  let execute = tokio::spawn({
    let (runtime, created, request_id) = (runtime.clone(), created.clone(), request_id.clone());
    async move {
      runtime
        .execute_created(&created, request_id, created_first_message())
        .await
    }
  });

  observe_baseline_race(&runtime, &adapter, &created.target, Operation::State, 1, 1).await;
  let release_pending = hold_baseline_read(&adapter, Operation::PendingInteractions);
  release_state.send(()).unwrap();
  observe_baseline_race(
    &runtime,
    &adapter,
    &created.target,
    Operation::PendingInteractions,
    1,
    2,
  )
  .await;
  release_pending.send(()).unwrap();
  assert!(matches!(execute.await.unwrap().unwrap(), Reply::Admission(_)));

  let reads = adapter.baseline_reads.lock().unwrap().clone();
  assert_eq!(reads.len(), 4);
  for operation in [Operation::State, Operation::PendingInteractions] {
    let matching: Vec<_> = reads
      .iter()
      .filter(|request| request.command.operation() == operation)
      .collect();
    assert_eq!(matching.len(), 2);
    assert!(
      matching
        .iter()
        .all(|request| request.target == created.target && request.request_id != request_id)
    );
  }
  let sent = adapter.sent_messages.lock().unwrap().clone();
  assert_eq!(sent.len(), 1);
  assert_eq!(sent[0].request_id, request_id);
  assert_eq!(sent[0].target, created.target);
  assert!(matches!(
    &sent[0].command,
    Command::Message { input, delivery: DeliveryMode::StartOrSteer } if input.text == "first prompt for this created session"
  ));
  assert!(
    !runtime
      .0
      .interactions
      .snapshot(&created.target.runtime_id)
      .unwrap()
      .recovery_required
  );
  assert_eq!(shared.opens.load(Ordering::SeqCst), 1);
  assert_eq!(adapter.creates.load(Ordering::SeqCst), 1);
  assert_eq!(adapter.resumes.load(Ordering::SeqCst), 0);
  assert_eq!(adapter.sends.load(Ordering::SeqCst), 1);
  runtime.shutdown().await;
}

#[tokio::test]
async fn created_session_baseline_churn_exhausts_its_retry_budget_without_sending() {
  let (runtime, shared) = fixture();
  let created = create_baseline_fixture(&runtime, "created-churn").await;
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  let mut release = hold_baseline_read(&adapter, Operation::State);
  let execute = tokio::spawn({
    let (runtime, created) = (runtime.clone(), created.clone());
    async move {
      runtime
        .execute_created(&created, uuid::Uuid::new_v4().to_string(), created_first_message())
        .await
    }
  });

  for sequence in 1..3 {
    observe_baseline_race(
      &runtime,
      &adapter,
      &created.target,
      Operation::State,
      sequence as usize,
      sequence,
    )
    .await;
    let next = hold_baseline_read(&adapter, Operation::State);
    release.send(()).unwrap();
    release = next;
  }
  observe_baseline_race(&runtime, &adapter, &created.target, Operation::State, 3, 3).await;
  release.send(()).unwrap();
  let exhausted = execute.await.unwrap().unwrap_err();
  assert_eq!(exhausted.kind, ErrorKind::Unavailable);
  assert_eq!(exhausted.message, BASELINE_ADVANCED_MESSAGE);
  let reads = adapter.baseline_reads.lock().unwrap().clone();
  assert_eq!(reads.len(), 3);
  assert!(
    reads
      .iter()
      .all(|request| request.command.operation() == Operation::State && request.target == created.target)
  );
  assert!(adapter.sent_messages.lock().unwrap().is_empty());
  assert_eq!(adapter.creates.load(Ordering::SeqCst), 1);
  assert_eq!(adapter.resumes.load(Ordering::SeqCst), 0);
  assert_eq!(adapter.sends.load(Ordering::SeqCst), 0);
  runtime.shutdown().await;
}

#[tokio::test]
async fn created_session_cannot_retry_a_baseline_on_a_replacement_runtime() {
  let (runtime, shared) = fixture();
  let created = create_baseline_fixture(&runtime, "created-replaced").await;
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  let release = hold_baseline_read(&adapter, Operation::State);
  let execute = tokio::spawn({
    let (runtime, created) = (runtime.clone(), created.clone());
    async move {
      runtime
        .execute_created(&created, uuid::Uuid::new_v4().to_string(), created_first_message())
        .await
    }
  });

  observe_baseline_race(&runtime, &adapter, &created.target, Operation::State, 1, 1).await;
  tokio::time::timeout(
    std::time::Duration::from_secs(2),
    runtime.close(CloseRuntimeRequest {
      request_id: uuid::Uuid::new_v4().to_string(),
      runtime_id: created.target.runtime_id.clone(),
      expected_instance_id: created.target.instance_id.clone(),
    }),
  )
  .await
  .unwrap()
  .unwrap();
  let replacement = create_baseline_fixture(&runtime, &created.native.native_id).await;
  let replacement_adapter = shared.adapter.lock().unwrap().clone().unwrap();
  assert_eq!(replacement.target.runtime_id, created.target.runtime_id);
  assert_eq!(replacement.target.session_id, created.target.session_id);
  assert_ne!(replacement.target.instance_id, created.target.instance_id);
  release.send(()).unwrap();

  assert_eq!(execute.await.unwrap().unwrap_err().kind, ErrorKind::StaleTarget);
  assert_eq!(adapter.baseline_reads.lock().unwrap().len(), 1);
  assert!(replacement_adapter.baseline_reads.lock().unwrap().is_empty());
  for instance in [&adapter, &replacement_adapter] {
    assert_eq!(instance.creates.load(Ordering::SeqCst), 1);
    assert_eq!(instance.resumes.load(Ordering::SeqCst), 0);
    assert_eq!(instance.sends.load(Ordering::SeqCst), 0);
  }
  assert_eq!(shared.opens.load(Ordering::SeqCst), 2);
  runtime.shutdown().await;
}

#[tokio::test]
async fn created_session_does_not_retry_a_failed_native_baseline_read() {
  let (runtime, shared) = fixture();
  let created = create_baseline_fixture(&runtime, "created-unavailable").await;
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  publish_created_state(&runtime, &adapter, &created.target, 1).await;
  adapter.unavailable_state.store(true, Ordering::SeqCst);
  let error = runtime
    .execute_created(&created, uuid::Uuid::new_v4().to_string(), created_first_message())
    .await
    .unwrap_err();
  assert_eq!(error.kind, ErrorKind::Unavailable);
  assert_eq!(error.message, BASELINE_ADVANCED_MESSAGE);
  assert_eq!(adapter.baseline_reads.lock().unwrap().len(), 1);
  assert_eq!(adapter.creates.load(Ordering::SeqCst), 1);
  assert_eq!(adapter.resumes.load(Ordering::SeqCst), 0);
  assert_eq!(adapter.sends.load(Ordering::SeqCst), 0);
  runtime.shutdown().await;
}

#[tokio::test]
async fn bind_retries_racing_baseline_reads_without_repeating_native_activation() {
  for operation in [Operation::State, Operation::PendingInteractions] {
    let (runtime, shared) = fixture();
    let info = runtime
      .start(StartRuntimeRequest {
        request_id: uuid::Uuid::new_v4().to_string(),
        profile_id: runtime.0.host.profile.profile_id.clone(),
        expected_revision: 1,
      })
      .await
      .unwrap();
    let adapter = shared.adapter.lock().unwrap().clone().unwrap();
    let (release, wait) = oneshot::channel();
    *adapter.baseline_wait.lock().unwrap() = Some((operation, wait));
    let bind = tokio::spawn({
      let runtime = runtime.clone();
      let info = info.clone();
      async move {
        runtime
          .bind(
            uuid::Uuid::new_v4().to_string(),
            "read-race".into(),
            info.profile_id,
            info.instance_id,
            "native-id".into(),
            Provider::Codex,
          )
          .await
      }
    });
    wait_until(|| {
      adapter
        .baseline_reads
        .lock()
        .unwrap()
        .iter()
        .any(|request| request.command.operation() == operation)
    })
    .await;
    adapter
      .events
      .send(RuntimeEvent {
        runtime_id: info.runtime_id.clone(),
        instance_id: info.instance_id.clone(),
        session_id: Some("native-id".into()),
        sequence: 1,
        kind: RuntimeEventKind::State(SessionState {
          session_id: Some("native-id".into()),
          status: ExecutionState::Idle,
          model: None,
          pending_inputs: Some(0),
          revision: None,
        }),
      })
      .unwrap();
    // Force the native event to win the first read before allowing its reply.
    wait_until(|| {
      runtime
        .0
        .interactions
        .snapshot(&info.runtime_id)
        .is_some_and(|snapshot| snapshot.last_sequence == Some(1))
    })
    .await;
    release.send(()).unwrap();
    let binding = bind.await.unwrap().unwrap();
    let snapshot = runtime.binding_snapshot("read-race").unwrap();
    assert_eq!(binding.target.instance_id, info.instance_id);
    assert!(snapshot.connected);
    assert!(!snapshot.recovery_required);
    assert_eq!(adapter.resumes.load(Ordering::SeqCst), 1);
    assert_eq!(adapter.sends.load(Ordering::SeqCst), 0);
    let reads = adapter.baseline_reads.lock().unwrap().clone();
    let repeated = reads
      .iter()
      .filter(|request| request.command.operation() == operation)
      .collect::<Vec<_>>();
    assert_eq!(repeated.len(), 2);
    assert_ne!(repeated[0].request_id, repeated[1].request_id);
    assert_eq!(reads.len(), 3);
    runtime.shutdown().await;
  }
}

#[tokio::test]
async fn bind_unavailable_baseline_retries_are_bounded_and_require_a_connected_instance() {
  for connected in [false, true] {
    let (runtime, shared) = fixture();
    let info = runtime
      .start(StartRuntimeRequest {
        request_id: uuid::Uuid::new_v4().to_string(),
        profile_id: runtime.0.host.profile.profile_id.clone(),
        expected_revision: 1,
      })
      .await
      .unwrap();
    let adapter = shared.adapter.lock().unwrap().clone().unwrap();
    if connected {
      adapter
        .events
        .send(RuntimeEvent {
          runtime_id: info.runtime_id.clone(),
          instance_id: info.instance_id.clone(),
          session_id: Some("native-id".into()),
          sequence: 1,
          kind: RuntimeEventKind::State(SessionState {
            session_id: Some("native-id".into()),
            status: ExecutionState::Idle,
            model: None,
            pending_inputs: Some(0),
            revision: None,
          }),
        })
        .unwrap();
      wait_until(|| {
        runtime
          .0
          .interactions
          .snapshot(&info.runtime_id)
          .is_some_and(|snapshot| snapshot.connected)
      })
      .await;
    }
    adapter.unavailable_state.store(true, Ordering::SeqCst);
    let error = runtime
      .bind(
        uuid::Uuid::new_v4().to_string(),
        "unavailable-baseline".into(),
        info.profile_id,
        info.instance_id,
        "native-id".into(),
        Provider::Codex,
      )
      .await
      .unwrap_err();
    assert_eq!(error, "Could not recover live session state");
    assert!(runtime.binding("unavailable-baseline").is_none());
    assert_eq!(
      adapter.baseline_reads.lock().unwrap().len(),
      if connected { 3 } else { 1 }
    );
    assert_eq!(adapter.resumes.load(Ordering::SeqCst), 1);
    assert_eq!(adapter.sends.load(Ordering::SeqCst), 0);
    runtime.shutdown().await;
  }
}

#[tokio::test]
async fn passive_inspection_concurrent_activation_and_idle_release_are_shared() {
  let (runtime, shared) = fixture();
  assert!(runtime.inventory().runtimes.is_empty());
  assert!(runtime.binding_snapshot("opaque-key").is_none());
  assert_eq!(shared.opens.load(Ordering::SeqCst), 0);
  let first_id = uuid::Uuid::new_v4().to_string();
  let second_id = uuid::Uuid::new_v4().to_string();
  let cwd = std::env::temp_dir();
  let (first, second) = tokio::join!(
    runtime.ensure_session(&first_id, "opaque-key", Provider::Codex, "native-id", &cwd),
    runtime.ensure_session(&second_id, "opaque-key", Provider::Codex, "native-id", &cwd),
  );
  let binding = first.unwrap();
  assert_eq!(binding.target, second.unwrap().target);
  assert_eq!(shared.opens.load(Ordering::SeqCst), 1);
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  assert_eq!(adapter.resumes.load(Ordering::SeqCst), 1);
  let request_id = uuid::Uuid::new_v4().to_string();
  let command = Command::Message {
    input: MessageInput {
      text: "one delivery".into(),
      ..Default::default()
    },
    delivery: DeliveryMode::StartOrSteer,
  };
  runtime
    .execute_binding(&binding, request_id.clone(), command.clone())
    .await
    .unwrap();
  runtime.execute_binding(&binding, request_id, command).await.unwrap();
  assert_eq!(adapter.sends.load(Ordering::SeqCst), 1);
  runtime.release_binding("opaque-key").await.unwrap();
  assert!(runtime.binding_snapshot("opaque-key").is_none());
  assert!(
    runtime
      .0
      .session_ownership
      .as_ref()
      .unwrap()
      .acquire(Provider::Codex, "native-id")
      .is_ok()
  );
  assert_eq!(
    runtime
      .execute_binding(&binding, uuid::Uuid::new_v4().to_string(), Command::State)
      .await
      .unwrap_err()
      .kind,
    ErrorKind::StaleTarget
  );
  runtime.shutdown().await;
}

#[tokio::test]
async fn cancelled_start_is_owned_until_shutdown_finishes_its_cleanup() {
  let (runtime, shared) = fixture();
  let (release, wait) = oneshot::channel();
  *shared.open_wait.lock().unwrap() = Some(wait);
  let request = StartRuntimeRequest {
    request_id: uuid::Uuid::new_v4().to_string(),
    profile_id: runtime.0.host.profile.profile_id.clone(),
    expected_revision: 1,
  };
  let starting = {
    let runtime = runtime.clone();
    let request = request.clone();
    tokio::spawn(async move { runtime.start(request).await })
  };
  shared.open_started.notified().await;
  starting.abort();
  let shutdown = {
    let runtime = runtime.clone();
    tokio::spawn(async move { runtime.shutdown().await })
  };
  wait_until(|| runtime.is_stopping()).await;
  assert!(!shutdown.is_finished());
  release.send(()).unwrap();
  shutdown.await.unwrap();
  assert_eq!(shared.opens.load(Ordering::SeqCst), 1);
  assert_eq!(
    shared
      .adapter
      .lock()
      .unwrap()
      .as_ref()
      .unwrap()
      .closes
      .load(Ordering::SeqCst),
    1
  );
  assert!(runtime.inventory().runtimes.is_empty());
  assert!(runtime.start(request).await.is_err());
  assert_eq!(shared.opens.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn disconnected_native_owner_requires_its_exact_runtime_close() {
  let (runtime, shared) = fixture();
  assert!(
    runtime
      .native_bindings(Provider::Codex, "native-id")
      .unwrap()
      .is_empty()
  );
  let binding = runtime
    .ensure_session(
      &uuid::Uuid::new_v4().to_string(),
      "opaque-key",
      Provider::Codex,
      "native-id",
      &std::env::temp_dir(),
    )
    .await
    .unwrap();
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  assert_eq!(
    runtime.native_bindings(Provider::Codex, "native-id").unwrap()[0].target,
    binding.target
  );
  assert!(runtime.native_recovery(Provider::Codex, "native-id").is_none());
  let detail = RuntimeDisconnect {
    cause: RuntimeDisconnectCause::EventStreamTimedOut,
    owned_process: Some(RuntimeProcessState::Running),
  };
  let later_detail = RuntimeDisconnect {
    cause: RuntimeDisconnectCause::EventStreamUnavailable,
    owned_process: Some(RuntimeProcessState::Exited),
  };
  let emit = |runtime_id: &str, instance_id: &str, sequence, kind| {
    adapter
      .events
      .send(RuntimeEvent {
        runtime_id: runtime_id.into(),
        instance_id: instance_id.into(),
        session_id: None,
        sequence,
        kind,
      })
      .unwrap();
  };
  let disconnected = |detail| RuntimeEventKind::Disconnected {
    reason: "private provider diagnostic fixture".into(),
    detail: Some(detail),
  };
  let target = &binding.target;
  emit(&target.runtime_id, "wrong-instance", 1, disconnected(later_detail));
  emit("wrong-runtime", &target.instance_id, 2, disconnected(later_detail));
  emit(&target.runtime_id, &target.instance_id, 3, disconnected(detail));
  wait_until(|| runtime.inventory().runtimes[0].status == "disconnected").await;
  let mut changes = runtime.subscribe();
  emit(&target.runtime_id, &target.instance_id, 4, disconnected(later_detail));
  emit(
    &target.runtime_id,
    &target.instance_id,
    5,
    RuntimeEventKind::InteractionResolved {
      interaction_id: "fixture".into(),
    },
  );
  tokio::time::timeout(std::time::Duration::from_secs(1), changes.recv())
    .await
    .unwrap()
    .unwrap();

  let (current, _, _) = runtime.instance_state(&target.instance_id).unwrap();
  assert_eq!(current.disconnect, Some(detail));
  assert!(
    !serde_json::to_string(&current)
      .unwrap()
      .contains("private provider diagnostic fixture")
  );
  assert!(runtime.binding("opaque-key").is_none());
  assert!(runtime.native_bindings(Provider::Codex, "native-id").is_err());
  let instance = &runtime.inventory().runtimes[0];
  assert_eq!(
    runtime.native_recovery(Provider::Codex, "native-id"),
    Some(RuntimeRecovery {
      instance_id: binding.target.instance_id.clone(),
      profile_revision: instance.profile_revision,
      ownership: instance.ownership,
      reason: RuntimeRecoveryReason::Disconnected,
      disconnect: Some(detail),
      retained_sessions: 1,
    })
  );
  assert!(runtime.native_recovery(Provider::OpenCode, "native-id").is_none());
  assert!(runtime.native_recovery(Provider::Codex, "other-native-id").is_none());
  assert!(
    runtime
      .0
      .session_ownership
      .as_ref()
      .unwrap()
      .acquire(Provider::Codex, "native-id")
      .is_err()
  );
  assert!(
    runtime
      .close(CloseRuntimeRequest {
        request_id: uuid::Uuid::new_v4().to_string(),
        runtime_id: binding.target.runtime_id.clone(),
        expected_instance_id: "stale-instance".into(),
      })
      .await
      .is_err()
  );
  runtime
    .close(CloseRuntimeRequest {
      request_id: uuid::Uuid::new_v4().to_string(),
      runtime_id: binding.target.runtime_id,
      expected_instance_id: binding.target.instance_id,
    })
    .await
    .unwrap();
  assert!(
    runtime
      .native_bindings(Provider::Codex, "native-id")
      .unwrap()
      .is_empty()
  );
  assert!(runtime.native_recovery(Provider::Codex, "native-id").is_none());
  assert!(
    runtime
      .0
      .session_ownership
      .as_ref()
      .unwrap()
      .acquire(Provider::Codex, "native-id")
      .is_ok()
  );
  runtime.shutdown().await;
}

#[test]
fn older_disconnect_and_recovery_payloads_keep_their_previous_shape() {
  let event = serde_json::json!({"type":"disconnected","data":{"reason":"fixture"}});
  let decoded: RuntimeEventKind = serde_json::from_value(event.clone()).unwrap();
  assert!(matches!(&decoded, RuntimeEventKind::Disconnected { detail: None, .. }));
  assert_eq!(serde_json::to_value(decoded).unwrap(), event);

  let recovery = serde_json::json!({
    "instance_id": "fixture",
    "profile_revision": 1,
    "ownership": "managed",
    "reason": "disconnected",
    "retained_sessions": 1
  });
  let decoded: RuntimeRecovery = serde_json::from_value(recovery.clone()).unwrap();
  assert_eq!(decoded.disconnect, None);
  assert_eq!(serde_json::to_value(decoded).unwrap(), recovery);
}

#[tokio::test]
async fn unregistered_uncertain_cleanup_remains_visible_and_holds_profile_lease_until_shutdown() {
  let directory = tempfile::tempdir().unwrap();
  let lease_directory = directory.path().join("rpc-leases");
  let (mut first, shared) = fixture();
  Arc::get_mut(&mut first.0).unwrap().lease_directory = Some(lease_directory.clone());
  let profile = first.0.host.profile.clone();
  let second = RuntimeCoordinator::new(
    FakeHost {
      profile: profile.clone(),
      shared: shared.clone(),
    },
    InteractionService::default(),
    Some(lease_directory.clone()),
    SessionOwnership::new(None),
  );
  let mut request = StartRuntimeRequest {
    request_id: uuid::Uuid::new_v4().to_string(),
    profile_id: profile.profile_id.clone(),
    expected_revision: profile.revision,
  };
  let lease = RuntimeLease::acquire(&lease_directory.join(format!("{}.lock", profile.profile_id))).unwrap();
  // A concurrent fork inherits this same open-file description until exec.
  // Keep its deterministic equivalent alive across the owning host's shutdown.
  let inherited = lease.0.try_clone().unwrap();
  let handle = first
    .0
    .host
    .open(&format!("rpc:{}", profile.profile_id), &profile)
    .await
    .unwrap();
  first.retain_unconfirmed_start(Some(handle), Some(lease), &profile);
  let info = first.inventory().runtimes[0].clone();
  assert_eq!(info.status, "cleanup_failed");
  assert!(info.last_error.is_some());
  assert!(first.0.interactions.snapshots().is_empty());
  assert!(first.start(request.clone()).await.is_err());
  assert!(
    first
      .close(CloseRuntimeRequest {
        request_id: uuid::Uuid::new_v4().to_string(),
        runtime_id: info.runtime_id,
        expected_instance_id: info.instance_id,
      })
      .await
      .is_err()
  );
  assert!(
    first
      .with_inactive_profile(profile.profile_id.clone(), || Ok(()))
      .await
      .is_err()
  );
  assert!(
    second
      .with_inactive_profile(profile.profile_id.clone(), || Ok(()))
      .await
      .is_err()
  );
  request.request_id = uuid::Uuid::new_v4().to_string();
  assert!(second.start(request.clone()).await.is_err());
  assert_eq!(shared.opens.load(Ordering::SeqCst), 1);
  assert_eq!(first.inventory().runtimes[0].status, "cleanup_failed");
  first.shutdown().await;
  assert!(first.inventory().runtimes.is_empty());
  request.request_id = uuid::Uuid::new_v4().to_string();
  second
    .start(request)
    .await
    .expect("shutdown must unlock its lease even while an inherited descriptor remains open");
  assert!(inherited.metadata().is_ok());
  assert_eq!(shared.opens.load(Ordering::SeqCst), 2);
  second.shutdown().await;
}

fn resolved_test_plan(runtime: &RuntimeCoordinator<FakeHost>) -> crate::runtime_plan::RuntimePlan {
  use crate::runtime_plan::{RuntimeConfigurationIdentity, RuntimePlan, RuntimeReuseScope, RuntimeStrategy};
  let profile = &runtime.0.host.profile;
  RuntimePlan {
    provider: profile.provider,
    configuration: RuntimeConfigurationIdentity {
      id: profile.profile_id.clone(),
      revision: profile.revision,
    },
    ownership: profile.ownership,
    reuse_scope: RuntimeReuseScope::Runtime,
    strategy: RuntimeStrategy::SharedRuntime,
    working_directory: std::env::temp_dir(),
  }
}

fn verified_test_session(plan: &crate::runtime_plan::RuntimePlan) -> crate::runtime_plan::VerifiedSessionDescriptor {
  crate::runtime_plan::VerifiedSessionDescriptor::from_verified_history(
    plan.provider,
    NativeSessionDescriptor {
      native_id: "planned-native-id".into(),
      working_directory: plan.working_directory.clone(),
      history_path: Some(std::env::temp_dir().join("host-verified-history.jsonl")),
    },
  )
  .unwrap()
}

#[tokio::test]
async fn planned_resume_pins_configuration_and_deduplicates_without_sending_input() {
  let (runtime, shared) = fixture();
  let plan = resolved_test_plan(&runtime);
  let descriptor = verified_test_session(&plan);
  let request_id = uuid::Uuid::new_v4().to_string();
  let second_id = uuid::Uuid::new_v4().to_string();
  let (first, concurrent) = tokio::join!(
    runtime.ensure_session_with_plan(&request_id, "planned-key", plan.clone(), descriptor.clone()),
    runtime.ensure_session_with_plan(&second_id, "planned-key", plan.clone(), descriptor.clone()),
  );
  let binding = first.unwrap();
  assert_eq!(binding.target, concurrent.unwrap().target);
  assert_eq!(
    runtime
      .ensure_session_with_plan(&request_id, "planned-key", plan.clone(), descriptor.clone())
      .await
      .unwrap()
      .target,
    binding.target
  );
  assert_eq!(
    shared.selections.load(Ordering::SeqCst),
    0,
    "a pinned plan must never resolve another default"
  );
  assert_eq!(shared.opens.load(Ordering::SeqCst), 1);
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  assert_eq!(adapter.resumes.load(Ordering::SeqCst), 1);
  assert_eq!(adapter.creates.load(Ordering::SeqCst), 0);
  assert_eq!(adapter.sends.load(Ordering::SeqCst), 0);
  let mut changed = plan.clone();
  changed.reuse_scope = crate::runtime_plan::RuntimeReuseScope::Project;
  assert!(
    runtime
      .ensure_session_with_plan(&request_id, "planned-key", changed, descriptor.clone())
      .await
      .is_err()
  );
  let mut changed = descriptor.native().clone();
  changed.history_path = Some(std::env::temp_dir().join("another-verified-history.jsonl"));
  let changed = crate::runtime_plan::VerifiedSessionDescriptor::from_verified_history(plan.provider, changed).unwrap();
  assert!(
    runtime
      .ensure_session_with_plan(&request_id, "planned-key", plan, changed)
      .await
      .is_err()
  );
  assert_eq!(adapter.resumes.load(Ordering::SeqCst), 1);
  runtime.shutdown().await;
}

#[tokio::test]
async fn planned_resume_rejects_stale_or_mismatched_configuration_before_opening() {
  let (runtime, shared) = fixture();
  let plan = resolved_test_plan(&runtime);
  let mut stale = plan.clone();
  stale.configuration.revision += 1;
  let mut provider = plan.clone();
  provider.provider = Provider::OpenCode;
  let mut ownership = plan.clone();
  ownership.ownership = Ownership::Managed;
  let mut worker = ownership.clone();
  worker.strategy = crate::runtime_plan::RuntimeStrategy::SessionWorker;
  worker.reuse_scope = crate::runtime_plan::RuntimeReuseScope::Session;
  for invalid in [stale, provider, ownership, worker] {
    let descriptor = verified_test_session(&invalid);
    assert!(
      runtime
        .ensure_session_with_plan(&uuid::Uuid::new_v4().to_string(), "key", invalid, descriptor)
        .await
        .is_err()
    );
  }
  let mut other_directory = plan.clone();
  other_directory.working_directory.push("another-project");
  assert!(
    runtime
      .ensure_session_with_plan(
        &uuid::Uuid::new_v4().to_string(),
        "key",
        plan,
        verified_test_session(&other_directory)
      )
      .await
      .is_err()
  );
  assert_eq!(shared.opens.load(Ordering::SeqCst), 0);
  assert_eq!(shared.selections.load(Ordering::SeqCst), 0);
  runtime.shutdown().await;
}

#[tokio::test]
async fn planned_resume_does_not_reuse_a_binding_from_another_configuration_or_revision() {
  let (runtime, shared) = fixture();
  let plan = resolved_test_plan(&runtime);
  let descriptor = verified_test_session(&plan);
  runtime
    .ensure_session_with_plan(
      &uuid::Uuid::new_v4().to_string(),
      "key",
      plan.clone(),
      descriptor.clone(),
    )
    .await
    .unwrap();
  let mut updated = runtime.0.host.profile.clone();
  updated.revision += 1;
  for different_profile in [false, true] {
    if different_profile {
      updated.profile_id = uuid::Uuid::new_v4().to_string();
    }
    *shared.profile_override.lock().unwrap() = Some(updated.clone());
    let mut changed = plan.clone();
    changed.configuration.id = updated.profile_id.clone();
    changed.configuration.revision = updated.revision;
    let error = runtime
      .ensure_session_with_plan(&uuid::Uuid::new_v4().to_string(), "key", changed, descriptor.clone())
      .await
      .unwrap_err();
    assert!(error.contains("different runtime configuration"), "{error}");
  }
  assert_eq!(shared.opens.load(Ordering::SeqCst), 1);
  assert_eq!(shared.selections.load(Ordering::SeqCst), 0);
  let adapter = shared.adapter.lock().unwrap().clone().unwrap();
  assert_eq!(adapter.resumes.load(Ordering::SeqCst), 1);
  runtime.shutdown().await;
}
