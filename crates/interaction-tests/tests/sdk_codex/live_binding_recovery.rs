use super::{MODEL, has_current_prompt, model_config, model_tools};
use serde_json::{Value, json};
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
use tokio::sync::{broadcast, oneshot};
use tokn_codex_adapter::{CodexAdapter, EndpointOptions, LaunchOptions, ManagedThreadConfig, ThreadOptions};
use tokn_interaction_core::{
  AdapterFuture, Command, DeliveryMode, ErrorKind, ExecutionState, InteractionAdapter, InteractionError,
  InteractionRequest, InteractionService, MessageInput, Ownership, Provider, Reply, RuntimeDescriptor, RuntimeEvent,
  RuntimeEventKind, SessionTarget,
  app_tools::{AppToolCall, AppToolReceiptStatus, AppToolResult},
  creation::ProviderCreationOptions,
  runtime::{
    CreateNativeSessionRequest, NativeSessionDescriptor, ProfileDescriptor, RuntimeCoordinator, RuntimeHandle,
    RuntimeHost, SessionBinding,
  },
  session_ownership::SessionOwnership,
};
use tokn_interaction_tests::{ModelGate, ModelServer, ModelStep, TestResult};
use tokn_session_sdk::{Uuid, codex::CodexDynamicTool};

const SIBLING_PROMPT: &str = "Return the held local sibling fixture response.";
const TOOL_PROMPT: &str = "Ask the local fixture app for its recovery note.";
const CALL_ID: &str = "call_app_fixture_recovery";
const NAMESPACE: &str = "fixture";
const TOOL: &str = "lookup";
const RESULT_TEXT: &str = "Original synthetic callback result after live recovery.";

