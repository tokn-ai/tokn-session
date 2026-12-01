//! Passive executable inventory and automatic launch selection on the host.
use crate::{InstalledTool, ToolCopy, ToolEntry, ToolId, ToolInventory, ToolSource, ToolStore};
use std::{
  ffi::{OsStr, OsString},
  path::{Path, PathBuf},
};
use tokn_session_storage::{find_executable, find_executables};

/// Inspect available copies. Configured profile paths are listed, while
/// `selected` describes the default for automatic launch without a profile.
pub fn discover(store: &ToolStore, bundled_dir: Option<&Path>, configured: &[(ToolId, PathBuf)]) -> ToolInventory {
  let search_path = std::env::var_os("PATH");
  let mut tools = Vec::new();
  for tool in ToolId::ALL.iter().copied() {
    let override_value = tool.override_key().and_then(std::env::var_os);
    tools.push(discover_tool(
      tool,
      store,
      bundled_dir,
      configured,
      override_value.as_deref(),
      search_path.as_deref(),
    ));
  }
  ToolInventory {
    tools,
    ..Default::default()
  }
}

pub(super) fn discover_tool(
  tool: ToolId,
  store: &ToolStore,
  bundled_dir: Option<&Path>,
  configured: &[(ToolId, PathBuf)],
  override_value: Option<&OsStr>,
  search_path: Option<&OsStr>,
) -> ToolEntry {
  Candidates::read(
    tool,
    Some(store),
    bundled_dir,
    override_value,
    search_path,
    &external_fallbacks(tool),
  )
  .inventory(tool, configured)
}

/// Resolve the exact launcher spelling, including any dispatching symlink.
pub fn launch_path(tool: ToolId, store: &ToolStore, bundled_dir: Option<&Path>) -> Result<Option<PathBuf>, String> {
  let override_value = tool.override_key().and_then(std::env::var_os);
  launch_path_with_environment(
    tool,
    Some(store),
    bundled_dir,
    override_value.as_deref(),
    std::env::var_os("PATH").as_deref(),
    &external_fallbacks(tool),
  )
}

pub fn external_fallbacks(tool: ToolId) -> Vec<PathBuf> {
  if tool == ToolId::Codex {
    tokn_codex_adapter::executable::bundled_executables()
  } else {
    Vec::new()
  }
}

/// Resolve with a supplied environment, for hosts that snapshot configuration.
pub fn launch_path_with_environment(
  tool: ToolId,
  store: Option<&ToolStore>,
  bundled_dir: Option<&Path>,
  override_value: Option<&OsStr>,
  search_path: Option<&OsStr>,
  fallbacks: &[PathBuf],
) -> Result<Option<PathBuf>, String> {
  Candidates::read(tool, store, bundled_dir, override_value, search_path, fallbacks)
    .preferred()
    .map(|path| path.map(Path::to_owned))
}

struct Candidates {
  override_path: Option<Result<PathBuf, String>>,
  installed: Result<Option<InstalledTool>, String>,
  bundled: Option<PathBuf>,
  external: Vec<PathBuf>,
}

impl Candidates {
  fn read(
    tool: ToolId,
    store: Option<&ToolStore>,
    bundled_dir: Option<&Path>,
    override_value: Option<&OsStr>,
    search_path: Option<&OsStr>,
    fallbacks: &[PathBuf],
  ) -> Self {
    let override_path = override_value.map(|value| {
      find_executable(Path::new(value), search_path).ok_or_else(|| {
        let name = tool.name();
        match tool.override_key() {
          Some(key) => format!("The configured {name} executable is unavailable. Check {key}."),
          None => format!("The configured {name} executable is unavailable."),
        }
      })
    });
    let installed = if ToolStore::supports(tool) {
      store
        .map(|store| store.installed(tool))
        .transpose()
        .map(Option::flatten)
    } else {
      Ok(None)
    };
    let bundled = bundled_dir.filter(|dir| dir.is_absolute()).and_then(|dir| {
      let root = dir.canonicalize().ok()?;
      find_executables(&dir.join(tool.command()), None)
        .into_iter()
        .find(|path| path.canonicalize().is_ok_and(|target| target.starts_with(&root)))
    });
    let mut external = find_executables(Path::new(tool.command()), search_path);
    if tool == ToolId::Qoder {
      external.extend(find_executables(Path::new("qoder"), search_path));
    }
    external.extend(
      fallbacks
        .iter()
        .filter(|path| path.is_absolute())
        .filter_map(|path| find_executable(path, None)),
    );
    Self {
      override_path,
      installed,
      bundled,
      external,
    }
  }

