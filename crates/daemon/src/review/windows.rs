use super::{PathBuf, SessionPaths, io};
use sha2::{Digest, Sha256};
use std::{
  ffi::OsString,
  os::windows::{
    ffi::{OsStrExt, OsStringExt},
    io::{AsRawHandle, FromRawHandle, OwnedHandle},
  },
};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions};
use windows_sys::Win32::System::{
  Pipes::{GetNamedPipeClientProcessId, GetNamedPipeServerProcessId},
  Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW},
};

fn address(paths: &SessionPaths) -> String {
  let mut digest = Sha256::new();
  for c in paths.viewer_dir().as_os_str().encode_wide() {
    digest.update(c.to_le_bytes());
  }
  format!(r"\\.\pipe\tokn-desktop-review-{:x}", digest.finalize())
}

pub(super) struct Listener {
  name: String,
  next: NamedPipeServer,
}

impl Listener {
  pub(super) fn bind(paths: &SessionPaths) -> io::Result<Self> {
    let name = address(paths);
    let next = ServerOptions::new()
      .reject_remote_clients(true)
      .first_pipe_instance(true)
      .create(&name)?;
    Ok(Self { name, next })
  }

  pub(super) async fn accept(&mut self) -> io::Result<NamedPipeServer> {
    loop {
      // A peer may open and close its instance before ConnectNamedPipe is
      // polled. Keep listening for the next live native request in that case.
      let result = self.next.connect().await;
      let next = ServerOptions::new().reject_remote_clients(true).create(&self.name)?;
      let current = std::mem::replace(&mut self.next, next);
      match result {
        Ok(()) => return Ok(current),
        Err(error) if error.raw_os_error() == Some(windows_sys::Win32::Foundation::ERROR_NO_DATA as i32) => continue,
        Err(error) => return Err(error),
      }
    }
  }

  pub(super) fn unpublish(&mut self) {}
}

pub(super) async fn connect(paths: &SessionPaths) -> io::Result<NamedPipeClient> {
  // Tokio's default SECURITY_IDENTIFICATION prevents server impersonation.
  let path = address(paths);
  tokio::time::timeout(std::time::Duration::from_secs(1), async {
    loop {
      match ClientOptions::new().open(&path) {
        Err(error) if error.raw_os_error() == Some(windows_sys::Win32::Foundation::ERROR_PIPE_BUSY as i32) => {
          tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        result => return result,
      }
    }
  })
  .await?
}

pub(super) fn requester_pid(stream: &NamedPipeServer) -> io::Result<u32> {
  let mut pid = 0;
  // SAFETY: stream owns a valid pipe handle; pid is writable.
  if unsafe { GetNamedPipeClientProcessId(stream.as_raw_handle(), &mut pid) } == 0 {
    return Err(io::Error::last_os_error());
  }
  Ok(pid)
}

pub(super) fn reviewer_peer(stream: &NamedPipeClient) -> io::Result<(u32, PathBuf)> {
  let mut pid = 0;
  // SAFETY: stream owns a valid pipe handle; pid is writable.
  if unsafe { GetNamedPipeServerProcessId(stream.as_raw_handle(), &mut pid) } == 0 {
    return Err(io::Error::last_os_error());
  }
  // SAFETY: only query access is requested, with no handle inheritance.
  let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
  if raw.is_null() {
    return Err(io::Error::last_os_error());
  }
  // SAFETY: OpenProcess returned a newly owned, valid process handle.
  let process = unsafe { OwnedHandle::from_raw_handle(raw) };
  let mut name = vec![0u16; 32768];
  let mut length = name.len() as u32;
  // SAFETY: the process handle is live and length describes the writable buffer.
  if unsafe { QueryFullProcessImageNameW(process.as_raw_handle(), 0, name.as_mut_ptr(), &mut length) } == 0 {
    return Err(io::Error::last_os_error());
  }
  Ok((pid, PathBuf::from(OsString::from_wide(&name[..length as usize]))))
}