#[tokio::test]
#[ignore = "requires the pinned Codex CLI package in the network-disabled SDK Docker runner"]
async fn recovers_live_codex_app_tool_binding_after_an_ordered_gap() -> TestResult {
  let root = PathBuf::from(env::var_os("TOKN_SDK_TEST_ROOT").ok_or("Missing fixture home")?);
  let codex_home = PathBuf::from(env::var_os("CODEX_HOME").ok_or("Missing isolated Codex home")?);
  let executable = PathBuf::from(env::var_os("TOKN_SESSION_CODEX_EXECUTABLE").ok_or("Missing Codex executable")?);
  let project = root.join("codex-live-recovery-project");
  fs::create_dir(&project)?;
  fs::create_dir_all(&codex_home)?;
  let sibling_gate = ModelGate::default();
  let model = ModelServer::start_with_request_override(Vec::new(), {
    let gate = sibling_gate.clone();
    move |request| model_step(request, &gate)
  })
  .await?;
  let config = model_config(&project, &model, MODEL, "disabled");
  let config_path = codex_home.join("config.toml");
  fs::write(&config_path, &config)?;
  let probes = Arc::new(Probes::default());
  let interactions = InteractionService::default();
  let runtime = RuntimeCoordinator::new(
    FixtureHost {
      profile: ProfileDescriptor {
        profile_id: Uuid::new_v4().to_string(),
        revision: 0,
        name: "Offline live recovery fixture".into(),
        provider: Provider::Codex,
        ownership: Ownership::Managed,
      },
      launch: LaunchOptions {
        executable,
        working_directory: project.clone(),
        arguments: Vec::new(),
        environment: BTreeMap::from([("CODEX_HOME".into(), codex_home.into_os_string())]),
      },
      probes: probes.clone(),
    },
    interactions.clone(),
    None,
    SessionOwnership::new(None),
  );
  let sibling = create_binding(&runtime, &project, None).await?;
  let target = create_binding(
    &runtime,
    &project,
    Some(ProviderCreationOptions::encode(&[CodexDynamicTool {
      namespace: NAMESPACE.into(),
      name: TOOL.into(),
      description: "Read a synthetic fixture note.".into(),
      input_schema: json!({"type":"object","properties":{"note":{"type":"string"}},"required":["note"]}),
    }])?),
  )
  .await?;
  assert_eq!(target.target.runtime_id, sibling.target.runtime_id);
  assert_eq!(target.target.instance_id, sibling.target.instance_id);
  assert_ne!(target.target.session_id, sibling.target.session_id);
  assert!(runtime.pending_app_tool_calls(&target).await?.is_empty());
  assert!(runtime.pending_app_tool_calls(&sibling).await?.is_empty());

  // The sibling has already entered its model turn. Its eventual completion
  // gives the forwarder a later real event while the target callback stays held.
  send(&runtime, &sibling, SIBLING_PROMPT).await?;
  let tools = model_tools(&model, 1, SIBLING_PROMPT).await?;
  assert!(tools.iter().all(|tool| tool["name"] != NAMESPACE));
  let (omitted, saw_omission) = oneshot::channel();
  let (following, saw_following) = oneshot::channel();
  *probes.loss.lock().unwrap() = Some(LossRequest {
    native_id: target
      .target
      .session_id
      .clone()
      .ok_or("Missing native Codex thread ID")?,
    omitted,
    following,
  });
  let mut invalidation = runtime.subscribe_app_tool_invalidations();
  let turn = send(&runtime, &target, TOOL_PROMPT).await?;
  let tools = model_tools(&model, 2, TOOL_PROMPT).await?;
  assert!(
    tools
      .iter()
      .any(|tool| tool["type"] == "namespace" && tool["name"] == NAMESPACE)
  );
  let (previous, withheld) = tokio::time::timeout(Duration::from_secs(25), saw_omission).await??;
  assert_eq!(previous + 1, withheld);
  sibling_gate.release();
  let next = tokio::time::timeout(Duration::from_secs(25), saw_following).await??;
  assert_eq!(withheld + 1, next);
  tokio::time::timeout(Duration::from_secs(25), invalidation.changed()).await??;
  let snapshot = interactions
    .snapshot(&target.target.runtime_id)
    .ok_or("Missing runtime after the event gap")?;
  assert!(snapshot.last_sequence.is_some_and(|last| last >= next));
  assert!(snapshot.connected && snapshot.recovery_required);

  assert_recovery_required(&runtime, &target).await;
  assert_recovery_required(&runtime, &sibling).await;
  let mut wrong_key = target.clone();
  wrong_key.session_key = sibling.session_key.clone();
  let mut wrong_native = target.clone();
  wrong_native.target.session_id = sibling.target.session_id.clone();
  let mut wrong_instance = target.clone();
  wrong_instance.target.instance_id = Uuid::new_v4().to_string();
  for wrong in [wrong_key, wrong_native, wrong_instance] {
    let error = runtime
      .recover_binding_baseline(&wrong)
      .await
      .expect_err("Recovery accepted a mismatched binding");
    assert_eq!(error.kind, ErrorKind::StaleTarget);
  }
  assert_recovery_required(&runtime, &target).await;
  assert_recovery_required(&runtime, &sibling).await;

  runtime.recover_binding_baseline(&target).await?;
  let expected = AppToolCall {
    id: CALL_ID.into(),
    turn_id: turn,
    namespace: NAMESPACE.into(),
    name: TOOL.into(),
    arguments: tool_arguments(),
  };
  assert_eq!(runtime.pending_app_tool_calls(&target).await?, [expected.clone()]);
  let rebound = runtime
    .binding(&target.session_key)
    .ok_or("Missing recovered binding")?;
  assert_eq!(rebound.target, target.target);
  assert_eq!(rebound.profile_id, target.profile_id);
  assert_recovery_required(&runtime, &sibling).await;
  runtime.recover_binding_baseline(&sibling).await?;
  assert!(runtime.pending_app_tool_calls(&sibling).await?.is_empty());
  assert_eq!(runtime.pending_app_tool_calls(&target).await?, [expected]);
  let inventory = runtime.inventory();
  assert_eq!(inventory.runtimes.len(), 1);
  assert_eq!(inventory.runtimes[0].instance_id, target.target.instance_id);
  assert_eq!(probes.launches.load(Ordering::Relaxed), 1);
  assert_eq!(probes.creations.load(Ordering::Relaxed), 2);
  assert_eq!(probes.activations.load(Ordering::Relaxed), 0);
  assert_eq!(model.requests().len(), 2, "Live binding recovery replayed model input");

  let receipt_id = Uuid::new_v4().to_string();
  let result = AppToolResult {
    success: true,
    text: RESULT_TEXT.into(),
  };
  assert_eq!(
    runtime
      .respond_to_app_tool_call(&target, CALL_ID, &receipt_id, &result)
      .await?,
    AppToolReceiptStatus::Sent
  );
  assert_eq!(
    runtime.app_tool_receipt(&target, CALL_ID, &receipt_id, &result).await?,
    AppToolReceiptStatus::Sent
  );
  assert_eq!(
    runtime
      .respond_to_app_tool_call(&target, CALL_ID, &receipt_id, &result)
      .await?,
    AppToolReceiptStatus::Sent
  );
  model_tools(&model, 3, TOOL_PROMPT).await?;
  let requests = model.requests();
  let inputs = requests[2]["input"].as_array().ok_or("Missing continuation input")?;
  assert_eq!(
    inputs
      .iter()
      .filter(|value| value["type"] == "function_call_output"
        && value["call_id"] == CALL_ID
        && value["output"] == RESULT_TEXT)
      .count(),
    1
  );
  tokio::time::timeout(Duration::from_secs(25), async {
    loop {
      let reply = runtime
        .execute_binding(&target, Uuid::new_v4().to_string(), Command::State)
        .await?;
      if matches!(reply, Reply::State(state) if state.status == ExecutionState::Idle) {
        return Ok::<_, InteractionError>(());
      }
      tokio::time::sleep(Duration::from_millis(80)).await;
    }
  })
  .await??;
  assert_eq!(model.requests().len(), 3);
  assert!(runtime.pending_app_tool_calls(&target).await?.is_empty());
  assert_eq!(fs::read_to_string(config_path)?, config);
  runtime.shutdown().await;
  Ok(())
}

