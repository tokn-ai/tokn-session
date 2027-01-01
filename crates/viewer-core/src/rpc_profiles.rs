//! Host-owned runtime configuration. Public snapshots expose secret names and
//! kinds, while secret values are available only to the host runtime factory.
use crate::{
  codex_mcp::{
    self, CodexMcpServer, CodexMcpServerInfo, StoredCodexMcpServer, validate_codex_mcp_servers,
    validate_environment_references,
  },
  opencode_extensions::{CONFIG_CONTENT, OpenCodeExtensions},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
  collections::{BTreeMap, BTreeSet},
  path::{Path, PathBuf},
  sync::Mutex,
};
pub use tokn_codex_protocol::rpc::{
  CodexSubagent, CodexViewImagePolicy, CodexWebSearchPolicy, validate_codex_subagents,
};
pub use tokn_grok_protocol::GrokWebPolicy;
use tokn_interaction_core::{Ownership, Provider};
use tokn_session_storage::{read_private_json, update_private_json};

pub(crate) const PROFILE_FILE: &str = "rpc-runtimes.json";
const VERSION: u32 = 1;
const MAX_BYTES: u64 = 256 * 1024;
const MAX_PROFILES: usize = 32;
pub const MAX_RUNTIME_ENVIRONMENT_VALUE_BYTES: usize = 16 * 1024;
const MANAGED_GROK_WEB_POLICY: &str = "The Grok web policy requires a managed Grok runtime profile";
const MANAGED_CODEX_WEB_SEARCH_POLICY: &str = "The Codex web search policy requires a managed Codex runtime profile";
const MANAGED_CODEX_VIEW_IMAGE_POLICY: &str = "The Codex view_image policy requires a managed Codex runtime profile";
const MANAGED_CODEX_MCP: &str = "Codex MCP servers require a managed Codex runtime profile";
const MANAGED_CODEX_SUBAGENTS: &str = "Codex subagents require a managed Codex runtime profile";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RpcRuntimeMode {
  Managed,
  Attached,
  /// The stock CLI owns its default local daemon and all agent configuration.
  CodexDaemon,
}

impl RpcRuntimeMode {
  pub(crate) fn ownership(self) -> Ownership {
    match self {
      Self::Managed => Ownership::Managed,
      Self::Attached | Self::CodexDaemon => Ownership::Attached,
    }
  }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct RpcRuntimeProfile {
  pub profile_id: String,
  pub name: String,
  pub provider: Provider,
  pub mode: RpcRuntimeMode,
  pub executable: Option<String>,
  pub arguments: Vec<String>,
  pub working_directory: Option<String>,
  pub endpoint: Option<String>,
  pub environment_keys: Vec<String>,
  pub credential_kind: Option<String>,
  #[serde(default, skip_serializing_if = "GrokWebPolicy::is_inherited")]
  pub grok_web_policy: GrokWebPolicy,
  #[serde(default, skip_serializing_if = "CodexWebSearchPolicy::is_inherited")]
  pub codex_web_search_policy: CodexWebSearchPolicy,
  #[serde(default, skip_serializing_if = "CodexViewImagePolicy::is_inherited")]
  pub codex_view_image_policy: CodexViewImagePolicy,
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub codex_mcp_servers: Vec<CodexMcpServerInfo>,
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub codex_subagent_names: Vec<String>,
  pub is_default: bool,
}

/// Write-only credentials. Deliberately has no Debug implementation, including
/// on all containing input and private storage records.
#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum RpcCredentials {
  #[default]
  None,
  Bearer {
    token: String,
  },
  Basic {
    username: String,
    password: String,
  },
}

