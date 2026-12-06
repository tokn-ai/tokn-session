use super::*;
use tokn_interaction_core::runtime_plan::{RuntimeReuseScope, RuntimeStrategy};
use tokn_session_tools::{ToolId, discovery::launch_path_with_environment};

#[cfg(unix)]
fn managed_codex_fixture(root: &Path) -> (PathBuf, String) {
  use std::{
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
  };

  let generation = uuid::Uuid::new_v4().to_string();
  let installation = root.join("codex");
  let directory = installation.join("generations").join(&generation);
  let leases = installation.join("leases");
  fs::DirBuilder::new()
    .mode(0o700)
    .recursive(true)
    .create(&directory)
    .unwrap();
  fs::DirBuilder::new().mode(0o700).create(&leases).unwrap();
  for path in [root, &installation, directory.parent().unwrap(), &directory, &leases] {
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
  }
  let launcher = directory.join("codex");
  let script = br#"#!/bin/sh
while IFS= read -r input; do
  case "$input" in
    *'"method":"initialize"'*)
      id=$(printf '%s' "$input" | sed -n 's/.*"id":\("[^"]*"\).*/\1/p')
      printf '{"id":%s,"result":{"userAgent":"fixture"}}\n' "$id" ;;
  esac
done
"#;
  fs::write(&launcher, script).unwrap();
  fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
  for (path, value) in [
    (
      directory.join("tool.json"),
      serde_json::json!({
        "schema":1,"tool":"codex","generation":generation,"version":"0.1.0",
        "entrypoint":"codex","entrypoint_size":script.len(),"artifact_digest":"0123456789abcdef".repeat(4),
      }),
    ),
    (
      installation.join("current.json"),
      serde_json::json!({"schema":1,"generation":generation}),
    ),
  ] {
    fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
  }
  (launcher, generation)
}

#[cfg(unix)]
#[tokio::test]
async fn installed_agent_keeps_its_lease_until_close_and_prelaunch_refusal_can_retry() {
  use std::{fs, os::unix::fs::OpenOptionsExt};
  use tokn_session_tools::ToolStore;

  let root = tempfile::tempdir().unwrap();
  let store = ToolStore::new(root.path().to_path_buf());
  if !ToolStore::supports(ToolId::Codex) {
    return;
  }
  let (launcher, generation) = managed_codex_fixture(root.path());
  let manager = RpcRuntimeManager::new_with_tool_store(
    None,
    InteractionService::default(),
    None,
    Some(store.clone()),
    Weak::new(),
  );
  let bin = tempfile::tempdir().unwrap();
  executable(bin.path(), "codex");
  install_environment(&manager, bin.path());
  let project = tempfile::tempdir().unwrap();
  let selection = manager
    .resolve_plan(Provider::Codex, project.path(), None)
    .unwrap()
    .shared_runtime_selection()
    .unwrap();
  let locked = fs::OpenOptions::new()
    .create(true)
    .read(true)
    .write(true)
    .truncate(false)
    .mode(0o600)
    .open(root.path().join("codex/leases").join(format!("{generation}.lock")))
    .unwrap();
  locked.try_lock().unwrap();
  let request = || RpcStartRuntimeRequest {
    request_id: uuid::Uuid::new_v4().to_string(),
    profile_id: selection.profile_id.clone(),
    expected_revision: selection.expected_revision,
  };
  let error = manager.start(request()).await.unwrap_err();
  assert!(!error.contains("reserved"), "{error}");
  assert!(manager.inventory().runtimes.is_empty());
  locked.unlock().unwrap();

  let info = manager.start(request()).await.unwrap();
  store.remove(ToolId::Codex, &generation).unwrap();
  assert!(
    launcher.exists(),
    "retiring this generation must protect the already-running child"
  );
  assert!(locked.try_lock().is_err());
  manager.close(close_request(&info)).await.unwrap();
  locked.try_lock().unwrap();
}

fn executable(directory: &Path, name: &str) -> PathBuf {
  let path = directory.join(if cfg!(windows) {
    format!("{name}.exe")
  } else {
    name.into()
  });
  std::fs::write(&path, b"fixture executable; resolution must not run this file").unwrap();
  #[cfg(unix)]
  {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
  }
  path
}

fn install_environment(manager: &RpcRuntimeManager, bin: &Path) {
  manager.set_discovery_environment(discovery::DiscoveryEnvironment {
    path: Some(std::env::join_paths([bin]).unwrap()),
    ..Default::default()
  });
}

