use crate::{ToolId, fetch};
use serde::{Deserialize, Serialize};
use std::{
  fs::{self, File, OpenOptions},
  io::Write,
  path::{Component, Path, PathBuf},
  sync::Arc,
};
use tokn_session_storage::{read_private_json, update_private_json};
use uuid::Uuid;

const RECORD_LIMIT: u64 = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledTool {
  pub path: PathBuf,
  pub version: String,
  pub generation: String,
  pub ready: bool,
}

#[derive(Debug)]
pub struct ToolLease {
  file: File,
  directory: PathBuf,
  tool: ToolId,
  generation: String,
}

impl Drop for ToolLease {
  fn drop(&mut self) {
    let _ = self.file.unlock();
    // A retired generation ID is never selected again. Checking the pointer
    // after unlocking pairs with the publisher's post-commit sweep, so one
    // side sees both retirement and the released lease.
    if read_current(&self.directory).is_ok_and(|generation| generation.as_deref() != Some(self.generation.as_str())) {
      reclaim_generation(&self.directory, self.tool, &self.generation);
    }
  }
}

struct ExclusiveLock(File);

impl Drop for ExclusiveLock {
  fn drop(&mut self) {
    let _ = self.0.unlock();
  }
}

#[derive(Clone, Debug)]
pub struct ToolStore {
  root: PathBuf,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Current {
  schema: u8,
  generation: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
  schema: u8,
  tool: String,
  generation: String,
  version: String,
  entrypoint: PathBuf,
  entrypoint_size: u64,
  artifact_digest: String,
}

pub(crate) struct StagedTool {
  pub version: String,
  pub entrypoint: PathBuf,
  pub artifact_digest: String,
}

impl ToolStore {
  pub fn new(root: PathBuf) -> Self {
    Self { root }
  }

  pub fn supports(tool: ToolId) -> bool {
    fetch::supports(tool)
  }

  pub fn installed(&self, tool: ToolId) -> Result<Option<InstalledTool>, String> {
    let Some(directory) = self.existing_tool_directory(tool)? else {
      return Ok(None);
    };
    let Some(generation) = read_current(&directory)? else {
      return Ok(None);
    };
    let found = read_installed(&directory, tool, &generation);
    if found.as_ref().is_ok_and(|copy| copy.ready) {
      return found.map(Some);
    }
    // The prior generation may have been reclaimed between reading the
    // selection and opening its files. Retry only when the selection changed.
    match read_current(&directory)? {
      Some(current) if current != generation => read_installed(&directory, tool, &current).map(Some),
      None => Ok(None),
      _ => found.map(Some),
    }
  }

  pub async fn install(&self, tool: ToolId) -> Result<(), String> {
    self.install_generation(tool, None).await
  }

  pub async fn update(&self, tool: ToolId, generation: &str) -> Result<(), String> {
    self.install_generation(tool, Some(generation)).await
  }

  async fn install_generation(&self, tool: ToolId, expected: Option<&str>) -> Result<(), String> {
    if !Self::supports(tool) {
      return Err("There is no managed installation recipe for this tool on this host".into());
    }
    let directory = if expected.is_some() {
      self
        .existing_tool_directory(tool)?
        .ok_or("This tool is not installed by Tokn")?
    } else {
      self.prepare_tool_directory(tool)?
    };
    let _mutation = mutation_lock(&directory)?;
    require_generation(&directory, tool, expected)?;
    prune_retired(&directory, tool, expected);

    let stage = Arc::new(new_stage(&directory)?);
    let staged = fetch::stage_tool(tool, &stage).await?;
    let stage = Arc::try_unwrap(stage).map_err(|_| "Tool package staging is still in use")?;
    publish(&directory, tool, stage, staged)?;
    Ok(())
  }

  /// Retire the exact active generation. A running child keeps its copy
  /// through its lease and releasing the last lease permits reclamation.
  pub fn remove(&self, tool: ToolId, generation: &str) -> Result<(), String> {
    let directory = self
      .existing_tool_directory(tool)?
      .ok_or("This tool is not installed by Tokn")?;
    let _mutation = mutation_lock(&directory)?;
    require_generation(&directory, tool, Some(generation))?;
    write_current(&directory, None)?;
    prune_retired(&directory, tool, None);
    Ok(())
  }