impl RpcCredentials {
  fn kind(&self) -> Option<String> {
    match self {
      Self::None => None,
      Self::Bearer { .. } => Some("bearer".into()),
      Self::Basic { .. } => Some("basic".into()),
    }
  }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RpcRuntimeProfileInput {
  pub profile_id: Option<String>,
  pub name: String,
  pub provider: Provider,
  pub mode: RpcRuntimeMode,
  pub executable: Option<String>,
  #[serde(default)]
  pub arguments: Vec<String>,
  pub working_directory: Option<String>,
  pub endpoint: Option<String>,
  /// None retains existing values; an empty map clears them.
  pub environment: Option<BTreeMap<String, String>>,
  /// None retains existing values; `type: none` clears them.
  pub credentials: Option<RpcCredentials>,
  #[serde(default)]
  pub is_default: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct RpcRuntimeProfilesSnapshot {
  pub version: u32,
  pub revision: u64,
  pub profiles: Vec<RpcRuntimeProfile>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RpcSaveProfileRequest {
  pub expected_revision: u64,
  pub profile: RpcRuntimeProfileInput,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RpcSaveGrokProfileRequest {
  pub expected_revision: u64,
  pub profile: RpcRuntimeProfileInput,
  pub web_policy: GrokWebPolicy,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RpcSetGrokWebPolicyRequest {
  pub expected_revision: u64,
  pub profile_id: String,
  pub web_policy: GrokWebPolicy,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RpcSaveCodexProfileRequest {
  pub expected_revision: u64,
  pub profile: RpcRuntimeProfileInput,
  pub web_search_policy: CodexWebSearchPolicy,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RpcSetCodexWebSearchPolicyRequest {
  pub expected_revision: u64,
  pub profile_id: String,
  pub web_search_policy: CodexWebSearchPolicy,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RpcSetCodexViewImagePolicyRequest {
  pub expected_revision: u64,
  pub profile_id: String,
  pub view_image_policy: CodexViewImagePolicy,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RpcSetCodexMcpServersRequest {
  pub expected_revision: u64,
  pub profile_id: String,
  pub servers: Vec<CodexMcpServer>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RpcCompareCodexMcpServersRequest {
  pub profile_id: String,
  pub servers: Vec<CodexMcpServer>,
}

/// Exact equality of the saved declarations at the observed profile revision.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CodexMcpConfigurationMatch {
  pub profile_id: String,
  pub revision: u64,
  pub matches_current: bool,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RpcSetCodexSubagentsRequest {
  pub expected_revision: u64,
  pub profile_id: String,
  pub subagents: Vec<CodexSubagent>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RpcCompareCodexSubagentsRequest {
  pub profile_id: String,
  pub subagents: Vec<CodexSubagent>,
}

/// Exact equality of the saved definitions at the observed profile revision.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CodexSubagentConfigurationMatch {
  pub profile_id: String,
  pub revision: u64,
  pub matches_current: bool,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RpcSetOpenCodeExtensionsRequest {
  pub expected_revision: u64,
  pub profile_id: String,
  pub extensions: OpenCodeExtensions,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RpcCompareOpenCodeExtensionsRequest {
  pub profile_id: String,
  pub extensions: OpenCodeExtensions,
}

/// An exact comparison against one saved overlay at the observed revision.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RpcOpenCodeExtensionsMatch {
  pub profile_id: String,
  pub revision: u64,
  pub matches_current: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RpcRemoveProfileRequest {
  pub expected_revision: u64,
  pub profile_id: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct RpcProfileValidationIssue {
  pub field: String,
  pub message: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct RpcProfileValidation {
  pub valid: bool,
  pub issues: Vec<RpcProfileValidationIssue>,
  pub executable_exists: Option<bool>,
  pub working_directory_exists: Option<bool>,
}

/// Host-only launch input, deliberately neither serializable nor Debug.
#[derive(Clone)]
pub struct RpcResolvedProfile {
  pub revision: u64,
  pub profile: RpcRuntimeProfile,
  pub environment: BTreeMap<String, String>,
  pub codex_mcp_servers: BTreeMap<String, Value>,
  pub codex_subagents: Vec<CodexSubagent>,
  pub credentials: RpcCredentials,
}

impl RpcResolvedProfile {
  /// A bounded filesystem preflight for local executables. Explicit endpoints
  /// are never probed here, and diagnostics never include configuration values.
  pub fn validate_launch_ready(&self) -> Result<(), String> {
    if self.profile.mode == RpcRuntimeMode::Attached {
      return Ok(());
    }
    if self.profile.mode == RpcRuntimeMode::CodexDaemon {
      if !cfg!(unix) || self.profile.provider != Provider::Codex {
        return Err("The shared Codex daemon requires Codex on a Unix host".into());
      }
      if self.profile.endpoint.is_some()
        || !self.profile.arguments.is_empty()
        || !self.profile.environment_keys.is_empty()
        || self.profile.credential_kind.is_some()
        || !self.environment.is_empty()
        || !matches!(self.credentials, RpcCredentials::None)
        || !self.profile.codex_web_search_policy.is_inherited()
        || !self.profile.codex_view_image_policy.is_inherited()
        || !self.profile.codex_mcp_servers.is_empty()
        || !self.profile.codex_subagent_names.is_empty()
        || !self.codex_mcp_servers.is_empty()
        || !self.codex_subagents.is_empty()
      {
        return Err("The shared daemon inherits its settings and tools from the Codex CLI".into());
      }
    }
    if !self
      .profile
      .executable
      .as_ref()
      .is_some_and(|path| absolute_path(path) && executable_ready(Path::new(path)))
    {
      return Err("Runtime executable is unavailable; validate the profile on this machine".into());
    }
    if !self
      .profile
      .working_directory
      .as_ref()
      .is_some_and(|path| absolute_path(path) && Path::new(path).is_dir())
    {
      return Err("Runtime working directory is unavailable; validate the profile on this machine".into());
    }
    Ok(())
  }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StoredProfile {
  profile_id: String,
  name: String,
  provider: Provider,
  mode: RpcRuntimeMode,
  executable: Option<String>,
  arguments: Vec<String>,
  working_directory: Option<String>,
  endpoint: Option<String>,
  environment: BTreeMap<String, String>,
  #[serde(default, skip_serializing_if = "OpenCodeExtensions::is_empty")]
  opencode_extensions: OpenCodeExtensions,
  #[serde(default, skip_serializing_if = "GrokWebPolicy::is_inherited")]
  grok_web_policy: GrokWebPolicy,
  #[serde(default, skip_serializing_if = "CodexWebSearchPolicy::is_inherited")]
  codex_web_search_policy: CodexWebSearchPolicy,
  #[serde(default, skip_serializing_if = "CodexViewImagePolicy::is_inherited")]
  codex_view_image_policy: CodexViewImagePolicy,
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  codex_mcp_servers: Vec<StoredCodexMcpServer>,
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  codex_subagents: Vec<CodexSubagent>,
  credentials: RpcCredentials,
  is_default: bool,
}

impl StoredProfile {
  fn public(&self) -> RpcRuntimeProfile {
    RpcRuntimeProfile {
      profile_id: self.profile_id.clone(),
      name: self.name.clone(),
      provider: self.provider,
      mode: self.mode,
      executable: self.executable.clone(),
      arguments: self.arguments.clone(),
      working_directory: self.working_directory.clone(),
      endpoint: self.endpoint.clone(),
      environment_keys: self.environment.keys().cloned().collect(),
      credential_kind: self.credentials.kind(),
      grok_web_policy: self.grok_web_policy,
      codex_web_search_policy: self.codex_web_search_policy,
      codex_view_image_policy: self.codex_view_image_policy,
      codex_mcp_servers: self.codex_mcp_servers.iter().map(StoredCodexMcpServer::info).collect(),
      codex_subagent_names: self
        .codex_subagents
        .iter()
        .map(|subagent| subagent.name.clone())
        .collect(),
      is_default: self.is_default,
    }
  }

  fn is_managed_opencode(&self) -> bool {
    self.provider == Provider::OpenCode && self.mode == RpcRuntimeMode::Managed
  }

  fn is_managed_grok(&self) -> bool {
    self.provider == Provider::Grok && self.mode == RpcRuntimeMode::Managed
  }

  fn is_managed_codex(&self) -> bool {
    self.provider == Provider::Codex && self.mode == RpcRuntimeMode::Managed
  }

  fn opencode_environment(&self) -> Result<Option<BTreeMap<String, String>>, String> {
    if self.opencode_extensions.is_empty() {
      return Ok(None);
    }
    if !self.is_managed_opencode() {
      return Err("OpenCode extensions require a managed OpenCode runtime profile".into());
    }
    let base = self.environment.get(CONFIG_CONTENT).map(String::as_str);
    let mut environment = self.environment.clone();
    if let Some(content) = self.opencode_extensions.compose(base)? {
      environment.insert(CONFIG_CONTENT.into(), content);
    }
    if !valid_environment(&environment) {
      return Err("Runtime environment with OpenCode extensions exceeds its limits".into());
    }
    Ok(Some(environment))
  }
}

enum PolicyUpdate {
  GrokWeb(GrokWebPolicy),
  CodexWebSearch(CodexWebSearchPolicy),
  CodexViewImage(CodexViewImagePolicy),
}

impl PolicyUpdate {
  fn apply(self, profile: &mut StoredProfile) -> Result<(), String> {
    match self {
      Self::GrokWeb(policy) if profile.is_managed_grok() => profile.grok_web_policy = policy,
      Self::CodexWebSearch(policy) if profile.is_managed_codex() => profile.codex_web_search_policy = policy,
      Self::CodexViewImage(policy) if profile.is_managed_codex() => profile.codex_view_image_policy = policy,
      Self::GrokWeb(_) => return Err(MANAGED_GROK_WEB_POLICY.into()),
      Self::CodexWebSearch(_) => return Err(MANAGED_CODEX_WEB_SEARCH_POLICY.into()),
      Self::CodexViewImage(_) => return Err(MANAGED_CODEX_VIEW_IMAGE_POLICY.into()),
    }
    Ok(())
  }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StoredProfiles {
  version: u32,
  revision: u64,
  profiles: Vec<StoredProfile>,
}

impl Default for StoredProfiles {
  fn default() -> Self {
    Self {
      version: VERSION,
      revision: 0,
      profiles: Vec::new(),
    }
  }
}

impl StoredProfiles {
  fn snapshot(&self) -> RpcRuntimeProfilesSnapshot {
    RpcRuntimeProfilesSnapshot {
      version: self.version,
      revision: self.revision,
      profiles: self.profiles.iter().map(StoredProfile::public).collect(),
    }
  }

  fn validate(&self) -> Result<(), String> {
    if self.version != VERSION || self.profiles.len() > MAX_PROFILES {
      return Err("Unsupported or oversized runtime profile storage; restore it before making changes".into());
    }
    let mut ids = BTreeSet::new();
    let mut codex_mcp_names = BTreeSet::new();
    let mut defaults = Vec::new();
    for profile in &self.profiles {
      if !ids.insert(profile.profile_id.clone())
        || !schema_issues(profile).is_empty()
        || profile
          .codex_mcp_servers
          .iter()
          .any(|entry| !entry.valid_native_name() || !codex_mcp_names.insert(entry.native_name.as_str()))
        || (profile.is_default && defaults.contains(&profile.provider))
      {
        return Err("Invalid runtime profile storage; restore it before making changes".into());
      }
      if profile.is_default {
        defaults.push(profile.provider);
      }
    }
    Ok(())
  }

  fn resolve_input(&self, input: RpcRuntimeProfileInput) -> Result<StoredProfile, String> {
    let previous = if let Some(id) = &input.profile_id {
      Some(
        self
          .profiles
          .iter()
          .find(|profile| profile.profile_id == *id)
          .ok_or("Runtime profile no longer exists; reload the configuration")?,
      )
    } else {
      None
    };
    let opencode_extensions = previous
      .map(|profile| profile.opencode_extensions.clone())
      .unwrap_or_default();
    if !opencode_extensions.is_empty()
      && (input.provider != Provider::OpenCode || input.mode != RpcRuntimeMode::Managed)
    {
      return Err("Clear the saved OpenCode extensions before changing the runtime provider or mode".into());
    }
    let grok_web_policy = previous.map(|profile| profile.grok_web_policy).unwrap_or_default();
    if !grok_web_policy.is_inherited() && (input.provider != Provider::Grok || input.mode != RpcRuntimeMode::Managed) {
      return Err("Restore the inherited Grok web policy before changing the runtime provider or mode".into());
    }
    let codex_web_search_policy = previous
      .map(|profile| profile.codex_web_search_policy)
      .unwrap_or_default();
    if !codex_web_search_policy.is_inherited()
      && (input.provider != Provider::Codex || input.mode != RpcRuntimeMode::Managed)
    {
      return Err("Restore the inherited Codex web search policy before changing the runtime provider or mode".into());
    }
    let codex_view_image_policy = previous
      .map(|profile| profile.codex_view_image_policy)
      .unwrap_or_default();
    if !codex_view_image_policy.is_inherited()
      && (input.provider != Provider::Codex || input.mode != RpcRuntimeMode::Managed)
    {
      return Err("Restore the inherited Codex view_image policy before changing the runtime provider or mode".into());
    }
    let mut codex_mcp_servers = previous
      .map(|profile| profile.codex_mcp_servers.clone())
      .unwrap_or_default();
    if !codex_mcp_servers.is_empty() && (input.provider != Provider::Codex || input.mode != RpcRuntimeMode::Managed) {
      return Err("Clear the saved Codex MCP servers before changing the runtime provider or mode".into());
    }
    let codex_subagents = previous
      .map(|profile| profile.codex_subagents.clone())
      .unwrap_or_default();
    if !codex_subagents.is_empty() && (input.provider != Provider::Codex || input.mode != RpcRuntimeMode::Managed) {
      return Err("Clear the saved Codex subagents before changing the runtime provider or mode".into());
    }
    let environment = input
      .environment
      .unwrap_or_else(|| previous.map(|profile| profile.environment.clone()).unwrap_or_default());
    if let Some(previous) = previous {
      validate_environment_references(codex_mcp_servers.iter().map(|entry| &entry.server), &environment)?;
      for entry in &mut codex_mcp_servers {
        entry.rotate_if_environment_changed(&previous.environment, &environment);
      }
    }
    Ok(StoredProfile {
      profile_id: input.profile_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
      name: input.name,
      provider: input.provider,
      mode: input.mode,
      executable: input.executable,
      arguments: input.arguments,
      working_directory: input.working_directory,
      endpoint: input.endpoint,
      environment,
      opencode_extensions,
      grok_web_policy,
      codex_web_search_policy,
      codex_view_image_policy,
      codex_mcp_servers,
      codex_subagents,
      credentials: input
        .credentials
        .unwrap_or_else(|| previous.map(|profile| profile.credentials.clone()).unwrap_or_default()),
      is_default: input.is_default,
    })
  }
}

/// None selects a private in-memory store, useful for isolated viewer instances.
/// Disk snapshots reread their owner file so other writers cannot remain hidden.
pub struct RpcProfileStore {
  path: Option<PathBuf>,
  memory: Mutex<StoredProfiles>,
}

impl RpcProfileStore {
  /// Inspect configured executable paths for the local software inventory.
  /// This works before the index or any runtime has started.
  pub fn local_executables() -> Result<Vec<(tokn_session_tools::ToolId, PathBuf)>, String> {
    let path = tokn_session_storage::SessionPaths::discover()?
      .viewer_dir()
      .join(PROFILE_FILE);
    let profiles = Self::configured(Some(path)).snapshot()?.profiles;
    Ok(
      profiles
        .into_iter()
        .filter_map(|profile| {
          Some((
            crate::rpc_runtime::tool_id(profile.provider),
            profile.executable?.into(),
          ))
        })
        .collect(),
    )
  }

  /// Bind a storage location without reading it. Operations retry inspection on
  /// every access, so an operator can repair invalid files without restarting.
  pub fn configured(path: Option<PathBuf>) -> Self {
    Self {
      path,
      memory: Mutex::new(StoredProfiles::default()),
    }
  }

  /// Pure inspection: never creates the file, its parent, or a lock file.
  pub fn new(path: Option<PathBuf>) -> Result<Self, String> {
    let store = Self::configured(path);
    store.read()?;
    Ok(store)
  }

  fn read(&self) -> Result<StoredProfiles, String> {
    let value: StoredProfiles = match &self.path {
      Some(path) => read_private_json(path, MAX_BYTES)?.unwrap_or_default(),
      None => self
        .memory
        .lock()
        .map_err(|_| "Runtime profile store is unavailable")?
        .clone(),
    };
    value.validate()?;
    Ok(value)
  }

  pub fn snapshot(&self) -> Result<RpcRuntimeProfilesSnapshot, String> {
    Ok(self.read()?.snapshot())
  }

  pub fn resolve(&self, profile_id: &str) -> Result<RpcResolvedProfile, String> {
    Self::resolve_stored(self.read()?, profile_id)
  }

  pub fn resolve_at_revision(&self, profile_id: &str, expected_revision: u64) -> Result<RpcResolvedProfile, String> {
    let stored = self.read()?;
    if stored.revision != expected_revision {
      return Err("Runtime profiles changed on this machine; reload before connecting".into());
    }
    Self::resolve_stored(stored, profile_id)
  }

  fn resolve_stored(stored: StoredProfiles, profile_id: &str) -> Result<RpcResolvedProfile, String> {
    let revision = stored.revision;
    let stored = stored
      .profiles
      .into_iter()
      .find(|profile| profile.profile_id == profile_id)
      .ok_or("Runtime profile no longer exists; reload the configuration")?;
    let profile = stored.public();
    let codex_mcp_servers = stored
      .codex_mcp_servers
      .iter()
      .map(|entry| (entry.native_name.clone(), entry.native_table()))
      .collect();
    let environment = stored.opencode_environment()?.unwrap_or(stored.environment);
    Ok(RpcResolvedProfile {
      revision,
      profile,
      environment,
      codex_mcp_servers,
      codex_subagents: stored.codex_subagents,
      credentials: stored.credentials,
    })
  }

  /// Checks the selected host's files only; never launches a process or contacts
  /// an endpoint. Saved paths may be temporarily absent without corrupting storage.
  pub fn validate(&self, input: RpcRuntimeProfileInput) -> Result<RpcProfileValidation, String> {
    let profile = self.read()?.resolve_input(input)?;
    let mut issues = schema_issues(&profile);
    let executable_exists = profile.executable.as_ref().map(|executable| {
      let ready = executable_ready(Path::new(executable));
      if !ready {
        issue(
          &mut issues,
          "executable",
          "Choose an existing executable file on this machine",
        );
      }
      ready
    });
    let working_directory_exists = profile.working_directory.as_ref().map(|directory| {
      let ready = Path::new(directory).is_dir();
      if !ready {
        issue(
          &mut issues,
          "working_directory",
          "Choose an existing directory on this machine",
        );
      }
      ready
    });
    Ok(RpcProfileValidation {
      valid: issues.is_empty(),
      issues,
      executable_exists,
      working_directory_exists,
    })
  }

  pub fn save(&self, request: RpcSaveProfileRequest) -> Result<RpcRuntimeProfilesSnapshot, String> {
    self.save_profile(request.expected_revision, request.profile, None)
  }

  /// Save the managed Grok profile and its web policy in the same revision.
  pub fn save_grok_profile(&self, request: RpcSaveGrokProfileRequest) -> Result<RpcRuntimeProfilesSnapshot, String> {
    self.save_profile(
      request.expected_revision,
      request.profile,
      Some(PolicyUpdate::GrokWeb(request.web_policy)),
    )
  }

  /// Save the managed Codex profile and its web search policy in one revision.
  pub fn save_codex_profile(&self, request: RpcSaveCodexProfileRequest) -> Result<RpcRuntimeProfilesSnapshot, String> {
    self.save_profile(
      request.expected_revision,
      request.profile,
      Some(PolicyUpdate::CodexWebSearch(request.web_search_policy)),
    )
  }

  fn save_profile(
    &self,
    expected_revision: u64,
    input: RpcRuntimeProfileInput,
    policy: Option<PolicyUpdate>,
  ) -> Result<RpcRuntimeProfilesSnapshot, String> {
    self.update(expected_revision, |stored| {
      let mut profile = stored.resolve_input(input)?;
      if let Some(policy) = policy {
        policy.apply(&mut profile)?;
      }
      if !schema_issues(&profile).is_empty() {
        return Err("Runtime profile is invalid; validate it and correct the reported fields".into());
      }
      let existing = stored
        .profiles
        .iter()
        .position(|item| item.profile_id == profile.profile_id);
      if existing.is_none() && stored.profiles.len() >= MAX_PROFILES {
        return Err("A machine supports at most 32 runtime profiles".into());
      }
      if profile.is_default {
        for other in &mut stored.profiles {
          if other.provider == profile.provider {
            other.is_default = false;
          }
        }
      }
      if let Some(index) = existing {
        stored.profiles[index] = profile;
      } else {
        stored.profiles.push(profile);
      }
      Ok(())
    })
  }

  /// Change the policy for the next launch while retaining all other settings.
  pub fn set_grok_web_policy(&self, request: RpcSetGrokWebPolicyRequest) -> Result<RpcRuntimeProfilesSnapshot, String> {
    self.set_policy(
      request.expected_revision,
      &request.profile_id,
      PolicyUpdate::GrokWeb(request.web_policy),
    )
  }

  /// Change web search for the next managed Codex launch, retaining all other settings.
  pub fn set_codex_web_search_policy(
    &self,
    request: RpcSetCodexWebSearchPolicyRequest,
  ) -> Result<RpcRuntimeProfilesSnapshot, String> {
    self.set_policy(
      request.expected_revision,
      &request.profile_id,
      PolicyUpdate::CodexWebSearch(request.web_search_policy),
    )
  }

  /// Change the stock image tool policy for the next managed Codex launch.
  pub fn set_codex_view_image_policy(
    &self,
    request: RpcSetCodexViewImagePolicyRequest,
  ) -> Result<RpcRuntimeProfilesSnapshot, String> {
    self.set_policy(
      request.expected_revision,
      &request.profile_id,
      PolicyUpdate::CodexViewImage(request.view_image_policy),
    )
  }

  fn set_policy(
    &self,
    expected_revision: u64,
    profile_id: &str,
    policy: PolicyUpdate,
  ) -> Result<RpcRuntimeProfilesSnapshot, String> {
    self.update(expected_revision, |stored| {
      let profile = stored
        .profiles
        .iter_mut()
        .find(|profile| profile.profile_id == profile_id)
        .ok_or("Runtime profile no longer exists; reload the configuration")?;
      policy.apply(profile)
    })
  }

  /// Replace the complete managed Codex MCP set for future launches.
  pub fn set_codex_mcp_servers(
    &self,
    request: RpcSetCodexMcpServersRequest,
  ) -> Result<RpcRuntimeProfilesSnapshot, String> {
    validate_codex_mcp_servers(&request.servers)?;
    self.update(request.expected_revision, |stored| {
      let profile = stored
        .profiles
        .iter_mut()
        .find(|profile| profile.profile_id == request.profile_id)
        .ok_or("Runtime profile no longer exists; reload the configuration")?;
      if !profile.is_managed_codex() {
        return Err(MANAGED_CODEX_MCP.into());
      }
      validate_environment_references(&request.servers, &profile.environment)?;
      let mut previous: BTreeMap<_, _> = std::mem::take(&mut profile.codex_mcp_servers)
        .into_iter()
        .map(|entry| (entry.server.name.clone(), entry))
        .collect();
      profile.codex_mcp_servers = request
        .servers
        .into_iter()
        .map(|server| {
          if let Some(entry) = previous.remove(&server.name).filter(|entry| entry.server == server) {
            entry
          } else {
            StoredCodexMcpServer::new(server)
          }
        })
        .collect();
      Ok(())
    })
  }

  /// Inspect the saved declarations without rewriting configuration or starting a runtime.
  pub fn compare_codex_mcp_servers(
    &self,
    request: RpcCompareCodexMcpServersRequest,
  ) -> Result<CodexMcpConfigurationMatch, String> {
    validate_codex_mcp_servers(&request.servers)?;
    let stored = self.read()?;
    let profile = stored
      .profiles
      .into_iter()
      .find(|profile| profile.profile_id == request.profile_id)
      .ok_or("Runtime profile no longer exists; reload the configuration")?;
    if !profile.is_managed_codex() {
      return Err(MANAGED_CODEX_MCP.into());
    }
    validate_environment_references(&request.servers, &profile.environment)?;
    Ok(CodexMcpConfigurationMatch {
      profile_id: profile.profile_id,
      revision: stored.revision,
      matches_current: profile
        .codex_mcp_servers
        .iter()
        .map(|entry| &entry.server)
        .eq(&request.servers),
    })
  }

  /// Replace the complete managed Codex subagent set for future runtime instances.
  pub fn set_codex_subagents(
    &self,
    request: RpcSetCodexSubagentsRequest,
  ) -> Result<RpcRuntimeProfilesSnapshot, String> {
    validate_codex_subagents(&request.subagents)?;
    self.update(request.expected_revision, |stored| {
      let profile = stored
        .profiles
        .iter_mut()
        .find(|profile| profile.profile_id == request.profile_id)
        .ok_or("Runtime profile no longer exists; reload the configuration")?;
      if !profile.is_managed_codex() {
        return Err(MANAGED_CODEX_SUBAGENTS.into());
      }
      profile.codex_subagents = request.subagents;
      Ok(())
    })
  }

  /// Compare saved definitions without disclosing their contents or starting a runtime.
  pub fn compare_codex_subagents(
    &self,
    request: RpcCompareCodexSubagentsRequest,
  ) -> Result<CodexSubagentConfigurationMatch, String> {
    validate_codex_subagents(&request.subagents)?;
    let stored = self.read()?;
    let profile = stored
      .profiles
      .into_iter()
      .find(|profile| profile.profile_id == request.profile_id)
      .ok_or("Runtime profile no longer exists; reload the configuration")?;
    if !profile.is_managed_codex() {
      return Err(MANAGED_CODEX_SUBAGENTS.into());
    }
    Ok(CodexSubagentConfigurationMatch {
      profile_id: profile.profile_id,
      revision: stored.revision,
      matches_current: profile.codex_subagents == request.subagents,
    })
  }

  /// Replace the app-supplied overlay without reading or rewriting the base
  /// configuration on behalf of the caller. An empty overlay restores the base.
  pub fn set_opencode_extensions(
    &self,
    request: RpcSetOpenCodeExtensionsRequest,
  ) -> Result<RpcRuntimeProfilesSnapshot, String> {
    self.update(request.expected_revision, |stored| {
      let profile = stored
        .profiles
        .iter_mut()
        .find(|profile| profile.profile_id == request.profile_id)
        .ok_or("Runtime profile no longer exists; reload the configuration")?;
      if !profile.is_managed_opencode() {
        return Err("OpenCode extensions require a managed OpenCode runtime profile".into());
      }
      profile.opencode_extensions = request.extensions;
      profile.opencode_environment()?;
      Ok(())
    })
  }

  /// Inspect saved state without writing configuration or connecting a runtime.
  pub fn compare_opencode_extensions(
    &self,
    request: RpcCompareOpenCodeExtensionsRequest,
  ) -> Result<RpcOpenCodeExtensionsMatch, String> {
    request.extensions.validate()?;
    let stored = self.read()?;
    let profile = stored
      .profiles
      .into_iter()
      .find(|profile| profile.profile_id == request.profile_id)
      .ok_or("Runtime profile no longer exists; reload the configuration")?;
    if !profile.is_managed_opencode() {
      return Err("OpenCode extensions require a managed OpenCode runtime profile".into());
    }
    Ok(RpcOpenCodeExtensionsMatch {
      profile_id: profile.profile_id,
      revision: stored.revision,
      matches_current: profile.opencode_extensions == request.extensions,
    })
  }

  pub fn remove(&self, request: RpcRemoveProfileRequest) -> Result<RpcRuntimeProfilesSnapshot, String> {
    self.update(request.expected_revision, |stored| {
      let index = stored
        .profiles
        .iter()
        .position(|profile| profile.profile_id == request.profile_id)
        .ok_or("Runtime profile no longer exists; reload the configuration")?;
      stored.profiles.remove(index);
      Ok(())
    })
  }

  fn update(
    &self,
    expected_revision: u64,
    update: impl FnOnce(&mut StoredProfiles) -> Result<(), String>,
  ) -> Result<RpcRuntimeProfilesSnapshot, String> {
    let apply = |mut stored: StoredProfiles| {
      stored.validate()?;
      if stored.revision != expected_revision {
        return Err("Runtime profiles changed on this machine; reload before saving".into());
      }
      update(&mut stored)?;
      stored.revision = stored
        .revision
        .checked_add(1)
        .ok_or("Runtime profile revision limit reached")?;
      stored.validate()?;
      Ok(stored)
    };
    let stored = if let Some(path) = &self.path {
      update_private_json(path, MAX_BYTES, |previous| apply(previous.unwrap_or_default()))?
    } else {
      let mut memory = self.memory.lock().map_err(|_| "Runtime profile store is unavailable")?;
      let next = apply(memory.clone())?;
      if serde_json::to_vec_pretty(&next)
        .map_err(|_| "Could not encode runtime profiles")?
        .len() as u64
        > MAX_BYTES
      {
        return Err("Updated runtime profiles exceed their size limit".into());
      }
      *memory = next.clone();
      next
    };
    Ok(stored.snapshot())
  }
}

fn executable_ready(path: &Path) -> bool {
  let Ok(metadata) = path.metadata() else { return false };
  if !metadata.is_file() {
    return false;
  }
  #[cfg(unix)]
  {
    use std::os::unix::fs::PermissionsExt;
    if metadata.permissions().mode() & 0o111 == 0 {
      return false;
    }
  }
  true
}

fn issue(issues: &mut Vec<RpcProfileValidationIssue>, field: &str, message: &str) {
  issues.push(RpcProfileValidationIssue {
    field: field.into(),
    message: message.into(),
  });
}

fn absolute_path(value: &str) -> bool {
  value.len() <= 4096 && !value.contains('\0') && Path::new(value).is_absolute()
}

pub(crate) fn qoder_storage_override(arguments: &[String]) -> bool {
  arguments.iter().any(|argument| {
    let name = argument.split('=').next().unwrap_or(argument);
    matches!(
      name,
      "--config-dir"
        | "--resume"
        | "--resume-session"
        | "--continue"
        | "--continue-session"
        | "--remote"
        | "--remote-session"
        | "--worktree"
        | "--session-id"
        | "--fork-session"
        | "--print"
        | "--prompt"
        | "--cwd"
        | "--workspace"
        | "--directory"
        | "--chdir"
        | "--acp"
    ) || (!argument.starts_with("--")
      && ["-r", "-c", "-w", "-p"]
        .iter()
        .any(|prefix| argument.starts_with(prefix)))
  })
}

fn schema_issues(profile: &StoredProfile) -> Vec<RpcProfileValidationIssue> {
  let mut issues = Vec::new();
  if uuid::Uuid::parse_str(&profile.profile_id).is_err() {
    issue(&mut issues, "profile_id", "Invalid runtime profile identifier");
  }
  if profile.name.trim().is_empty() || profile.name.len() > 128 || profile.name.chars().any(char::is_control) {
    issue(
      &mut issues,
      "name",
      "Enter a name with at most 128 bytes and no control characters",
    );
  }
  if profile.arguments.len() > 128
    || profile
      .arguments
      .iter()
      .any(|arg| arg.len() > 4096 || arg.contains('\0'))
  {
    issue(
      &mut issues,
      "arguments",
      "Arguments exceed their limits or contain a null character",
    );
  }
  if profile.provider == Provider::Qoder && qoder_storage_override(&profile.arguments) {
    issue(
      &mut issues,
      "arguments",
      "The host owns Qoder ACP, session, project and history options; use the matching QODER_CONFIG_DIR environment instead of --config-dir",
    );
  }
  if !profile.grok_web_policy.is_inherited() && !profile.is_managed_grok() {
    issue(&mut issues, "grok_web_policy", MANAGED_GROK_WEB_POLICY);
  }
  if !profile.codex_web_search_policy.is_inherited() && !profile.is_managed_codex() {
    issue(&mut issues, "codex_web_search_policy", MANAGED_CODEX_WEB_SEARCH_POLICY);
  }
  if !profile.codex_view_image_policy.is_inherited() && !profile.is_managed_codex() {
    issue(&mut issues, "codex_view_image_policy", MANAGED_CODEX_VIEW_IMAGE_POLICY);
  }
  if !profile.codex_mcp_servers.is_empty() {
    if !profile.is_managed_codex() {
      issue(&mut issues, "codex_mcp_servers", MANAGED_CODEX_MCP);
    }
    if let Err(error) = codex_mcp::validate_definitions(profile.codex_mcp_servers.iter().map(|entry| &entry.server))
      .and_then(|()| {
        validate_environment_references(
          profile.codex_mcp_servers.iter().map(|entry| &entry.server),
          &profile.environment,
        )
      })
    {
      issue(&mut issues, "codex_mcp_servers", &error);
    }
  }
  if !profile.codex_subagents.is_empty() && !profile.is_managed_codex() {
    issue(&mut issues, "codex_subagents", MANAGED_CODEX_SUBAGENTS);
  }
  if let Err(error) = validate_codex_subagents(&profile.codex_subagents) {
    issue(&mut issues, "codex_subagents", &error);
  }
  if profile
    .working_directory
    .as_ref()
    .is_some_and(|path| !absolute_path(path))
  {
    issue(
      &mut issues,
      "working_directory",
      "Working directory must be an absolute path on this machine",
    );
  }
  match profile.mode {
    RpcRuntimeMode::Managed | RpcRuntimeMode::CodexDaemon => {
      if profile.mode == RpcRuntimeMode::CodexDaemon {
        if !cfg!(unix) || profile.provider != Provider::Codex {
          issue(&mut issues, "mode", "The shared daemon requires Codex on a Unix host");
        }
        if !profile.arguments.is_empty() {
          issue(
            &mut issues,
            "arguments",
            "The shared daemon uses the Codex CLI's own settings",
          );
        }
        if !profile.environment.is_empty() {
          issue(
            &mut issues,
            "environment",
            "The shared daemon inherits the Codex CLI environment",
          );
        }
      }
      if profile.executable.as_ref().is_none_or(|path| !absolute_path(path)) {
        issue(
          &mut issues,
          "executable",
          "Enter an absolute executable path on this machine",
        );
      }
      if profile.working_directory.is_none() {
        issue(
          &mut issues,
          "working_directory",
          "Enter a working directory for the executable",
        );
      }
      if profile.endpoint.is_some() {
        issue(&mut issues, "endpoint", "The executable determines the endpoint");
      }
      if matches!(profile.provider, Provider::OpenCode | Provider::Dsh) && !profile.arguments.is_empty() {
        issue(
          &mut issues,
          "arguments",
          "This provider's managed launcher does not support extra arguments",
        );
      }
      if !matches!(profile.credentials, RpcCredentials::None) {
        issue(
          &mut issues,
          "credentials",
          "Endpoint credentials are only supported for explicit connections",
        );
      }
    }
    RpcRuntimeMode::Attached => {
      if profile.provider == Provider::Pi {
        issue(
          &mut issues,
          "mode",
          "Pi attachment requires supplied process pipes and cannot use a saved endpoint",
        );
      }
      if profile.provider == Provider::ZCode {
        issue(&mut issues, "mode", "ZCode requires a managed stdio process");
      }
      if matches!(profile.provider, Provider::Qoder | Provider::Grok) {
        issue(&mut issues, "mode", "This provider requires a managed ACP process");
      }
      if profile.executable.is_some() || !profile.arguments.is_empty() {
        issue(
          &mut issues,
          "executable",
          "Attached runtimes use an endpoint instead of an executable or arguments",
        );
      }
      if !profile.environment.is_empty() {
        issue(
          &mut issues,
          "environment",
          "Environment overrides apply only to managed processes",
        );
      }
      if profile.provider == Provider::OpenCode && profile.working_directory.is_none() {
        issue(
          &mut issues,
          "working_directory",
          "OpenCode attachment requires its project working directory",
        );
      }
      let codex_unix = profile.provider == Provider::Codex
        && profile
          .endpoint
          .as_deref()
          .is_some_and(|endpoint| tokn_codex_adapter::unix_socket_path(endpoint).is_some());
      let endpoint_ok = profile.endpoint.as_ref().is_some_and(|endpoint| {
        if endpoint.len() > 4096 || endpoint.chars().any(char::is_control) || endpoint.trim() != endpoint {
          return false;
        }
        if codex_unix {
          return true;
        }
        // Url normalizes empty userinfo away; native WebSocket transports also
        // reject that authority form, so validate the original authority too.
        if endpoint.split_once("://").is_some_and(|(_, rest)| {
          rest
            .split(['/', '?', '#'])
            .next()
            .is_some_and(|authority| authority.contains('@'))
        }) {
          return false;
        }
        let Ok(url) = url::Url::parse(endpoint) else {
          return false;
        };
        let scheme_ok = match profile.provider {
          Provider::Codex => matches!(url.scheme(), "ws" | "wss"),
          Provider::OpenCode | Provider::Dsh => matches!(url.scheme(), "http" | "https") && url.path() == "/",
          Provider::Pi | Provider::ZCode | Provider::Qoder | Provider::Grok => false,
        };
        scheme_ok
          && url.host_str().is_some()
          && url.username().is_empty()
          && url.password().is_none()
          && url.query().is_none()
          && url.fragment().is_none()
      });
      if !endpoint_ok {
        issue(
          &mut issues,
          "endpoint",
          "Use a Codex WS(S) or absolute Unix socket URL, or an OpenCode/DSH HTTP(S) origin without credentials, query, or fragment",
        );
      }
      if codex_unix && !matches!(profile.credentials, RpcCredentials::None) {
        issue(
          &mut issues,
          "credentials",
          "Clear credentials to use a Codex Unix socket. Access uses local filesystem permissions.",
        );
      } else if !matches!(profile.credentials, RpcCredentials::None)
        && !matches!(
          (&profile.credentials, profile.provider),
          (RpcCredentials::Basic { .. }, Provider::OpenCode)
            | (RpcCredentials::Bearer { .. }, Provider::Codex | Provider::Dsh)
        )
      {
        issue(
          &mut issues,
          "credentials",
          "Use basic credentials for OpenCode or a bearer token for Codex/DSH",
        );
      }
    }
  }
  if !valid_environment(&profile.environment) {
    issue(
      &mut issues,
      "environment",
      "Environment overrides exceed their limits or contain invalid keys or values",
    );
  }
  if let Err(message) = profile.opencode_environment() {
    issue(&mut issues, "environment", &message);
  }
  let credentials_ok = match &profile.credentials {
    RpcCredentials::None => true,
    RpcCredentials::Bearer { token } => {
      !token.is_empty() && token.len() <= 16 * 1024 && token.bytes().all(|byte| matches!(byte, 0x21..=0x7e))
    }
    RpcCredentials::Basic { username, password } => {
      !username.is_empty()
        && username.len() <= 1024
        && !username.contains(':')
        && !username.chars().any(char::is_control)
        && password.len() <= 16 * 1024
        && !password.chars().any(char::is_control)
    }
  };
  if !credentials_ok {
    issue(
      &mut issues,
      "credentials",
      "Credentials are empty, oversized, or contain unsupported characters",
    );
  }
  issues
}

fn valid_environment(environment: &BTreeMap<String, String>) -> bool {
  environment.len() <= 64
    && environment.iter().all(|(key, value)| {
      valid_environment_key(key) && value.len() <= MAX_RUNTIME_ENVIRONMENT_VALUE_BYTES && !value.contains('\0')
    })
    && environment
      .iter()
      .map(|(key, value)| key.len() + value.len())
      .sum::<usize>()
      <= 64 * 1024
}

pub(crate) fn valid_environment_key(key: &str) -> bool {
  !key.is_empty()
    && key.len() <= 128
    && key
      .bytes()
      .enumerate()
      .all(|(index, byte)| byte == b'_' || byte.is_ascii_alphabetic() || (index > 0 && byte.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::codex_mcp::CodexMcpTransport;
  use serde_json::json;

  fn managed(directory: &Path) -> RpcRuntimeProfileInput {
    RpcRuntimeProfileInput {
      profile_id: None,
      name: "Local Pi".into(),
      provider: Provider::Pi,
      mode: RpcRuntimeMode::Managed,
      executable: Some(std::env::current_exe().unwrap().to_string_lossy().into_owned()),
      arguments: Vec::new(),
      working_directory: Some(directory.to_string_lossy().into_owned()),
      endpoint: None,
      environment: None,
      credentials: None,
      is_default: true,
    }
  }

  fn attached() -> RpcRuntimeProfileInput {
    RpcRuntimeProfileInput {
      profile_id: None,
      name: "Codex remote".into(),
      provider: Provider::Codex,
      mode: RpcRuntimeMode::Attached,
      executable: None,
      arguments: Vec::new(),
      working_directory: None,
      endpoint: Some("wss://codex.example/rpc".into()),
      environment: None,
      credentials: Some(RpcCredentials::Bearer {
        token: "do-not-disclose-this-bearer".into(),
      }),
      is_default: true,
    }
  }

  fn save(store: &RpcProfileStore, profile: RpcRuntimeProfileInput) -> RpcRuntimeProfilesSnapshot {
    store
      .save(RpcSaveProfileRequest {
        expected_revision: store.snapshot().unwrap().revision,
        profile,
      })
      .unwrap()
  }

  #[cfg(unix)]
  #[test]
  fn cli_daemon_profiles_inherit_the_complete_codex_configuration() {
    let directory = tempfile::tempdir().unwrap();
    let store = RpcProfileStore::new(Some(directory.path().join("profiles.json"))).unwrap();
    let mut profile = managed(directory.path());
    profile.name = "Local Codex".into();
    profile.provider = Provider::Codex;
    profile.mode = RpcRuntimeMode::CodexDaemon;
    let reject = |input| {
      assert!(
        store
          .save(RpcSaveProfileRequest {
            expected_revision: 0,
            profile: input
          })
          .is_err()
      );
    };
    for provider in [Provider::Grok, Provider::Pi, Provider::OpenCode] {
      reject(RpcRuntimeProfileInput {
        provider,
        ..profile.clone()
      });
    }
    reject(RpcRuntimeProfileInput {
      arguments: vec!["--config".into()],
      ..profile.clone()
    });
    reject(RpcRuntimeProfileInput {
      environment: Some(BTreeMap::from([("CODEX_HOME".into(), "/other".into())])),
      ..profile.clone()
    });
    reject(RpcRuntimeProfileInput {
      credentials: attached().credentials,
      ..profile.clone()
    });
    reject(RpcRuntimeProfileInput {
      endpoint: attached().endpoint,
      ..profile.clone()
    });
    let saved = save(&store, profile);
    let resolved = store
      .resolve_at_revision(&saved.profiles[0].profile_id, saved.revision)
      .unwrap();
    assert_eq!(resolved.profile.mode, RpcRuntimeMode::CodexDaemon);
    assert_eq!(resolved.profile.mode.ownership(), Ownership::Attached);
    assert!(resolved.validate_launch_ready().is_ok());
    assert!(resolved.codex_subagents.is_empty() && resolved.codex_mcp_servers.is_empty());
  }

  #[test]
  fn grok_web_policy_preserves_legacy_profiles_and_ordinary_edits() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("profiles.json");
    let store = RpcProfileStore::new(Some(path.clone())).unwrap();
    let mut profile = managed(directory.path());
    profile.provider = Provider::Grok;
    profile.environment = Some(BTreeMap::from([("XAI_API_KEY".into(), "fixture-private-token".into())]));
    let legacy = save(&store, profile.clone());
    let inherited = serde_json::to_value(&legacy.profiles[0]).unwrap();
    assert!(inherited.get("grok_web_policy").is_none());
    assert!(!std::fs::read_to_string(&path).unwrap().contains("grok_web_policy"));
    let restored: RpcRuntimeProfile = serde_json::from_value(inherited).unwrap();
    assert_eq!(restored.grok_web_policy, GrokWebPolicy::Inherit);

    let profile_id = restored.profile_id;
    profile.profile_id = Some(profile_id.clone());
    profile.environment = None;
    profile.name = "Restricted Grok".into();
    let configured = store
      .save_grok_profile(RpcSaveGrokProfileRequest {
        expected_revision: legacy.revision,
        profile: profile.clone(),
        web_policy: GrokWebPolicy::DisableSearchAndFetch,
      })
      .unwrap();
    assert_eq!(configured.revision, legacy.revision + 1);
    assert_eq!(configured.profiles[0].name, profile.name);
    assert_eq!(
      configured.profiles[0].grok_web_policy,
      GrokWebPolicy::DisableSearchAndFetch
    );
    assert!(
      !serde_json::to_string(&configured)
        .unwrap()
        .contains("fixture-private-token")
    );
    let reopened = RpcProfileStore::new(Some(path.clone())).unwrap();
    let resolved = reopened.resolve_at_revision(&profile_id, configured.revision).unwrap();
    assert_eq!(resolved.profile.grok_web_policy, GrokWebPolicy::DisableSearchAndFetch);
    assert_eq!(resolved.environment["XAI_API_KEY"], "fixture-private-token");

    profile.name = "Renamed Grok".into();
    let edited = save(&reopened, profile.clone());
    assert_eq!(edited.profiles[0].grok_web_policy, GrokWebPolicy::DisableSearchAndFetch);
    profile.provider = Provider::Pi;
    let before = std::fs::read(&path).unwrap();
    assert!(
      reopened
        .save(RpcSaveProfileRequest {
          expected_revision: edited.revision,
          profile: profile.clone(),
        })
        .unwrap_err()
        .contains("inherited Grok web policy")
    );
    let clear = |expected_revision| RpcSetGrokWebPolicyRequest {
      expected_revision,
      profile_id: profile_id.clone(),
      web_policy: GrokWebPolicy::Inherit,
    };
    assert!(reopened.set_grok_web_policy(clear(configured.revision)).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), before);

    let cleared = reopened.set_grok_web_policy(clear(edited.revision)).unwrap();
    assert_eq!(cleared.revision, edited.revision + 1);
    assert_eq!(cleared.profiles[0].name, "Renamed Grok");
    assert_eq!(
      reopened.resolve(&profile_id).unwrap().environment["XAI_API_KEY"],
      "fixture-private-token"
    );
    assert!(!std::fs::read_to_string(&path).unwrap().contains("grok_web_policy"));
    assert_eq!(save(&reopened, profile).profiles[0].provider, Provider::Pi);
  }

  #[test]
  fn grok_web_policy_rejects_incompatible_profiles_and_invalid_saved_state() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("profiles.json");
    let store = RpcProfileStore::new(Some(path.clone())).unwrap();
    let profile = managed(directory.path());
    let saved = save(&store, profile.clone());
    let profile_id = saved.profiles[0].profile_id.clone();
    assert!(
      store
        .save_grok_profile(RpcSaveGrokProfileRequest {
          expected_revision: saved.revision,
          profile,
          web_policy: GrokWebPolicy::Inherit,
        })
        .is_err()
    );
    assert!(
      store
        .set_grok_web_policy(RpcSetGrokWebPolicyRequest {
          expected_revision: saved.revision,
          profile_id: profile_id.clone(),
          web_policy: GrokWebPolicy::Inherit,
        })
        .is_err()
    );
    assert_eq!(store.snapshot().unwrap(), saved);

    update_private_json(&path, MAX_BYTES, |current: Option<serde_json::Value>| {
      let mut current = current.unwrap();
      current["profiles"][0]["grok_web_policy"] = json!("disable_search_and_fetch");
      Ok(current)
    })
    .unwrap();
    assert!(store.resolve(&profile_id).is_err());
    assert!(store.snapshot().is_err());
  }

  #[test]
  fn codex_web_search_policy_preserves_legacy_profiles_and_ordinary_edits() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("profiles.json");
    let store = RpcProfileStore::new(Some(path.clone())).unwrap();
    let mut profile = managed(directory.path());
    profile.provider = Provider::Codex;
    profile.environment = Some(BTreeMap::from([("FIXTURE_KEY".into(), "fixture-private-value".into())]));
    let legacy = save(&store, profile.clone());
    let inherited = serde_json::to_value(&legacy.profiles[0]).unwrap();
    assert!(inherited.get("codex_web_search_policy").is_none());
    assert!(
      !std::fs::read_to_string(&path)
        .unwrap()
        .contains("codex_web_search_policy")
    );
    let inherited: RpcRuntimeProfile = serde_json::from_value(inherited).unwrap();
    assert_eq!(inherited.codex_web_search_policy, CodexWebSearchPolicy::Inherit);
    let reopened = RpcProfileStore::new(Some(path.clone())).unwrap();
    let profile_id = legacy.profiles[0].profile_id.clone();
    assert_eq!(
      reopened.resolve(&profile_id).unwrap().profile.codex_web_search_policy,
      CodexWebSearchPolicy::Inherit,
    );
    profile.profile_id = Some(profile_id.clone());
    profile.name = "Restricted Codex".into();
    profile.environment = None;
    let disabled = reopened
      .save_codex_profile(RpcSaveCodexProfileRequest {
        expected_revision: legacy.revision,
        profile: profile.clone(),
        web_search_policy: CodexWebSearchPolicy::Disabled,
      })
      .unwrap();
    assert_eq!(disabled.revision, legacy.revision + 1);
    assert_eq!(disabled.profiles[0].name, profile.name);
    let encoded = serde_json::to_value(&disabled.profiles[0]).unwrap();
    assert_eq!(encoded["codex_web_search_policy"], "disabled");
    assert!(!encoded.to_string().contains("fixture-private-value"));
    assert!(reopened.resolve_at_revision(&profile_id, legacy.revision).is_err());

    profile.name = "Renamed Codex".into();
    let edited = save(&reopened, profile.clone());
    let launch = reopened.resolve_at_revision(&profile_id, edited.revision).unwrap();
    assert_eq!(launch.profile.codex_web_search_policy, CodexWebSearchPolicy::Disabled);
    assert_eq!(launch.environment["FIXTURE_KEY"], "fixture-private-value");

    let clear = |expected_revision| RpcSetCodexWebSearchPolicyRequest {
      expected_revision,
      profile_id: profile_id.clone(),
      web_search_policy: CodexWebSearchPolicy::Inherit,
    };
    let before = std::fs::read(&path).unwrap();
    assert!(reopened.set_codex_web_search_policy(clear(disabled.revision)).is_err());
    let retype = RpcRuntimeProfileInput {
      provider: Provider::Pi,
      ..profile
    };
    let attach = RpcRuntimeProfileInput {
      profile_id: Some(profile_id.clone()),
      environment: Some(BTreeMap::new()),
      ..attached()
    };
    for incompatible in [retype, attach.clone()] {
      assert!(
        reopened
          .save(RpcSaveProfileRequest {
            expected_revision: edited.revision,
            profile: incompatible,
          })
          .unwrap_err()
          .contains("inherited Codex web search policy"),
      );
    }
    assert_eq!(std::fs::read(&path).unwrap(), before);

    let cleared = reopened.set_codex_web_search_policy(clear(edited.revision)).unwrap();
    assert_eq!(cleared.revision, edited.revision + 1);
    assert_eq!(cleared.profiles[0].name, "Renamed Codex");
    assert_eq!(
      reopened.resolve(&profile_id).unwrap().environment["FIXTURE_KEY"],
      "fixture-private-value"
    );
    assert!(
      !std::fs::read_to_string(&path)
        .unwrap()
        .contains("codex_web_search_policy")
    );
    assert_eq!(save(&reopened, attach).profiles[0].mode, RpcRuntimeMode::Attached);
  }

  #[test]
  fn codex_web_search_policy_rejects_attached_other_provider_and_invalid_saved_state() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("profiles.json");
    let store = RpcProfileStore::new(Some(path.clone())).unwrap();
    let other_provider = managed(directory.path());
    let attached_codex = attached();
    save(&store, other_provider.clone());
    let saved = save(&store, attached_codex.clone());
    for (mut input, observed) in [other_provider, attached_codex].into_iter().zip(&saved.profiles) {
      input.profile_id = Some(observed.profile_id.clone());
      assert!(
        store
          .save_codex_profile(RpcSaveCodexProfileRequest {
            expected_revision: saved.revision,
            profile: input,
            web_search_policy: CodexWebSearchPolicy::Inherit,
          })
          .is_err(),
      );
      assert!(
        store
          .set_codex_web_search_policy(RpcSetCodexWebSearchPolicyRequest {
            expected_revision: saved.revision,
            profile_id: observed.profile_id.clone(),
            web_search_policy: CodexWebSearchPolicy::Inherit,
          })
          .is_err(),
      );
    }
    assert_eq!(store.snapshot().unwrap(), saved);

    update_private_json(&path, MAX_BYTES, |current: Option<serde_json::Value>| {
      let mut current = current.unwrap();
      current["profiles"][1]["codex_web_search_policy"] = json!("disabled");
      Ok(current)
    })
    .unwrap();
    assert!(store.resolve(&saved.profiles[1].profile_id).is_err());
    assert!(store.snapshot().is_err());
  }

  #[test]
  fn codex_view_image_policy_fences_revisions_and_retains_other_settings() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("profiles.json");
    let store = RpcProfileStore::new(Some(path.clone())).unwrap();
    let mut input = managed(directory.path());
    input.provider = Provider::Codex;
    let environment = BTreeMap::from([
      ("APP_TOKEN".into(), "fixture-private-token".into()),
      ("LOCAL_OPTION".into(), "fixture-private-setting".into()),
    ]);
    input.environment = Some(environment.clone());
    let legacy = save(&store, input.clone());
    let observed = &legacy.profiles[0];
    let profile_id = &observed.profile_id;
    assert!(
      !std::fs::read_to_string(&path)
        .unwrap()
        .contains("codex_view_image_policy")
    );
    let public_wire = serde_json::to_value(observed).unwrap();
    assert!(public_wire.get("codex_view_image_policy").is_none());
    let decoded: RpcRuntimeProfile = serde_json::from_value(public_wire).unwrap();
    assert_eq!(decoded.codex_view_image_policy, CodexViewImagePolicy::Inherit);

    input.profile_id = Some(profile_id.clone());
    input.environment = None;
    let reopened = RpcProfileStore::new(Some(path.clone())).unwrap();
    assert_eq!(
      reopened.resolve(profile_id).unwrap().profile.codex_view_image_policy,
      CodexViewImagePolicy::Inherit
    );
    let set = |expected_revision, view_image_policy| RpcSetCodexViewImagePolicyRequest {
      expected_revision,
      profile_id: profile_id.clone(),
      view_image_policy,
    };
    let disabled = reopened
      .set_codex_view_image_policy(set(legacy.revision, CodexViewImagePolicy::Disabled))
      .unwrap();
    assert_eq!(disabled.revision, legacy.revision + 1);
    assert_eq!(
      serde_json::to_value(&disabled.profiles[0]).unwrap()["codex_view_image_policy"],
      "disabled"
    );
    let before = std::fs::read(&path).unwrap();
    assert!(
      reopened
        .set_codex_view_image_policy(set(legacy.revision, CodexViewImagePolicy::Inherit))
        .is_err()
    );
    assert!(reopened.resolve_at_revision(profile_id, legacy.revision).is_err());
    let attach = RpcRuntimeProfileInput {
      profile_id: input.profile_id.clone(),
      ..attached()
    };
    let retype = RpcRuntimeProfileInput {
      provider: Provider::Pi,
      ..input.clone()
    };
    for changed in [attach, retype] {
      assert!(
        reopened
          .save(RpcSaveProfileRequest {
            expected_revision: disabled.revision,
            profile: changed
          })
          .unwrap_err()
          .contains("inherited Codex view_image policy")
      );
    }
    assert_eq!(std::fs::read(&path).unwrap(), before);

    let web = reopened
      .set_codex_web_search_policy(RpcSetCodexWebSearchPolicyRequest {
        expected_revision: disabled.revision,
        profile_id: profile_id.clone(),
        web_search_policy: CodexWebSearchPolicy::Disabled,
      })
      .unwrap();
    let mcp = reopened
      .set_codex_mcp_servers(RpcSetCodexMcpServersRequest {
        expected_revision: web.revision,
        profile_id: profile_id.clone(),
        servers: codex_mcp_fixture(),
      })
      .unwrap();
    let subagents = codex_subagent_fixture();
    let configured = reopened
      .set_codex_subagents(RpcSetCodexSubagentsRequest {
        expected_revision: mcp.revision,
        profile_id: profile_id.clone(),
        subagents: subagents.clone(),
      })
      .unwrap();
    input.name = "Renamed managed Codex".into();
    let edited = reopened
      .save(RpcSaveProfileRequest {
        expected_revision: configured.revision,
        profile: input,
      })
      .unwrap();
    let launch = reopened.resolve_at_revision(profile_id, edited.revision).unwrap();
    assert_eq!(launch.profile.codex_view_image_policy, CodexViewImagePolicy::Disabled);
    assert_eq!(launch.profile.codex_web_search_policy, CodexWebSearchPolicy::Disabled);
    assert_eq!(launch.profile.codex_mcp_servers, mcp.profiles[0].codex_mcp_servers);
    assert_eq!(launch.codex_mcp_servers.len(), 2);
    assert_eq!(launch.codex_subagents, subagents);
    assert_eq!(launch.environment, environment);

    let cleared = reopened
      .set_codex_view_image_policy(set(edited.revision, CodexViewImagePolicy::Inherit))
      .unwrap();
    let mut unchanged = launch.profile;
    unchanged.codex_view_image_policy = CodexViewImagePolicy::Inherit;
    assert_eq!(cleared.profiles[0], unchanged);
    assert_eq!(cleared.revision, edited.revision + 1);
    assert!(
      !std::fs::read_to_string(&path)
        .unwrap()
        .contains("codex_view_image_policy")
    );
  }

  #[test]
  fn codex_view_image_policy_rejects_incompatible_profiles_and_invalid_saved_state() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("profiles.json");
    let store = RpcProfileStore::new(Some(path.clone())).unwrap();
    save(&store, managed(directory.path()));
    let saved = save(&store, attached());
    for observed in &saved.profiles {
      for view_image_policy in [CodexViewImagePolicy::Inherit, CodexViewImagePolicy::Disabled] {
        assert_eq!(
          store
            .set_codex_view_image_policy(RpcSetCodexViewImagePolicyRequest {
              expected_revision: saved.revision,
              profile_id: observed.profile_id.clone(),
              view_image_policy,
            })
            .unwrap_err(),
          MANAGED_CODEX_VIEW_IMAGE_POLICY
        );
      }
    }
    assert_eq!(store.snapshot().unwrap(), saved);

    update_private_json(&path, MAX_BYTES, |current: Option<serde_json::Value>| {
      let mut current = current.unwrap();
      current["profiles"][1]["codex_view_image_policy"] = json!("disabled");
      Ok(current)
    })
    .unwrap();
    assert!(store.resolve(&saved.profiles[1].profile_id).is_err());
    assert!(store.snapshot().is_err());
  }

  fn codex_mcp_fixture() -> Vec<CodexMcpServer> {
    vec![
      CodexMcpServer {
        name: "documents".into(),
        transport: CodexMcpTransport::StreamableHttp {
          url: "http://localhost/private-endpoint".into(),
          env_http_headers: [("Authorization".into(), "APP_TOKEN".into())].into(),
        },
      },
      CodexMcpServer {
        name: "local".into(),
        transport: CodexMcpTransport::Stdio {
          command: "fixture-tools".into(),
          args: vec!["--fixture".into()],
          env_vars: vec!["LOCAL_OPTION".into()],
        },
      },
    ]
  }

  #[test]
  fn codex_mcp_servers_compare_the_exact_declarations_and_retain_only_unchanged_native_names() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("profiles.json");
    let store = RpcProfileStore::new(Some(path.clone())).unwrap();
    let mut input = managed(directory.path());
    input.provider = Provider::Codex;
    input.environment = Some(
      [
        ("APP_TOKEN".into(), "Bearer fixture-secret".into()),
        ("LOCAL_OPTION".into(), "a".into()),
      ]
      .into(),
    );
    let legacy = save(&store, input);
    let profile_id = &legacy.profiles[0].profile_id;
    assert!(
      serde_json::to_value(&legacy.profiles[0])
        .unwrap()
        .get("codex_mcp_servers")
        .is_none()
    );
    assert!(!std::fs::read_to_string(&path).unwrap().contains("codex_mcp_servers"));
    let set = |expected_revision, servers| RpcSetCodexMcpServersRequest {
      expected_revision,
      profile_id: profile_id.clone(),
      servers,
    };
    let compare = |servers| RpcCompareCodexMcpServersRequest {
      profile_id: profile_id.clone(),
      servers,
    };

    let mut desired = codex_mcp_fixture();
    let saved = store
      .set_codex_mcp_servers(set(legacy.revision, desired.clone()))
      .unwrap();
    assert_eq!(saved.revision, legacy.revision + 1);
    let details = &saved.profiles[0].codex_mcp_servers;
    assert_eq!(
      details.iter().map(|entry| entry.name.as_str()).collect::<Vec<_>>(),
      ["documents", "local"]
    );
    assert_ne!(details[0].native_name, details[1].native_name);
    let public = serde_json::to_value(&saved.profiles[0]).unwrap();
    assert_eq!(
      public["codex_mcp_servers"][0],
      json!({"name":"documents", "native_name":details[0].native_name})
    );
    assert!(!public.to_string().contains("private-endpoint"));
    assert!(!public.to_string().contains("Authorization"));
    assert!(!public.to_string().contains("fixture-secret"));

    let reopened = RpcProfileStore::new(Some(path.clone())).unwrap();
    let resolved = reopened.resolve_at_revision(profile_id, saved.revision).unwrap();
    assert_eq!(resolved.profile, saved.profiles[0]);
    assert_eq!(
      resolved.codex_mcp_servers,
      BTreeMap::from([
        (
          details[0].native_name.clone(),
          json!({"url":"http://localhost/private-endpoint", "env_http_headers":{"Authorization":"APP_TOKEN"}})
        ),
        (
          details[1].native_name.clone(),
          json!({"command":"fixture-tools", "args":["--fixture"], "env_vars":["LOCAL_OPTION"]})
        ),
      ])
    );
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(
      reopened.compare_codex_mcp_servers(compare(desired.clone())).unwrap(),
      CodexMcpConfigurationMatch {
        profile_id: profile_id.clone(),
        revision: saved.revision,
        matches_current: true,
      }
    );
    desired.reverse();
    assert!(
      !reopened
        .compare_codex_mcp_servers(compare(desired.clone()))
        .unwrap()
        .matches_current
    );
    assert!(
      reopened
        .set_codex_mcp_servers(set(legacy.revision, desired.clone()))
        .is_err()
    );
    assert_eq!(std::fs::read(&path).unwrap(), bytes);

    let reversed = reopened
      .set_codex_mcp_servers(set(saved.revision, desired.clone()))
      .unwrap();
    assert_eq!(
      reversed.profiles[0].codex_mcp_servers,
      [details[1].clone(), details[0].clone()]
    );
    let CodexMcpTransport::StreamableHttp { url, .. } = &mut desired[1].transport else {
      panic!("expected HTTP MCP configuration");
    };
    *url = "http://localhost/updated-endpoint".into();
    let edited = reopened.set_codex_mcp_servers(set(reversed.revision, desired)).unwrap();
    assert_eq!(edited.profiles[0].codex_mcp_servers[0], details[1]);
    assert_ne!(
      edited.profiles[0].codex_mcp_servers[1].native_name,
      details[0].native_name
    );
  }

  #[test]
  fn codex_mcp_servers_reject_missing_credentials_and_fence_environment_and_provider_edits() {
    let directory = tempfile::tempdir().unwrap();
    let store = RpcProfileStore::new(None).unwrap();
    let mut input = managed(directory.path());
    input.provider = Provider::Codex;
    input.environment = Some(
      [
        ("APP_TOKEN".into(), "Bearer first".into()),
        ("LOCAL_OPTION".into(), "one".into()),
      ]
      .into(),
    );
    let legacy = save(&store, input.clone());
    let profile_id = legacy.profiles[0].profile_id.clone();
    let set = |expected_revision, servers| RpcSetCodexMcpServersRequest {
      expected_revision,
      profile_id: profile_id.clone(),
      servers,
    };
    let mut missing = codex_mcp_fixture();
    let CodexMcpTransport::StreamableHttp { env_http_headers, .. } = &mut missing[0].transport else {
      panic!("expected HTTP MCP configuration");
    };
    env_http_headers.insert("Authorization".into(), "UNSAVED_KEY".into());
    assert!(store.set_codex_mcp_servers(set(legacy.revision, missing)).is_err());
    assert_eq!(store.snapshot().unwrap(), legacy);
    let saved = store
      .set_codex_mcp_servers(set(legacy.revision, codex_mcp_fixture()))
      .unwrap();
    let names = &saved.profiles[0].codex_mcp_servers;

    input.profile_id = Some(profile_id.clone());
    input.name = "Renamed Codex".into();
    input.environment = None;
    let renamed = save(&store, input.clone());
    assert_eq!(renamed.profiles[0].codex_mcp_servers, *names);
    for environment in [
      BTreeMap::from([("LOCAL_OPTION".into(), "one".into())]),
      BTreeMap::from([
        ("APP_TOKEN".into(), "Bearer broken\r\nvalue".into()),
        ("LOCAL_OPTION".into(), "one".into()),
      ]),
    ] {
      let mut edited = input.clone();
      edited.environment = Some(environment);
      assert!(
        store
          .save(RpcSaveProfileRequest {
            expected_revision: renamed.revision,
            profile: edited
          })
          .is_err()
      );
    }
    let mut other_provider = input.clone();
    other_provider.provider = Provider::Pi;
    assert!(
      store
        .save(RpcSaveProfileRequest {
          expected_revision: renamed.revision,
          profile: other_provider.clone()
        })
        .is_err()
    );
    assert_eq!(store.snapshot().unwrap(), renamed);

    input.environment = Some(
      [
        ("APP_TOKEN".into(), "Bearer second".into()),
        ("LOCAL_OPTION".into(), "one".into()),
      ]
      .into(),
    );
    let updated = save(&store, input);
    assert_ne!(
      updated.profiles[0].codex_mcp_servers[0].native_name,
      names[0].native_name
    );
    assert_eq!(updated.profiles[0].codex_mcp_servers[1], names[1]);
    let cleared = store.set_codex_mcp_servers(set(updated.revision, Vec::new())).unwrap();
    assert!(cleared.profiles[0].codex_mcp_servers.is_empty());
    assert_eq!(
      store.resolve(&profile_id).unwrap().environment["APP_TOKEN"],
      "Bearer second"
    );
    assert_eq!(save(&store, other_provider).profiles[0].provider, Provider::Pi);
  }

  #[test]
  fn codex_mcp_store_rejects_incompatible_profiles_and_invalid_or_duplicate_native_names() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("profiles.json");
    let store = RpcProfileStore::new(Some(path.clone())).unwrap();
    save(&store, attached());
    let unsupported = save(&store, managed(directory.path()));
    for profile in &unsupported.profiles {
      let profile_id = profile.profile_id.clone();
      assert!(
        store
          .set_codex_mcp_servers(RpcSetCodexMcpServersRequest {
            expected_revision: unsupported.revision,
            profile_id: profile_id.clone(),
            servers: Vec::new(),
          })
          .is_err()
      );
      assert!(
        store
          .compare_codex_mcp_servers(RpcCompareCodexMcpServersRequest {
            profile_id,
            servers: Vec::new(),
          })
          .is_err()
      );
    }
    assert_eq!(store.snapshot().unwrap(), unsupported);

    let mut input = managed(directory.path());
    input.provider = Provider::Codex;
    input.environment = Some(
      [
        ("APP_TOKEN".into(), "Bearer fixture-value".into()),
        ("LOCAL_OPTION".into(), "one".into()),
      ]
      .into(),
    );
    let added = save(&store, input);
    let profile_id = added.profiles[2].profile_id.clone();
    let saved = store
      .set_codex_mcp_servers(RpcSetCodexMcpServersRequest {
        expected_revision: added.revision,
        profile_id: profile_id.clone(),
        servers: codex_mcp_fixture(),
      })
      .unwrap();
    let duplicate = &saved.profiles[2].codex_mcp_servers[0].native_name;
    for tampered in ["tokn_00000000000000000000000000000000", duplicate] {
      update_private_json(&path, MAX_BYTES, |current: Option<Value>| {
        let mut current = current.unwrap();
        current["profiles"][2]["codex_mcp_servers"][1]["native_name"] = json!(tampered);
        Ok(current)
      })
      .unwrap();
      assert!(store.snapshot().is_err());
      assert!(store.resolve(&profile_id).is_err());
    }
  }

  fn codex_subagent_fixture() -> Vec<CodexSubagent> {
    vec![
      CodexSubagent {
        name: "reviewer".into(),
        description: "Private role description fixture".into(),
        developer_instructions: "Private role instruction fixture".into(),
      },
      CodexSubagent {
        name: "explorer".into(),
        description: "Override the native explorer".into(),
        developer_instructions: "Use the app's exploration instructions".into(),
      },
    ]
  }

  #[test]
  fn codex_subagent_profiles_keep_definitions_private_and_compare_exact_saved_revisions() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("profiles.json");
    let store = RpcProfileStore::new(Some(path.clone())).unwrap();
    let mut input = managed(directory.path());
    input.provider = Provider::Codex;
    input.environment = Some([("APP_TOKEN".into(), "private-environment-fixture".into())].into());
    let legacy = save(&store, input.clone());
    let profile_id = legacy.profiles[0].profile_id.clone();
    assert!(!std::fs::read_to_string(&path).unwrap().contains("codex_subagents"));
    let legacy_public = serde_json::to_value(&legacy.profiles[0]).unwrap();
    assert!(legacy_public.get("codex_subagent_names").is_none());
    let decoded: RpcRuntimeProfile = serde_json::from_value(legacy_public).unwrap();
    assert!(decoded.codex_subagent_names.is_empty());

    let set = |expected_revision, subagents| RpcSetCodexSubagentsRequest {
      expected_revision,
      profile_id: profile_id.clone(),
      subagents,
    };
    let compare = |subagents| RpcCompareCodexSubagentsRequest {
      profile_id: profile_id.clone(),
      subagents,
    };
    let reopened = RpcProfileStore::new(Some(path.clone())).unwrap();
    let definitions = codex_subagent_fixture();
    assert!(reopened.resolve(&profile_id).unwrap().codex_subagents.is_empty());
    assert!(
      !reopened
        .compare_codex_subagents(compare(definitions.clone()))
        .unwrap()
        .matches_current
    );
    assert!(
      reopened
        .compare_codex_subagents(compare(Vec::new()))
        .unwrap()
        .matches_current
    );

    let configured = store
      .set_codex_subagents(set(legacy.revision, definitions.clone()))
      .unwrap();
    let public = serde_json::to_value(&configured).unwrap();
    assert_eq!(
      public["profiles"][0]["codex_subagent_names"],
      json!(["reviewer", "explorer"])
    );
    assert!(public["profiles"][0].get("codex_subagents").is_none());
    let public = public.to_string();
    assert!(!public.contains(&definitions[0].description));
    assert!(!public.contains(&definitions[0].developer_instructions));
    assert!(!public.contains("private-environment-fixture"));
    let persisted = std::fs::read(&path).unwrap();
    assert_eq!(reopened.resolve(&profile_id).unwrap().codex_subagents, definitions);
    assert_eq!(
      reopened.compare_codex_subagents(compare(definitions.clone())).unwrap(),
      CodexSubagentConfigurationMatch {
        profile_id: profile_id.clone(),
        revision: configured.revision,
        matches_current: true,
      },
    );
    let mut changed = definitions.clone();
    changed[0].developer_instructions.push_str(". Different instructions.");
    assert!(
      !reopened
        .compare_codex_subagents(compare(changed))
        .unwrap()
        .matches_current
    );
    let mut reordered = definitions.clone();
    reordered.reverse();
    assert!(
      !reopened
        .compare_codex_subagents(compare(reordered))
        .unwrap()
        .matches_current
    );
    assert!(reopened.set_codex_subagents(set(legacy.revision, Vec::new())).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), persisted);

    input.profile_id = Some(profile_id.clone());
    input.name = "Renamed Codex".into();
    input.environment = None;
    let edited = save(&reopened, input.clone());
    let resolved = reopened.resolve_at_revision(&profile_id, edited.revision).unwrap();
    assert_eq!(resolved.codex_subagents, definitions);
    assert_eq!(resolved.environment["APP_TOKEN"], "private-environment-fixture");
    let mut other_provider = input.clone();
    other_provider.provider = Provider::Pi;
    let mut other_mode = attached();
    other_mode.profile_id = Some(profile_id.clone());
    for replacement in [other_provider.clone(), other_mode] {
      let result = reopened.save(RpcSaveProfileRequest {
        expected_revision: edited.revision,
        profile: replacement,
      });
      assert!(result.unwrap_err().contains("Clear the saved Codex subagents"));
    }

    let cleared = reopened.set_codex_subagents(set(edited.revision, Vec::new())).unwrap();
    assert!(cleared.profiles[0].codex_subagent_names.is_empty());
    assert!(!std::fs::read_to_string(&path).unwrap().contains("codex_subagents"));
    assert!(
      !reopened
        .compare_codex_subagents(compare(definitions))
        .unwrap()
        .matches_current
    );
    assert!(
      reopened
        .compare_codex_subagents(compare(Vec::new()))
        .unwrap()
        .matches_current
    );
    assert_eq!(save(&reopened, other_provider).profiles[0].provider, Provider::Pi);
  }

  #[test]
  fn codex_subagent_profiles_reject_incompatible_profiles_and_invalid_definitions() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("profiles.json");
    let store = RpcProfileStore::new(Some(path.clone())).unwrap();
    save(&store, attached());
    let incompatible = save(&store, managed(directory.path()));
    for profile in &incompatible.profiles {
      let profile_id = profile.profile_id.clone();
      let result = store.set_codex_subagents(RpcSetCodexSubagentsRequest {
        expected_revision: incompatible.revision,
        profile_id: profile_id.clone(),
        subagents: Vec::new(),
      });
      assert_eq!(result.unwrap_err(), MANAGED_CODEX_SUBAGENTS);
      let result = store.compare_codex_subagents(RpcCompareCodexSubagentsRequest {
        profile_id,
        subagents: Vec::new(),
      });
      assert_eq!(result.unwrap_err(), MANAGED_CODEX_SUBAGENTS);
    }
    assert_eq!(store.snapshot().unwrap(), incompatible);

    let mut input = managed(directory.path());
    input.provider = Provider::Codex;
    let configured = save(&store, input);
    let profile_id = configured.profiles[2].profile_id.clone();
    let mut duplicate = codex_subagent_fixture();
    duplicate[1].name = duplicate[0].name.clone();
    assert!(
      store
        .set_codex_subagents(RpcSetCodexSubagentsRequest {
          expected_revision: configured.revision,
          profile_id: profile_id.clone(),
          subagents: duplicate.clone(),
        })
        .is_err()
    );
    assert_eq!(store.snapshot().unwrap(), configured);
    update_private_json(&path, MAX_BYTES, |current: Option<Value>| {
      let mut current = current.unwrap();
      current["profiles"][2]["codex_subagents"] = json!(duplicate);
      Ok(current)
    })
    .unwrap();
    assert!(store.snapshot().is_err());
    assert!(store.resolve(&profile_id).is_err());
  }

  fn opencode_extension(name: &str) -> OpenCodeExtensions {
    use tokn_interaction_core::{McpServer, McpTransport};

    OpenCodeExtensions {
      mcp_servers: vec![McpServer {
        name: name.into(),
        transport: McpTransport::Http {
          url: "https://mcp.example/overlay".into(),
          headers: BTreeMap::from([("Authorization".into(), "Bearer private-overlay-token".into())]),
        },
      }],
      ..Default::default()
    }
  }

  #[test]
  fn opencode_overlay_replaces_and_clears_without_rewriting_the_saved_environment() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("profiles.json");
    let store = RpcProfileStore::new(Some(file.clone())).unwrap();
    let mut input = managed(directory.path());
    input.provider = Provider::OpenCode;
    let base = r#"{
      "provider": {"example": {"options": {"apiKey": "private-inline-key"}}},
      "mcp": {"base": {"type": "remote", "url": "https://mcp.example/base", "enabled": true}}
    }"#;
    input.environment = Some(BTreeMap::from([
      (CONFIG_CONTENT.into(), base.into()),
      ("EXAMPLE_TOKEN".into(), "private-environment-value".into()),
    ]));
    let initial = save(&store, input.clone());
    assert!(!std::fs::read_to_string(&file).unwrap().contains("opencode_extensions"));

    let id = initial.profiles[0].profile_id.clone();
    let mut request = RpcSetOpenCodeExtensionsRequest {
      expected_revision: initial.revision,
      profile_id: id.clone(),
      extensions: opencode_extension("first"),
    };
    let first = store.set_opencode_extensions(request.clone()).unwrap();
    assert_eq!(first.revision, initial.revision + 1);
    assert_eq!(first.profiles, initial.profiles);
    let snapshot = serde_json::to_string(&first).unwrap();
    for secret in [
      "private-overlay-token",
      "private-inline-key",
      "private-environment-value",
    ] {
      assert!(!snapshot.contains(secret));
    }

    request.extensions = opencode_extension("second");
    let saved_before_stale_write = std::fs::read(&file).unwrap();
    assert!(store.set_opencode_extensions(request.clone()).is_err());
    assert_eq!(store.snapshot().unwrap(), first);
    assert_eq!(std::fs::read(&file).unwrap(), saved_before_stale_write);
    request.expected_revision = first.revision;
    let second = store.set_opencode_extensions(request).unwrap();
    let reopened = RpcProfileStore::new(Some(file)).unwrap();
    assert!(reopened.resolve_at_revision(&id, first.revision).is_err());
    let resolved = reopened.resolve_at_revision(&id, second.revision).unwrap();
    let config: serde_json::Value = serde_json::from_str(&resolved.environment[CONFIG_CONTENT]).unwrap();
    assert_eq!(resolved.environment["EXAMPLE_TOKEN"], "private-environment-value");
    assert_eq!(config["provider"]["example"]["options"]["apiKey"], "private-inline-key");
    assert_eq!(config["mcp"]["base"]["url"], "https://mcp.example/base");
    assert!(config["mcp"]["servers"].get("first").is_none());
    assert_eq!(
      config["mcp"]["servers"]["second"]["headers"]["Authorization"],
      "Bearer private-overlay-token"
    );

    input.profile_id = Some(id.clone());
    input.name = "Renamed OpenCode".into();
    input.environment = None;
    let renamed = save(&reopened, input.clone());
    assert_eq!(renamed.profiles[0].name, "Renamed OpenCode");
    assert_eq!(reopened.resolve(&id).unwrap().environment, resolved.environment);

    input.provider = Provider::Codex;
    let retype = RpcSaveProfileRequest {
      expected_revision: renamed.revision,
      profile: input,
    };
    assert!(
      reopened
        .save(retype.clone())
        .unwrap_err()
        .contains("Clear the saved OpenCode extensions")
    );
    assert_eq!(reopened.snapshot().unwrap(), renamed);
    let cleared = reopened
      .set_opencode_extensions(RpcSetOpenCodeExtensionsRequest {
        expected_revision: renamed.revision,
        profile_id: id.clone(),
        extensions: OpenCodeExtensions::default(),
      })
      .unwrap();
    let resolved = reopened.resolve(&id).unwrap();
    assert_eq!(resolved.environment[CONFIG_CONTENT], base);
    assert_eq!(resolved.environment["EXAMPLE_TOKEN"], "private-environment-value");
    let retyped = reopened
      .save(RpcSaveProfileRequest {
        expected_revision: cleared.revision,
        ..retype
      })
      .unwrap();
    assert_eq!(retyped.profiles[0].provider, Provider::Codex);
    assert!(
      reopened
        .set_opencode_extensions(RpcSetOpenCodeExtensionsRequest {
          expected_revision: retyped.revision,
          profile_id: id,
          extensions: opencode_extension("second"),
        })
        .is_err()
    );
    assert_eq!(reopened.snapshot().unwrap(), retyped);
  }

  #[test]
  fn opencode_comparison_reads_exact_saved_state_without_rewriting_the_store() {
    use crate::opencode_extensions::{OpenCodePermissionEffect, OpenCodeToolPolicy};
    use tokn_interaction_core::McpTransport;

    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("profiles.json");
    let store = RpcProfileStore::new(Some(file.clone())).unwrap();
    let mut input = managed(directory.path());
    input.provider = Provider::OpenCode;
    let base = r#"{"provider":{"example":{"options":{"apiKey":"private-inline-key"}}}}"#;
    input.environment = Some(BTreeMap::from([
      (CONFIG_CONTENT.into(), base.into()),
      ("EXAMPLE_TOKEN".into(), "private-environment-value".into()),
    ]));
    let initial = save(&store, input);
    let id = initial.profiles[0].profile_id.clone();
    let mut desired = opencode_extension("example");
    desired.tool_policy = OpenCodeToolPolicy {
      deny_native_web_search: true,
      ..OpenCodeToolPolicy::default()
    }
    .with_mcp_permission("example", "fetch_document", OpenCodePermissionEffect::Ask);
    let empty = OpenCodeExtensions::default();
    let compare = |extensions: &OpenCodeExtensions| {
      let before = std::fs::read(&file).unwrap();
      let result = store
        .compare_opencode_extensions(RpcCompareOpenCodeExtensionsRequest {
          profile_id: id.clone(),
          extensions: extensions.clone(),
        })
        .unwrap();
      assert_eq!(std::fs::read(&file).unwrap(), before);
      assert_eq!(result.profile_id, id);
      result
    };
    assert!(compare(&empty).matches_current);
    assert!(!compare(&desired).matches_current);

    let invalid = OpenCodeExtensions {
      tool_policy: OpenCodeToolPolicy::default().with_mcp_permission("example", "*", OpenCodePermissionEffect::Allow),
      ..desired.clone()
    };
    let before = std::fs::read(&file).unwrap();
    assert!(
      store
        .set_opencode_extensions(RpcSetOpenCodeExtensionsRequest {
          expected_revision: initial.revision,
          profile_id: id.clone(),
          extensions: invalid.clone(),
        })
        .is_err()
    );
    assert!(
      store
        .compare_opencode_extensions(RpcCompareOpenCodeExtensionsRequest {
          profile_id: id.clone(),
          extensions: invalid,
        })
        .is_err()
    );
    assert_eq!(std::fs::read(&file).unwrap(), before);

    let write = RpcSetOpenCodeExtensionsRequest {
      expected_revision: initial.revision,
      profile_id: id.clone(),
      extensions: desired.clone(),
    };
    // Recover the intended state without using the successful write response.
    store.set_opencode_extensions(write.clone()).unwrap();
    let confirmed = compare(&desired);
    assert_eq!(
      serde_json::to_value(&confirmed).unwrap(),
      json!({"profile_id": id, "revision": initial.revision + 1, "matches_current": true})
    );
    assert!(!compare(&empty).matches_current);
    assert!(!compare(&opencode_extension("example")).matches_current);
    let mut other_policy = desired.clone();
    other_policy.tool_policy =
      other_policy
        .tool_policy
        .with_mcp_permission("example", "fetch_document", OpenCodePermissionEffect::Allow);
    assert!(!compare(&other_policy).matches_current);
    assert!(store.set_opencode_extensions(write).is_err());

    let writer = RpcProfileStore::new(Some(file.clone())).unwrap();
    let unrelated = save(&writer, attached());
    assert_eq!(compare(&desired).revision, unrelated.revision);
    assert!(compare(&desired).matches_current);

    let mut replacement = desired.clone();
    let McpTransport::Http { headers, .. } = &mut replacement.mcp_servers[0].transport else {
      panic!("Expected an HTTP extension");
    };
    headers.insert("Authorization".into(), "Bearer changed-private-token".into());
    let replaced = writer
      .set_opencode_extensions(RpcSetOpenCodeExtensionsRequest {
        expected_revision: unrelated.revision,
        profile_id: id.clone(),
        extensions: replacement.clone(),
      })
      .unwrap();
    assert_eq!(
      compare(&desired),
      RpcOpenCodeExtensionsMatch {
        profile_id: id.clone(),
        revision: replaced.revision,
        matches_current: false,
      }
    );
    assert!(compare(&replacement).matches_current);

    let cleared = writer
      .set_opencode_extensions(RpcSetOpenCodeExtensionsRequest {
        expected_revision: replaced.revision,
        profile_id: id.clone(),
        extensions: empty.clone(),
      })
      .unwrap();
    let current = compare(&empty);
    assert!(current.matches_current);
    assert_eq!(current.revision, cleared.revision);
    assert!(!compare(&replacement).matches_current);
    let environment = store.resolve(&id).unwrap().environment;
    assert_eq!(environment[CONFIG_CONTENT], base);
    assert_eq!(environment["EXAMPLE_TOKEN"], "private-environment-value");
  }

  #[test]
  fn opencode_comparison_requires_an_existing_managed_opencode_profile() {
    let directory = tempfile::tempdir().unwrap();
    let store = RpcProfileStore::new(None).unwrap();
    let other = save(&store, managed(directory.path()));
    let attached = save(
      &store,
      RpcRuntimeProfileInput {
        provider: Provider::OpenCode,
        name: "Attached OpenCode".into(),
        endpoint: Some("https://opencode.example/".into()),
        working_directory: Some(directory.path().to_string_lossy().into_owned()),
        credentials: None,
        ..attached()
      },
    );

    for profile_id in [
      uuid::Uuid::new_v4().to_string(),
      other.profiles[0].profile_id.clone(),
      attached.profiles[1].profile_id.clone(),
    ] {
      assert!(
        store
          .compare_opencode_extensions(RpcCompareOpenCodeExtensionsRequest {
            profile_id,
            extensions: OpenCodeExtensions::default(),
          })
          .is_err()
      );
    }
    assert_eq!(store.snapshot().unwrap(), attached);
  }

  #[test]
  fn opencode_overlay_rejects_invalid_base_or_oversized_environment_atomically() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("profiles.json");
    let store = RpcProfileStore::new(Some(file.clone())).unwrap();
    for environment in [
      BTreeMap::from([(CONFIG_CONTENT.into(), "{private-invalid-base".into())]),
      (0..64)
        .map(|index| (format!("EXAMPLE_{index}"), "value".into()))
        .collect(),
    ] {
      let mut input = managed(directory.path());
      input.provider = Provider::OpenCode;
      input.environment = Some(environment);
      let saved = save(&store, input);
      let id = &saved.profiles.last().unwrap().profile_id;
      let before = std::fs::read(&file).unwrap();
      let result = store
        .set_opencode_extensions(RpcSetOpenCodeExtensionsRequest {
          expected_revision: saved.revision,
          profile_id: id.clone(),
          extensions: opencode_extension("second"),
        })
        .unwrap_err();
      assert!(!result.contains("private-invalid-base"));
      assert_eq!(store.snapshot().unwrap(), saved);
      assert_eq!(std::fs::read(&file).unwrap(), before);
    }
  }

  #[test]
  fn inspection_and_validation_do_not_create_storage_or_launch_processes() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("viewer/rpc-profiles.json");
    let store = RpcProfileStore::new(Some(path.clone())).unwrap();
    assert_eq!(store.snapshot().unwrap().revision, 0);
    assert!(store.snapshot().unwrap().profiles.is_empty());
    let checked = store.validate(managed(directory.path())).unwrap();
    assert!(checked.valid, "{:?}", checked.issues);
    assert_eq!(checked.executable_exists, Some(true));
    assert_eq!(checked.working_directory_exists, Some(true));
    assert!(!path.parent().unwrap().exists());
  }

  #[test]
  fn public_snapshots_and_validation_never_return_environment_or_credentials() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("profiles.json");
    let store = RpcProfileStore::new(Some(path.clone())).unwrap();
    let mut local = managed(directory.path());
    local.environment = Some(BTreeMap::from([("API_KEY".into(), "private-env-value".into())]));
    let first = save(&store, local);
    let local_id = first.profiles[0].profile_id.clone();
    let saved = save(&store, attached());
    let public = serde_json::to_string(&saved).unwrap();
    assert!(public.contains("API_KEY"));
    assert!(public.contains("bearer"));
    assert!(!public.contains("private-env-value"));
    assert!(!public.contains("do-not-disclose-this-bearer"));
    assert!(!format!("{saved:?}").contains("private-env-value"));
    assert_eq!(
      store.resolve(&local_id).unwrap().environment["API_KEY"],
      "private-env-value"
    );
    let disk = std::fs::read_to_string(path).unwrap();
    assert!(disk.contains("private-env-value"));
    assert!(disk.contains("do-not-disclose-this-bearer"));
    #[cfg(unix)]
    {
      use std::os::unix::fs::PermissionsExt;
      assert_eq!(
        std::fs::metadata(store.path.as_ref().unwrap())
          .unwrap()
          .permissions()
          .mode()
          & 0o777,
        0o600
      );
    }
  }

  #[test]
  fn retained_secrets_are_resolved_host_side_and_can_be_explicitly_cleared() {
    let directory = tempfile::tempdir().unwrap();
    let store = RpcProfileStore::new(None).unwrap();
    let mut local = managed(directory.path());
    local.environment = Some(BTreeMap::from([("TOKEN".into(), "private".into())]));
    let saved = save(&store, local.clone());
    local.profile_id = Some(saved.profiles[0].profile_id.clone());
    local.environment = None;
    local.name = "Renamed".into();
    assert!(store.validate(local.clone()).unwrap().valid);
    assert_eq!(save(&store, local.clone()).profiles[0].environment_keys, vec!["TOKEN"]);
    local.environment = Some(BTreeMap::new());
    assert!(save(&store, local).profiles[0].environment_keys.is_empty());

    let mut remote = attached();
    let saved = save(&store, remote.clone());
    let id = saved.profiles.last().unwrap().profile_id.clone();
    remote.profile_id = Some(id.clone());
    remote.credentials = None;
    assert_eq!(
      save(&store, remote.clone())
        .profiles
        .last()
        .unwrap()
        .credential_kind
        .as_deref(),
      Some("bearer")
    );
    assert!(matches!(
      store.resolve(&id).unwrap().credentials,
      RpcCredentials::Bearer { .. }
    ));
    remote.credentials = Some(RpcCredentials::None);
    assert_eq!(save(&store, remote).profiles.last().unwrap().credential_kind, None);
  }

  #[test]
  fn revisions_detect_independent_writers_and_defaults_are_atomic_per_provider() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("profiles.json");
    let first = RpcProfileStore::new(Some(path.clone())).unwrap();
    let second = RpcProfileStore::new(Some(path)).unwrap();
    save(&first, managed(directory.path()));
    assert_eq!(second.snapshot().unwrap().revision, 1);
    assert!(
      second
        .save(RpcSaveProfileRequest {
          expected_revision: 0,
          profile: attached()
        })
        .is_err()
    );
    let mut another = managed(directory.path());
    another.name = "Second Pi".into();
    let saved = save(&second, another);
    assert!(!saved.profiles[0].is_default);
    assert!(saved.profiles[1].is_default);
    let saved = save(&first, attached());
    assert!(saved.profiles[1].is_default);
    assert!(saved.profiles[2].is_default);
    assert_eq!(first.snapshot().unwrap(), second.snapshot().unwrap());
    assert!(first.resolve_at_revision(&saved.profiles[0].profile_id, 1).is_err());
    assert_eq!(
      first
        .resolve_at_revision(&saved.profiles[0].profile_id, 3)
        .unwrap()
        .revision,
      3
    );
  }

