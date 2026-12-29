//! Configuration-only local executable discovery. Tests inject a snapshot rather
//! than changing process-wide environment variables or launching agent processes.
use super::*;
use sha2::{Digest, Sha256};
use std::{ffi::OsString, path::Path};
use tokn_session_tools::{ToolId, ToolStore, discovery::launch_path_with_environment};

#[derive(Clone, Debug, Default)]
pub(crate) struct DiscoveryEnvironment {
  pub path: Option<OsString>,
  pub executables: BTreeMap<String, OsString>,
  pub bundled_codex: Vec<PathBuf>,
  pub bundled_tools: Option<PathBuf>,
}

impl DiscoveryEnvironment {
  pub(crate) fn current() -> Self {
    Self {
      path: std::env::var_os("PATH"),
      bundled_codex: tokn_codex_adapter::executable::bundled_executables(),
      bundled_tools: tokn_session_tools::bundled_tool_dir(),
      executables: [
        Provider::Codex,
        Provider::OpenCode,
        Provider::ZCode,
        Provider::Qoder,
        Provider::Grok,
        Provider::Dsh,
      ]
      .into_iter()
      .filter_map(|provider| {
        let key = tool_id(provider).override_key().expect("agent executable override");
        std::env::var_os(key).map(|value| (key.to_owned(), value))
      })
      .collect(),
    }
  }
}

pub fn tool_id(provider: Provider) -> ToolId {
  match provider {
    Provider::Codex => ToolId::Codex,
    Provider::OpenCode => ToolId::OpenCode,
    Provider::ZCode => ToolId::ZCode,
    Provider::Qoder => ToolId::Qoder,
    Provider::Grok => ToolId::Grok,
    Provider::Dsh => ToolId::Dsh,
    Provider::Pi => ToolId::Pi,
  }
}

pub(super) fn builtin_profile(
  provider: Provider,
  cwd: &Path,
  environment: &DiscoveryEnvironment,
  store: Option<&ToolStore>,
) -> Result<RpcResolvedProfile, String> {
  if provider == Provider::Pi {
    return Err("Pi uses its verified managed-session driver".into());
  }
  let tool = tool_id(provider);
  let name = tool.name();
  let key = tool.override_key().expect("agent executable override");
  let cwd = std::fs::canonicalize(cwd).map_err(|_| "The session working directory is unavailable")?;
  if !cwd.is_dir() {
    return Err("The session working directory is unavailable".into());
  }
  let configured = environment.executables.get(key).map(OsString::as_os_str);
  let fallbacks = if provider == Provider::Codex {
    environment.bundled_codex.as_slice()
  } else {
    &[]
  };
  let executable = launch_path_with_environment(
    tool,
    store,
    environment.bundled_tools.as_deref(),
    configured,
    environment.path.as_deref(),
    fallbacks,
  )?
  .ok_or_else(|| {
    format!("{name} is unavailable. Install it, set {key}, or configure an Agent runtimes profile on this machine.")
  })?;
  let mode = builtin_mode(provider);
  let mut profile = RpcResolvedProfile {
    revision: 0,
    profile: RpcRuntimeProfile {
      profile_id: uuid::Uuid::nil().to_string(),
      name: if mode == RpcRuntimeMode::CodexDaemon {
        "Codex CLI daemon".into()
      } else {
        format!("Local {name}")
      },
      provider,
      mode,
      executable: Some(
        executable
          .to_str()
          .ok_or("Runtime executable paths must be valid Unicode")?
          .to_owned(),
      ),
      arguments: Vec::new(),
      working_directory: Some(
        cwd
          .to_str()
          .ok_or("Runtime project paths must be valid Unicode")?
          .to_owned(),
      ),
      endpoint: None,
      environment_keys: Vec::new(),
      credential_kind: None,
      grok_web_policy: GrokWebPolicy::Inherit,
      codex_web_search_policy: CodexWebSearchPolicy::Inherit,
      codex_view_image_policy: CodexViewImagePolicy::Inherit,
      codex_mcp_servers: Vec::new(),
      codex_subagent_names: Vec::new(),
      is_default: false,
    },
    environment: BTreeMap::new(),
    codex_mcp_servers: BTreeMap::new(),
    codex_subagents: Vec::new(),
    credentials: RpcCredentials::None,
  };
  profile.profile.profile_id = configuration_id(&profile)?;
  profile.validate_launch_ready()?;
  Ok(profile)
}

fn builtin_mode(provider: Provider) -> RpcRuntimeMode {
  if cfg!(unix) && provider == Provider::Codex {
    RpcRuntimeMode::CodexDaemon
  } else {
    RpcRuntimeMode::Managed
  }
}

