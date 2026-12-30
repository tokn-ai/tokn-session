//! Host-owned preferences for inspection of provider-native records.
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tokn_session_storage::{SessionPaths, read_private_json, update_private_json};

const LIMIT: u64 = 16_384;

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReaderSettings {
  pub include_native: bool,
}

pub fn native_path(paths: &SessionPaths) -> PathBuf {
  paths.viewer_dir().join("reader.json")
}

pub fn load(path: &Path) -> Result<ReaderSettings, String> {
  Ok(read_private_json(path, LIMIT)?.unwrap_or_default())
}

pub fn save(path: &Path, settings: &ReaderSettings) -> Result<(), String> {
  update_private_json(path, LIMIT, |_: Option<ReaderSettings>| Ok(settings.clone()))?;
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::fs;

  #[test]
  fn native_records_are_opt_in_and_unknown_settings_are_not_overwritten() {
    let home = tempfile::tempdir().unwrap();
    let paths = SessionPaths::from_home(home.path());
    let path = native_path(&paths);
    assert!(!load(&path).unwrap().include_native);
    assert!(!paths.root().exists());
    let settings = ReaderSettings { include_native: true };
    save(&path, &settings).unwrap();
    assert_eq!(load(&path).unwrap(), settings);
    let unknown = r#"{"include_native":true,"endpoint":"invalid"}"#;
    fs::write(&path, unknown).unwrap();
    assert!(load(&path).is_err());
    assert!(save(&path, &settings).is_err());
    assert_eq!(fs::read_to_string(path).unwrap(), unknown);
  }

  #[cfg(unix)]
  #[test]
  fn non_private_settings_are_rejected() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let path = native_path(&SessionPaths::from_home(home.path()));
    save(&path, &ReaderSettings::default()).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(load(&path).is_err());
  }
}