#[test]
fn discovered_codex_profile_requires_inherited_tool_policies() {
  let manager = manager();
  let bin = tempfile::tempdir().unwrap();
  executable(bin.path(), "codex");
  install_environment(&manager, bin.path());
  let project = tempfile::tempdir().unwrap();
  let discovered = manager.resolve_plan(Provider::Codex, project.path(), None).unwrap();
  let mut profile = manager
    .0
    .resolver
    .resolve_profile(&discovered.configuration.id, discovered.configuration.revision)
    .unwrap();
  assert_eq!(profile.profile.codex_web_search_policy, CodexWebSearchPolicy::Inherit);
  profile.profile.codex_web_search_policy = CodexWebSearchPolicy::Disabled;
  assert!(manager.0.resolver.pin_builtin_profile(profile.clone()).is_err());
  profile.profile.codex_web_search_policy = CodexWebSearchPolicy::Inherit;
  assert_eq!(profile.profile.codex_view_image_policy, CodexViewImagePolicy::Inherit);
  profile.profile.codex_view_image_policy = CodexViewImagePolicy::Disabled;
  assert!(manager.0.resolver.pin_builtin_profile(profile).is_err());
  assert!(manager.inventory().runtimes.is_empty());
}

#[test]
fn saved_grok_web_policy_is_part_of_the_revision_fenced_launch_plan() {
  let manager = manager();
  let bin = tempfile::tempdir().unwrap();
  let grok = executable(bin.path(), "grok");
  install_environment(&manager, bin.path());
  let project = tempfile::tempdir().unwrap();
  let discovered = manager.resolve_plan(Provider::Grok, project.path(), None).unwrap();
  let mut transient = manager
    .0
    .resolver
    .resolve_profile(&discovered.configuration.id, 0)
    .unwrap();
  assert_eq!(transient.profile.grok_web_policy, GrokWebPolicy::Inherit);
  transient.profile.grok_web_policy = GrokWebPolicy::DisableSearchAndFetch;
  assert!(manager.0.resolver.pin_builtin_profile(transient).is_err());

  let store = manager.profiles().unwrap();
  let saved = store
    .save_grok_profile(RpcSaveGrokProfileRequest {
      expected_revision: 0,
      profile: RpcRuntimeProfileInput {
        profile_id: None,
        name: "Managed Grok".into(),
        provider: Provider::Grok,
        mode: RpcRuntimeMode::Managed,
        executable: Some(grok.to_string_lossy().into_owned()),
        arguments: Vec::new(),
        working_directory: Some(project.path().to_string_lossy().into_owned()),
        endpoint: None,
        environment: None,
        credentials: None,
        is_default: true,
      },
      web_policy: GrokWebPolicy::DisableSearchAndFetch,
    })
    .unwrap();
  let policy_plan = manager.resolve_plan(Provider::Grok, project.path(), None).unwrap();
  assert_eq!(policy_plan.configuration.id, saved.profiles[0].profile_id);
  assert_eq!(policy_plan.configuration.revision, saved.revision);
  assert_eq!(
    store
      .resolve(&policy_plan.configuration.id)
      .unwrap()
      .profile
      .grok_web_policy,
    GrokWebPolicy::DisableSearchAndFetch
  );

  store
    .set_grok_web_policy(RpcSetGrokWebPolicyRequest {
      expected_revision: saved.revision,
      profile_id: policy_plan.configuration.id.clone(),
      web_policy: GrokWebPolicy::Inherit,
    })
    .unwrap();
  let previous = policy_plan.shared_runtime_selection().unwrap();
  assert!(
    manager
      .resolve_plan(Provider::Grok, project.path(), Some(&previous))
      .is_err()
  );
  let fresh = manager.resolve_plan(Provider::Grok, project.path(), None).unwrap();
  assert_eq!(fresh.configuration.id, policy_plan.configuration.id);
  assert_ne!(fresh.fingerprint().unwrap(), policy_plan.fingerprint().unwrap());
  assert!(manager.inventory().runtimes.is_empty());
}

