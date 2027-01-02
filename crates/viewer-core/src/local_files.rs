//! Open files below a trusted directory without following links in the supplied path.
#[cfg(unix)]
use std::ffi::OsStr;
use std::{
  fs::File,
  path::{Component, Path},
};

#[cfg(unix)]
pub(crate) fn open_directory(root: &Path) -> Result<File, String> {
  use std::os::unix::fs::OpenOptionsExt;
  File::options()
    .read(true)
    .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
    .open(root)
    .map_err(|_| "Could not open the source directory".into())
}

#[cfg(unix)]
pub(crate) fn open_child(directory: &File, name: &OsStr, is_directory: bool) -> Result<File, String> {
  use std::os::{
    fd::{AsRawFd, FromRawFd},
    unix::ffi::OsStrExt,
  };
  if Path::new(name).file_name() != Some(name) {
    return Err("Invalid file component".into());
  }
  let name = std::ffi::CString::new(name.as_bytes()).map_err(|_| "Invalid file name")?;
  let flags = libc::O_RDONLY
    | libc::O_CLOEXEC
    | libc::O_NOFOLLOW
    | libc::O_NONBLOCK
    | if is_directory { libc::O_DIRECTORY } else { 0 };
  // The parent stays open and name is a single component. O_NOFOLLOW
  // excludes symlinks at every step, even if the path changes during a read.
  let descriptor = unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), flags) };
  if descriptor < 0 {
    return Err("File unavailable. Check that it still exists and is not a symlink.".into());
  }
  Ok(unsafe { File::from_raw_fd(descriptor) })
}

#[cfg(unix)]
pub(crate) fn open_relative(root: &Path, path: &Path) -> Result<File, String> {
  let mut directory = open_directory(root)?;
  let mut parts = path.components().peekable();
  while let Some(part) = parts.next() {
    let Component::Normal(name) = part else {
      return Err("Invalid project file path".into());
    };
    if parts.peek().is_none() {
      return open_child(&directory, name, false);
    }
    directory = open_child(&directory, name, true)?;
  }
  Err("Missing file name".into())
}

#[cfg(windows)]
pub(crate) fn open_relative(root: &Path, path: &Path) -> Result<File, String> {
  use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
  use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
  };

  // Hold directories without delete/write sharing until the leaf is open.
  // Inspect each handle itself so a junction or symlink cannot be substituted
  // between a path-based metadata check and the actual open.
  let mut parents = Vec::new();
  let mut current = root.to_owned();
  let mut parts = path.components().peekable();
  loop {
    let mut options = File::options();
    options
      .read(true)
      .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS);
    if parts.peek().is_some() {
      options.share_mode(FILE_SHARE_READ);
    }
    let file = options.open(&current).map_err(|_| "File unavailable")?;
    let metadata = file.metadata().map_err(|_| "Could not inspect this file.")?;
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
      return Err("Previewing linked files is unavailable".into());
    }
    match parts.next() {
      None => return Ok(file),
      Some(Component::Normal(name)) if metadata.is_dir() => {
        parents.push(file);
        current.push(name);
      }
      _ => return Err("Invalid project file path".into()),
    }
  }
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn open_relative(_: &Path, _: &Path) -> Result<File, String> {
  Err("Workspace file previews are unavailable on this host.".into())
}
