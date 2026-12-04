//! One private, read-only plugin package for an isolated Grok process.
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

const MAX_NATIVE_PLUGINS: usize = 512;
type PluginFingerprint = [u8; 32];

pub(super) fn supported(grok_shell: bool, version: Option<&str>) -> bool {
  grok_shell && version == Some(grok_acp::TESTED_PROCESS_PLUGIN_VERSION)
}

struct Package {
  fingerprint: PluginFingerprint,
  artifacts: Vec<GrokSubagentArtifact>,
}

impl Package {
  fn prepare(definitions: &[GrokSubagent]) -> Result<Option<Self>, InteractionError> {
    if definitions.is_empty() {
      return Ok(None);
    }
    let artifacts =
      render_session_subagents(definitions).map_err(|error| InteractionError::invalid(error.to_string()))?;
    let mut digest = Sha256::new();
    digest.update(b"tokn-grok-process-subagents-v1");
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

pub(super) struct ProcessPackage {
  directory: PathBuf,
  cleanup: Mutex<Option<TempDir>>,
  fingerprint: PluginFingerprint,
  names: BTreeSet<String>,
}

impl ProcessPackage {
  pub(super) fn install(project: &Path, definitions: &[GrokSubagent]) -> Result<Option<Self>, InteractionError> {
    let Some(package) = Package::prepare(definitions)? else {
      return Ok(None);
    };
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
    builder.prefix("tokn-grok-runtime-");
    #[cfg(unix)]
    {
      use std::os::unix::fs::PermissionsExt;
      builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let mut dir = builder.tempdir_in(parent).map_err(|_| package_io())?;
    if dir.path().to_str().is_none() {
      return Err(package_io());
    }
    package.write(dir.path())?;
    // Once spawn is attempted, an unconfirmed failure must preserve the
    // package. Only the confirmed child-reaping path closes the directory.
    dir.disable_cleanup(true);
    Ok(Some(Self {
      directory: dir.path().to_owned(),
      cleanup: Mutex::new(Some(dir)),
      fingerprint: package.fingerprint,
      names: definitions
        .iter()
        .map(|definition| definition.name().to_owned())
        .collect(),
    }))
  }

  pub(super) fn path(&self) -> &Path {
    &self.directory
  }

  pub(super) fn remove_after_reap(&self) {
    let directory = self.cleanup.lock().unwrap().take();
    if let Some(directory) = directory {
      let _ = directory.close();
    }
  }

  pub(super) fn check_definitions(
    current: Option<&Self>,
    definitions: &[GrokSubagent],
  ) -> Result<(), InteractionError> {
    let requested = Package::prepare(definitions)?.map(|package| package.fingerprint);
    if current.map(|package| package.fingerprint) != requested {
      return Err(InteractionError::new(
        ErrorKind::Conflict,
        "This Grok process was started with different private subagent definitions",
      ));
    }
    Ok(())
  }
}

impl Inner {
  pub(super) async fn verify_session_package(
    &self,
    session: &str,
    package: &ProcessPackage,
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
    let names: BTreeSet<_> = entry.agent_names.iter().collect();
    if entry.root != package.path()
      || entry.scope != "cli"
      || !entry.enabled
      || !entry.trusted
      || entry.conflict.is_some()
      || entry.agent_count != names.len()
      || entry.agent_names.len() != names.len()
      || names.iter().copied().ne(package.names.iter())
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

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_package_survives_drop_without_confirmed_process_cleanup() {
    let project = tempfile::tempdir().unwrap();
    let definitions = [GrokSubagent::new("reviewer", "Review the fixture", "Read the fixture.").unwrap()];
    let package = ProcessPackage::install(project.path(), &definitions).unwrap().unwrap();
    let directory = package.path().to_owned();
    drop(package);
    assert!(directory.join("agents/reviewer.md").is_file());
    fs::remove_dir_all(directory).unwrap();
  }
}
