//! Private, read-only packages for Grok's session plugin input.
use super::*;
use sha2::{Digest, Sha256};
use std::{
  collections::BTreeSet,
  fs::{self, OpenOptions},
  io::Write,
  path::Path,
};
use tempfile::TempDir;
use tokn_grok_protocol::subagents::{
  GrokSubagent, GrokSubagentArtifact, SESSION_SUBAGENT_PLUGIN_NAME, render_session_subagents,
};

const MAX_SESSION_PACKAGES: usize = 128;
const MAX_NATIVE_PLUGINS: usize = 512;
pub(super) type PluginFingerprint = [u8; 32];

pub(super) fn supported(grok_shell: bool, version: Option<&str>, value: &Value) -> bool {
  grok_shell
    && version == Some(grok_acp::TESTED_SESSION_PLUGIN_VERSION)
    && value["_meta"][grok_acp::SESSION_PLUGIN_DIRS_CAPABILITY] == true
}

pub(super) struct SessionPackage {
  fingerprint: PluginFingerprint,
  artifacts: Vec<GrokSubagentArtifact>,
}

impl SessionPackage {
  pub(super) fn prepare(definitions: &[GrokSubagent]) -> Result<Option<Self>, InteractionError> {
    if definitions.is_empty() {
      return Ok(None);
    }
    let artifacts =
      render_session_subagents(definitions).map_err(|error| InteractionError::invalid(error.to_string()))?;
    let mut digest = Sha256::new();
    digest.update(b"tokn-grok-session-subagents-v1");
    for artifact in &artifacts {
      let markdown = artifact.markdown().as_bytes();
      digest.update((markdown.len() as u64).to_be_bytes());
      digest.update(markdown);
    }
    Ok(Some(Self {
      fingerprint: digest.finalize().into(),
      artifacts,
    }))
  }

  pub(super) fn fingerprint(&self) -> PluginFingerprint {
    self.fingerprint
  }

  fn names(&self) -> BTreeSet<&str> {
    self
      .artifacts
      .iter()
      .filter_map(|artifact| artifact.relative_path().file_stem()?.to_str())
      .collect()
  }

  fn write(&self, dir: &Path) -> Result<(), InteractionError> {
    let manifest = json!({"name": SESSION_SUBAGENT_PLUGIN_NAME}).to_string();
    write_private(&dir.join("plugin.json"), manifest.as_bytes())?;
    let agents = dir.join("agents");
    fs::create_dir(&agents).map_err(|_| package_io())?;
    for artifact in &self.artifacts {
      let file = artifact.relative_path().file_name().ok_or_else(package_io)?;
      write_private(&agents.join(file), artifact.markdown().as_bytes())?;
    }
    Ok(())
  }
}

#[derive(Default)]
pub(super) struct SessionPackages {
  directories: BTreeMap<PluginFingerprint, TempDir>,
}

impl SessionPackages {
  pub(super) fn install(&mut self, project: &Path, package: &SessionPackage) -> Result<PathBuf, InteractionError> {
    if let Some(dir) = self.directories.get(&package.fingerprint()) {
      return Ok(dir.path().to_owned());
    }
    if self.directories.len() >= MAX_SESSION_PACKAGES {
      return Err(InteractionError::unavailable(
        "Grok has too many private session packages",
      ));
    }
    let parent = std::env::temp_dir().canonicalize().map_err(|_| package_io())?;
    let checkout = project
      .ancestors()
      .find(|ancestor| ancestor.join(".git").exists())
      .unwrap_or(project);
    if parent.starts_with(checkout) {
      return Err(InteractionError::unavailable(
        "Grok private package storage must be outside the selected checkout",
      ));
    }
    let mut builder = tempfile::Builder::new();
    builder.prefix("tokn-grok-session-");
    #[cfg(unix)]
    {
      use std::os::unix::fs::PermissionsExt;
      builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let dir = builder.tempdir_in(parent).map_err(|_| package_io())?;
    if dir.path().to_str().is_none() {
      return Err(package_io());
    }
    package.write(dir.path())?;
    let path = dir.path().to_owned();
    // Register before sending the native mutation. The provider could have
    // consumed the path even if its confirmation never arrives.
    self.directories.insert(package.fingerprint(), dir);
    Ok(path)
  }

  pub(super) fn clear(&mut self) {
    self.directories.clear();
  }
}

impl Inner {
  pub(super) async fn verify_session_package(
    &self,
    session: &str,
    path: &Path,
    package: &SessionPackage,
  ) -> Result<(), InteractionError> {
    let reply = self
      .transport
      .call(grok_acp::LIST_PLUGINS_METHOD, json!({"sessionId":session}), false)
      .await
      .map_err(|_| unverified_package())?;
    let reply: grok_acp::ExtensionResult<grok_acp::SessionPluginCatalog> =
      decode(reply, false).map_err(|_| unverified_package())?;
    let plugins = match (reply.result, reply.error) {
      (Some(catalog), None) if catalog.plugins.len() <= MAX_NATIVE_PLUGINS => catalog.plugins,
      _ => return Err(unverified_package()),
    };
    let mut matches = plugins
      .into_iter()
      .filter(|plugin| plugin["name"] == SESSION_SUBAGENT_PLUGIN_NAME);
    let entry = matches.next().ok_or_else(unverified_package)?;
    if matches.next().is_some() {
      return Err(unverified_package());
    }
    let entry: grok_acp::SessionPluginEntry = decode(entry, false).map_err(|_| unverified_package())?;
    let names: BTreeSet<_> = entry.agent_names.iter().map(String::as_str).collect();
    if entry.root != path
      || entry.scope != "cli"
      || !entry.enabled
      || !entry.trusted
      || entry.conflict.is_some()
      || entry.agent_count != names.len()
      || entry.agent_names.len() != names.len()
      || names != package.names()
      || entry.skill_count != 0
      || entry.hook_count != 0
      || entry.mcp_server_count != 0
    {
      return Err(unverified_package());
    }
    Ok(())
  }
}

fn write_private(file: &Path, bytes: &[u8]) -> Result<(), InteractionError> {
  let mut options = OpenOptions::new();
  options.write(true).create_new(true);
  #[cfg(unix)]
  {
    use std::os::unix::fs::OpenOptionsExt;
    options.mode(0o400);
  }
  let mut file = options.open(file).map_err(|_| package_io())?;
  file.write_all(bytes).map_err(|_| package_io())
}

fn package_io() -> InteractionError {
  InteractionError::unavailable("Could not create Grok's private subagent package")
}

fn unverified_package() -> InteractionError {
  InteractionError::uncertain("Grok did not confirm the exact private subagent package for this session")
}
