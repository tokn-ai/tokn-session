use super::*;
use crate::runtime::NativeSessionDescriptor;
use crate::{Capabilities, HiddenTools, ImageInput, SessionTarget};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

struct Host {
  creates: AtomicUsize,
  sends: AtomicUsize,
  cancels: AtomicUsize,
  uncertain_create: AtomicBool,
  uncertain_send: AtomicBool,
  reject_model: AtomicBool,
  initial_models: Mutex<Vec<Option<ModelIdentity>>>,
  initial_hidden_tools: Mutex<Vec<HiddenTools>>,
  history_ready: AtomicBool,
  history_attempts: AtomicUsize,
  history_wait: Mutex<Option<oneshot::Receiver<()>>>,
  history_started: Notify,
  started: Notify,
  create_wait: Mutex<Option<oneshot::Receiver<()>>>,
  send_wait: Mutex<Option<oneshot::Receiver<()>>>,
  send_release: Mutex<Option<oneshot::Sender<()>>>,
  send_started: Notify,
}
impl Default for Host {
  fn default() -> Self {
    Self {
      creates: AtomicUsize::new(0),
      sends: AtomicUsize::new(0),
      cancels: AtomicUsize::new(0),
      uncertain_create: AtomicBool::new(false),
      uncertain_send: AtomicBool::new(false),
      reject_model: AtomicBool::new(false),
      initial_models: Mutex::new(Vec::new()),
      initial_hidden_tools: Mutex::new(Vec::new()),
      history_ready: AtomicBool::new(false),
      history_attempts: AtomicUsize::new(0),
      history_wait: Mutex::new(None),
      history_started: Notify::new(),
      started: Notify::new(),
      create_wait: Mutex::new(None),
      send_wait: Mutex::new(None),
      send_release: Mutex::new(None),
      send_started: Notify::new(),
    }
  }
}
impl CreationHost for Host {
  fn plan_native_id(&self, _provider: Provider, id: &str) -> Result<Option<String>, String> {
    Ok(Some(format!("native-{id}")))
  }
  fn native_input_guard(&self, request: &CreationRequest) -> Result<Option<[u8; 32]>, InteractionError> {
    if request.provider != Provider::OpenCode {
      return Ok(None);
    }
    request
      .provider_options
      .as_ref()
      .map(|options| options.decode())
      .transpose()
  }
  fn create_native<'a>(
    &'a self,
    request: &'a CreationRequest,
    id: Option<&'a str>,
  ) -> AdapterFuture<'a, Result<CreatedNativeSession, InteractionError>> {
    Box::pin(async move {
      self.creates.fetch_add(1, Ordering::SeqCst);
      self.started.notify_one();
      let wait = self.create_wait.lock().unwrap().take();
      if let Some(wait) = wait {
        let _ = wait.await;
      }
      if self.uncertain_create.load(Ordering::SeqCst) {
        return Err(InteractionError::uncertain("Create acknowledgement lost"));
      }
      Ok(CreatedNativeSession {
        provider: request.provider,
        profile_id: if request.coordinator_tools.is_some() {
          crate::CoordinatorToolEndpoint::runtime_profile_id(&request.request_id)
        } else {
          "64f80e49-1898-462c-8a21-598ad0cd405f".into()
        },
        target: SessionTarget {
          runtime_id: "shared-runtime".into(),
          instance_id: "instance".into(),
          session_id: id.map(str::to_owned),
        },
        native: NativeSessionDescriptor {
          native_id: id.unwrap().into(),
          working_directory: request.working_directory.clone(),
          history_path: None,
        },
        capabilities: Capabilities::default(),
      })
    })
  }
  fn send_initial<'a>(
    &'a self,
    _created: &'a CreatedNativeSession,
    _id: &'a str,
    input: &'a MessageInput,
    model: Option<&'a ModelIdentity>,
  ) -> AdapterFuture<'a, Result<(), InteractionError>> {
    Box::pin(async move {
      self.initial_models.lock().unwrap().push(model.cloned());
      self
        .initial_hidden_tools
        .lock()
        .unwrap()
        .push(input.hidden_tools.clone());
      if self.reject_model.load(Ordering::SeqCst) {
        return Err(InteractionError::invalid(
          "The created model differs from the requested model",
        ));
      }
      self.sends.fetch_add(1, Ordering::SeqCst);
      self.send_started.notify_one();
      let wait = self.send_wait.lock().unwrap().take();
      if let Some(wait) = wait {
        let _ = wait.await;
      }
      if self.uncertain_send.load(Ordering::SeqCst) {
        Err(InteractionError::uncertain("Input acknowledgement lost"))
      } else {
        Ok(())
      }
    })
  }
  fn cancel_initial<'a>(
    &'a self,
    _created: &'a CreatedNativeSession,
  ) -> AdapterFuture<'a, Result<(), InteractionError>> {
    Box::pin(async move {
      self.cancels.fetch_add(1, Ordering::SeqCst);
      if let Some(release) = self.send_release.lock().unwrap().take() {
        let _ = release.send(());
      }
      Ok(())
    })
  }
  fn publish_history<'a>(&'a self, receipt: &'a CreationSnapshot) -> AdapterFuture<'a, Result<Option<String>, String>> {
    Box::pin(async move {
      self.history_attempts.fetch_add(1, Ordering::SeqCst);
      let wait = self.history_wait.lock().unwrap().take();
      if let Some(wait) = wait {
        self.history_started.notify_one();
        let _ = wait.await;
      }
      Ok(
        self
          .history_ready
          .load(Ordering::SeqCst)
          .then(|| format!("verified-{}", receipt.request_id)),
      )
    })
  }
}
fn request() -> CreationRequest {
  CreationRequest {
    request_id: uuid::Uuid::new_v4().to_string(),
    provider: Provider::Codex,
    project_id: "project".into(),
    working_directory: std::env::temp_dir(),
    input: MessageInput {
      text: "private first prompt".into(),
      ..Default::default()
    },
    image_ids: vec![],
    runtime: None,
    runtime_plan: None,
    runtime_plan_id: None,
    model: None,
    coordinator_tools: None,
    initial_mcp_servers: Vec::new(),
    provider_options: None,
  }
}