  fn preferred(&self) -> Result<Option<&Path>, String> {
    if let Some(result) = &self.override_path {
      return result.as_deref().map(Some).map_err(Clone::clone);
    }
    let installed = self.installed.as_ref().map_err(Clone::clone)?;
    if installed.as_ref().is_some_and(|copy| !copy.ready) {
      return Err("The managed tool executable is missing or damaged; update the installation".into());
    }
    Ok(
      installed
        .as_ref()
        .map(|tool| tool.path.as_path())
        .or(self.bundled.as_deref())
        .or(self.external.first().map(PathBuf::as_path)),
    )
  }

  fn inventory(self, tool: ToolId, configured: &[(ToolId, PathBuf)]) -> ToolEntry {
    // An explicit but invalid override blocks automatic launch. Other copies
    // can still be shown so the user can understand and repair that choice.
    let selected = self.preferred().ok().flatten().map(Path::to_owned);
    let issue = self.installed.as_ref().err().cloned();
    let installable = issue.is_none() && ToolStore::supports(tool);
    let install_changes_default =
      installable && matches!(self.installed, Ok(None)) && self.override_path.is_none() && selected.is_some();
    let mut copies: Vec<(LaunchIdentity, ToolCopy)> = Vec::new();
    let mut add = |path: PathBuf, source, version: Option<String>, generation, ready| {
      let is_selected = ready && selected.as_ref() == Some(&path);
      let identity = LaunchIdentity::new(&path);
      if let Some((_, copy)) = copies.iter_mut().find(|(existing, _)| *existing == identity) {
        if is_selected && copy.ready {
          copy.path = path;
          copy.selected = true;
        }
      } else {
        let version = version.or_else(|| crate::versions::read(tool, &identity.target));
        copies.push((
          identity,
          ToolCopy {
            source,
            path,
            version,
            generation,
            ready,
            selected: is_selected,
          },
        ));
      }
    };
    if let Ok(Some(installed)) = self.installed {
      add(
        installed.path,
        ToolSource::ToknInstalled,
        Some(installed.version),
        Some(installed.generation),
        installed.ready,
      );
    }
    if let Some(path) = self.bundled {
      add(path, ToolSource::Bundled, None, None, true);
    }
    if let Some(Ok(path)) = self.override_path {
      add(path, ToolSource::External, None, None, true);
    }
    for path in configured
      .iter()
      .filter(|(id, path)| *id == tool && path.is_absolute())
      .filter_map(|(_, path)| find_executable(path, None))
      .chain(self.external)
    {
      add(path, ToolSource::External, None, None, true);
    }
    ToolEntry {
      id: tool.as_str().to_owned(),
      name: tool.name().to_owned(),
      group: tool.group(),
      installable,
      install_changes_default,
      issue,
      copies: copies.into_iter().map(|(_, copy)| copy).collect(),
    }
  }
}

#[derive(PartialEq, Eq, Hash)]
pub(super) struct LaunchIdentity {
  pub(super) target: PathBuf,
  name: Option<OsString>,
}

impl LaunchIdentity {
  pub(super) fn new(path: &Path) -> Self {
    Self {
      target: path.canonicalize().unwrap_or_else(|_| path.to_owned()),
      name: path.file_name().map(OsStr::to_owned),
    }
  }
}

#[cfg(all(unix, test))]
mod tests {
  use super::*;
  use std::{fs, os::unix::fs::PermissionsExt};

  fn executable(path: PathBuf) -> PathBuf {
    fs::write(&path, b"fixture executable must never be run").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
  }