  /// Acquire before spawning. A managed selection that has been updated or
  /// removed is stale even if a running process still leases its files.
  pub fn acquire(&self, tool: ToolId, path: &Path) -> Result<Option<ToolLease>, String> {
    let alias = if path.starts_with(&self.root) {
      None
    } else {
      let (Ok(canonical), Ok(root)) = (path.canonicalize(), self.root.canonicalize()) else {
        return Ok(None);
      };
      if !canonical.starts_with(root) {
        return Ok(None);
      }
      Some(canonical)
    };

    let directory = self
      .existing_tool_directory(tool)?
      .ok_or("The managed tool is no longer installed")?;
    let generation = read_current(&directory)?.ok_or("The managed tool is no longer installed")?;
    let file = generation_lock(&directory, &generation)?;
    file
      .try_lock_shared()
      .map_err(|_| "The selected managed tool is being reclaimed; refresh the selection")?;
    let guard = ToolLease {
      file,
      directory: directory.clone(),
      tool,
      generation: generation.clone(),
    };
    if read_current(&directory)?.as_deref() != Some(generation.as_str()) {
      return Err("The managed tool changed; refresh the selection".into());
    }
    let installed = read_installed(&directory, tool, &generation)?;
    if !installed.ready {
      return Err("The managed tool executable is missing or damaged; update the installation".into());
    }
    let matches = match alias {
      Some(target) => installed.path.canonicalize().is_ok_and(|path| path == target),
      None => installed.path == path,
    };
    if !matches {
      return Err("The selected path does not match the current managed tool".into());
    }
    Ok(Some(guard))
  }

  fn existing_tool_directory(&self, tool: ToolId) -> Result<Option<PathBuf>, String> {
    let path = self.root.join(tool.as_str());
    if !self.root.is_absolute() {
      return Err("The managed tool store must use an absolute path".into());
    }
    if checked_directory(&self.root)? && checked_directory(&path)? {
      Ok(Some(path))
    } else {
      Ok(None)
    }
  }

