use std::{
  fs::{self, File, OpenOptions},
  io::{self, Read},
  path::{Component, Path, PathBuf},
};

const EXPANDED_LIMIT: u64 = 2 * 1024 * 1024 * 1024;
const ENTRY_LIMIT: usize = 16_384;
const DEPTH_LIMIT: usize = 64;

pub(super) fn unpack(archive: &Path, asset: &str, destination: &Path) -> Result<(), String> {
  fs::create_dir(destination).map_err(|_| "Could not create tool package storage")?;
  let file = File::open(archive).map_err(|_| "Could not open the verified tool archive")?;
  if asset.ends_with(".zip") {
    extract_zip(file, destination)?;
  } else if asset.ends_with(".tar.gz") {
    extract_tar(file, destination)?;
  } else {
    return Err("Unsupported official tool package format".into());
  }
  sync_directories(destination)
}

fn archive_path(path: &Path) -> Result<PathBuf, String> {
  if path.to_string_lossy().contains(['\\', ':']) {
    return Err("The tool archive contains an unsafe path".into());
  }
  let mut clean = PathBuf::new();
  for component in path.components() {
    match component {
      Component::Normal(part) if supported_component(part) => clean.push(part),
      Component::CurDir => {}
      _ => return Err("The tool archive contains an unsafe path".into()),
    }
  }
  if clean.components().count() > DEPTH_LIMIT {
    return Err("The tool archive contains too many nested directories".into());
  }
  Ok(clean)
}

fn supported_component(part: &std::ffi::OsStr) -> bool {
  if !cfg!(windows) {
    return true;
  }
  let name = part.to_string_lossy();
  if name.ends_with([' ', '.']) {
    return false;
  }
  let prefix = name.split('.').next().unwrap_or_default().to_ascii_uppercase();
  !matches!(prefix.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
    && !["COM", "LPT"].iter().any(|reserved| {
      prefix.strip_prefix(reserved).is_some_and(|suffix| {
        matches!(
          suffix,
          "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
        )
      })
    })
}

fn count_bytes(expanded: &mut u64, size: u64) -> Result<(), String> {
  *expanded = expanded
    .checked_add(size)
    .filter(|total| *total <= EXPANDED_LIMIT)
    .ok_or("The expanded tool archive exceeds its size limit")?;
  Ok(())
}

fn extract_zip(file: File, destination: &Path) -> Result<(), String> {
  let mut zip = zip::ZipArchive::new(file).map_err(|_| "The tool ZIP archive is invalid")?;
  if zip.len() > ENTRY_LIMIT {
    return Err("The tool archive contains too many entries".into());
  }
  let mut expanded = 0;
  for index in 0..zip.len() {
    let mut entry = zip.by_index(index).map_err(|_| "Could not read a tool ZIP entry")?;
    let path = archive_path(Path::new(
      entry.name().map_err(|_| "The tool ZIP entry name is invalid")?.as_ref(),
    ))?;
    let mode = entry.unix_mode().unwrap_or(0);
    let kind = mode & 0o170000;
    if !matches!(kind, 0 | 0o100000 | 0o040000) {
      return Err("The tool ZIP contains a link or unsupported file type".into());
    }
    let size = entry.size();
    count_bytes(&mut expanded, size)?;
    if entry.is_dir() {
      fs::create_dir_all(destination.join(path)).map_err(|_| "Could not create a tool package directory")?;
    } else {
      copy_file(&mut entry, &destination.join(path), size, mode)?;
    }
  }
  Ok(())
}

struct ArchiveReader<R> {
  reader: R,
  remaining: u64,
}

impl<R: Read> Read for ArchiveReader<R> {
  fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
    let limit = buffer.len().min(self.remaining.saturating_add(1) as usize);
    let length = self.reader.read(&mut buffer[..limit])?;
    if length as u64 > self.remaining {
      return Err(io::Error::other("The expanded tool archive exceeds its size limit"));
    }
    self.remaining -= length as u64;
    Ok(length)
  }
}