async fn create_binding(
  runtime: &RuntimeCoordinator<FixtureHost>,
  project: &Path,
  options: Option<ProviderCreationOptions>,
) -> TestResult<SessionBinding> {
  let created = runtime
    .create_native_with_options(
      Provider::Codex,
      None,
      CreateNativeSessionRequest {
        working_directory: project.to_owned(),
        native_id: None,
        model: None,
        initial_mcp_servers: Vec::new(),
        provider_options: options,
      },
    )
    .await?;
  let key = format!("fixture-codex:{}", created.native.native_id);
  Ok(runtime.adopt_created(&created, key).await?)
}

async fn send(runtime: &RuntimeCoordinator<FixtureHost>, binding: &SessionBinding, prompt: &str) -> TestResult<String> {
  let reply = runtime
    .execute_binding(
      binding,
      Uuid::new_v4().to_string(),
      Command::Message {
        input: MessageInput {
          text: prompt.into(),
          images: Vec::new(),
          model: None,
          expected_revision: None,
          hidden_tools: Default::default(),
        },
        delivery: DeliveryMode::StartOrSteer,
      },
    )
    .await?;
  let Reply::Admission(receipt) = reply else {
    return Err("Codex did not acknowledge the native fixture prompt".into());
  };
  receipt.native_id.ok_or_else(|| "Codex did not return a turn ID".into())
}

async fn assert_recovery_required(runtime: &RuntimeCoordinator<FixtureHost>, binding: &SessionBinding) {
  let error = runtime
    .pending_app_tool_calls(binding)
    .await
    .expect_err("A binding used an unverified app tool roster");
  assert_eq!(error.kind, ErrorKind::Unavailable);
}

