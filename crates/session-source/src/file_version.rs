use std::{path::Path, time::SystemTime};
#[derive(Clone, PartialEq, Eq)]
pub struct FileVersion {
  pub length: u64,
  /// The source's write time, independent of when a reader last ran.
  pub modified: SystemTime,
  #[cfg(unix)]
  pub identity: (u64, u64),
}

pub fn versions(path: &Path, database: bool) -> Vec<Option<FileVersion>> {
  let mut paths = vec![path.to_owned()];
  if database {
    let mut wal = path.as_os_str().to_os_string();
    wal.push("-wal");
    paths.push(wal.into());
  }
  paths
    .into_iter()
    .map(|path| {
      std::fs::metadata(path).ok().and_then(|m| {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Some(FileVersion {
          length: m.len(),
          modified: m.modified().ok()?,
          #[cfg(unix)]
          identity: (m.dev(), m.ino()),
        })
      })
    })
    .collect()
}

pub(crate) fn session_versions(
  entry: &crate::SourceEntry,
  root: &std::path::Path,
) -> Result<Vec<Option<FileVersion>>, String> {
  use tokn_session_core::Provider;
  let path = &entry.header.path;
  let mut version = versions(path, matches!(entry.provider, Provider::OpenCode | Provider::ZCode));
  let dependencies = match entry.provider {
    Provider::Dsh => tokn_session_dsh::storage_dependency_paths(path)?,
    Provider::Grok => tokn_session_grok::storage_dependency_paths(path)?,
    Provider::WorkBuddy => {
      let database = tokn_session_workbuddy::WorkBuddySessionSource::new(Some(root.to_owned())).database_path()?;
      version.extend(versions(&database, true));
      Vec::new()
    }
    _ => Vec::new(),
  };
  for dependency in dependencies.into_iter().filter(|dep| dep != path) {
    version.extend(versions(&dependency, false));
  }
  Ok(version)
}