fn published_receipt(path: &Path) -> CreationSnapshot {
  let request = request();
  let profile_id = uuid::Uuid::new_v4().to_string();
  let native_id = "verified-native".to_owned();
  CreationSnapshot {
    request_id: request.request_id,
    provider: Provider::OpenCode,
    project_id: request.project_id,
    working_directory: path.to_path_buf(),
    runtime: None,
    runtime_plan: None,
    runtime_plan_id: None,
    model: None,
    coordinator_tools: None,
    fingerprint: "0".repeat(64),
    revision: 1,
    phase: CreationPhase::Ready,
    planned_native_id: Some(native_id.clone()),
    native_input_guard: None,
    created: Some(CreatedNativeSession {
      provider: Provider::OpenCode,
      profile_id,
      target: SessionTarget {
        runtime_id: "runtime".into(),
        instance_id: "instance".into(),
        session_id: Some(native_id.clone()),
      },
      native: NativeSessionDescriptor {
        native_id,
        working_directory: path.to_path_buf(),
        history_path: Some(path.join("verified.db")),
      },
      capabilities: Capabilities::default(),
    }),
    first_input: FirstInputState::Accepted,
    session_key: Some("source-bound-key".into()),
    message: None,
    cancel_requested: false,
  }
}

fn verified(receipt: &CreationSnapshot) -> VerifiedSessionDescriptor {
  VerifiedSessionDescriptor::from_verified_history(
    receipt.provider,
    NativeSessionDescriptor {
      native_id: receipt.planned_native_id.clone().unwrap(),
      working_directory: receipt.working_directory.clone(),
      history_path: Some(receipt.working_directory.join("verified.db")),
    },
  )
  .unwrap()
}

#[tokio::test]
async fn native_input_guard_survives_lost_creation_acknowledgement_before_history_publication() {
  let directory = tempfile::tempdir().unwrap();
  let path = directory.path().join("private").join("creations.json");
  let host = Arc::new(Host::default());
  host.uncertain_create.store(true, Ordering::SeqCst);
  let (release, wait) = oneshot::channel();
  *host.create_wait.lock().unwrap() = Some(wait);
  let manager = CreationManager::new(Some(path.clone()), host.clone()).unwrap();
  let mut request = request();
  let request_id = request.request_id.clone();
  let digest = [37_u8; 32];
  let profile_id = "00000000-0000-8000-8000-000000000001";
  let renewed_discovery = "00000000-0000-8000-8000-000000000002";
  request.provider = Provider::OpenCode;
  request.runtime = Some(RuntimeSelection {
    profile_id: profile_id.into(),
    expected_revision: 1,
  });
  request.provider_options = Some(ProviderCreationOptions::encode(&digest).unwrap());
  let admitted = manager.create(request).await.unwrap();
  let id = admitted.planned_native_id.as_deref().unwrap();
  host.started.notified().await;
  assert_eq!(
    retained_native_input_guard(&path, Provider::OpenCode, id, None, profile_id).unwrap(),
    Some(digest)
  );
  assert_eq!(
    retained_native_input_guard(&path, Provider::OpenCode, id, None, renewed_discovery).unwrap(),
    Some(digest)
  );
  assert!(retained_native_input_guard(&path, Provider::OpenCode, id, None, &uuid::Uuid::new_v4().to_string()).is_err());
  assert_eq!(
    retained_native_input_guard(&path, Provider::Grok, id, None, profile_id).unwrap(),
    None
  );
  release.send(()).unwrap();
  let uncertain = settled(&manager, &request_id).await;
  assert_eq!(uncertain.phase, CreationPhase::NativeCreateUncertain);
  assert!(uncertain.created.is_none() && uncertain.session_key.is_none());
  assert_eq!(host.sends.load(Ordering::SeqCst), 0);
  let restarted = CreationManager::new(Some(path.clone()), host).unwrap();
  assert_eq!(
    restarted
      .retained_native_input_guard(Provider::OpenCode, id, None, profile_id)
      .unwrap(),
    Some(digest)
  );
  assert_eq!(
    restarted
      .retained_session_profile("verified-key", &verified(&uncertain))
      .unwrap()
      .as_deref(),
    Some(profile_id)
  );

  let (store, _) = Store::new(Some(path)).unwrap();
  let mut changed = uncertain;
  changed.revision += 1;
  changed.native_input_guard = None;
  assert!(store.save(changed).is_err());
}

#[test]
fn retained_profile_reads_only_the_exact_verified_history() {
  let directory = tempfile::tempdir().unwrap();
  let receipts = directory.path().join("control").join("creations.json");
  let receipt = published_receipt(directory.path());
  let history = verified(&receipt);
  let key = receipt.session_key.as_deref().unwrap();
  let profile = receipt.created.as_ref().unwrap().profile_id.clone();
  assert_eq!(retained_session_profile(&receipts, key, &history).unwrap(), None);
  assert!(!receipts.parent().unwrap().exists());
  let (store, _) = Store::new(Some(receipts.clone())).unwrap();
  store.admit(receipt.clone()).unwrap();

  assert_eq!(
    retained_session_profile(&receipts, key, &history).unwrap(),
    Some(profile)
  );
  assert_eq!(
    retained_session_profile(&receipts, "other-source-key", &history).unwrap(),
    None
  );
  for (provider, native) in [
    (Provider::Grok, history.native().clone()),
    (
      history.provider(),
      NativeSessionDescriptor {
        native_id: "other-native".into(),
        ..history.native().clone()
      },
    ),
    (
      history.provider(),
      NativeSessionDescriptor {
        working_directory: directory.path().join("different-project"),
        ..history.native().clone()
      },
    ),
    (
      history.provider(),
      NativeSessionDescriptor {
        history_path: Some(directory.path().join("other-source.db")),
        ..history.native().clone()
      },
    ),
    (
      history.provider(),
      NativeSessionDescriptor {
        history_path: None,
        ..history.native().clone()
      },
    ),
  ] {
    let mismatch = VerifiedSessionDescriptor::from_verified_history(provider, native).unwrap();
    assert!(retained_session_profile(&receipts, key, &mismatch).is_err());
  }

  let mut duplicate = receipt;
  duplicate.request_id = uuid::Uuid::new_v4().to_string();
  store.admit(duplicate).unwrap();
  assert!(
    retained_session_profile(&receipts, "source-bound-key", &history)
      .unwrap_err()
      .contains("More than one creation receipt")
  );
}

