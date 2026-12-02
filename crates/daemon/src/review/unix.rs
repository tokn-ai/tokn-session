use super::{PathBuf, SessionPaths, io};
use sha2::{Digest, Sha256};
use std::{
  fs,
  os::unix::{
    ffi::OsStrExt,
    fs::{FileTypeExt, MetadataExt, PermissionsExt},
  },
};
use tokio::net::{UnixListener, UnixStream};

pub(super) struct Listener {
  socket: UnixListener,
  path: PathBuf,
}

fn address(paths: &SessionPaths) -> PathBuf {
  let path = paths.viewer_dir().join("desktop-review.sock");
  // sockaddr_un.sun_path fits 104 bytes on macOS and 108 on Linux.
  if path.as_os_str().as_bytes().len() < 104 {
    return path;
  }
  // A long home still has a stable short socket name. The private PID
  // registration and exclusive lock always stay in the user's storage.
  let digest = Sha256::digest(path.as_os_str().as_bytes());
  PathBuf::from(format!("/tmp/tokn-desktop-review-{digest:x}.sock"))
}

impl Listener {
  pub(super) fn bind(paths: &SessionPaths) -> io::Result<Self> {
    let path = address(paths);
    // The caller holds the exclusive registration lock. Retire only an old socket.
    match fs::symlink_metadata(&path) {
      Ok(meta) if meta.file_type().is_socket() && meta.uid() == unsafe { libc::geteuid() } => fs::remove_file(&path)?,
      Ok(_) => return Err(io::Error::other("Invalid native review socket")),
      Err(error) if error.kind() == io::ErrorKind::NotFound => {}
      Err(error) => return Err(error),
    }
    let socket = UnixListener::bind(&path)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    Ok(Self { socket, path })
  }

  pub(super) async fn accept(&mut self) -> io::Result<UnixStream> {
    self.socket.accept().await.map(|(stream, _)| stream)
  }

  pub(super) fn unpublish(&mut self) {
    let _ = fs::remove_file(&self.path);
  }
}

pub(super) async fn connect(paths: &SessionPaths) -> io::Result<UnixStream> {
  UnixStream::connect(address(paths)).await
}

pub(super) fn requester_pid(stream: &UnixStream) -> io::Result<u32> {
  let peer = stream.peer_cred()?;
  // SAFETY: geteuid has no preconditions.
  if peer.uid() != unsafe { libc::geteuid() } {
    return Err(io::Error::other("Unexpected native review user"));
  }
  peer
    .pid()
    .and_then(|pid| u32::try_from(pid).ok())
    .filter(|pid| *pid != 0)
    .ok_or_else(|| io::Error::other("Missing native review process identity"))
}

pub(super) fn reviewer_peer(stream: &UnixStream) -> io::Result<(u32, PathBuf)> {
  let pid = requester_pid(stream)?;
  #[cfg(target_os = "linux")]
  let image = PathBuf::from(format!("/proc/{pid}/exe"));
  #[cfg(target_os = "macos")]
  let image = {
    use std::{
      ffi::{CStr, OsStr},
      os::unix::ffi::OsStrExt,
    };
    let mut path = vec![0; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: the writable path buffer has the supplied size.
    let written = unsafe { libc::proc_pidpath(pid as i32, path.as_mut_ptr().cast(), path.len() as u32) };
    if written <= 0 {
      return Err(io::Error::last_os_error());
    }
    PathBuf::from(OsStr::from_bytes(
      CStr::from_bytes_until_nul(&path).map_err(io::Error::other)?.to_bytes(),
    ))
  };
  Ok((pid, image))
}
