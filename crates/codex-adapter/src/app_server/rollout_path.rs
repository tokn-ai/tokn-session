use std::{
  io::ErrorKind,
  path::{Path, PathBuf},
};

/// Compare the canonical location and plain filename, including a logical
/// plain path that refers to a compressed sibling.
pub(super) fn logical_rollout_path(path: &Path) -> Option<PathBuf> {
  if !path.is_absolute() || path.to_str().is_none() || plain_name(path).is_none() {
    return None;
  }
  let resolved = match path.canonicalize() {
    Ok(path) => path,
    Err(error) if error.kind() == ErrorKind::NotFound => path.parent()?.canonicalize().ok()?.join(path.file_name()?),
    Err(_) => return None,
  };
  plain_name(&resolved)
}

/// Resolve an existing rollout file or its plain/compressed sibling. Preserve
/// the complete filename so snapshots and continuation segments stay distinct.
pub(super) fn retained_logical_rollout_path(path: &Path) -> Option<PathBuf> {
  if !path.is_absolute() || path.to_str().is_none() {
    return None;
  }
  let plain = plain_name(path)?;
  let resolved = match path.canonicalize() {
    Ok(path) => path,
    Err(error) if error.kind() == ErrorKind::NotFound => {
      let sibling = if path == plain {
        plain.with_extension("jsonl.zst")
      } else {
        plain
      };
      sibling.canonicalize().ok()?
    }
    Err(_) => return None,
  };
  if !resolved.is_file() {
    return None;
  }
  plain_name(&resolved)
}

fn plain_name(path: &Path) -> Option<PathBuf> {
  match path.extension()?.to_str()? {
    "jsonl" => Some(path.to_owned()),
    "zst" => {
      let plain = path.with_extension("");
      (plain.extension()?.to_str()? == "jsonl").then_some(plain)
    }
    _ => None,
  }
}