#[cfg(unix)]
#[test]
fn retained_profile_requires_real_matching_aliases_without_rewriting_history() {
  use std::os::unix::fs::symlink;
  let directory = tempfile::tempdir().unwrap();
  let working_directory = directory.path().join("project");
  std::fs::create_dir(&working_directory).unwrap();
  let source = working_directory.join("verified.db");
  std::fs::write(&source, []).unwrap();
  let work_alias = directory.path().join("work-alias");
  let source_alias = directory.path().join("source-alias");
  symlink(&working_directory, &work_alias).unwrap();
  symlink(&source, &source_alias).unwrap();
  let receipt = published_receipt(&working_directory);
  let (store, _) = Store::new(None).unwrap();
  store.admit(receipt.clone()).unwrap();
  let history = VerifiedSessionDescriptor::from_verified_history(
    receipt.provider,
    NativeSessionDescriptor {
      native_id: receipt.planned_native_id.clone().unwrap(),
      working_directory: work_alias,
      history_path: Some(source_alias.clone()),
    },
  )
  .unwrap();
  let key = receipt.session_key.as_deref().unwrap();
  assert_eq!(
    store.retained_session_profile(key, &history).unwrap(),
    receipt.created.map(|created| created.profile_id)
  );
  std::fs::remove_file(&source_alias).unwrap();
  assert!(store.retained_session_profile(key, &history).is_err());
  assert_eq!(history.history_path(), Some(source_alias.as_path()));
}

#[test]
fn profile_recovery_accepts_confirmed_and_verified_planned_receipts() {
  use crate::runtime_plan::{RuntimeConfigurationIdentity, RuntimePlan, RuntimeReuseScope, RuntimeStrategy};
  let (store, _) = Store::new(None).unwrap();
  let mut receipt = published_receipt(&std::env::temp_dir());
  let history = verified(&receipt);
  let key = receipt.session_key.clone().unwrap();
  let native_profile = receipt.created.as_ref().unwrap().profile_id.clone();
  receipt.created.as_mut().unwrap().native.history_path = None;
  receipt.phase = CreationPhase::FirstInputUncertain;
  receipt.first_input = FirstInputState::Uncertain;
  store.admit(receipt.clone()).unwrap();
  assert_eq!(
    store.retained_session_profile(&key, &history).unwrap(),
    Some(native_profile.clone())
  );

  for saved_plan in [true, false] {
    let (store, _) = Store::new(None).unwrap();
    let mut planned = receipt.clone();
    planned.created = None;
    planned.phase = CreationPhase::NativeCreateUncertain;
    planned.first_input = FirstInputState::NotAttempted;
    planned.session_key = None;
    if saved_plan {
      planned.runtime_plan = Some(RuntimePlan {
        provider: planned.provider,
        configuration: RuntimeConfigurationIdentity {
          id: native_profile.clone(),
          revision: 4,
        },
        ownership: crate::Ownership::Managed,
        reuse_scope: RuntimeReuseScope::Project,
        strategy: RuntimeStrategy::SharedRuntime,
        working_directory: planned.working_directory.clone(),
      });
    } else {
      planned.runtime = Some(RuntimeSelection {
        profile_id: native_profile.clone(),
        expected_revision: 4,
      });
    }
    store.admit(planned.clone()).unwrap();
    assert_eq!(store.retained_session_profile(&key, &history).unwrap(), None);
    planned.session_key = Some(key.clone());
    planned.revision += 1;
    store.save(planned.clone()).unwrap();
    assert_eq!(
      store.retained_session_profile(&key, &history).unwrap(),
      Some(native_profile.clone())
    );
    planned.phase = CreationPhase::Failed;
    planned.revision += 1;
    store.save(planned).unwrap();
    assert_eq!(store.retained_session_profile(&key, &history).unwrap(), None);
  }
}

#[test]
fn manager_profile_lookup_uses_the_store_without_falling_back_to_cached_evidence() {
  let directory = tempfile::tempdir().unwrap();
  let path = directory.path().join("receipts.json");
  let manager = CreationManager::new(Some(path.clone()), Arc::new(Host::default())).unwrap();
  let receipt = published_receipt(directory.path());
  let key = receipt.session_key.clone().unwrap();
  let expected = receipt.created.as_ref().map(|created| created.profile_id.clone());
  let history = verified(&receipt);
  assert_eq!(manager.retained_session_profile(&key, &history).unwrap(), None);
  let (other, _) = Store::new(Some(path.clone())).unwrap();
  other.admit(receipt.clone()).unwrap();
  assert_eq!(manager.retained_session_profile(&key, &history).unwrap(), expected);

  let cached = CreationManager::new(Some(path.clone()), Arc::new(Host::default())).unwrap();
  std::fs::remove_file(path).unwrap();
  assert!(cached.get(&receipt.request_id).unwrap().is_some());
  assert_eq!(cached.retained_session_profile(&key, &history).unwrap(), None);

  let ephemeral = CreationManager::new(None, Arc::new(Host::default())).unwrap();
  ephemeral.0.store.admit(receipt).unwrap();
  assert_eq!(ephemeral.retained_session_profile(&key, &history).unwrap(), expected);
}