fn extract_tar(file: File, destination: &Path) -> Result<(), String> {
  // This also bounds extension records and padding consumed inside the parser.
  let mut tar = tar::Archive::new(ArchiveReader {
    reader: flate2::read::GzDecoder::new(file),
    remaining: EXPANDED_LIMIT,
  });
  let mut links = Vec::new();
  let mut expanded = 0;
  for (index, entry) in tar
    .entries()
    .map_err(|_| "The tool tar archive is invalid")?
    .enumerate()
  {
    if index >= ENTRY_LIMIT {
      return Err("The tool archive contains too many entries".into());
    }
    let mut entry = entry.map_err(|_| "Could not read a tool archive entry")?;
    let path = archive_path(&entry.path().map_err(|_| "The tool archive path is invalid")?)?;
    let kind = entry.header().entry_type();
    let size = entry.size();
    count_bytes(&mut expanded, size)?;
    if kind.is_dir() {
      fs::create_dir_all(destination.join(path)).map_err(|_| "Could not create a tool package directory")?;
    } else if kind.is_file() {
      let mode = entry.header().mode().unwrap_or(0o644);
      copy_file(&mut entry, &destination.join(path), size, mode)?;
    } else if kind.is_symlink() {
      let target = entry
        .link_name()
        .map_err(|_| "Invalid tool archive link")?
        .ok_or("Missing tool archive link target")?
        .into_owned();
      validate_link(&path, &target)?;
      links.push((path, target));
    } else {
      return Err("The tool archive contains an unsupported file type".into());
    }
  }
  // Install links only once all regular paths have been written, so extraction
  // never follows a link into another directory while creating package files.
  install_links(destination, &links)
}

fn validate_link(path: &Path, target: &Path) -> Result<(), String> {
  let invalid = || "The tool archive contains a link outside its package".to_owned();
  if path.as_os_str().is_empty() || target.as_os_str().is_empty() || target.to_string_lossy().contains(['\\', ':']) {
    return Err(invalid());
  }
  let mut depth = path.components().count() - 1;
  for component in target.components() {
    match component {
      Component::Normal(part) if supported_component(part) => depth += 1,
      Component::CurDir => {}
      Component::ParentDir if depth > 0 => depth -= 1,
      _ => return Err(invalid()),
    }
    if depth > DEPTH_LIMIT {
      return Err(invalid());
    }
  }
  if depth == 0 {
    return Err(invalid());
  }
  Ok(())
}

fn install_links(root: &Path, links: &[(PathBuf, PathBuf)]) -> Result<(), String> {
  #[cfg(unix)]
  {
    for (path, target) in links {
      let destination = root.join(path);
      // Do not create links through parent aliases from this archive.
      let mut parent = PathBuf::from(root);
      for component in path.parent().unwrap_or(Path::new("")).components() {
        parent.push(component);
        if !fs::symlink_metadata(&parent).is_ok_and(|metadata| metadata.is_dir() && !metadata.is_symlink()) {
          return Err("The tool archive contains an invalid link parent".into());
        }
      }
      std::os::unix::fs::symlink(target, destination).map_err(|_| "Could not create a tool package link")?;
    }
    let root = root
      .canonicalize()
      .map_err(|_| "Could not validate tool package links")?;
    for (path, _) in links {
      if !root
        .join(path)
        .canonicalize()
        .is_ok_and(|target| target.starts_with(&root))
      {
        return Err("The tool archive contains an unresolved or escaping link".into());
      }
    }
  }
  #[cfg(not(unix))]
  {
    let _ = root;
    if !links.is_empty() {
      return Err("This host cannot install tool archives containing symbolic links".into());
    }
  }
  Ok(())
}