#[test]
fn recorded_saved_resume_uses_the_same_profile_at_its_current_revision() {
  let manager = manager();
  let project = tempfile::tempdir().unwrap();
  let other = tempfile::tempdir().unwrap();
  let grok = executable(project.path(), "grok");
  let input = RpcRuntimeProfileInput {
    name: "Restricted Grok".into(),
    provider: Provider::Grok,
    mode: RpcRuntimeMode::Managed,
    executable: Some(grok.to_string_lossy().into_owned()),
    working_directory: Some(project.path().to_string_lossy().into_owned()),
    endpoint: None,
    is_default: false,
    ..attached_profile("unused".into())
  };
  let store = manager.profiles().unwrap();
  let original = store
    .save_grok_profile(RpcSaveGrokProfileRequest {
      expected_revision: 0,
      profile: input.clone(),
      web_policy: GrokWebPolicy::DisableSearchAndFetch,
    })
    .unwrap();
  let profile_id = &original.profiles[0].profile_id;
  let default = save_profile(
    &manager,
    RpcRuntimeProfileInput {
      name: "Default Grok".into(),
      is_default: true,
      ..input
    },
  );
  assert_eq!(
    manager
      .resolve_resume_plan(Provider::Grok, project.path(), None)
      .unwrap()
      .configuration
      .id,
    default.profile_id,
  );
  let recorded = manager
    .resolve_resume_plan(Provider::Grok, project.path(), Some(profile_id))
    .unwrap();
  assert_eq!(&recorded.configuration.id, profile_id);
  assert_eq!(recorded.configuration.revision, default.expected_revision);
  assert!(
    manager
      .resolve_resume_plan(Provider::Codex, project.path(), Some(profile_id))
      .is_err()
  );
  assert!(
    manager
      .resolve_resume_plan(Provider::Grok, other.path(), Some(profile_id))
      .is_err()
  );
  let edited = store
    .set_grok_web_policy(RpcSetGrokWebPolicyRequest {
      expected_revision: default.expected_revision,
      profile_id: profile_id.clone(),
      web_policy: GrokWebPolicy::Inherit,
    })
    .unwrap();
  let latest = manager
    .resolve_resume_plan(Provider::Grok, project.path(), Some(profile_id))
    .unwrap();
  assert_eq!(&latest.configuration.id, profile_id);
  assert_eq!(latest.configuration.revision, edited.revision);

  store
    .remove(RpcRemoveProfileRequest {
      expected_revision: edited.revision,
      profile_id: profile_id.clone(),
    })
    .unwrap();
  assert!(
    manager
      .resolve_resume_plan(Provider::Grok, project.path(), Some(profile_id))
      .unwrap_err()
      .contains("no longer exists")
  );
  assert!(manager.inventory().runtimes.is_empty());
}