#[tokio::test]
async fn creation_plan_survives_restart_without_replaying_input_or_re_resolving_configuration() {
  use crate::runtime_plan::{RuntimeConfigurationIdentity, RuntimePlan, RuntimeReuseScope, RuntimeStrategy};
  let directory = tempfile::tempdir().unwrap();
  let path = directory.path().join("receipts.json");
  let host = Arc::new(Host::default());
  host.uncertain_send.store(true, Ordering::SeqCst);
  let manager = CreationManager::new(Some(path.clone()), host.clone()).unwrap();
  let mut request = request();
  let plan = RuntimePlan {
    provider: request.provider,
    configuration: RuntimeConfigurationIdentity {
      id: "64f80e49-1898-462c-8a21-598ad0cd405f".into(),
      revision: 7,
    },
    ownership: crate::Ownership::Managed,
    reuse_scope: RuntimeReuseScope::Project,
    strategy: RuntimeStrategy::SharedRuntime,
    working_directory: request.working_directory.clone(),
  };
  request.runtime_plan_id = Some(plan.fingerprint().unwrap());
  request.runtime_plan = Some(plan.clone());
  manager.create(request.clone()).await.unwrap();
  let snapshot = settled(&manager, &request.request_id).await;
  assert_eq!(snapshot.runtime_plan, Some(plan));
  assert_eq!(snapshot.first_input, FirstInputState::Uncertain);
  manager.shutdown().await;
  drop(manager);
  let restored = CreationManager::new(Some(path), host.clone()).unwrap();
  let receipt = restored.create(request.clone()).await.unwrap();
  assert_eq!(receipt.runtime_plan_id, request.runtime_plan_id);
  assert_eq!(host.creates.load(Ordering::SeqCst), 1);
  assert_eq!(host.sends.load(Ordering::SeqCst), 1);
  request.runtime_plan_id = None;
  assert_eq!(restored.receipt(&request).unwrap_err().kind, ErrorKind::Conflict);
  let mut changed = request.clone();
  changed.runtime_plan.as_mut().unwrap().working_directory = directory.path().to_path_buf();
  assert_eq!(restored.receipt(&changed).unwrap_err().kind, ErrorKind::InvalidRequest);
}

#[test]
fn model_intent_preserves_legacy_fingerprints_and_ignores_display_labels() {
  let mut request = request();
  let legacy = serde_json::to_vec(&(
    request.provider,
    &request.project_id,
    &request.working_directory,
    &request.input.text,
    &request.image_ids,
    &request.runtime,
  ))
  .unwrap();
  let old = format!("{:x}", Sha256::digest(legacy));
  assert_eq!(fingerprint(&request).unwrap(), old);
  request.model = Some(ModelIdentity {
    model_provider: Some("provider".into()),
    model_id: "model".into(),
    display_name: Some("One label".into()),
  });
  let selected = fingerprint(&request).unwrap();
  assert_ne!(selected, old);
  request.model.as_mut().unwrap().display_name = Some("Changed label".into());
  assert_eq!(fingerprint(&request).unwrap(), selected);
  request.model.as_mut().unwrap().model_id = "different".into();
  assert_ne!(fingerprint(&request).unwrap(), selected);
}

