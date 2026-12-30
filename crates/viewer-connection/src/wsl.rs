//! Windows discovers a distribution's private Viewer registration over wsl.exe.
//! Only the native client sees this credential. The provider socket stays in Linux.
use crate::{
  ViewerEvent,
  http::{HttpViewer, VerifyError},
  read_endpoint, validate_distribution,
};
use serde_json::Value;
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{
  io::{AsyncReadExt, AsyncWriteExt},
  process::Command,
  time::{Instant, sleep, timeout},
};
use tokio_util::sync::CancellationToken;
use tokn_session_storage::viewer_host::{MAX_ENDPOINT_BYTES, ViewerHostEndpoint};

#[cfg(windows)]
use std::path::PathBuf;

#[cfg(test)]
mod tests;

const LIST_LIMIT: u64 = 64 * 1024;

#[cfg(windows)]
fn wsl_executable() -> Result<PathBuf, String> {
  use std::{ffi::OsString, os::windows::ffi::OsStringExt};
  use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

  // Never search the working directory or PATH for the bootstrap executable.
  let mut path = [0u16; 1024];
  // SAFETY: path is writable for exactly the number of UTF-16 units passed.
  let length = unsafe { GetSystemDirectoryW(path.as_mut_ptr(), path.len() as u32) } as usize;
  if length == 0 || length >= path.len() {
    return Err("Could not locate the Windows system directory".into());
  }
  Ok(PathBuf::from(OsString::from_wide(&path[..length])).join("wsl.exe"))
}

fn command(executable: &Path) -> Command {
  let mut command = Command::new(executable);
  #[cfg(windows)]
  command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
  command
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .kill_on_drop(true);
  command
}

async fn run(mut command: Command, input: Option<&str>, limit: u64, deadline: Duration) -> Result<Vec<u8>, String> {
  if input.is_some() {
    command.stdin(Stdio::piped());
  }
  let mut child = command
    .spawn()
    .map_err(|_| "Could not start wsl.exe. Check that WSL is installed.")?;
  let mut stdout = child.stdout.take().ok_or("Could not read WSL output")?.take(limit + 1);
  let mut stdin = child.stdin.take();
  let mut bytes = Vec::new();
  let status = timeout(deadline, async {
    let write = async move {
      if let (Some(mut stdin), Some(script)) = (stdin.take(), input) {
        stdin
          .write_all(script.as_bytes())
          .await
          .map_err(|_| "Could not send the WSL bootstrap")?;
      }
      Ok::<_, &str>(())
    };
    let read = async {
      stdout
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| "Could not read WSL output")?;
      if bytes.len() as u64 > limit {
        return Err("WSL returned too much data");
      }
      child.wait().await.map_err(|_| "Could not wait for wsl.exe")
    };
    tokio::try_join!(write, read)
  })
  .await
  .map_err(|_| "Timed out waiting for WSL. Check the distribution in a terminal.")??
  .1;
  // Never log stdout or stderr. The registration contains a bearer token.
  if !status.success() {
    return Err(
      match (input.is_some(), status.code()) {
        (false, _) => "Could not list WSL distributions. Check wsl.exe --list --quiet in a terminal.",
        (true, Some(74)) => {
          "Install tokn-session in this distribution or run tokn-session daemon there, then reconnect."
        }
        (true, Some(75)) => {
          "Could not start Tokn in WSL. Run tokn-session daemon start in the distribution to check its installation."
        }
        _ => "Could not open the WSL distribution. Check its default user and try again.",
      }
      .into(),
    );
  }
  Ok(bytes)
}

