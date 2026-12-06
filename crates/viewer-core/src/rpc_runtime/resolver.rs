//! One host policy for availability, model catalogs and first input. Resolution
//! reads configuration/metadata only; runtime startup stays in the coordinator.
use super::*;
use std::path::Path;
use tokn_interaction_core::runtime_plan::{
  RuntimeConfigurationIdentity, RuntimePlan, RuntimeReuseScope, RuntimeStrategy,
};

#[derive(Clone)]
pub(super) struct RuntimeResolver {
  pub profiles: Arc<RpcProfileStore>,
  pub transient_profiles: Arc<Mutex<BTreeMap<String, RpcResolvedProfile>>>,
  pub coordinator_profiles: Arc<Mutex<BTreeMap<String, RpcResolvedProfile>>>,
  pub discovery_environment: Arc<Mutex<Option<discovery::DiscoveryEnvironment>>>,
  pub tool_store: Option<tokn_session_tools::ToolStore>,
}

impl RuntimeResolver {
  pub fn resolve_plan(
    &self,
    provider: Provider,
    cwd: &Path,
    selected: Option<&core_runtime::RuntimeSelection>,
  ) -> Result<RuntimePlan, String> {
    let canonical_cwd = resolve_directory(provider, cwd)?;
    let profile = if let Some(selection) = selected {
      self.resolve_profile(&selection.profile_id, selection.expected_revision)?
    } else {
      let saved = self.profiles.snapshot()?;
      if let Some(profile) = select_profile(&saved, provider, &canonical_cwd)? {
        self.profiles.resolve_at_revision(&profile.profile_id, saved.revision)?
      } else {
        let profile = self.discover(provider, &canonical_cwd)?;
        self.pin_builtin_profile(profile.clone())?;
        profile
      }
    };
    self.plan_for_profile(provider, cwd, &canonical_cwd, profile)
  }

  pub fn resolve_recorded_plan(&self, provider: Provider, cwd: &Path, profile_id: &str) -> Result<RuntimePlan, String> {
    let id =
      uuid::Uuid::parse_str(profile_id).map_err(|_| "The runtime profile recorded for this session is invalid")?;
    let canonical_cwd = resolve_directory(provider, cwd)?;
    let saved = self.profiles.snapshot()?;
    let profile = if saved.profiles.iter().any(|profile| profile.profile_id == profile_id) {
      self.profiles.resolve_at_revision(profile_id, saved.revision)?
    } else if id.get_version() == Some(uuid::Version::Custom) {
      // Rediscovery follows a local executable upgrade while bypassing saved
      // defaults. Pin the freshly discovered binary until activation.
      let profile = self.discover(provider, &canonical_cwd)?;
      self.pin_builtin_profile(profile.clone())?;
      profile
    } else {
      return Err("The saved runtime profile for this session no longer exists".into());
    };
    self.plan_for_profile(provider, cwd, &canonical_cwd, profile)
  }

  fn discover(&self, provider: Provider, cwd: &Path) -> Result<RpcResolvedProfile, String> {
    let environment = self
      .discovery_environment
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .clone()
      .unwrap_or_else(discovery::DiscoveryEnvironment::current);
    discovery::builtin_profile(provider, cwd, &environment, self.tool_store.as_ref())
  }

  fn plan_for_profile(
    &self,
    provider: Provider,
    cwd: &Path,
    canonical_cwd: &Path,
    profile: RpcResolvedProfile,
  ) -> Result<RuntimePlan, String> {
    if profile.profile.provider != provider {
      return Err("The chosen runtime belongs to another agent".into());
    }
    if profile.coordinator.is_some() {
      return Err("Coordinator runtimes can only be selected by their verified creation receipt".into());
    }
    profile.validate_launch_ready()?;
    let project_scoped = self.is_discovered(&profile.profile.profile_id) || requires_project_scope(provider);
    if project_scoped {
      let configured = profile
        .profile
        .working_directory
        .as_deref()
        .ok_or("This runtime needs a project folder")?;
      let configured = std::fs::canonicalize(configured).map_err(|_| "The runtime project folder is unavailable")?;
      if configured != canonical_cwd {
        return Err("The selected runtime belongs to another project folder".into());
      }
    }
    let plan = RuntimePlan {
      provider,
      configuration: RuntimeConfigurationIdentity {
        id: profile.profile.profile_id,
        revision: profile.revision,
      },
      ownership: match profile.profile.mode {
        RpcRuntimeMode::Managed => Ownership::Managed,
        RpcRuntimeMode::Attached => Ownership::Attached,
      },
      reuse_scope: if project_scoped {
        RuntimeReuseScope::Project
      } else {
        RuntimeReuseScope::Runtime
      },
      strategy: RuntimeStrategy::SharedRuntime,
      working_directory: cwd.to_path_buf(),
    };
    plan.validate()?;
    Ok(plan)
  }