#[tokio::test]
async fn model_is_part_of_durable_creation_intent_without_changing_message_input() {
  let host = Arc::new(Host::default());
  let manager = CreationManager::new(None, host.clone()).unwrap();
  let mut request = request();
  request.model = Some(ModelIdentity {
    model_provider: None,
    model_id: "chosen".into(),
    display_name: Some("Visible label".into()),
  });
  manager.create(request.clone()).await.unwrap();
  let snapshot = settled(&manager, &request.request_id).await;
  assert_eq!(snapshot.model.as_ref().unwrap().model_id, "chosen");
  assert!(snapshot.model.as_ref().unwrap().display_name.is_none());
  assert!(request.input.model.is_none());
  assert_eq!(
    host.initial_models.lock().unwrap()[0].as_ref().unwrap().model_id,
    "chosen"
  );
  request.model.as_mut().unwrap().display_name = None;
  assert!(manager.receipt(&request).unwrap().is_some());
  request.model = None;
  assert_eq!(manager.receipt(&request).unwrap_err().kind, ErrorKind::Conflict);
  assert_eq!(host.creates.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn initial_extensions_are_exact_in_the_creation_receipt_without_storing_private_values() {
  let temporary = tempfile::tempdir().unwrap();
  let path = temporary.path().join("receipts.json");
  let host = Arc::new(Host::default());
  let manager = CreationManager::new(Some(path.clone()), host.clone()).unwrap();
  let mut request = request();
  request.provider = Provider::Grok;
  request.initial_mcp_servers = vec![crate::McpServer::http("fixtures", "https://localhost/test")];
  let crate::McpTransport::Http { headers, .. } = &mut request.initial_mcp_servers[0].transport else {
    unreachable!();
  };
  headers.insert("Authorization".into(), "Bearer fixture-secret".into());
  let provider_options = ProviderCreationOptions::encode(&["private-provider-configuration"]).unwrap();
  assert!(!format!("{provider_options:?}").contains("private-provider-configuration"));
  request.provider_options = Some(provider_options.clone());
  manager.create(request.clone()).await.unwrap();
  manager.shutdown().await;
  drop(manager);
  let serialized = std::fs::read_to_string(&path).unwrap();
  assert!(!serialized.contains("fixture-secret"));
  assert!(!serialized.contains("private-provider-configuration"));

  let restored = CreationManager::new(Some(path), host.clone()).unwrap();
  assert!(restored.receipt(&request).unwrap().is_some());
  restored.create(request.clone()).await.unwrap();
  request.provider_options = None;
  assert_eq!(restored.receipt(&request).unwrap_err().kind, ErrorKind::Conflict);
  request.provider_options = Some(ProviderCreationOptions::encode(&["different configuration"]).unwrap());
  assert_eq!(restored.receipt(&request).unwrap_err().kind, ErrorKind::Conflict);
  request.provider_options = Some(provider_options);
  let crate::McpTransport::Http { headers, .. } = &mut request.initial_mcp_servers[0].transport else {
    unreachable!();
  };
  headers.insert("Authorization".into(), "Bearer changed-fixture-secret".into());
  assert_eq!(restored.receipt(&request).unwrap_err().kind, ErrorKind::Conflict);
  request.initial_mcp_servers.clear();
  assert_eq!(restored.receipt(&request).unwrap_err().kind, ErrorKind::Conflict);
  assert_eq!(host.creates.load(Ordering::SeqCst), 1);
}

#[test]
fn empty_first_input_mask_preserves_the_fingerprint_with_all_launch_options() {
  use crate::runtime_plan::{RuntimeConfigurationIdentity, RuntimePlan, RuntimeReuseScope, RuntimeStrategy};

  let mut request = request();
  request.provider = Provider::ZCode;
  let plan = RuntimePlan {
    provider: request.provider,
    configuration: RuntimeConfigurationIdentity {
      id: "64f80e49-1898-462c-8a21-598ad0cd405f".into(),
      revision: 7,
    },
    ownership: crate::Ownership::Managed,
    reuse_scope: RuntimeReuseScope::Project,
    strategy: RuntimeStrategy::SharedRuntime,
    working_directory: request.working_directory.clone(),
  };
  request.runtime = Some(plan.shared_runtime_selection().unwrap());
  request.runtime_plan_id = Some(plan.fingerprint().unwrap());
  request.runtime_plan = Some(plan);
  request.model = Some(ModelIdentity {
    model_provider: Some("fixture".into()),
    model_id: "fixture-model".into(),
    display_name: Some("Fixture display name".into()),
  });
  request.initial_mcp_servers = vec![crate::McpServer::stdio("fixture", "/fixture/mcp")];
  let prior_options = serde_json::json!({"kind":"managed","profiles":["fixture-role"]});
  request.provider_options = Some(ProviderCreationOptions::encode(&prior_options).unwrap());
  let prior_payload = serde_json::to_vec(&(
    (
      request.provider,
      &request.project_id,
      &request.working_directory,
      &request.input.text,
      &request.image_ids,
      &request.runtime,
    ),
    request.model.as_ref().map(crate::runtime::creation_model_identity),
    &request.runtime_plan,
    &request.runtime_plan_id,
  ))
  .unwrap();
  let mut prior = Sha256::new();
  prior.update(prior_payload);
  prior.update(b"\0session-mcp-v1\0");
  prior.update(serde_json::to_vec(&request.initial_mcp_servers).unwrap());
  prior.update(b"\0provider-creation-options-v1\0");
  prior.update(serde_json::to_vec(&prior_options).unwrap());
  let expected = format!("{:x}", prior.finalize());
  assert_eq!(fingerprint(&request).unwrap(), expected);

  request.input.hidden_tools = HiddenTools::new(["WebSearch", "WebFetch"]).unwrap();
  assert_ne!(fingerprint(&request).unwrap(), expected);
}

#[tokio::test]
async fn first_input_hidden_tools_fence_changed_retries_and_survive_restart() {
  let temporary = tempfile::tempdir().unwrap();
  let path = temporary.path().join("receipts.json");
  let host = Arc::new(Host::default());
  host.uncertain_send.store(true, Ordering::SeqCst);
  let manager = CreationManager::new(Some(path.clone()), host.clone()).unwrap();
  let mut request = request();
  request.provider = Provider::ZCode;
  request.input.hidden_tools = HiddenTools::new(["WebSearch", "mcp__fixture__lookup"]).unwrap();
  let mut reordered = request.clone();
  reordered.input.hidden_tools = HiddenTools::new(["mcp__fixture__lookup", "WebSearch"]).unwrap();
  let first = manager.create(request.clone()).await.unwrap();
  let repeated = manager.create(reordered.clone()).await.unwrap();
  assert_eq!(first.fingerprint, repeated.fingerprint);
  let snapshot = settled(&manager, &request.request_id).await;
  assert_eq!(snapshot.first_input, FirstInputState::Uncertain);
  assert_eq!(
    *host.initial_hidden_tools.lock().unwrap(),
    [request.input.hidden_tools.clone()]
  );
  manager.shutdown().await;
  drop(manager);

  let saved = std::fs::read_to_string(&path).unwrap();
  assert!(!saved.contains("WebSearch"));
  assert!(!saved.contains("mcp__fixture__lookup"));
  let restored = CreationManager::new(Some(path), host.clone()).unwrap();
  let receipt = restored.receipt(&reordered).unwrap().unwrap();
  assert_eq!(receipt.first_input, FirstInputState::Uncertain);
  assert_eq!(restored.create(reordered).await.unwrap().fingerprint, first.fingerprint);

  for tools in [
    HiddenTools::default(),
    HiddenTools::new(["WebFetch", "mcp__fixture__lookup"]).unwrap(),
  ] {
    let mut changed = request.clone();
    changed.input.hidden_tools = tools;
    assert_eq!(restored.receipt(&changed).unwrap_err().kind, ErrorKind::Conflict);
    assert_eq!(restored.create(changed).await.unwrap_err().kind, ErrorKind::Conflict);
  }
  assert_eq!(host.creates.load(Ordering::SeqCst), 1);
  assert_eq!(host.sends.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn first_input_masks_are_rejected_for_other_providers_before_admission_or_receipt_matching() {
  let host = Arc::new(Host::default());
  let manager = CreationManager::new(None, host.clone()).unwrap();
  let mut request = request();
  request.input.hidden_tools = HiddenTools::new(["WebFetch"]).unwrap();
  for provider in [
    Provider::Codex,
    Provider::Pi,
    Provider::OpenCode,
    Provider::Qoder,
    Provider::Grok,
    Provider::Dsh,
  ] {
    request.provider = provider;
    assert_eq!(manager.receipt(&request).unwrap_err().kind, ErrorKind::Unsupported);
    assert_eq!(
      manager.create(request.clone()).await.unwrap_err().kind,
      ErrorKind::Unsupported
    );
    assert!(manager.get(&request.request_id).unwrap().is_none());
  }
  assert_eq!(host.creates.load(Ordering::SeqCst), 0);
  assert_eq!(host.sends.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn rejected_initial_model_preserves_created_identity_and_never_replays_input() {
  let host = Arc::new(Host::default());
  host.reject_model.store(true, Ordering::SeqCst);
  let manager = CreationManager::new(None, host.clone()).unwrap();
  let mut request = request();
  request.model = Some(ModelIdentity {
    model_provider: None,
    model_id: "chosen".into(),
    display_name: None,
  });
  manager.create(request.clone()).await.unwrap();
  let receipt = settled(&manager, &request.request_id).await;
  assert!(receipt.created.is_some());
  assert_eq!(receipt.first_input, FirstInputState::Rejected);
  assert!(receipt.message.unwrap().contains("differs"));
  host.reject_model.store(false, Ordering::SeqCst);
  manager.create(request).await.unwrap();
  assert_eq!(host.sends.load(Ordering::SeqCst), 0);
  assert_eq!(host.creates.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn noncanonical_uuid_aliases_reject_before_native_admission() {
  let host = Arc::new(Host::default());
  let manager = CreationManager::new(None, host.clone()).unwrap();
  let mut request = request();
  request.request_id = "64f80e49-1898-462c-8a21-598ad0cd405f".into();
  for alias in [request.request_id.to_uppercase(), request.request_id.replace('-', "")] {
    let mut aliased = request.clone();
    aliased.request_id = alias;
    assert_eq!(
      manager.create(aliased).await.unwrap_err().kind,
      ErrorKind::InvalidRequest
    );
  }
  assert_eq!(host.creates.load(Ordering::SeqCst), 0);
  manager.create(request.clone()).await.unwrap();
  settled(&manager, &request.request_id).await;
  assert_eq!(host.creates.load(Ordering::SeqCst), 1);
}
async fn settled(manager: &CreationManager, id: &str) -> CreationSnapshot {
  tokio::time::timeout(std::time::Duration::from_secs(3), async {
    loop {
      let snapshot = manager.get(id).unwrap().unwrap();
      if matches!(
        snapshot.phase,
        CreationPhase::HistoryPending | CreationPhase::Ready | CreationPhase::Failed
      ) || snapshot.message.is_some()
      {
        return snapshot;
      }
      tokio::task::yield_now().await;
    }
  })
  .await
  .unwrap()
}

fn coordinator_request(provider: Provider) -> CreationRequest {
  use crate::runtime_plan::{RuntimeConfigurationIdentity, RuntimePlan, RuntimeReuseScope, RuntimeStrategy};
  let mut request = request();
  request.provider = provider;
  request.runtime_plan = Some(RuntimePlan {
    provider,
    configuration: RuntimeConfigurationIdentity {
      id: uuid::Uuid::new_v4().to_string(),
      revision: 1,
    },
    ownership: crate::Ownership::Managed,
    reuse_scope: RuntimeReuseScope::Project,
    strategy: RuntimeStrategy::SharedRuntime,
    working_directory: request.working_directory.clone(),
  });
  request.coordinator_tools = Some(crate::CoordinatorToolEndpoint {
    port: 49152,
    token: "ab".repeat(32),
    certificate_der: vec![0x30, 3, 2, 1, 1],
  });
  request
}

#[tokio::test]
async fn coordinator_endpoint_is_immutable_and_recovers_with_its_native_identity() {
  let directory = tempfile::tempdir().unwrap();
  let path = directory.path().join("creations.json");
  let host = Arc::new(Host::default());
  let manager = CreationManager::new(Some(path.clone()), host.clone()).unwrap();
  let mut request = coordinator_request(Provider::Grok);
  let endpoint = request.coordinator_tools.clone().unwrap();
  manager.create(request.clone()).await.unwrap();
  let saved = settled(&manager, &request.request_id).await;
  assert_eq!(saved.first_input, FirstInputState::Accepted);
  let native_id = saved.created.unwrap().native.native_id;
  drop(manager);

  #[cfg(unix)]
  {
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
  }

  let retained = retained_coordinator_for_native(&path, Provider::Grok, &native_id)
    .unwrap()
    .unwrap();
  assert_eq!(retained.coordinator_tools, Some(endpoint.clone()));
  assert!(
    retained_coordinator_for_native(&path, Provider::OpenCode, &native_id)
      .unwrap()
      .is_none()
  );

  let reopened = CreationManager::new(Some(path), host.clone()).unwrap();
  let receipt = reopened
    .coordinator_for_native(Provider::Grok, &native_id)
    .unwrap()
    .unwrap();
  assert_eq!(receipt.coordinator_tools, Some(endpoint.clone()));
  assert!(!format!("{receipt:?}").contains(&endpoint.token));
  reopened.create(request.clone()).await.unwrap();
  for changed in [
    None,
    Some(crate::CoordinatorToolEndpoint {
      port: 49153,
      ..endpoint.clone()
    }),
    Some(crate::CoordinatorToolEndpoint {
      certificate_der: vec![0x30, 3, 2, 1, 2],
      ..endpoint
    }),
  ] {
    request.coordinator_tools = changed;
    assert!(reopened.create(request.clone()).await.is_err());
  }
  assert_eq!(host.creates.load(Ordering::SeqCst), 1);
  assert_eq!(host.sends.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn opencode_coordinator_recovers_its_reserved_identity_without_sending_after_lost_creation() {
  let directory = tempfile::tempdir().unwrap();
  let path = directory.path().join("creations.json");
  let host = Arc::new(Host::default());
  host.uncertain_create.store(true, Ordering::SeqCst);
  let manager = CreationManager::new(Some(path.clone()), host.clone()).unwrap();
  let request = coordinator_request(Provider::OpenCode);
  manager.create(request.clone()).await.unwrap();
  let saved = settled(&manager, &request.request_id).await;
  assert_eq!(saved.phase, CreationPhase::NativeCreateUncertain);
  assert!(saved.created.is_none());
  assert!(saved.session_key.is_none());
  let reserved = saved.planned_native_id.unwrap();
  drop(manager);

  let reopened = CreationManager::new(Some(path), host.clone()).unwrap();
  assert!(
    reopened
      .coordinator_for_native(Provider::Grok, &reserved)
      .unwrap()
      .is_none()
  );
  let receipt = reopened
    .coordinator_for_native(Provider::OpenCode, &reserved)
    .unwrap()
    .unwrap();
  assert!(receipt.session_key.is_none());

  host.history_ready.store(true, Ordering::SeqCst);
  reopened.refresh(&request.request_id).await.unwrap();
  reopened.create(request.clone()).await.unwrap();
  let verified = reopened
    .coordinator_for_native(Provider::OpenCode, &reserved)
    .unwrap()
    .unwrap();
  assert_eq!(verified.coordinator_tools, request.coordinator_tools);
  assert_eq!(verified.session_key, Some(format!("verified-{}", request.request_id)));
  assert_eq!(host.creates.load(Ordering::SeqCst), 1);
  assert_eq!(host.sends.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn duplicate_creation_and_restart_never_replay_private_input() {
  let directory = tempfile::tempdir().unwrap();
  let path = directory.path().join("viewer/creations.json");
  let host = Arc::new(Host::default());
  let manager = CreationManager::new(Some(path.clone()), host.clone()).unwrap();
  let mut request = request();
  request.image_ids.push(uuid::Uuid::new_v4().to_string());
  request.input.images.push(ImageInput {
    mime_type: "image/png".into(),
    data: "private-image-data".into(),
  });
  let (first, repeated) = tokio::join!(manager.create(request.clone()), manager.create(request.clone()));
  assert_eq!(first.unwrap().request_id, repeated.unwrap().request_id);
  assert_eq!(
    settled(&manager, &request.request_id).await.phase,
    CreationPhase::HistoryPending
  );
  let saved = std::fs::read_to_string(&path).unwrap();
  assert!(!saved.contains("private first prompt"));
  assert!(!saved.contains("private-image-data"));
  let mut without_bytes = request.clone();
  without_bytes.input.images.clear();
  assert!(
    manager.receipt(&without_bytes).unwrap().is_some(),
    "accepted receipts never need upload bytes again"
  );
  let mut changed = request.clone();
  changed.input.text.push_str(" changed");
  assert_eq!(manager.create(changed).await.unwrap_err().kind, ErrorKind::Conflict);
  manager.shutdown().await;
  let restarted = CreationManager::new(Some(path), host.clone()).unwrap();
  restarted.create(request.clone()).await.unwrap();
  host.history_ready.store(true, Ordering::SeqCst);
  assert_eq!(
    restarted.refresh(&request.request_id).await.unwrap().unwrap().phase,
    CreationPhase::Ready
  );
  assert_eq!(host.creates.load(Ordering::SeqCst), 1);
  assert_eq!(host.sends.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn uncertain_native_or_input_outcomes_are_observed_without_retries() {
  for uncertain_create in [true, false] {
    let host = Arc::new(Host::default());
    host.uncertain_create.store(uncertain_create, Ordering::SeqCst);
    host.uncertain_send.store(!uncertain_create, Ordering::SeqCst);
    let manager = CreationManager::new(None, host.clone()).unwrap();
    let request = request();
    manager.create(request.clone()).await.unwrap();
    let snapshot = settled(&manager, &request.request_id).await;
    assert_eq!(
      snapshot.phase,
      if uncertain_create {
        CreationPhase::NativeCreateUncertain
      } else {
        CreationPhase::FirstInputUncertain
      }
    );
    manager.create(request.clone()).await.unwrap();
    host.history_ready.store(true, Ordering::SeqCst);
    assert!(
      manager
        .refresh(&request.request_id)
        .await
        .unwrap()
        .unwrap()
        .session_key
        .is_some()
    );
    assert_eq!(host.creates.load(Ordering::SeqCst), 1);
    assert_eq!(host.sends.load(Ordering::SeqCst), usize::from(!uncertain_create));
  }
}

#[tokio::test]
async fn admission_survives_caller_cancellation_and_cross_process_observers() {
  let directory = tempfile::tempdir().unwrap();
  let path = directory.path().join("creations.json");
  let host = Arc::new(Host::default());
  let (release, wait) = oneshot::channel();
  *host.create_wait.lock().unwrap() = Some(wait);
  let manager = CreationManager::new(Some(path.clone()), host.clone()).unwrap();
  let request = request();
  let creator = manager.clone();
  let submitted = request.clone();
  let caller = tokio::spawn(async move { creator.create(submitted).await });
  host.started.notified().await;
  caller.abort();
  let other = CreationManager::new(Some(path), host.clone()).unwrap();
  other.create(request.clone()).await.unwrap();
  assert!(
    other.cancel(&request.request_id).await.is_err(),
    "another host's request lease also fences cancellation"
  );
  assert_eq!(host.creates.load(Ordering::SeqCst), 1);
  let shutting_down = manager.clone();
  let shutdown = tokio::spawn(async move { shutting_down.shutdown().await });
  tokio::task::yield_now().await;
  assert!(!shutdown.is_finished());
  release.send(()).unwrap();
  shutdown.await.unwrap();
  assert_eq!(host.sends.load(Ordering::SeqCst), 1);
  assert_eq!(manager.create(request).await.unwrap_err().kind, ErrorKind::Unavailable);
}

#[tokio::test]
async fn cancellation_before_first_input_fences_delivery_and_survives_restart() {
  let directory = tempfile::tempdir().unwrap();
  let path = directory.path().join("creation.json");
  let host = Arc::new(Host::default());
  let (release, wait) = oneshot::channel();
  *host.create_wait.lock().unwrap() = Some(wait);
  let manager = CreationManager::new(Some(path.clone()), host.clone()).unwrap();
  let request = request();
  manager.create(request.clone()).await.unwrap();
  host.started.notified().await;
  let cancelling = manager.clone();
  let id = request.request_id.clone();
  let cancelled = tokio::spawn(async move { cancelling.cancel(&id).await });
  tokio::time::timeout(std::time::Duration::from_secs(2), async {
    while !manager.get(&request.request_id).unwrap().unwrap().cancel_requested {
      tokio::task::yield_now().await;
    }
  })
  .await
  .unwrap();
  release.send(()).unwrap();
  let snapshot = cancelled.await.unwrap().unwrap().unwrap();
  assert_eq!(snapshot.first_input, FirstInputState::NotAttempted);
  assert!(snapshot.cancel_requested);
  assert_eq!(host.sends.load(Ordering::SeqCst), 0);
  manager.shutdown().await;
  let restarted = CreationManager::new(Some(path), host.clone()).unwrap();
  restarted.create(request).await.unwrap();
  assert_eq!(host.sends.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn cancellation_unblocks_an_in_flight_initial_admission_without_closing_its_runtime() {
  let host = Arc::new(Host::default());
  let (release, wait) = oneshot::channel();
  *host.send_wait.lock().unwrap() = Some(wait);
  *host.send_release.lock().unwrap() = Some(release);
  let manager = CreationManager::new(None, host.clone()).unwrap();
  let request = request();
  manager.create(request.clone()).await.unwrap();
  host.send_started.notified().await;
  let snapshot = tokio::time::timeout(std::time::Duration::from_secs(2), manager.cancel(&request.request_id))
    .await
    .unwrap()
    .unwrap()
    .unwrap();
  assert!(snapshot.cancel_requested);
  assert_eq!(host.sends.load(Ordering::SeqCst), 1);
  assert!(host.cancels.load(Ordering::SeqCst) >= 1);
  manager.create(request).await.unwrap();
  assert_eq!(host.sends.load(Ordering::SeqCst), 1);
}

fn pending_history_fixture(directory: &Path, host: Arc<Host>) -> (CreationManager, String) {
  let path = directory.join("creation.json");
  let mut receipt = published_receipt(directory);
  receipt.phase = CreationPhase::HistoryPending;
  receipt.session_key = None;
  let id = receipt.request_id.clone();
  let (store, _) = Store::new(Some(path.clone())).unwrap();
  assert!(store.admit(receipt).unwrap().1.is_some());
  (CreationManager::new(Some(path), host).unwrap(), id)
}

async fn block_history_reconciliation(
  manager: &CreationManager,
  host: &Host,
  id: &str,
) -> (oneshot::Sender<()>, tokio::task::JoinHandle<Result<(), String>>) {
  let (release, wait) = oneshot::channel();
  *host.history_wait.lock().unwrap() = Some(wait);
  let manager = manager.clone();
  let id = id.to_owned();
  let reconcile = tokio::spawn(async move { manager.reconcile_pending_history(&id).await });
  tokio::time::timeout(Duration::from_secs(3), host.history_started.notified())
    .await
    .expect("reconciliation reached the history publisher");
  (release, reconcile)
}

#[tokio::test]
async fn stop_waits_for_local_history_reconciliation_and_prevents_another_attempt() {
  let directory = tempfile::tempdir().unwrap();
  let host = Arc::new(Host::default());
  let (manager, id) = pending_history_fixture(directory.path(), host.clone());
  assert_eq!(manager.pending_history_requests(), vec![id.clone()]);
  let (release, reconcile) = block_history_reconciliation(&manager, &host, &id).await;

  let stop = manager.cancel(&id);
  tokio::pin!(stop);
  assert!(
    tokio::time::timeout(Duration::from_millis(100), &mut stop)
      .await
      .is_err(),
    "Stop must wait for same-host reconciliation to release the request lease"
  );
  release.send(()).unwrap();
  reconcile.await.unwrap().unwrap();
  let cancelled = tokio::time::timeout(Duration::from_secs(3), &mut stop)
    .await
    .unwrap()
    .unwrap()
    .unwrap();
  assert!(cancelled.cancel_requested);
  assert_eq!(cancelled.first_input, FirstInputState::Accepted);
  assert!(cancelled.session_key.is_none());
  assert!(manager.pending_history_requests().is_empty());

  host.history_ready.store(true, Ordering::SeqCst);
  manager.reconcile_pending_history(&id).await.unwrap();
  let saved = manager.0.store.latest(&id).unwrap().unwrap();
  assert!(saved.cancel_requested);
  assert!(saved.session_key.is_none());
  assert_eq!(host.history_attempts.load(Ordering::SeqCst), 1);
  assert_eq!(host.creates.load(Ordering::SeqCst), 0);
  assert_eq!(host.sends.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn shutdown_drains_history_reconciliation_when_its_caller_is_dropped() {
  let directory = tempfile::tempdir().unwrap();
  let host = Arc::new(Host::default());
  let (manager, id) = pending_history_fixture(directory.path(), host.clone());
  let (release, caller) = block_history_reconciliation(&manager, &host, &id).await;
  caller.abort();
  assert!(caller.await.unwrap_err().is_cancelled());

  let shutdown = manager.shutdown();
  tokio::pin!(shutdown);
  assert!(
    tokio::time::timeout(Duration::from_millis(100), &mut shutdown)
      .await
      .is_err(),
    "shutdown must wait for the admitted publication after its caller disappears"
  );
  host.history_ready.store(true, Ordering::SeqCst);
  release.send(()).unwrap();
  tokio::time::timeout(Duration::from_secs(3), &mut shutdown)
    .await
    .unwrap();

  let saved = manager.0.store.latest(&id).unwrap().unwrap();
  assert_eq!(saved.session_key, Some(format!("verified-{id}")));
  assert_eq!(saved.phase, CreationPhase::Ready);
  assert_eq!(saved.first_input, FirstInputState::Accepted);
  assert_eq!(host.history_attempts.load(Ordering::SeqCst), 1);
  assert_eq!(host.creates.load(Ordering::SeqCst), 0);
  assert_eq!(host.sends.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn pending_first_admission_publishes_history_so_its_native_question_can_be_answered() {
  let host = Arc::new(Host::default());
  host.history_ready.store(true, Ordering::SeqCst);
  let (release, wait) = oneshot::channel();
  *host.send_wait.lock().unwrap() = Some(wait);
  let manager = CreationManager::new(None, host.clone()).unwrap();
  let request = request();
  manager.create(request.clone()).await.unwrap();
  host.send_started.notified().await;
  let early = tokio::time::timeout(
    std::time::Duration::from_millis(50),
    manager.refresh(&request.request_id),
  )
  .await
  .expect("refresh must not await the initial question's admission")
  .unwrap()
  .unwrap();
  assert_eq!(early.first_input, FirstInputState::Uncertain);
  let pending = tokio::time::timeout(std::time::Duration::from_secs(2), async {
    loop {
      let snapshot = manager.get(&request.request_id).unwrap().unwrap();
      if snapshot.session_key.is_some() {
        return snapshot;
      }
      tokio::task::yield_now().await;
    }
  })
  .await
  .unwrap();
  assert_eq!(pending.first_input, FirstInputState::Uncertain);
  assert_eq!(pending.phase, CreationPhase::FirstInputUncertain);
  let refreshed = tokio::time::timeout(
    std::time::Duration::from_millis(50),
    manager.refresh(&request.request_id),
  )
  .await
  .expect("published history must remain immediately available while native input waits")
  .unwrap()
  .unwrap();
  assert_eq!(refreshed.session_key, pending.session_key);
  tokio::time::sleep(std::time::Duration::from_millis(550)).await;
  assert_eq!(
    manager.get(&request.request_id).unwrap().unwrap().revision,
    pending.revision,
    "published history does not cause repeated receipt writes while awaiting native admission"
  );
  // Reading the exact history provides the UI route needed to answer the native
  // preflight question. Completing that one admission must advance Ready.
  release.send(()).unwrap();
  assert_eq!(settled(&manager, &request.request_id).await.phase, CreationPhase::Ready);
  assert_eq!(host.creates.load(Ordering::SeqCst), 1);
  assert_eq!(host.sends.load(Ordering::SeqCst), 1);
}