/// Discovered profiles are immutable executable/configuration snapshots. A
/// replaced binary must not silently take over an already verified catalog.
pub(super) fn validate_builtin(profile: &RpcResolvedProfile) -> Result<(), String> {
  if profile.profile.mode != builtin_mode(profile.profile.provider) {
    return Err("The discovered runtime mode changed; refresh the runtime selection".into());
  }
  if !profile.profile.grok_web_policy.is_inherited() {
    return Err("The Grok web policy requires a saved managed Grok runtime profile".into());
  }
  if !profile.profile.codex_web_search_policy.is_inherited() {
    return Err("The Codex web search policy requires a saved managed Codex runtime profile".into());
  }
  if !profile.profile.codex_view_image_policy.is_inherited() {
    return Err("The Codex view_image policy requires a saved managed Codex runtime profile".into());
  }
  if !profile.profile.codex_mcp_servers.is_empty() || !profile.codex_mcp_servers.is_empty() {
    return Err("Codex MCP servers require a saved managed Codex runtime profile".into());
  }
  if !profile.profile.codex_subagent_names.is_empty() || !profile.codex_subagents.is_empty() {
    return Err("Codex subagent overrides require a saved managed Codex runtime profile".into());
  }
  profile.validate_launch_ready()?;
  if configuration_id(profile)? != profile.profile.profile_id {
    return Err("The discovered executable changed; refresh the runtime or model selection".into());
  }
  Ok(())
}

fn configuration_id(profile: &RpcResolvedProfile) -> Result<String, String> {
  let executable = profile
    .profile
    .executable
    .as_deref()
    .ok_or("Discovered runtime executable is missing")?;
  configuration_digest(
    profile.profile.provider,
    profile.profile.working_directory.as_deref(),
    Path::new(executable),
    &profile.profile.arguments,
    &profile.environment,
  )
}

pub(crate) fn executable_configuration_id(provider: Provider, cwd: &Path, executable: &Path) -> Result<String, String> {
  let cwd = std::fs::canonicalize(cwd).map_err(|_| "The runtime project folder is unavailable")?;
  configuration_digest(
    provider,
    Some(cwd.to_str().ok_or("Runtime project paths must be valid Unicode")?),
    executable,
    &[],
    &BTreeMap::new(),
  )
}

fn configuration_digest(
  provider: Provider,
  cwd: Option<&str>,
  executable: &Path,
  arguments: &[String],
  environment: &BTreeMap<String, String>,
) -> Result<String, String> {
  let canonical = std::fs::canonicalize(executable).map_err(|_| "The discovered executable is unavailable")?;
  let metadata = canonical
    .metadata()
    .map_err(|_| "Could not inspect the discovered executable")?;
  let modified = metadata
    .modified()
    .ok()
    .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
    .map(|time| time.as_nanos());
  let mut digest = Sha256::new();
  if builtin_mode(provider) == RpcRuntimeMode::CodexDaemon {
    digest.update(b"tokn:codex-cli-daemon:v1\0");
    for key in ["CODEX_HOME", "HOME"] {
      if let Some(home) = std::env::var_os(key) {
        digest.update(key.as_bytes());
        digest.update(b"\0");
        digest.update(home.as_encoded_bytes());
        digest.update(b"\0");
        break;
      }
    }
  } else {
    digest.update(b"tokn:local-managed-runtime:v2\0");
  }
  digest.update(
    serde_json::to_vec(&(
      provider,
      cwd,
      canonical
        .to_str()
        .ok_or("Runtime executable paths must be valid Unicode")?,
      arguments,
      environment,
      metadata.len(),
      modified,
    ))
    .map_err(|_| "Could not fingerprint local runtime configuration")?,
  );
  // A shim can run a different command depending on its invoked path.
  // Keep its launch name in the identity alongside the resolved target.
  if executable != canonical {
    digest.update(b"\0launcher\0");
    digest.update(
      executable
        .to_str()
        .ok_or("Runtime executable paths must be valid Unicode")?,
    );
  }
  #[cfg(unix)]
  {
    use std::os::unix::fs::MetadataExt;
    digest.update(metadata.dev().to_le_bytes());
    digest.update(metadata.ino().to_le_bytes());
  }
  let mut bytes: [u8; 16] = digest.finalize()[..16].try_into().expect("SHA-256 prefix");
  bytes[6] = (bytes[6] & 0x0f) | 0x80;
  bytes[8] = (bytes[8] & 0x3f) | 0x80;
  Ok(uuid::Uuid::from_bytes(bytes).to_string())
}