#[test]
fn recorded_discovery_resumes_with_the_updated_executable() {
  let first_manager = manager();
  let bin = tempfile::tempdir().unwrap();
  let project = tempfile::tempdir().unwrap();
  let discovered_executable = executable(bin.path(), "grok");
  install_environment(&first_manager, bin.path());
  let old = first_manager
    .resolve_resume_plan(Provider::Grok, project.path(), None)
    .unwrap();
  assert_eq!(
    uuid::Uuid::parse_str(&old.configuration.id).unwrap().get_version(),
    Some(uuid::Version::Custom)
  );

  std::fs::write(&discovered_executable, b"replaced auto-discovered executable").unwrap();
  let restarted = manager();
  install_environment(&restarted, bin.path());
  let saved_executable = executable(bin.path(), "saved-grok");
  let default = save_profile(
    &restarted,
    RpcRuntimeProfileInput {
      name: "Saved Grok runtime".into(),
      provider: Provider::Grok,
      mode: RpcRuntimeMode::Managed,
      executable: Some(saved_executable.to_string_lossy().into_owned()),
      working_directory: Some(project.path().to_string_lossy().into_owned()),
      endpoint: None,
      ..attached_profile("unused".into())
    },
  );
  assert_eq!(
    restarted
      .resolve_resume_plan(Provider::Grok, project.path(), None)
      .unwrap()
      .configuration
      .id,
    default.profile_id,
  );
  let plan = restarted
    .resolve_resume_plan(Provider::Grok, project.path(), Some(&old.configuration.id))
    .unwrap();
  assert_ne!(plan.configuration.id, old.configuration.id);
  assert_ne!(plan.configuration.id, default.profile_id);
  let selection = plan.shared_runtime_selection().unwrap();
  let resolved = restarted
    .0
    .resolver
    .resolve_profile(&selection.profile_id, selection.expected_revision)
    .unwrap();
  assert_eq!(resolved.profile.executable.as_deref(), discovered_executable.to_str());
  assert_eq!(selection.expected_revision, 0);
  std::fs::write(&discovered_executable, b"second executable replacement").unwrap();
  assert!(
    restarted
      .resolve_plan(Provider::Grok, project.path(), Some(&selection))
      .is_err()
  );
  assert!(restarted.inventory().runtimes.is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn reaped_grok_policy_refusal_allows_a_fresh_profile_revision() {
  use std::os::unix::fs::PermissionsExt;

  let manager = manager();
  let fixture = tempfile::tempdir().unwrap();
  let grok = fixture.path().join("grok");
  let launches = fixture.path().join("launches");
  std::fs::write(&grok, br#"#!/bin/sh
policy=inherit
for argument in "$@"; do
  if [ "$argument" = --disable-web-search ]; then policy=disabled; fi
done
printf '%s\n' "$policy" >> "$FIXTURE_LAUNCHES"
while IFS= read -r input; do
  case "$input" in
    *'"method":"initialize"'*)
      id=$(printf '%s' "$input" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"_meta":{"grokShell":true,"agentVersion":"1.0.95"}}}\n' "$id" ;;
  esac
done
"#).unwrap();
  std::fs::set_permissions(&grok, std::fs::Permissions::from_mode(0o700)).unwrap();

  let store = manager.profiles().unwrap();
  let saved = store
    .save_grok_profile(RpcSaveGrokProfileRequest {
      expected_revision: 0,
      profile: RpcRuntimeProfileInput {
        profile_id: None,
        name: "Grok fixture".into(),
        provider: Provider::Grok,
        mode: RpcRuntimeMode::Managed,
        executable: Some(grok.to_string_lossy().into_owned()),
        arguments: Vec::new(),
        working_directory: Some(fixture.path().to_string_lossy().into_owned()),
        endpoint: None,
        environment: Some(BTreeMap::from([(
          "FIXTURE_LAUNCHES".into(),
          launches.to_string_lossy().into_owned(),
        )])),
        credentials: None,
        is_default: true,
      },
      web_policy: GrokWebPolicy::DisableSearchAndFetch,
    })
    .unwrap();
  let profile_id = &saved.profiles[0].profile_id;
  let start = |expected_revision| RpcStartRuntimeRequest {
    request_id: uuid::Uuid::new_v4().to_string(),
    profile_id: profile_id.clone(),
    expected_revision,
  };
  let set = |expected_revision, web_policy| RpcSetGrokWebPolicyRequest {
    expected_revision,
    profile_id: profile_id.clone(),
    web_policy,
  };
  let refusal = manager.start(start(saved.revision)).await.unwrap_err();
  assert!(refusal.contains("requires the verified Grok Build 1.0.96"), "{refusal}");
  assert!(manager.inventory().runtimes.is_empty());

  let inherited = store
    .set_grok_web_policy(set(saved.revision, GrokWebPolicy::Inherit))
    .unwrap();
  let runtime = manager.start(start(inherited.revision)).await.unwrap();
  assert_eq!(runtime.profile_revision, inherited.revision);
  let restricted = store
    .set_grok_web_policy(set(inherited.revision, GrokWebPolicy::DisableSearchAndFetch))
    .unwrap();
  let refusal = manager.start(start(restricted.revision)).await.unwrap_err();
  assert!(refusal.contains("Close this runtime instance"), "{refusal}");
  let selected = core_runtime::RuntimeSelection {
    profile_id: profile_id.clone(),
    expected_revision: restricted.revision,
  };
  assert!(
    manager
      .creation_models(Provider::Grok, fixture.path().to_owned(), Some(selected))
      .await
      .is_err()
  );
  assert_eq!(manager.inventory().runtimes[0].instance_id, runtime.instance_id);
  assert_eq!(std::fs::read_to_string(launches).unwrap(), "disabled\ninherit\n");
  manager.close(close_request(&runtime)).await.unwrap();
}

#[test]
fn coordinator_runtime_selection_is_scoped_to_its_verified_native_session() {
  let directory = tempfile::tempdir().unwrap();
  let project = directory.path().canonicalize().unwrap();
  let launcher = executable(&project, "grok");
  let setup = || {
    let manager = RpcRuntimeManager::new_with_tool_store(None, InteractionService::default(), None, None, Weak::new());
    manager.set_discovery_environment(discovery::DiscoveryEnvironment {
      executables: [(
        discovery::tool_id(Provider::Grok).override_key().unwrap().into(),
        launcher.clone().into(),
      )]
      .into(),
      ..Default::default()
    });
    manager
  };
  let manager = setup();
  let base = manager.resolve_plan(Provider::Grok, &project, None).unwrap();
  assert!(!CoordinatorToolEndpoint::is_runtime_profile_id(&base.configuration.id));
  let request_id = uuid::Uuid::new_v4().to_string();
  let endpoint = CoordinatorToolEndpoint {
    port: 49152,
    token: "ab".repeat(32),
    certificate_der: vec![0x30, 3, 2, 1, 1],
  };
  let create = CoordinatorTarget::Create { planned_id: None };
  let scoped = manager.coordinator_plan(&base, &request_id, &endpoint, create).unwrap();
  assert_eq!(scoped.reuse_scope, RuntimeReuseScope::Session);
  let selection = scoped.shared_runtime_selection().unwrap();
  assert!(CoordinatorToolEndpoint::is_runtime_profile_id(&selection.profile_id));
  assert!(
    manager
      .resolve_plan(Provider::Grok, &project, Some(&selection))
      .is_err()
  );
  assert!(
    manager
      .coordinator_plan(
        &base,
        &request_id,
        &endpoint,
        CoordinatorTarget::Restore {
          native_id: "unverified"
        }
      )
      .is_err()
  );
  let reopened = setup();
  assert_eq!(
    reopened
      .coordinator_plan(
        &base,
        &request_id,
        &endpoint,
        CoordinatorTarget::Restore { native_id: "confirmed" }
      )
      .unwrap(),
    scoped
  );
  assert!(
    reopened
      .coordinator_plan(
        &base,
        &request_id,
        &endpoint,
        CoordinatorTarget::Restore { native_id: "other" }
      )
      .is_err()
  );
  let unrelated = reopened
    .coordinator_plan(&base, &uuid::Uuid::new_v4().to_string(), &endpoint, create)
    .unwrap();
  assert_ne!(unrelated.configuration.id, scoped.configuration.id);
}

#[test]
fn opencode_coordinator_requires_and_restores_its_reserved_native_identity() {
  let directory = tempfile::tempdir().unwrap();
  let project = directory.path().canonicalize().unwrap();
  let launcher = executable(&project, "opencode");
  let manager = RpcRuntimeManager::new_with_tool_store(None, InteractionService::default(), None, None, Weak::new());
  manager.set_discovery_environment(discovery::DiscoveryEnvironment {
    executables: [(
      discovery::tool_id(Provider::OpenCode).override_key().unwrap().into(),
      launcher.into(),
    )]
    .into(),
    ..Default::default()
  });
  let base = manager.resolve_plan(Provider::OpenCode, &project, None).unwrap();
  let request_id = uuid::Uuid::new_v4().to_string();
  let endpoint = CoordinatorToolEndpoint {
    port: 49152,
    token: "ab".repeat(32),
    certificate_der: vec![0x30, 3, 2, 1, 1],
  };
  let reserved = "ses_reserved";
  let other = "ses_other";
  assert!(
    manager
      .coordinator_plan(
        &base,
        &request_id,
        &endpoint,
        CoordinatorTarget::Create { planned_id: None }
      )
      .is_err()
  );
  let scoped = manager
    .coordinator_plan(
      &base,
      &request_id,
      &endpoint,
      CoordinatorTarget::Create {
        planned_id: Some(reserved),
      },
    )
    .unwrap();
  let selection = scoped.shared_runtime_selection().unwrap();
  assert_eq!(scoped.reuse_scope, RuntimeReuseScope::Session);
  assert!(
    manager
      .resolve_plan(Provider::OpenCode, &project, Some(&selection))
      .is_err()
  );
  let profile = manager
    .0
    .resolver
    .resolve_profile(&selection.profile_id, selection.expected_revision)
    .unwrap();
  let scope = profile.coordinator.unwrap();
  assert_eq!(scope.expected_native_id().as_deref(), Some(reserved));
  assert!(!scope.owns(reserved));
  assert!(scope.begin_creation(Some(other)).is_err());
  scope.begin_creation(Some(reserved)).unwrap();
  assert!(scope.created(other).is_err());
  assert!(
    manager
      .coordinator_plan(
        &base,
        &request_id,
        &endpoint,
        CoordinatorTarget::Restore { native_id: other }
      )
      .is_err()
  );
  assert_eq!(
    manager
      .coordinator_plan(
        &base,
        &request_id,
        &endpoint,
        CoordinatorTarget::Restore { native_id: reserved }
      )
      .unwrap(),
    scoped
  );
  assert!(scope.owns(reserved));
  assert!(scope.begin_creation(Some(reserved)).is_err());
}

#[test]
fn codex_resolves_a_bundled_launcher_without_a_shell_path() {
  let manager = manager();
  let directory = tempfile::tempdir().unwrap();
  let project = tempfile::tempdir().unwrap();
  let launcher = executable(directory.path(), "bundled codex");
  manager.set_discovery_environment(discovery::DiscoveryEnvironment {
    bundled_codex: vec![launcher.clone()],
    ..Default::default()
  });
  let plan = manager.resolve_plan(Provider::Codex, project.path(), None).unwrap();
  let selected = plan.shared_runtime_selection().unwrap();
  let resolved = manager
    .0
    .resolver
    .resolve_profile(&selected.profile_id, selected.expected_revision)
    .unwrap();
  assert_eq!(resolved.profile.executable.as_deref(), launcher.to_str());
}

#[cfg(unix)]
#[test]
fn codex_discovery_keeps_the_shim_and_fences_changes_to_its_target() {
  use std::os::unix::fs::symlink;

  let manager = manager();
  let bin = tempfile::tempdir().unwrap();
  let project = tempfile::tempdir().unwrap();
  let dispatcher = executable(bin.path(), "dispatcher");
  let launcher = bin.path().join("codex");
  symlink(&dispatcher, &launcher).unwrap();
  install_environment(&manager, bin.path());

  let plan = manager.resolve_plan(Provider::Codex, project.path(), None).unwrap();
  let selected = plan.shared_runtime_selection().unwrap();
  let profile = manager
    .0
    .resolver
    .resolve_profile(&selected.profile_id, selected.expected_revision)
    .unwrap();
  assert_eq!(profile.profile.executable.as_deref(), launcher.to_str());
  manager.set_discovery_environment(discovery::DiscoveryEnvironment {
    executables: BTreeMap::from([(
      tokn_codex_adapter::executable::EXECUTABLE_OVERRIDE.into(),
      dispatcher.into_os_string(),
    )]),
    ..Default::default()
  });
  let direct = manager.resolve_plan(Provider::Codex, project.path(), None).unwrap();
  assert_ne!(plan.configuration, direct.configuration);

  std::fs::remove_file(&launcher).unwrap();
  symlink(executable(bin.path(), "replacement"), &launcher).unwrap();
  assert!(
    manager
      .resolve_plan(Provider::Codex, project.path(), Some(&selected))
      .unwrap_err()
      .contains("changed")
  );
}

#[tokio::test]
async fn qoder_discovery_accepts_both_official_commands_without_overriding_explicit_configuration() {
  let manager = manager();
  let bin = tempfile::tempdir().unwrap();
  let project = tempfile::tempdir().unwrap();
  let qoder = executable(bin.path(), "qoder");
  install_environment(&manager, bin.path());
  let plan = manager.resolve_plan(Provider::Qoder, project.path(), None).unwrap();
  let selected = plan.shared_runtime_selection().unwrap();
  let resolved = manager
    .0
    .resolver
    .resolve_profile(&selected.profile_id, selected.expected_revision)
    .unwrap();
  assert_eq!(resolved.profile.executable.as_deref(), qoder.to_str());
  manager.set_discovery_environment(discovery::DiscoveryEnvironment {
    path: Some(std::env::join_paths([bin.path()]).unwrap()),
    executables: BTreeMap::from([(
      "TOKN_SESSION_QODER_EXECUTABLE".into(),
      bin.path().join("missing-qoder").into_os_string(),
    )]),
    ..Default::default()
  });
  assert!(
    manager
      .resolve_plan(Provider::Qoder, project.path(), None)
      .unwrap_err()
      .contains("configured")
  );
  assert!(manager.inventory().runtimes.is_empty());
  manager.shutdown().await;
}

#[tokio::test]
async fn all_shared_providers_discover_the_same_plan_for_availability_catalog_and_startup_policy() {
  let manager = manager();
  let bin = tempfile::tempdir().unwrap();
  let project = tempfile::tempdir().unwrap();
  let cwd = std::fs::canonicalize(project.path()).unwrap();
  for command in ["codex", "opencode", "zcode", "qodercli", "grok", "dsh"] {
    executable(bin.path(), command);
  }
  install_environment(&manager, bin.path());
  let host = Host {
    creation_path: None,
    creations: Weak::new(),
    session_configuration_directory: None,
    resolver: manager.0.resolver.clone(),
    codex_human_command_reviewer: None,
    uncertain_tool_leases: Default::default(),
  };
  for provider in [
    Provider::Codex,
    Provider::OpenCode,
    Provider::ZCode,
    Provider::Qoder,
    Provider::Grok,
    Provider::Dsh,
  ] {
    let plan = manager.resolve_plan(provider, &cwd, None).unwrap();
    assert_eq!(plan.provider, provider);
    assert_eq!(plan.ownership, Ownership::Managed);
    assert_eq!(plan.reuse_scope, RuntimeReuseScope::Project);
    assert_eq!(plan.strategy, RuntimeStrategy::SharedRuntime);
    assert_eq!(plan.working_directory, cwd);
    let selection = plan.shared_runtime_selection().unwrap();
    assert_eq!(
      manager.creation_selection(provider, &cwd, Some(&selection)).unwrap(),
      Some(selection.clone())
    );
    assert!(
      manager.creation_selection(provider, &cwd, None).unwrap().is_none(),
      "legacy default receipts remain unpinned"
    );
    assert_eq!(manager.resolve_resume_plan(provider, &cwd, None).unwrap(), plan);
    assert_eq!(
      core_runtime::RuntimeHost::select_profile(&host, provider, &cwd)
        .await
        .unwrap(),
      (selection.profile_id.clone(), selection.expected_revision)
    );
    assert_eq!(manager.resolve_plan(provider, &cwd, Some(&selection)).unwrap(), plan);
  }
  assert!(manager.resolve_plan(Provider::Pi, &cwd, None).is_err());
  assert!(manager.inventory().runtimes.is_empty());
  assert!(manager.0.interactions.snapshots().is_empty());
}

#[test]
fn discovered_identity_fences_provider_project_executable_and_replacement() {
  let manager = manager();
  let bin = tempfile::tempdir().unwrap();
  let exe = executable(bin.path(), "agent");
  let project = tempfile::tempdir().unwrap();
  let other = tempfile::tempdir().unwrap();
  let mut environment = discovery::DiscoveryEnvironment {
    path: None,
    executables: [
      "TOKN_SESSION_CODEX_EXECUTABLE",
      "TOKN_SESSION_OPENCODE_EXECUTABLE",
      "TOKN_SESSION_ZCODE_EXECUTABLE",
      "TOKN_SESSION_DSH_EXECUTABLE",
    ]
    .into_iter()
    .map(|key| (key.to_owned(), exe.clone().into_os_string()))
    .collect(),
    ..Default::default()
  };
  manager.set_discovery_environment(environment.clone());
  let first = manager.resolve_plan(Provider::Codex, project.path(), None).unwrap();
  let alias = manager
    .resolve_plan(Provider::Codex, &project.path().join("."), None)
    .unwrap();
  assert_eq!(first.configuration, alias.configuration);
  assert_ne!(
    first.configuration,
    manager
      .resolve_plan(Provider::Dsh, project.path(), None)
      .unwrap()
      .configuration
  );
  assert_ne!(
    first.configuration,
    manager
      .resolve_plan(Provider::ZCode, project.path(), None)
      .unwrap()
      .configuration
  );
  assert_ne!(
    first.configuration,
    manager
      .resolve_plan(Provider::Codex, other.path(), None)
      .unwrap()
      .configuration
  );
  let selected = first.shared_runtime_selection().unwrap();
  assert!(
    manager
      .resolve_plan(Provider::Codex, other.path(), Some(&selected))
      .is_err()
  );
  std::fs::write(&exe, b"changed executable bytes with different length").unwrap();
  assert!(
    manager
      .resolve_plan(Provider::Codex, project.path(), Some(&selected))
      .unwrap_err()
      .contains("changed")
  );
  let updated = manager.resolve_plan(Provider::Codex, project.path(), None).unwrap();
  assert_ne!(first.configuration, updated.configuration);
  environment.executables.insert(
    "TOKN_SESSION_CODEX_EXECUTABLE".into(),
    executable(bin.path(), "another").into_os_string(),
  );
  manager.set_discovery_environment(environment);
  assert_ne!(
    updated.configuration,
    manager
      .resolve_plan(Provider::Codex, project.path(), None)
      .unwrap()
      .configuration
  );
}

#[test]
fn explicit_or_invalid_saved_profiles_never_fall_back_to_discovery() {
  let manager = manager();
  let bin = tempfile::tempdir().unwrap();
  executable(bin.path(), "codex");
  install_environment(&manager, bin.path());
  let project = tempfile::tempdir().unwrap();
  let saved = save_profile(&manager, attached_profile("ws://127.0.0.1:1".into()));
  let plan = manager.resolve_plan(Provider::Codex, project.path(), None).unwrap();
  assert_eq!(plan.configuration.id, saved.profile_id);
  assert_eq!(plan.ownership, Ownership::Attached);
  assert_eq!(plan.reuse_scope, RuntimeReuseScope::Runtime);
  let selected = plan.shared_runtime_selection().unwrap();
  assert!(
    manager
      .resolve_plan(Provider::Dsh, project.path(), Some(&selected))
      .is_err()
  );
  let mut stale = selected.clone();
  stale.expected_revision += 1;
  assert!(
    manager
      .resolve_plan(Provider::Codex, project.path(), Some(&stale))
      .is_err()
  );
  let mut invalid = attached_profile("ws://127.0.0.1:1".into());
  invalid.mode = RpcRuntimeMode::Managed;
  invalid.endpoint = None;
  invalid.executable = Some(bin.path().join("missing").to_string_lossy().into_owned());
  invalid.working_directory = Some(project.path().to_string_lossy().into_owned());
  let broken = save_profile(&manager, invalid);
  assert!(
    manager
      .resolve_plan(
        Provider::Codex,
        project.path(),
        Some(&core_runtime::RuntimeSelection {
          profile_id: broken.profile_id,
          expected_revision: broken.expected_revision
        })
      )
      .is_err()
  );
  assert!(
    manager.resolve_plan(Provider::Codex, project.path(), None).is_err(),
    "invalid configured default must not silently launch discovered binary"
  );
  assert!(manager.inventory().runtimes.is_empty());
}

#[test]
fn project_scoped_profiles_allow_another_projects_local_default_but_reject_explicit_mismatch() {
  let manager = manager();
  let bin = tempfile::tempdir().unwrap();
  executable(bin.path(), "opencode");
  let zcode = executable(bin.path(), "zcode");
  install_environment(&manager, bin.path());
  let project = tempfile::tempdir().unwrap();
  let other = tempfile::tempdir().unwrap();
  let directory = project.path().to_string_lossy().into_owned();
  for profile in [
    RpcRuntimeProfileInput {
      provider: Provider::OpenCode,
      working_directory: Some(directory.clone()),
      ..attached_profile("http://127.0.0.1:1".into())
    },
    RpcRuntimeProfileInput {
      provider: Provider::ZCode,
      mode: RpcRuntimeMode::Managed,
      executable: Some(zcode.to_string_lossy().into_owned()),
      working_directory: Some(directory),
      endpoint: None,
      ..attached_profile("unused".into())
    },
  ] {
    let provider = profile.provider;
    let saved = save_profile(&manager, profile);
    let explicit = core_runtime::RuntimeSelection {
      profile_id: saved.profile_id,
      expected_revision: saved.expected_revision,
    };
    assert_eq!(
      manager
        .resolve_plan(provider, project.path(), Some(&explicit))
        .unwrap()
        .reuse_scope,
      RuntimeReuseScope::Project
    );
    assert!(manager.resolve_plan(provider, other.path(), Some(&explicit)).is_err());
    let discovered = manager.resolve_plan(provider, other.path(), None).unwrap();
    assert_eq!(discovered.ownership, Ownership::Managed);
    assert_ne!(discovered.configuration.id, explicit.profile_id);
  }
  assert!(manager.inventory().runtimes.is_empty());
}

#[test]
fn invalid_explicit_executable_override_does_not_search_for_a_different_binary() {
  let bin = tempfile::tempdir().unwrap();
  let valid = executable(bin.path(), "dsh");
  let path = std::env::join_paths([bin.path()]).unwrap();
  let missing = bin.path().join("missing");
  let resolve = |value| launch_path_with_environment(ToolId::Dsh, None, None, value, Some(&path), &[]);
  assert!(resolve(Some(missing.as_os_str())).is_err());
  assert_eq!(resolve(None).unwrap(), Some(valid));
}

#[cfg(windows)]
#[test]
fn windows_bare_commands_find_native_binaries_and_package_manager_shims() {
  let bin = tempfile::tempdir().unwrap();
  let path = std::env::join_paths([bin.path()]).unwrap();
  for (tool, extension) in [
    (ToolId::Pi, "exe"),
    (ToolId::Codex, "cmd"),
    (ToolId::OpenCode, "bat"),
    (ToolId::ZCode, "exe"),
    (ToolId::Dsh, "com"),
  ] {
    let command = tool.command();
    let absolute = bin.path().join(command);
    let executable = absolute.with_extension(extension);
    std::fs::write(&executable, b"metadata fixture; never launch").unwrap();
    let resolve = |value, search_path| launch_path_with_environment(tool, None, None, value, search_path, &[]);
    assert_eq!(
      resolve(Some(command.as_ref()), Some(&path)).unwrap(),
      Some(executable.clone())
    );
    assert_eq!(resolve(None, Some(&path)).unwrap(), Some(executable.clone()));
    assert_eq!(resolve(Some(absolute.as_os_str()), None).unwrap(), Some(executable));
    let wrong_extension = absolute.with_extension("missing");
    assert!(resolve(Some(wrong_extension.as_os_str()), Some(&path)).is_err());
  }
}
