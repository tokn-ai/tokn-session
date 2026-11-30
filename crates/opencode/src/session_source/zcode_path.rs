use std::{
  ffi::OsString,
  fs::File,
  io::{BufReader, ErrorKind},
  path::{Path, PathBuf},
};

use serde::Deserialize;

#[derive(Default, Deserialize)]
struct UserConfig {
  #[serde(default)]
  storage: Storage,
}

#[derive(Default, Deserialize)]
struct Storage {
  #[serde(rename = "sessionDbPath")]
  session_db_path: Option<String>,
}

pub(super) fn resolve(explicit: Option<PathBuf>) -> Result<PathBuf, String> {
  if let Some(path) = explicit {
    if !path.is_dir() {
      return Ok(path);
    }
    let direct = path.join("db.sqlite");
    let nested = path.join("cli/db/db.sqlite");
    return Ok(if direct.exists() || !nested.exists() {
      direct
    } else {
      nested
    });
  }
  discover(std::env::vars_os(), std::env::home_dir())
}

fn discover(
  environment: impl IntoIterator<Item = (OsString, OsString)>,
  home: Option<PathBuf>,
) -> Result<PathBuf, String> {
  // The CLI assigns both aliases to the same setting in environment order.
  let mut setting = None;
  for (key, value) in environment {
    if key == "ZCODE_SESSION_DB_PATH" || key == "ZCODE_SESSION_DB" {
      setting = Some(value);
    }
  }
  if let Some(path) = setting.as_deref().filter(|value| !value.is_empty()) {
    return expand(Path::new(path), home.as_deref());
  }

  let home = home.ok_or("set ZCODE_SESSION_DB_PATH or --session-dir to locate ZCode sessions")?;
  let cli_dir = home.join(".zcode/cli");
  match File::open(cli_dir.join("config.json")) {
    Ok(file) => {
      let config: UserConfig = serde_json::from_reader(BufReader::new(file))
        .map_err(|error| format!("invalid ZCode user config ({error}); specify --session-dir to select a database"))?;
      if let Some(value) = config.storage.session_db_path.filter(|value| !value.is_empty()) {
        return expand(Path::new(&value), Some(&home));
      }
    }
    Err(error) if error.kind() == ErrorKind::NotFound => {}
    Err(error) => {
      return Err(format!(
        "unable to read ZCode user config ({error}); specify --session-dir"
      ));
    }
  }
  Ok(cli_dir.join("db/db.sqlite"))
}

fn expand(path: &Path, home: Option<&Path>) -> Result<PathBuf, String> {
  if path.is_absolute() {
    return Ok(path.to_owned());
  }
  if let Ok(relative) = path.strip_prefix("~")
    && !relative.as_os_str().is_empty()
  {
    return home
      .map(|home| home.join(relative))
      .ok_or_else(|| "unable to expand ZCode database path without a home directory".into());
  }
  // Native relative settings resolve against each agent's workspace. A history
  // scan has no agent workspace and must not silently inspect another database.
  Err("relative ZCode session database path requires an explicit --session-dir".into())
}

#[cfg(test)]
mod tests {
  use super::*;

  fn env(entries: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
    entries
      .iter()
      .map(|(key, value)| ((*key).into(), (*value).into()))
      .collect()
  }

  #[test]
  fn native_storage_dir_does_not_relocate_database() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let environment = env(&[("ZCODE_STORAGE_DIR", "artifacts")]);
    assert_eq!(
      discover(environment, Some(home.into())).unwrap(),
      home.join(".zcode/cli/db/db.sqlite")
    );
  }

  #[test]
  fn user_config_and_environment_follow_native_precedence() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let config = home.join(".zcode/cli/config.json");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(&config, r#"{"storage":{"sessionDbPath":"~/configured.sqlite"}}"#).unwrap();
    assert_eq!(discover([], Some(home.into())).unwrap(), home.join("configured.sqlite"));
    for (first, last) in [
      ("ZCODE_SESSION_DB_PATH", "ZCODE_SESSION_DB"),
      ("ZCODE_SESSION_DB", "ZCODE_SESSION_DB_PATH"),
    ] {
      let environment = env(&[(first, "~/first.sqlite"), (last, "~/last.sqlite")]);
      assert_eq!(
        discover(environment, Some(home.into())).unwrap(),
        home.join("last.sqlite")
      );
    }
    std::fs::write(&config, r#"{"storage":{"sessionDbPath":"workspace.sqlite"}}"#).unwrap();
    assert!(discover([], Some(home.into())).unwrap_err().contains("--session-dir"));
    std::fs::write(config, "{").unwrap();
    assert!(discover([], Some(home.into())).is_err());
    let explicit = home.join("selected.sqlite");
    assert_eq!(resolve(Some(explicit.clone())).unwrap(), explicit);
  }
}
