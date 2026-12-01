//! Look up the version of this Node distribution without running its executable.
use super::{matches_entrypoint, open_regular, read_manifest, read_metadata, valid_version};
use serde::Deserialize;
use std::{
  io::Read,
  path::{Path, PathBuf},
};

#[cfg(windows)]
mod windows;

#[derive(Deserialize)]
struct RuntimeManifest {
  node_path: PathBuf,
  node_binary_version: String,
}

pub(super) fn read(target: &Path) -> Option<String> {
  if !is_native_executable(target) {
    return None;
  }

  #[cfg(windows)]
  if let Some(version) = windows::product_version(target) {
    return Some(version);
  }

  let directory = target.parent()?;
  // Unix distributions put the launcher at bin/node. Windows archives commonly
  // put node.exe beside the manifest at their root.
  let prefix = if directory.file_name().is_some_and(|name| name == "bin") {
    directory.parent()?
  } else {
    directory
  };
  if let Some(manifest) = read_manifest::<RuntimeManifest>(&prefix.join("manifest.json"))
    && matches_entrypoint(prefix, &manifest.node_path, target)
    && let Some(version) = valid_version(manifest.node_binary_version)
  {
    return Some(version);
  }

  if directory == prefix || !matches!(target.file_name()?.to_str()?, "node" | "nodejs") {
    return None;
  }
  let header = read_metadata(&prefix.join("include/node/node_version.h"))?;
  header_version(std::str::from_utf8(&header).ok()?)
}

fn is_native_executable(path: &Path) -> bool {
  let Some(mut file) = open_regular(path) else {
    return false;
  };
  let mut magic = [0; 4];
  file.read_exact(&mut magic).is_ok()
    && (magic == *b"\x7fELF"
      || magic.starts_with(b"MZ")
      || matches!(
        u32::from_be_bytes(magic),
        0xfeedface | 0xcefaedfe | 0xfeedfacf | 0xcffaedfe | 0xcafebabe | 0xbebafeca | 0xcafebabf | 0xbfbafeca
      ))
}

fn header_version(header: &str) -> Option<String> {
  fn define<'a>(header: &'a str, name: &str) -> Option<&'a str> {
    let mut definitions = header.lines().filter_map(|line| {
      let mut parts = line.split_ascii_whitespace();
      if parts.next()? == "#define" && parts.next()? == name {
        Some(parts)
      } else {
        None
      }
    });
    let mut parts = definitions.next()?;
    let value = parts.next()?;
    (parts.next().is_none() && definitions.next().is_none()).then_some(value)
  }

  // Pre-release tags can be supplied by the build and omitted from the header.
  if define(header, "NODE_VERSION_IS_RELEASE")? != "1" {
    return None;
  }
  let major = define(header, "NODE_MAJOR_VERSION")?;
  let minor = define(header, "NODE_MINOR_VERSION")?;
  let patch = define(header, "NODE_PATCH_VERSION")?;
  if ![major, minor, patch]
    .iter()
    .all(|n| n.bytes().all(|b| b.is_ascii_digit()))
  {
    return None;
  }
  valid_version(format!("{major}.{minor}.{patch}"))
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::fs;

  fn header(major: &str, release: u8) -> String {
    format!(
      "#define NODE_MAJOR_VERSION {major}\n#define NODE_MINOR_VERSION 1\n#define NODE_PATCH_VERSION 2\n#define NODE_VERSION_IS_RELEASE {release}\n"
    )
  }

  fn distribution(root: &Path, name: &str, major: &str) -> PathBuf {
    let include = root.join("include/node");
    fs::create_dir_all(&include).unwrap();
    fs::write(include.join("node_version.h"), header(major, 1)).unwrap();
    fs::create_dir_all(root.join("bin")).unwrap();
    let binary = root.join("bin").join(name);
    fs::write(&binary, b"\x7fELF fixture").unwrap();
    binary.canonicalize().unwrap()
  }

  #[test]
  fn native_version_is_scoped_to_its_own_bin_directory() {
    let dir = tempfile::tempdir().unwrap();
    let first = distribution(&dir.path().join("first"), "node", "22");
    let second = distribution(&dir.path().join("second"), "node", "24");
    assert_eq!(read(&first).as_deref(), Some("22.1.2"));
    assert_eq!(read(&second).as_deref(), Some("24.1.2"));

    let renamed = first.with_file_name("dispatcher");
    fs::rename(&first, &renamed).unwrap();
    assert_eq!(read(&renamed), None);

    // A script shim can dispatch to any version.
    fs::write(&first, b"#!/bin/sh\nexit 1\n").unwrap();
    assert_eq!(read(&first), None);

    let unrelated = second
      .parent()
      .unwrap()
      .parent()
      .unwrap()
      .join("another-directory/node");
    fs::create_dir(unrelated.parent().unwrap()).unwrap();
    fs::copy(&second, &unrelated).unwrap();
    assert_eq!(read(&unrelated), None);
  }

  #[test]
  fn headers_require_unambiguous_release_numbers() {
    for value in [
      header("24", 0),
      header("24u", 1),
      header("2 + 3", 1),
      header("24", 1) + "#define NODE_MAJOR_VERSION 26\n",
    ] {
      assert_eq!(header_version(&value), None);
    }
  }

  #[test]
  fn runtime_manifest_version_must_belong_to_exact_binary() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let manifest = root.join("manifest.json");
    let binary = root.join("node.exe");
    fs::write(&binary, b"MZ fixture").unwrap();
    let declare = |path, version| {
      fs::write(
        &manifest,
        serde_json::json!({
          "node_path":path, "node_binary_version":version, "node_version":"4.0.0-vendor.1"
        })
        .to_string(),
      )
      .unwrap()
    };
    declare("node.exe", "4.0.0-rc.2");
    assert_eq!(read(&binary).as_deref(), Some("4.0.0-rc.2"));
    declare("../node.exe", "4.0.0");
    assert_eq!(read(&binary), None);
    declare("node.exe", "invalid");
    assert_eq!(read(&binary), None);
    fs::copy(&binary, root.join("wrapper.exe")).unwrap();
    declare("wrapper.exe", "4.0.0");
    assert_eq!(read(&binary), None);
  }

  #[cfg(unix)]
  #[test]
  fn inventory_follows_the_node_symlink_to_its_distribution() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = tempfile::tempdir().unwrap();
    let binary = distribution(&dir.path().join("real package"), "node", "24");
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    let shim_dir = dir.path().join("shims");
    fs::create_dir(&shim_dir).unwrap();
    let shim = shim_dir.join("node");
    symlink(&binary, &shim).unwrap();

    let store = crate::ToolStore::new(dir.path().join("tools"));
    let entry =
      crate::discovery::discover_tool(crate::ToolId::Node, &store, None, &[], None, Some(shim_dir.as_os_str()));
    assert_eq!(entry.copies.len(), 1);
    assert_eq!(entry.copies[0].path, shim);
    assert_eq!(entry.copies[0].version.as_deref(), Some("24.1.2"));
  }
}
