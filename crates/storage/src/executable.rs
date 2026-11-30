use std::{
  ffi::OsStr,
  path::{Path, PathBuf},
};

/// Locate an executable by absolute path or on absolute entries in a supplied
/// search path. This checks file metadata without launching a process.
pub fn find_executable(command: &Path, search_path: Option<&OsStr>) -> Option<PathBuf> {
  executable_locations(command, search_path).next()
}

/// Locate every executable match in launch precedence without executing it.
pub fn find_executables(command: &Path, search_path: Option<&OsStr>) -> Vec<PathBuf> {
  executable_locations(command, search_path).collect()
}

fn executable_locations<'a>(command: &'a Path, search_path: Option<&'a OsStr>) -> impl Iterator<Item = PathBuf> + 'a {
  let direct = command.is_absolute().then(|| command.to_owned());
  let searched = search_path
    .filter(|_| !command.is_absolute())
    .into_iter()
    .flat_map(std::env::split_paths)
    .filter(|directory| directory.is_absolute())
    .map(move |directory| directory.join(command));
  direct
    .into_iter()
    .chain(searched)
    .flat_map(|path| executable_candidates(&path))
    .filter(|candidate| executable_ready(candidate))
}

fn executable_candidates(command: &Path) -> std::vec::IntoIter<PathBuf> {
  let mut candidates = vec![command.to_path_buf()];
  // Windows package managers can expose shims without an explicit extension
  // in configuration. Keep an explicitly supplied extension exact.
  if cfg!(windows) && command.extension().is_none() {
    candidates.extend(["exe", "com", "cmd", "bat"].map(|extension| command.with_extension(extension)));
  }
  candidates.into_iter()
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
