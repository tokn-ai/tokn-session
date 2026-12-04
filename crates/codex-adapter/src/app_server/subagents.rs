//! Private role files owned by one Codex app-server process.
use super::*;
use serde::Serialize;
use std::{
  fs::{self, OpenOptions},
  io::Write,
};
use tempfile::TempDir;

pub(super) struct RoleFiles {
  directory: TempDir,
  overlay: Arc<RoleOverlay>,
}

pub(super) struct RoleOverlay {
  directory: PathBuf,
  roles: BTreeMap<String, RoleDeclaration>,
}

#[derive(Serialize)]
struct RoleDeclaration {
  description: String,
  config_file: PathBuf,
}

#[derive(Serialize)]
struct RoleSettings<'a> {
  developer_instructions: &'a str,
}

impl RoleFiles {
  pub(super) fn install(project: &Path, roles: &[wire::CodexSubagent]) -> Result<Option<Self>, InteractionError> {
    if roles.is_empty() {
      return Ok(None);
    }
    wire::validate_codex_subagents(roles).map_err(InteractionError::invalid)?;
    if !cfg!(unix) {
      return Err(InteractionError::unsupported(
        "Managed Codex subagent files require Unix file permissions",
      ));
    }
    let root = std::env::temp_dir().canonicalize().map_err(|_| artifact_io())?;
    verify_outside_checkout(&root, project)?;
    let mut builder = tempfile::Builder::new();
    builder.prefix("tokn-codex-roles-");
    #[cfg(unix)]
    {
      use std::os::unix::fs::PermissionsExt;
      builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let directory = builder.tempdir_in(&root).map_err(|_| artifact_io())?;
    if directory.path().to_str().is_none() {
      return Err(artifact_io());
    }
    let roles = roles
      .iter()
      .enumerate()
      .map(|(index, role)| {
        let path = directory.path().join(format!("role-{index}.toml"));
        let document = toml::to_string(&RoleSettings {
          developer_instructions: &role.developer_instructions,
        })
        .map_err(|_| artifact_io())?;
        write_role(&path, document.as_bytes())?;
        Ok((
          role.name.clone(),
          RoleDeclaration {
            description: role.description.clone(),
            config_file: path,
          },
        ))
      })
      .collect::<Result<_, InteractionError>>()?;
    let overlay = Arc::new(RoleOverlay {
      directory: directory.path().to_owned(),
      roles,
    });
    Ok(Some(Self { directory, overlay }))
  }

  pub(super) fn overlay(&self) -> Arc<RoleOverlay> {
    Arc::clone(&self.overlay)
  }

  pub(super) fn retain_until_reaped(&mut self) {
    self.directory.disable_cleanup(true);
  }

  pub(super) fn remove_after_reap(self) {
    let _ = self.directory.close();
  }
}

impl RoleOverlay {
  pub(super) fn apply(&self, project: &Path, config: &mut BTreeMap<String, Value>) -> Result<(), InteractionError> {
    if config.keys().any(|key| key == "agents" || key.starts_with("agents.")) {
      return Err(InteractionError::invalid(
        "Managed Codex subagent roles conflict with a thread config override",
      ));
    }
    verify_outside_checkout(&self.directory, project)?;
    config.insert("agents".into(), json!(self.roles));
    Ok(())
  }
}

fn verify_outside_checkout(storage: &Path, project: &Path) -> Result<(), InteractionError> {
  let project = project
    .canonicalize()
    .ok()
    .filter(|path| path.is_dir())
    .ok_or_else(|| InteractionError::invalid("Managed Codex subagents require a verified working directory"))?;
  let checkout = project
    .ancestors()
    .find(|ancestor| ancestor.join(".git").symlink_metadata().is_ok())
    .unwrap_or(&project);
  if storage.starts_with(checkout) {
    return Err(InteractionError::unavailable(
      "Private Codex subagent files require storage outside the selected checkout",
    ));
  }
  Ok(())
}

fn write_role(path: &Path, bytes: &[u8]) -> Result<(), InteractionError> {
  let mut options = OpenOptions::new();
  options.create_new(true).write(true);
  #[cfg(unix)]
  {
    use std::os::unix::fs::OpenOptionsExt;
    options.mode(0o400);
  }
  let mut file = options.open(path).map_err(|_| artifact_io())?;
  file.write_all(bytes).map_err(|_| artifact_io())
}

fn artifact_io() -> InteractionError {
  InteractionError::unavailable("Could not create private Codex subagent files")
}