fn tool_arguments() -> Value {
  json!({"note":"same-local-callback"})
}

fn model_step(request: &Value, sibling_gate: &ModelGate) -> Option<ModelStep> {
  if has_current_prompt(request, SIBLING_PROMPT) {
    return Some(ModelStep::Text {
      text: "Local sibling response.".into(),
      delay: Duration::ZERO,
      gate: Some(sibling_gate.clone()),
    });
  }
  if has_current_prompt(request, TOOL_PROMPT) {
    let answered = request["input"].as_array().is_some_and(|items| {
      items
        .iter()
        .any(|item| item["type"] == "function_call_output" && item["call_id"] == CALL_ID)
    });
    return Some(if answered {
      ModelStep::text("Local fixture turn after recovery.")
    } else {
      ModelStep::ToolCall {
        id: Some(CALL_ID.into()),
        namespace: Some(NAMESPACE.into()),
        name: TOOL.into(),
        arguments: tool_arguments(),
      }
    });
  }
  None
}

#[derive(Default)]
struct Probes {
  launches: AtomicUsize,
  creations: AtomicUsize,
  activations: AtomicUsize,
  loss: Mutex<Option<LossRequest>>,
}

struct LossRequest {
  native_id: String,
  omitted: oneshot::Sender<(u64, u64)>,
  following: oneshot::Sender<u64>,
}

struct FixtureHost {
  profile: ProfileDescriptor,
  launch: LaunchOptions,
  probes: Arc<Probes>,
}

impl RuntimeHost for FixtureHost {
  type Profile = ProfileDescriptor;

  fn resolve_profile(&self, id: &str, revision: u64) -> Result<Self::Profile, String> {
    if id == self.profile.profile_id && revision == self.profile.revision {
      Ok(self.profile.clone())
    } else {
      Err("Unexpected fixture runtime profile".into())
    }
  }

  fn describe(&self, profile: &Self::Profile) -> ProfileDescriptor {
    profile.clone()
  }

  fn validate_launch_ready(&self, _profile: &Self::Profile) -> Result<(), String> {
    Ok(())
  }

  fn creation_launch_partition(
    &self,
    provider: Provider,
    _request: &CreateNativeSessionRequest,
  ) -> Result<Option<ProviderCreationOptions>, InteractionError> {
    assert_eq!(provider, Provider::Codex);
    Ok(None)
  }

  fn select_profile<'a>(
    &'a self,
    provider: Provider,
    cwd: &'a Path,
  ) -> AdapterFuture<'a, Result<(String, u64), String>> {
    Box::pin(async move {
      if provider != Provider::Codex || cwd != self.launch.working_directory {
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
        return Err("Fixture received an unexpected second launch".into());
      }
      let native = Arc::new(
        CodexAdapter::spawn(EndpointOptions::new(runtime_id), self.launch.clone())
          .await
          .map_err(|error| error.to_string())?,
      );
      let events = broadcast::channel(256).0;
      tokio::spawn(forward_events(native.subscribe(), events.clone(), self.probes.clone()));
      Ok(Arc::new(FixtureHandle {
        native: native.clone(),
        adapter: Arc::new(FixtureAdapter { native, events }),
        probes: self.probes.clone(),
      }) as Arc<dyn RuntimeHandle>)
    })
  }

  fn redact_error(&self, error: &str, _profile: &Self::Profile) -> String {
    error.to_owned()
  }
}

struct FixtureHandle {
  native: Arc<CodexAdapter>,
  adapter: Arc<FixtureAdapter>,
  probes: Arc<Probes>,
}

impl RuntimeHandle for FixtureHandle {
  fn adapter(&self) -> Arc<dyn InteractionAdapter> {
    self.adapter.clone()
  }

  fn bind_native<'a>(&'a self, _native_id: &'a str) -> AdapterFuture<'a, Result<(), String>> {
    self.probes.activations.fetch_add(1, Ordering::Relaxed);
    Box::pin(async { Err("The fixture does not permit native resume".into()) })
  }

