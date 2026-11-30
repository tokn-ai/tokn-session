use std::{
  fs::File,
  io::Read,
  path::{Component, Path, PathBuf},
};
use tokn_session_core::FileSessionCatalog;

pub(crate) const MAX_SOURCE_BYTES: usize = 128 * 1024 * 1024;
pub(crate) const MAX_SUMMARY_BYTES: usize = 1024 * 1024;
const MAX_CATALOG_ENTRIES: usize = 100_000;

pub fn default_session_root() -> Result<PathBuf, String> {
  let home = std::env::var_os("GROK_HOME")
    .filter(|value| !value.is_empty())
    .map(PathBuf::from)
    .or_else(|| dirs::home_dir().map(|home| home.join(".grok")))
    .ok_or("could not resolve Grok's home directory")?;
  Ok(home.join("sessions"))
}

/// Matches the pinned native `xai_grok_config::encode_cwd_dirname`.
pub fn encode_cwd_dirname(cwd: &str) -> String {
  let encoded = urlencoding::encode(cwd);
  if encoded.len() <= 255 {
    return encoded.into_owned();
  }
  let leaf = Path::new(cwd)
    .file_name()
    .and_then(|name| name.to_str())
    .unwrap_or("workspace");
  let mut slug = String::new();
  let mut previous_dash = false;
  for character in leaf.to_lowercase().chars() {
    if character.is_ascii_alphanumeric() {
      slug.push(character);
      previous_dash = false;
    } else if !previous_dash {
      slug.push('-');
      previous_dash = true;
    }
  }
  let slug: String = slug.trim_matches('-').chars().take(40).collect();
  let slug = if slug.is_empty() { "workspace" } else { &slug };
  format!("{slug}-{}", &blake3::hash(cwd.as_bytes()).to_hex()[..16])
}

pub(crate) fn valid_id(id: &str) -> bool {
  !id.is_empty()
    && id.len() <= 255
    && !id.contains(['/', '\\'])
    && !id.chars().any(char::is_control)
    && matches!(Path::new(id).components().next(), Some(Component::Normal(_)))
    && Path::new(id).components().count() == 1
}

/// `root` is the sessions directory, not GROK_HOME. Does not create anything.
pub fn session_path(root: &Path, cwd: &Path, id: &str) -> Result<PathBuf, String> {
  if !valid_id(id) {
    return Err("invalid Grok session ID".into());
  }
  let cwd = cwd.to_str().ok_or("Grok working directory is not UTF-8")?;
  Ok(root.join(encode_cwd_dirname(cwd)).join(id).join("updates.jsonl"))
}

pub(crate) fn primary_path(path: &Path) -> Result<PathBuf, String> {
  if path.is_dir() {
    return Ok(path.join("updates.jsonl"));
  }
  match path.file_name().and_then(|name| name.to_str()) {
    Some("updates.jsonl") => Ok(path.to_owned()),
    Some("summary.json") => Ok(path.with_file_name("updates.jsonl")),
    _ => Err("expected a Grok session directory, summary.json, or updates.jsonl".into()),
  }
}

pub fn storage_dependency_paths(path: &Path) -> Result<Vec<PathBuf>, String> {
  let primary = primary_path(path)?;
  Ok(vec![primary.clone(), primary.with_file_name("summary.json")])
}

pub(crate) fn read_bounded(path: &Path, max_bytes: usize) -> Result<Vec<u8>, String> {
  let metadata = std::fs::symlink_metadata(path).map_err(|error| format!("could not inspect Grok source: {error}"))?;
  if !metadata.file_type().is_file() {
    return Err("Grok source must be a regular file".into());
  }
  if metadata.len() > max_bytes as u64 {
    return Err("Grok source exceeds the snapshot size limit".into());
  }
  let mut bytes = Vec::new();
  File::open(path)
    .and_then(|file| file.take(max_bytes.saturating_add(1) as u64).read_to_end(&mut bytes))
    .map_err(|error| format!("could not read Grok source: {error}"))?;
  if bytes.len() > max_bytes {
    return Err("Grok source exceeds the snapshot size limit".into());
  }
  Ok(bytes)
}

pub(crate) fn catalog(root: &Path) -> FileSessionCatalog {
  let mut output = FileSessionCatalog {
    paths: Vec::new(),
    complete: true,
  };
  let mut visited = 0;
  collect(root, 0, &mut visited, &mut output);
  output.paths.sort();
  output
}

fn collect(directory: &Path, depth: usize, visited: &mut usize, output: &mut FileSessionCatalog) {
  let entries = match std::fs::read_dir(directory) {
    Ok(entries) => entries,
    Err(error) if error.kind() == std::io::ErrorKind::NotFound && depth == 0 => return,
    Err(_) => {
      output.complete = false;
      return;
    }
  };
  for entry in entries {
    *visited += 1;
    if *visited > MAX_CATALOG_ENTRIES {
      output.complete = false;
      return;
    }
    let Ok(entry) = entry else {
      output.complete = false;
      continue;
    };
    let Ok(kind) = entry.file_type() else {
      output.complete = false;
      continue;
    };
    if kind.is_symlink() {
      output.complete = false;
      continue;
    }
    if depth < 2 && kind.is_dir() {
      collect(&entry.path(), depth + 1, visited, output);
    }
    if depth == 2 && kind.is_file() && entry.file_name() == "summary.json" {
      output.paths.push(entry.path().with_file_name("updates.jsonl"));
    }
  }
}