  #[test]
  fn lists_distinct_path_matches_and_keeps_the_selected_shim_spelling() {
    let root = tempfile::tempdir().unwrap();
    let first = root.path().join("first");
    let second = root.path().join("second");
    let third = root.path().join("third");
    for directory in [&first, &second, &third] {
      fs::create_dir(directory).unwrap();
    }
    let launcher = executable(root.path().join("dispatcher"));
    let selected = first.join("codex");
    std::os::unix::fs::symlink(&launcher, &selected).unwrap();
    std::os::unix::fs::symlink(&launcher, second.join("codex")).unwrap();
    let other = executable(third.join("codex"));
    let configured = [(ToolId::Codex, launcher.clone())];
    let path = std::env::join_paths([first, second, third]).unwrap();
    let candidates = Candidates::read(ToolId::Codex, None, None, None, Some(&path), &[]);
    assert_eq!(candidates.preferred().unwrap(), Some(selected.as_path()));
    let entry = candidates.inventory(ToolId::Codex, &configured);
    assert_eq!(entry.copies.len(), 3);
    assert!(entry.copies.iter().any(|copy| copy.path == launcher && !copy.selected));
    assert!(entry.copies.iter().any(|copy| copy.path == selected && copy.selected));
    assert!(entry.copies.iter().any(|copy| copy.path == other && !copy.selected));
    assert!(entry.copies.iter().all(|copy| copy.version.is_none()));
  }

  #[test]
  fn ranks_managed_and_bundled_copies_but_invalid_override_blocks_launch() {
    let root = tempfile::tempdir().unwrap();
    let bundled = root.path().join("bundle");
    fs::create_dir(&bundled).unwrap();
    let bundled_path = executable(bundled.join("codex"));
    let external = executable(root.path().join("codex"));
    let installed = executable(root.path().join("managed-codex"));
    let mut candidates = Candidates::read(ToolId::Codex, None, Some(&bundled), None, None, &[external.clone()]);
    assert_eq!(candidates.preferred().unwrap(), Some(bundled_path.as_path()));
    candidates.installed = Ok(Some(InstalledTool {
      path: installed.clone(),
      version: "1.2.3".into(),
      generation: "known-generation".into(),
      ready: true,
    }));
    assert_eq!(candidates.preferred().unwrap(), Some(installed.as_path()));
    candidates.override_path = Some(Ok(external.clone()));
    assert_eq!(candidates.preferred().unwrap(), Some(external.as_path()));
    candidates.override_path = Some(Err("Override unavailable".into()));
    assert!(candidates.preferred().is_err());
    let entry = candidates.inventory(ToolId::Codex, &[]);
    assert_eq!(entry.copies.len(), 3);
    assert!(entry.copies.iter().all(|copy| !copy.selected));
    assert_eq!(entry.copies[0].version.as_deref(), Some("1.2.3"));
  }

  #[test]
  fn predicts_replacing_bundled_and_external_defaults_but_keeps_overrides() {
    let root = tempfile::tempdir().unwrap();
    let bundled = root.path().join("bundle");
    fs::create_dir(&bundled).unwrap();
    executable(bundled.join("codex"));
    let external = executable(root.path().join("codex"));
    let entry = |bundled, override_path, fallbacks: &[PathBuf]| {
      Candidates::read(ToolId::Codex, None, bundled, override_path, None, fallbacks).inventory(ToolId::Codex, &[])
    };
    let fallbacks = std::slice::from_ref(&external);
    let bundled_entry = entry(Some(bundled.as_path()), None, fallbacks);
    let external_entry = entry(None, None, fallbacks);
    assert_eq!(bundled_entry.install_changes_default, bundled_entry.installable);
    assert_eq!(external_entry.install_changes_default, external_entry.installable);
    assert!(
      !entry(None, Some(external.as_os_str()), fallbacks).install_changes_default,
      "an executable override still takes precedence after installation"
    );
    let missing = root.path().join("missing");
    assert!(!entry(None, Some(missing.as_os_str()), fallbacks).install_changes_default);
    assert!(!entry(None, None, &[]).install_changes_default);
  }

  #[test]
  fn rejects_bundled_symlinks_that_escape_the_trusted_directory() {
    let root = tempfile::tempdir().unwrap();
    let bundled = root.path().join("bundle");
    fs::create_dir(&bundled).unwrap();
    let outside = executable(root.path().join("codex"));
    std::os::unix::fs::symlink(&outside, bundled.join("codex")).unwrap();
    let candidates = Candidates::read(ToolId::Codex, None, Some(&bundled), None, None, &[]);
    assert_eq!(candidates.preferred().unwrap(), None);
  }
}
