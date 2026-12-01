//! Read release metadata for the discovered executable without invoking it.
mod node;

use crate::ToolId;
use serde::{Deserialize, de::DeserializeOwned};
use std::{
  collections::BTreeMap,
  fs::{self, OpenOptions},
  io::Read,
  path::{Component, Path, PathBuf},
};

const METADATA_LIMIT: u64 = 64 * 1024;
const MAX_ANCESTORS: usize = 5;

#[derive(Deserialize)]
struct Package {
  name: String,
  version: String,
  bin: Bins,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Bins {
  Single(PathBuf),
  Named(BTreeMap<String, PathBuf>),
}

#[derive(Deserialize)]
struct CodexPackage {
  entrypoint: PathBuf,
  version: String,
}

/// The caller has already resolved the launcher symlink for copy identity.
pub(crate) fn read(tool: ToolId, target: &Path) -> Option<String> {
  let packages: &[&str] = match tool {
    ToolId::Codex => &["@openai/codex"],
    ToolId::OpenCode => &["opencode-ai"],
    ToolId::Pi => &["@earendil-works/pi-coding-agent", "@mariozechner/pi-coding-agent"],
    ToolId::Dsh => &["@deepseek-ai/dsh"],
    ToolId::Qoder => &["@qoder-ai/qodercli"],
    ToolId::Node => return node::read(target),
    ToolId::Npm => &["npm"],
    _ => return None,
  };
  for directory in target.parent()?.ancestors().take(MAX_ANCESTORS) {
    if tool == ToolId::Codex
      && let Some(manifest) = read_manifest::<CodexPackage>(&directory.join("codex-package.json"))
      && matches_entrypoint(directory, &manifest.entrypoint, target)
      && let Some(version) = valid_version(manifest.version)
    {
      return Some(version);
    }
    let Some(package) = read_manifest::<Package>(&directory.join("package.json")) else {
      continue;
    };
    if !packages.contains(&package.name.as_str()) {
      continue;
    }
    let command_matches = |command: &str| command == tool.command() || (tool == ToolId::Qoder && command == "qoder");
    let matched = match package.bin {
      // npm's string shorthand declares a command with the unscoped package name.
      Bins::Single(path) => {
        package.name.rsplit('/').next().is_some_and(command_matches) && matches_entrypoint(directory, &path, target)
      }
      Bins::Named(bins) => bins
        .iter()
        .any(|(name, path)| command_matches(name) && matches_entrypoint(directory, path, target)),
    };
    if matched {
      return valid_version(package.version);
    }
  }
  None
}

fn valid_version(version: String) -> Option<String> {
  (version.len() <= 128 && semver::Version::parse(&version).is_ok()).then_some(version)
}

fn matches_entrypoint(directory: &Path, entrypoint: &Path, target: &Path) -> bool {
  entrypoint
    .components()
    .all(|part| matches!(part, Component::CurDir | Component::Normal(_)))
    && directory
      .join(entrypoint)
      .canonicalize()
      .is_ok_and(|path| path == target)
}

fn open_regular(path: &Path) -> Option<fs::File> {
  if !fs::symlink_metadata(path).ok()?.is_file() {
    return None;
  }
  let mut options = OpenOptions::new();
  options.read(true);
  #[cfg(unix)]
  {
    use std::os::unix::fs::OpenOptionsExt;
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
  }
  let file = options.open(path).ok()?;
  file.metadata().ok()?.is_file().then_some(file)
}

fn read_metadata(path: &Path) -> Option<Vec<u8>> {
  let file = open_regular(path)?;
  let metadata = file.metadata().ok()?;
  if metadata.len() > METADATA_LIMIT {
    return None;
  }
  let mut bytes = Vec::with_capacity(metadata.len() as usize);
  file.take(METADATA_LIMIT + 1).read_to_end(&mut bytes).ok()?;
  if bytes.len() as u64 > METADATA_LIMIT {
    return None;
  }
  Some(bytes)
}

fn read_manifest<T: DeserializeOwned>(path: &Path) -> Option<T> {
  serde_json::from_slice(&read_metadata(path)?).ok()
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  fn entrypoint(root: &Path, relative: &str) -> PathBuf {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, b"fixture executable, never run").unwrap();
    path.canonicalize().unwrap()
  }