fn copy_file(reader: impl Read, target: &Path, size: u64, mode: u32) -> Result<(), String> {
  if let Some(parent) = target.parent() {
    fs::create_dir_all(parent).map_err(|_| "Could not create a tool package directory")?;
  }
  let mut options = OpenOptions::new();
  options.write(true).create_new(true);
  #[cfg(unix)]
  {
    use std::os::unix::fs::OpenOptionsExt;
    options.mode(if mode & 0o111 == 0 { 0o600 } else { 0o700 });
  }
  #[cfg(not(unix))]
  let _ = mode;
  let mut file = options
    .open(target)
    .map_err(|_| "The tool archive contains a duplicate or invalid file")?;
  let actual =
    io::copy(&mut reader.take(size.saturating_add(1)), &mut file).map_err(|_| "Could not unpack tool archive data")?;
  if actual != size {
    return Err("A tool archive entry does not match its declared size".into());
  }
  file
    .sync_all()
    .map_err(|_| "Could not persist unpacked tool package data".into())
}

pub(super) fn mark_executable(path: &Path) -> Result<(), String> {
  #[cfg(unix)]
  {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
      .map_err(|_| "Could not make the tool entrypoint executable")?;
  }
  #[cfg(not(unix))]
  let _ = path;
  Ok(())
}

fn sync_directories(path: &Path) -> Result<(), String> {
  #[cfg(unix)]
  {
    for entry in fs::read_dir(path).map_err(|_| "Could not inspect the extracted tool package")? {
      let entry = entry.map_err(|_| "Could not inspect the extracted tool package")?;
      if entry
        .file_type()
        .map_err(|_| "Could not inspect the extracted tool package")?
        .is_dir()
      {
        sync_directories(&entry.path())?;
      }
    }
    File::open(path)
      .and_then(|directory| directory.sync_all())
      .map_err(|_| "Could not persist the extracted tool package")?;
  }
  #[cfg(not(unix))]
  let _ = path;
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn lexical_archive_paths_and_links_stay_inside_the_package() {
    assert_eq!(archive_path(Path::new("./bin/codex")).unwrap(), Path::new("bin/codex"));
    for path in ["/outside", "a/../../outside", "C:\\outside", "foo\\..\\outside"] {
      assert!(archive_path(Path::new(path)).is_err());
    }
    assert!(validate_link(Path::new("bin/codex"), Path::new("../CodexCLI.app/codex")).is_ok());
    assert!(validate_link(Path::new("bin/codex"), Path::new("../../outside")).is_err());
    assert!(validate_link(Path::new("bin/codex"), Path::new("/outside")).is_err());
  }

  #[cfg(unix)]
  #[test]
  fn extraction_keeps_the_bundled_executable_and_its_in_package_link() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("fixture.tar.gz");
    let file = File::create(&path).unwrap();
    let mut archive = tar::Builder::new(flate2::write::GzEncoder::new(file, flate2::Compression::default()));
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o755);
    header.set_size(3);
    header.set_cksum();
    archive
      .append_data(&mut header, "CodexCLI.app/Contents/MacOS/codex", &b"bin"[..])
      .unwrap();
    let mut directory_header = tar::Header::new_gnu();
    directory_header.set_entry_type(tar::EntryType::Directory);
    directory_header.set_mode(0o755);
    directory_header.set_size(0);
    directory_header.set_cksum();
    archive.append_data(&mut directory_header, "bin", io::empty()).unwrap();
    let mut link = tar::Header::new_gnu();
    link.set_entry_type(tar::EntryType::Symlink);
    link.set_mode(0o755);
    link.set_size(0);
    archive
      .append_link(&mut link, "bin/codex", "../CodexCLI.app/Contents/MacOS/codex")
      .unwrap();
    archive.into_inner().unwrap().finish().unwrap();

    let payload = directory.path().join("package");
    unpack(&path, "codex-package-fixture.tar.gz", &payload).unwrap();
    assert!(payload.join("bin/codex").is_symlink());
    assert_eq!(fs::read(payload.join("bin/codex")).unwrap(), b"bin");
  }
}