  fn create_native<'a>(
    &'a self,
    request: &'a CreateNativeSessionRequest,
  ) -> AdapterFuture<'a, Result<NativeSessionDescriptor, InteractionError>> {
    Box::pin(async move {
      self.probes.creations.fetch_add(1, Ordering::Relaxed);
      let tools: Option<Vec<CodexDynamicTool>> = request
        .provider_options
        .as_ref()
        .map(ProviderCreationOptions::decode)
        .transpose()?;
      let thread = self
        .native
        .create_thread_with_managed_config(
          ThreadOptions {
            cwd: Some(request.working_directory.clone()),
            ephemeral: Some(false),
            ..Default::default()
          },
          ManagedThreadConfig {
            dynamic_tools: tools.as_deref(),
            ..Default::default()
          },
        )
        .await?;
      Ok(NativeSessionDescriptor {
        native_id: thread
          .target
          .session_id
          .ok_or_else(|| InteractionError::unavailable("Missing native fixture thread ID"))?,
        working_directory: thread.working_directory,
        history_path: thread.history_path,
      })
    })
  }
}

struct FixtureAdapter {
  native: Arc<CodexAdapter>,
  events: broadcast::Sender<RuntimeEvent>,
}

impl InteractionAdapter for FixtureAdapter {
  fn descriptor(&self) -> RuntimeDescriptor {
    self.native.descriptor()
  }

  fn execute(&self, request: InteractionRequest) -> AdapterFuture<'_, Result<Reply, InteractionError>> {
    self.native.execute(request)
  }

  fn pending_app_tool_calls<'a>(
    &'a self,
    target: &'a SessionTarget,
  ) -> AdapterFuture<'a, Result<Vec<AppToolCall>, InteractionError>> {
    self.native.pending_app_tool_calls(target)
  }

  fn respond_to_app_tool_call<'a>(
    &'a self,
    target: &'a SessionTarget,
    call_id: &'a str,
    request_id: &'a str,
    result: &'a AppToolResult,
  ) -> AdapterFuture<'a, Result<AppToolReceiptStatus, InteractionError>> {
    self
      .native
      .respond_to_app_tool_call(target, call_id, request_id, result)
  }

  fn app_tool_receipt<'a>(
    &'a self,
    target: &'a SessionTarget,
    call_id: &'a str,
    request_id: &'a str,
    result: &'a AppToolResult,
  ) -> AdapterFuture<'a, Result<AppToolReceiptStatus, InteractionError>> {
    self.native.app_tool_receipt(target, call_id, request_id, result)
  }

  fn subscribe(&self) -> broadcast::Receiver<RuntimeEvent> {
    self.events.subscribe()
  }

  fn close(&self) -> AdapterFuture<'_, Result<(), InteractionError>> {
    self.native.close()
  }
}

async fn forward_events(
  mut source: broadcast::Receiver<RuntimeEvent>,
  output: broadcast::Sender<RuntimeEvent>,
  probes: Arc<Probes>,
) {
  let mut previous = None;
  let mut following = None;
  while let Ok(event) = source.recv().await {
    let omitted = {
      let mut loss = probes.loss.lock().unwrap();
      if matches!(event.kind, RuntimeEventKind::AppToolCallsChanged)
        && loss
          .as_ref()
          .is_some_and(|request| event.session_id.as_deref() == Some(request.native_id.as_str()))
      {
        loss.take()
      } else {
        None
      }
    };
    let sequence = event.sequence;
    if let Some(omitted) = omitted {
      let _ = omitted
        .omitted
        .send((previous.expect("Missing native event before deliberate gap"), sequence));
      following = Some(omitted.following);
    } else if output.send(event).is_ok() {
      if let Some(following) = following.take() {
        let _ = following.send(sequence);
      }
      previous = Some(sequence);
    }
  }
}