  #[test]
  fn npm_version_belongs_to_the_named_package_and_the_matching_command() {
    let dir = tempfile::tempdir().unwrap();
    let npm = entrypoint(dir.path(), "bin/npm-cli.js");
    let npx = entrypoint(dir.path(), "bin/npx-cli.js");
    let manifest = dir.path().join("package.json");
    let mut package = json!({"name":"npm","version":"11.0.1","bin":{"npm":"./bin/npm-cli.js","npx":"bin/npx-cli.js"}});
    fs::write(&manifest, package.to_string()).unwrap();
    assert_eq!(read(ToolId::Npm, &npm).as_deref(), Some("11.0.1"));
    assert_eq!(read(ToolId::Npm, &npx), None);
    assert_eq!(read(ToolId::Pi, &npm), None);

    package["bin"] = json!("bin/npm-cli.js");
    fs::write(&manifest, package.to_string()).unwrap();
    assert_eq!(read(ToolId::Npm, &npm).as_deref(), Some("11.0.1"));
    package["name"] = json!("unrelated");
    fs::write(&manifest, package.to_string()).unwrap();
    assert_eq!(read(ToolId::Npm, &npm), None);
  }

  #[test]
  fn codex_manifest_matches_a_single_entrypoint() {
    let dir = tempfile::tempdir().unwrap();
    let target = entrypoint(dir.path(), "bin/codex");
    let sibling = entrypoint(dir.path(), "bin/codex-helper");
    fs::write(
      dir.path().join("codex-package.json"),
      r#"{"version":"0.171.0-alpha.1","entrypoint":"bin/codex"}"#,
    )
    .unwrap();
    assert_eq!(read(ToolId::Codex, &target).as_deref(), Some("0.171.0-alpha.1"));
    assert_eq!(read(ToolId::Codex, &sibling), None);
    assert_eq!(read(ToolId::Git, &target), None);
  }

  #[test]
  fn lookup_bounds_size_depth_and_package_paths() {
    let dir = tempfile::tempdir().unwrap();
    let relative = "one/two/three/four/five/six/cli.js";
    let target = entrypoint(dir.path(), relative);
    let make = |bin: &str| json!({"name":"@deepseek-ai/dsh","version":"1.0.0","bin":{"dsh":bin}}).to_string();
    fs::write(dir.path().join("package.json"), make(relative)).unwrap();
    assert_eq!(read(ToolId::Dsh, &target), None);

    let manifest = target.parent().unwrap().join("package.json");
    fs::write(&manifest, make("../six/cli.js")).unwrap();
    assert_eq!(read(ToolId::Dsh, &target), None);
    fs::write(&manifest, make("cli.js") + &" ".repeat(METADATA_LIMIT as usize)).unwrap();
    assert_eq!(read(ToolId::Dsh, &target), None);
    fs::write(&manifest, make("cli.js").replace("1.0.0", "not a version")).unwrap();
    assert_eq!(read(ToolId::Dsh, &target), None);
  }

  #[cfg(unix)]
  #[test]
  fn bundled_launcher_uses_target_package_metadata_without_executing_it() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("bundle");
    let target = entrypoint(&root, "packages/pi/dist/cli.js");
    fs::set_permissions(&target, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(
      root.join("packages/pi/package.json"),
      r#"{"name":"@earendil-works/pi-coding-agent","version":"1.2.3","bin":{"pi":"dist/cli.js"}}"#,
    )
    .unwrap();
    symlink(&target, root.join("pi")).unwrap();
    let store = crate::ToolStore::new(dir.path().join("store"));
    let inventory = crate::discover(&store, Some(&root), &[]);
    let pi = inventory.tools.iter().find(|entry| entry.id == "pi").unwrap();
    let copy = pi.copies.iter().find(|copy| copy.path == root.join("pi")).unwrap();
    assert_eq!(copy.source, crate::ToolSource::Bundled);
    assert_eq!(copy.version.as_deref(), Some("1.2.3"));
  }
}