fn parse_distributions(bytes: &[u8]) -> Result<Vec<String>, String> {
  const INVALID: &str = "WSL returned an invalid distribution list";
  // Redirected output is UTF-16LE on older WSL releases. WSL_UTF8 and
  // newer releases can produce UTF-8 instead.
  let text = if bytes.starts_with(&[0xff, 0xfe]) || bytes.contains(&0) {
    if !bytes.len().is_multiple_of(2) {
      return Err(INVALID.into());
    }
    String::from_utf16(
      &bytes
        .chunks_exact(2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .collect::<Vec<_>>(),
    )
    .map_err(|_| INVALID)?
  } else {
    std::str::from_utf8(bytes).map_err(|_| INVALID)?.to_owned()
  };
  let mut names = Vec::new();
  for name in text
    .trim_start_matches('\u{feff}')
    .lines()
    .filter(|name| !name.is_empty())
  {
    validate_distribution(name)?;
    if !names.iter().any(|saved| saved == name) {
      names.push(name.to_owned());
    }
  }
  Ok(names)
}

async fn list(executable: &Path) -> Result<Vec<String>, String> {
  let mut process = command(executable);
  process.args(["--list", "--quiet"]).env("WSL_UTF8", "1");
  parse_distributions(&run(process, None, LIST_LIMIT, Duration::from_secs(10)).await?)
}

#[cfg(windows)]
pub async fn distributions() -> Result<Vec<String>, String> {
  list(&wsl_executable()?).await
}

fn bootstrap_script() -> String {
  // Scripts are part of this build. No distribution, path or other input
  // from the webview is interpolated into the shell program.
  concat!(
    include_str!("remote/private.sh"),
    "\n",
    include_str!("remote/wsl.sh"),
    "\n",
    include_str!("remote/registration.sh"),
    "\n",
  )
  .replace("\r\n", "\n")
}

async fn bootstrap(executable: &Path, distribution: &str, script: &str) -> Result<ViewerHostEndpoint, String> {
  validate_distribution(distribution)?;
  if !list(executable).await?.iter().any(|name| name == distribution) {
    return Err("This WSL distribution is no longer installed. Choose another distribution in Machines.".into());
  }
  let mut process = command(executable);
  process.args(["--distribution", distribution, "--cd", "~", "--exec", "/bin/sh", "-s"]);
  let bytes = run(process, Some(script), MAX_ENDPOINT_BYTES, Duration::from_secs(45)).await?;
  if bytes.is_empty() {
    return Err("No private Tokn Viewer endpoint was found. Check the WSL user's home directory and daemon.".into());
  }
  read_endpoint(&bytes)
}

pub struct WslViewer {
  http: HttpViewer,
  closed: CancellationToken,
}

impl WslViewer {
  #[cfg(windows)]
  pub async fn connect(distribution: &str) -> Result<Self, String> {
    Self::open(bootstrap(&wsl_executable()?, distribution, &bootstrap_script()).await?).await
  }

  async fn open(endpoint: ViewerHostEndpoint) -> Result<Self, String> {
    let http = HttpViewer::Wsl {
      port: endpoint.port,
      token: endpoint.token,
    };
    // Windows can take a moment to forward a newly bound WSL listener.
    // Readiness is the only request we retry.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
      match http.verify(&endpoint.instance_id).await {
        Ok(()) => break,
        Err(VerifyError::Unavailable(_)) if Instant::now() < deadline => sleep(Duration::from_millis(250)).await,
        Err(error) => return Err(error.to_string()),
      }
    }
    Ok(Self {
      http,
      closed: CancellationToken::new(),
    })
  }

  pub async fn request(&self, command: &str, payload: Value) -> Result<Value, String> {
    tokio::select! {
      biased;
      _ = self.closed.cancelled() => Err("WSL connection closed".into()),
      result = self.http.request(command, payload) => result,
    }
  }

  pub async fn subscribe(
    &self,
    subscription_prefix: &str,
    handler: impl FnMut(ViewerEvent) -> Result<(), String> + Send,
    cancel: CancellationToken,
  ) -> Result<(), String> {
    tokio::select! {
      biased;
      _ = self.closed.cancelled() => Ok(()),
      _ = cancel.cancelled() => Ok(()),
      result = self.http.subscribe(subscription_prefix, handler) => result,
    }
  }

  pub fn close(&self) {
    self.closed.cancel();
  }
}