  fn prepare_tool_directory(&self, tool: ToolId) -> Result<PathBuf, String> {
    if !self.root.is_absolute() {
      return Err("The managed tool store must use an absolute path".into());
    }
    create_private_directory(&self.root, true)?;
    let path = self.root.join(tool.as_str());
    create_private_directory(&path, false)?;
    create_private_directory(&path.join("generations"), false)?;
    create_private_directory(&path.join("leases"), false)?;
    Ok(path)
  }
}

fn generation_valid(generation: &str) -> bool {
  Uuid::parse_str(generation).is_ok_and(|uuid| uuid.to_string() == generation)
}

fn checked_directory(path: &Path) -> Result<bool, String> {
  let metadata = match fs::symlink_metadata(path) {
    Ok(metadata) => metadata,
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
    Err(_) => return Err("Could not inspect managed tool storage".into()),
  };
  if !metadata.is_dir() || metadata.file_type().is_symlink() {
    return Err("Managed tool storage must be a real directory".into());
  }
  #[cfg(unix)]
  {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid has no memory side effects.
    if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o077 != 0 {
      return Err("Managed tool storage must be private and owned by this user".into());
    }
  }
  Ok(true)
}

fn create_private_directory(path: &Path, recursive: bool) -> Result<(), String> {
  if checked_directory(path)? {
    return Ok(());
  }
  let mut builder = fs::DirBuilder::new();
  builder.recursive(recursive);
  #[cfg(unix)]
  {
    use std::os::unix::fs::DirBuilderExt;
    builder.mode(0o700);
  }
  match builder.create(path) {
    Ok(()) => Ok(()),
    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && checked_directory(path)? => Ok(()),
    Err(_) => Err("Could not create private managed tool storage".into()),
  }
}

fn open_lock(path: &Path) -> Result<File, String> {
  if fs::symlink_metadata(path).is_ok_and(|metadata| !metadata.is_file() || metadata.file_type().is_symlink()) {
    return Err("Invalid managed tool lock".into());
  }
  let mut options = OpenOptions::new();
  options.read(true).write(true).create(true).truncate(false);
  #[cfg(unix)]
  {
    use std::os::unix::fs::OpenOptionsExt;
    options.mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
  }
  let file = options.open(path).map_err(|_| "Could not open the managed tool lock")?;
  let metadata = file.metadata().map_err(|_| "Could not inspect the managed tool lock")?;
  if !metadata.is_file() {
    return Err("Invalid managed tool lock".into());
  }
  #[cfg(unix)]
  {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid has no memory side effects.
    if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o777 != 0o600 || metadata.nlink() != 1 {
      return Err("The managed tool lock must be private and owned by this user".into());
    }
  }
  Ok(file)
}

fn mutation_lock(directory: &Path) -> Result<ExclusiveLock, String> {
  let file = open_lock(&directory.join("mutation.lock"))?;
  file
    .try_lock()
    .map_err(|_| "Another operation is modifying this managed tool")?;
  Ok(ExclusiveLock(file))
}

fn new_stage(directory: &Path) -> Result<tempfile::TempDir, String> {
  let mut builder = tempfile::Builder::new();
  builder.prefix(".staging-");
  #[cfg(unix)]
  {
    use std::os::unix::fs::PermissionsExt;
    builder.permissions(fs::Permissions::from_mode(0o700));
  }
  builder
    .tempdir_in(directory.join("generations"))
    .map_err(|_| "Could not create private tool installation staging".into())
}

fn generation_lock(directory: &Path, generation: &str) -> Result<File, String> {
  let leases = directory.join("leases");
  if !generation_valid(generation) || !checked_directory(&leases)? {
    return Err("Invalid managed tool lease location".into());
  }
  open_lock(&leases.join(format!("{generation}.lock")))
}

fn read_current(directory: &Path) -> Result<Option<String>, String> {
  let record = read_private_json::<Current>(&directory.join("current.json"), RECORD_LIMIT)
    .map_err(|_| "The managed tool selection is unavailable or invalid")?;
  match record {
    None => Ok(None),
    Some(current) if current.schema == 1 && current.generation.as_deref().is_none_or(generation_valid) => {
      Ok(current.generation)
    }
    Some(_) => Err("The managed tool selection is unavailable or invalid".into()),
  }
}

fn write_current(directory: &Path, generation: Option<&str>) -> Result<(), String> {
  update_private_json::<Current>(&directory.join("current.json"), RECORD_LIMIT, |_| {
    Ok(Current {
      schema: 1,
      generation: generation.map(str::to_owned),
    })
  })
  .map(|_| ())
  .map_err(|_| "Could not publish the managed tool selection".into())
}

fn require_generation(directory: &Path, tool: ToolId, expected: Option<&str>) -> Result<(), String> {
  let current = read_current(directory)?;
  match (current.as_deref(), expected) {
    (None, None) => Ok(()),
    (Some(current), Some(expected)) if current == expected => read_manifest(directory, tool, current).map(|_| ()),
    (Some(_), None) => Err("This tool is already installed by Tokn; use Update".into()),
    _ => Err("The managed tool changed; refresh the installation list and retry".into()),
  }
}

pub(crate) fn relative_path(path: &Path) -> bool {
  !path.as_os_str().is_empty()
    && path
      .components()
      .all(|component| matches!(component, Component::Normal(_)))
}

fn executable_size(directory: &Path, entrypoint: &Path) -> Result<u64, String> {
  if !relative_path(entrypoint) {
    return Err("The managed tool entrypoint is invalid".into());
  }
  let root = directory
    .canonicalize()
    .map_err(|_| "The managed tool package is unavailable")?;
  let path = directory
    .join(entrypoint)
    .canonicalize()
    .map_err(|_| "The managed tool executable is unavailable")?;
  if !path.starts_with(root) {
    return Err("The managed tool executable escapes its package".into());
  }
  let metadata = path
    .metadata()
    .map_err(|_| "Could not inspect the managed tool executable")?;
  if !metadata.is_file() || metadata.is_symlink() || metadata.len() == 0 {
    return Err("The managed tool executable is invalid".into());
  }
  #[cfg(unix)]
  {
    use std::os::unix::fs::PermissionsExt;
    if metadata.permissions().mode() & 0o111 == 0 {
      return Err("The managed tool package entrypoint is not executable".into());
    }
  }
  Ok(metadata.len())
}

fn read_manifest(directory: &Path, tool: ToolId, generation: &str) -> Result<(PathBuf, Manifest), String> {
  let generations = directory.join("generations");
  let package = generations.join(generation);
  if !generation_valid(generation) || !checked_directory(&generations)? || !checked_directory(&package)? {
    return Err("The managed tool package is unavailable".into());
  }
  let manifest = read_private_json::<Manifest>(&package.join("tool.json"), RECORD_LIMIT)
    .map_err(|_| "The managed tool package metadata is unavailable or invalid")?
    .ok_or("The managed tool package metadata is missing")?;
  if manifest.schema != 1
    || manifest.tool != tool.as_str()
    || manifest.generation != generation
    || !relative_path(&manifest.entrypoint)
    || manifest.entrypoint_size == 0
  {
    return Err("The managed tool package does not match its selection".into());
  }
  Ok((package, manifest))
}

fn read_installed(directory: &Path, tool: ToolId, generation: &str) -> Result<InstalledTool, String> {
  let (package, manifest) = read_manifest(directory, tool, generation)?;
  let ready = executable_size(&package, &manifest.entrypoint).is_ok_and(|size| size == manifest.entrypoint_size);
  Ok(InstalledTool {
    path: package.join(manifest.entrypoint),
    version: manifest.version,
    generation: manifest.generation,
    ready,
  })
}

fn write_manifest(directory: &Path, manifest: &Manifest) -> Result<(), String> {
  let bytes = serde_json::to_vec(manifest).map_err(|_| "Could not encode tool package metadata")?;
  if bytes.len() as u64 > RECORD_LIMIT {
    return Err("Tool package metadata exceeds its size limit".into());
  }
  let mut options = OpenOptions::new();
  options.write(true).create_new(true);
  #[cfg(unix)]
  {
    use std::os::unix::fs::OpenOptionsExt;
    options.mode(0o600);
  }
  let mut file = options
    .open(directory.join("tool.json"))
    .map_err(|_| "Could not create tool package metadata")?;
  file
    .write_all(&bytes)
    .and_then(|_| file.sync_all())
    .map_err(|_| "Could not persist tool package metadata".into())
}

fn sync_directory(path: &Path) -> Result<(), String> {
  #[cfg(unix)]
  File::open(path)
    .and_then(|file| file.sync_all())
    .map_err(|_| "Could not persist managed tool storage")?;
  #[cfg(not(unix))]
  let _ = path;
  Ok(())
}

fn publish(directory: &Path, tool: ToolId, stage: tempfile::TempDir, staged: StagedTool) -> Result<(), String> {
  let generation = Uuid::new_v4().to_string();
  let manifest = Manifest {
    schema: 1,
    tool: tool.as_str().into(),
    generation: generation.clone(),
    version: staged.version,
    entrypoint_size: executable_size(stage.path(), &staged.entrypoint)?,
    entrypoint: staged.entrypoint,
    artifact_digest: staged.artifact_digest,
  };
  write_manifest(stage.path(), &manifest)?;
  sync_directory(stage.path())?;
  let generations = directory.join("generations");
  fs::rename(stage.path(), generations.join(&generation))
    .map_err(|_| "Could not stage the new managed tool package")?;
  sync_directory(&generations)?;
  write_current(directory, Some(&generation))?;
  prune_retired(directory, tool, Some(&generation));
  Ok(())
}

/// Caller holds the mutation lock. A valid generation marker is required
/// before deleting any directory. Staging directories and foreign paths are
/// never selected by the sweep.
fn prune_retired(directory: &Path, tool: ToolId, active: Option<&str>) {
  let generations = directory.join("generations");
  if !checked_directory(&generations).is_ok_and(|exists| exists) {
    return;
  }
  let Ok(entries) = fs::read_dir(&generations) else {
    return;
  };
  for entry in entries.flatten() {
    let name = entry.file_name();
    let Some(generation) = name.to_str() else { continue };
    if Some(generation) != active {
      reclaim_generation(directory, tool, generation);
    }
  }
}

fn reclaim_generation(directory: &Path, tool: ToolId, generation: &str) {
  let Ok((package, _)) = read_manifest(directory, tool, generation) else {
    return;
  };
  let Ok(file) = generation_lock(directory, generation) else {
    return;
  };
  if file.try_lock().is_ok() {
    let _guard = ExclusiveLock(file);
    let _ = fs::remove_dir_all(package);
  }
}

#[cfg(test)]
mod tests;