  #[test]
  fn deletion_uses_revision_and_never_reassigns_a_default_implicitly() {
    let directory = tempfile::tempdir().unwrap();
    let store = RpcProfileStore::new(None).unwrap();
    let saved = save(&store, managed(directory.path()));
    let id = saved.profiles[0].profile_id.clone();
    assert!(
      store
        .remove(RpcRemoveProfileRequest {
          expected_revision: 0,
          profile_id: id.clone()
        })
        .is_err()
    );
    let removed = store
      .remove(RpcRemoveProfileRequest {
        expected_revision: 1,
        profile_id: id.clone(),
      })
      .unwrap();
    assert_eq!(removed.revision, 2);
    assert!(removed.profiles.is_empty());
    assert!(store.resolve(&id).is_err());
    assert!(
      store
        .remove(RpcRemoveProfileRequest {
          expected_revision: 2,
          profile_id: id
        })
        .is_err()
    );
    assert_eq!(store.snapshot().unwrap().revision, 2);
  }

  #[test]
  fn malformed_or_semantically_invalid_storage_is_not_replaced() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("profiles.json");
    let store = RpcProfileStore::new(Some(path.clone())).unwrap();
    save(&store, attached());
    let original = std::fs::read_to_string(&path).unwrap();
    let mut duplicate_defaults: serde_json::Value = serde_json::from_str(&original).unwrap();
    let mut duplicate = duplicate_defaults["profiles"][0].clone();
    duplicate["profile_id"] = json!(uuid::Uuid::new_v4().to_string());
    duplicate_defaults["profiles"].as_array_mut().unwrap().push(duplicate);
    for invalid in [
      "broken".to_owned(),
      original.replace("\"version\": 1", "\"version\": 999"),
      original.replace("wss://codex.example/rpc", "file:///private-secret"),
      serde_json::to_string(&duplicate_defaults).unwrap(),
    ] {
      std::fs::write(&path, &invalid).unwrap();
      assert!(RpcProfileStore::new(Some(path.clone())).is_err());
      let error = store
        .save(RpcSaveProfileRequest {
          expected_revision: 1,
          profile: attached(),
        })
        .unwrap_err();
      assert!(!error.contains("private-secret"));
      assert_eq!(std::fs::read_to_string(&path).unwrap(), invalid);
    }
  }

  #[test]
  fn configured_store_recovers_after_operator_repairs_invalid_file() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("profiles.json");
    let valid = RpcProfileStore::new(Some(path.clone())).unwrap();
    save(&valid, attached());
    let original = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, "broken").unwrap();
    let store = RpcProfileStore::configured(Some(path.clone()));
    assert!(store.snapshot().is_err());
    assert!(store.validate(attached()).is_err());
    std::fs::write(&path, original).unwrap();
    assert_eq!(store.snapshot().unwrap().profiles.len(), 1);
    assert!(store.validate(attached()).unwrap().valid);
  }

  #[test]
  fn host_path_validation_does_not_make_saved_config_unreadable_when_binary_disappears() {
    let directory = tempfile::tempdir().unwrap();
    let store = RpcProfileStore::new(None).unwrap();
    let mut input = managed(directory.path());
    input.executable = Some(directory.path().join("not-installed").to_string_lossy().into_owned());
    input.working_directory = Some(directory.path().join("missing-folder").to_string_lossy().into_owned());
    let result = store.validate(input.clone()).unwrap();
    assert!(!result.valid);
    assert_eq!(result.executable_exists, Some(false));
    assert_eq!(result.working_directory_exists, Some(false));
    let saved = save(&store, input);
    assert_eq!(saved.profiles.len(), 1);
    assert!(
      store
        .resolve(&saved.profiles[0].profile_id)
        .unwrap()
        .validate_launch_ready()
        .is_err()
    );
    assert_eq!(store.snapshot().unwrap().profiles.len(), 1);
  }

  #[test]
  fn launch_preflight_checks_managed_files_and_does_not_probe_attached_endpoints() {
    let directory = tempfile::tempdir().unwrap();
    let store = RpcProfileStore::new(None).unwrap();
    let local = save(&store, managed(directory.path()));
    assert!(
      store
        .resolve(&local.profiles[0].profile_id)
        .unwrap()
        .validate_launch_ready()
        .is_ok()
    );
    let remote = save(&store, attached());
    assert!(
      store
        .resolve(&remote.profiles[1].profile_id)
        .unwrap()
        .validate_launch_ready()
        .is_ok()
    );
  }

  #[test]
  fn endpoint_validation_rejects_secret_bearing_urls_without_echoing_values() {
    let store = RpcProfileStore::new(None).unwrap();
    for endpoint in [
      "https://codex.example",
      "wss://@codex.example",
      "wss://user:secret-value@codex.example",
      "wss://codex.example/?token=secret-value",
      "wss://codex.example/#secret-value",
      "wss://codex.example/\n",
    ] {
      let mut input = attached();
      input.endpoint = Some(endpoint.into());
      let result = store.validate(input.clone()).unwrap();
      assert!(!result.valid, "accepted {endpoint}");
      assert!(!serde_json::to_string(&result).unwrap().contains("secret-value"));
      assert!(
        store
          .save(RpcSaveProfileRequest {
            expected_revision: 0,
            profile: input
          })
          .is_err()
      );
    }
    assert!(store.snapshot().unwrap().profiles.is_empty());
  }

  #[cfg(unix)]
  #[test]
  fn attached_codex_unix_profiles_use_filesystem_permissions() {
    let store = RpcProfileStore::new(None).unwrap();
    let mut input = attached();
    input.endpoint = Some("unix:///tmp/codex-control.sock".into());
    let result = store.validate(input.clone()).unwrap();
    assert!(!result.valid);
    assert_eq!(result.issues[0].field, "credentials");

    input.credentials = Some(RpcCredentials::None);
    assert!(store.validate(input.clone()).unwrap().valid);
    let saved = save(&store, input);
    let profile = &saved.profiles[0];
    assert_eq!(profile.endpoint.as_deref(), Some("unix:///tmp/codex-control.sock"));
    assert!(profile.credential_kind.is_none());
  }

  #[test]
  fn provider_transport_and_authentication_constraints_are_not_silently_ignored() {
    let directory = tempfile::tempdir().unwrap();
    let store = RpcProfileStore::new(None).unwrap();
    let mut input = attached();
    input.provider = Provider::Pi;
    assert!(!store.validate(input.clone()).unwrap().valid);
    input.provider = Provider::ZCode;
    input.credentials = Some(RpcCredentials::None);
    assert!(
      store
        .validate(input)
        .unwrap()
        .issues
        .iter()
        .any(|issue| issue.field == "mode")
    );
    let mut input = managed(directory.path());
    input.provider = Provider::ZCode;
    input.arguments.push("--fixture-argument".into());
    assert!(store.validate(input).unwrap().valid);

    let mut input = attached();
    input.provider = Provider::OpenCode;
    input.endpoint = Some("https://opencode.example".into());
    input.working_directory = Some(directory.path().to_string_lossy().into_owned());
    assert!(
      !store.validate(input.clone()).unwrap().valid,
      "bearer is not basic auth"
    );
    input.credentials = Some(RpcCredentials::Basic {
      username: "opencode".into(),
      password: "secret".into(),
    });
    assert!(store.validate(input.clone()).unwrap().valid);
    input.endpoint = Some("https://opencode.example/nested".into());
    assert!(!store.validate(input).unwrap().valid);
    for provider in [Provider::OpenCode, Provider::Dsh] {
      let mut input = managed(directory.path());
      input.provider = provider;
      input.arguments.push("unsupported".into());
      assert!(!store.validate(input).unwrap().valid);
    }
    let mut input = attached();
    input.environment = Some(BTreeMap::from([("TOKEN".into(), "secret".into())]));
    assert!(!store.validate(input).unwrap().valid);
  }

  #[test]
  fn invalid_secret_values_and_oversized_profiles_fail_without_advancing_revision() {
    let directory = tempfile::tempdir().unwrap();
    let store = RpcProfileStore::new(None).unwrap();
    let mut input = managed(directory.path());
    input.environment = Some(BTreeMap::from([("BAD=KEY".into(), "secret\0value".into())]));
    let checked = store.validate(input.clone()).unwrap();
    assert!(!checked.valid);
    assert!(!serde_json::to_string(&checked).unwrap().contains("secret"));
    assert!(
      store
        .save(RpcSaveProfileRequest {
          expected_revision: 0,
          profile: input
        })
        .is_err()
    );
    assert_eq!(store.snapshot().unwrap().revision, 0);
    let mut oversized = managed(directory.path());
    oversized.arguments = vec!["x".repeat(4096); 128];
    assert!(
      store
        .save(RpcSaveProfileRequest {
          expected_revision: 0,
          profile: oversized,
        })
        .is_err()
    );
    assert_eq!(store.snapshot().unwrap().revision, 0);
    for _ in 0..MAX_PROFILES {
      save(&store, managed(directory.path()));
    }
    assert!(
      store
        .save(RpcSaveProfileRequest {
          expected_revision: MAX_PROFILES as u64,
          profile: managed(directory.path())
        })
        .is_err()
    );
    assert_eq!(store.snapshot().unwrap().revision, MAX_PROFILES as u64);
  }

  #[test]
  fn retained_credentials_are_validated_after_changing_provider() {
    let directory = tempfile::tempdir().unwrap();
    let store = RpcProfileStore::new(None).unwrap();
    let mut input = attached();
    let saved = save(&store, input.clone());
    input.profile_id = Some(saved.profiles[0].profile_id.clone());
    input.credentials = None;
    input.provider = Provider::OpenCode;
    input.endpoint = Some("http://127.0.0.1:4096".into());
    input.working_directory = Some(directory.path().to_string_lossy().into_owned());
    assert!(!store.validate(input.clone()).unwrap().valid);
    input.credentials = Some(RpcCredentials::None);
    assert!(store.validate(input).unwrap().valid);
  }

  #[test]
  fn json_contract_has_snake_case_provider_and_explicit_credential_clear() {
    let input: RpcRuntimeProfileInput = serde_json::from_value(json!({
      "name": "OpenCode", "provider": "open_code", "mode": "attached",
      "endpoint": "https://opencode.example", "working_directory": "/tmp",
      "credentials": {"type": "none"}
    }))
    .unwrap();
    assert_eq!(input.provider, Provider::OpenCode);
    assert!(matches!(input.credentials, Some(RpcCredentials::None)));
    assert_eq!(serde_json::to_value(input).unwrap()["provider"], "open_code");
  }
}