  pub fn resolve_profile(&self, id: &str, revision: u64) -> Result<RpcResolvedProfile, String> {
    if let Some(profile) = self
      .coordinator_profiles
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .get(id)
      .cloned()
    {
      if profile.revision != revision {
        return Err("Coordinator runtime configuration changed".into());
      }
      return Ok(profile);
    }
    if let Some(profile) = self
      .transient_profiles
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .get(id)
      .cloned()
    {
      if profile.revision != revision {
        return Err("Runtime configuration changed before connection".into());
      }
      discovery::validate_builtin(&profile)?;
      return Ok(profile);
    }
    self.profiles.resolve_at_revision(id, revision)
  }

  pub fn coordinator_plan(
    &self,
    base: &RuntimePlan,
    request_id: &str,
    endpoint: &CoordinatorToolEndpoint,
    target: CoordinatorTarget<'_>,
  ) -> Result<RuntimePlan, String> {
    endpoint.validate()?;
    if !tokn_interaction_core::creation::supports_coordinator_tools(base.provider)
      || base.ownership != Ownership::Managed
    {
      return Err("Coordinator tools require managed Grok or OpenCode".into());
    }
    if let CoordinatorTarget::Create { planned_id } = target
      && planned_id.is_some() != (base.provider == Provider::OpenCode)
    {
      return Err("The coordinator creation has an invalid native identity reservation".into());
    }
    let current = self.resolve_plan(base.provider, &base.working_directory, None)?;
    if current != *base {
      return Err("The coordinator's original runtime configuration changed".into());
    }
    let mut profile = self.resolve_profile(&base.configuration.id, base.configuration.revision)?;
    let id = CoordinatorToolEndpoint::runtime_profile_id(request_id);
    let mut profiles = self
      .coordinator_profiles
      .lock()
      .unwrap_or_else(|error| error.into_inner());
    if let Some(existing) = profiles.get(&id) {
      let scope = existing
        .coordinator
        .as_ref()
        .ok_or("Coordinator profile is unavailable")?;
      if existing.profile.provider != base.provider || scope.endpoint != *endpoint || !scope.check_target(target) {
        return Err("Coordinator runtime does not match its creation receipt".into());
      }
    } else {
      profile.profile.profile_id = id.clone();
      profile.profile.name = match base.provider {
        Provider::Grok => "Swarm coordinator Grok Build",
        _ => "Swarm coordinator OpenCode",
      }
      .into();
      profile.coordinator = Some(CoordinatorScope::new(endpoint.clone(), target));
      profiles.insert(id.clone(), profile);
    }
    let mut plan = base.clone();
    plan.configuration.id = id;
    plan.reuse_scope = RuntimeReuseScope::Session;
    Ok(plan)
  }

  pub fn is_discovered(&self, id: &str) -> bool {
    self
      .transient_profiles
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .contains_key(id)
  }

  pub fn pin_builtin_profile(&self, profile: RpcResolvedProfile) -> Result<core_runtime::RuntimeSelection, String> {
    discovery::validate_builtin(&profile)?;
    let id = profile.profile.profile_id.clone();
    let mut transient = self
      .transient_profiles
      .lock()
      .unwrap_or_else(|error| error.into_inner());
    if !transient.contains_key(&id) && transient.len() >= 256 {
      return Err(
        "Project runtime configuration limit reached; reopen the app to clear inactive configurations".into(),
      );
    }
    transient.entry(id.clone()).or_insert(profile);
    Ok(core_runtime::RuntimeSelection {
      profile_id: id,
      expected_revision: 0,
    })
  }
}

fn resolve_directory(provider: Provider, cwd: &Path) -> Result<PathBuf, String> {
  if provider == Provider::Pi {
    return Err("Pi uses its verified managed-session driver".into());
  }
  if !cwd.is_absolute() || !cwd.is_dir() {
    return Err("This session needs an existing absolute working directory".into());
  }
  std::fs::canonicalize(cwd).map_err(|_| "The session working directory is unavailable".into())
}

fn select_profile<'a>(
  snapshot: &'a RpcRuntimeProfilesSnapshot,
  provider: Provider,
  canonical_cwd: &Path,
) -> Result<Option<&'a RpcRuntimeProfile>, String> {
  let suitable = snapshot
    .profiles
    .iter()
    .filter(|profile| {
      profile.provider == provider
        && (!requires_project_scope(provider)
          || profile
            .working_directory
            .as_ref()
            .is_some_and(|directory| std::fs::canonicalize(directory).is_ok_and(|cwd| cwd == canonical_cwd)))
    })
    .collect::<Vec<_>>();
  if let Some(profile) = suitable.iter().find(|profile| profile.is_default) {
    return Ok(Some(*profile));
  }
  match suitable.as_slice() {
    [] => Ok(None),
    [profile] => Ok(Some(*profile)),
    _ => Err("Choose a default RPC runtime profile for this provider before sending".into()),
  }
}

fn requires_project_scope(provider: Provider) -> bool {
  matches!(
    provider,
    Provider::OpenCode | Provider::ZCode | Provider::Qoder | Provider::Grok
  )
}
