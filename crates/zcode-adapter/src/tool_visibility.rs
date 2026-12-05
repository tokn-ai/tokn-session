//! Bind an exact version banner to the configured runtime entrypoint.
use super::{InteractionError, LaunchOptions, transport::configured_command};
use std::{
  fs,
  path::{Path, PathBuf},
  process::Stdio,
  time::{Duration, SystemTime},
};
use tokio::io::AsyncReadExt;
use tokn_zcode_protocol::rpc::{TESTED_TOOL_VISIBILITY_VERSION, supports_tool_visibility_banner};

// The launcher may load the bundled Node CLI before it can print the banner.
pub(super) const VERSION_DEADLINE: Duration = Duration::from_secs(10);
const REAP_DEADLINE: Duration = Duration::from_secs(1);
const MAX_BANNER: u64 = 64;

pub(super) struct LaunchFiles {
  executable: LaunchFile,
  bundle: Option<LaunchFile>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Verification {
  Verified,
  Incompatible,
  Unconfirmed,
}

impl Verification {
  pub(super) fn require(self, feature: &str) -> Result<(), InteractionError> {
    match self {
      Self::Verified => Ok(()),
      Self::Incompatible => Err(InteractionError::unsupported(format!(
        "This ZCode runtime does not support verified {feature}"
      ))),
      Self::Unconfirmed => Err(InteractionError::unavailable(format!(
        "Could not verify the ZCode CLI version for {feature}"
      ))),
    }
  }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Probe {
  Complete(Verification),
  TimedOutReaped,
}

impl Probe {
  pub(super) fn verification(self) -> Verification {
    match self {
      Self::Complete(verification) => verification,
      Self::TimedOutReaped => Verification::Unconfirmed,
    }
  }
}

#[derive(Eq, PartialEq)]
struct LaunchFile {
  configured: PathBuf,
  canonical: PathBuf,
  length: u64,
  modified: SystemTime,
  #[cfg(unix)]
  device: u64,
  #[cfg(unix)]
  inode: u64,
}

impl LaunchFile {
  fn read(path: &Path) -> Option<Self> {
    let canonical = path.canonicalize().ok()?;
    let metadata = fs::metadata(&canonical).ok()?;
    if !metadata.is_file() {
      return None;
    }
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    Some(Self {
      configured: path.to_owned(),
      canonical,
      length: metadata.len(),
      modified: metadata.modified().ok()?,
      #[cfg(unix)]
      device: metadata.dev(),
      #[cfg(unix)]
      inode: metadata.ino(),
    })
  }

  fn matches(&self) -> bool {
    Self::read(&self.configured).as_ref() == Some(self)
  }
}

impl LaunchFiles {
  pub(super) fn read(options: &LaunchOptions) -> Result<Self, Verification> {
    if !options.executable.is_absolute() {
      return Err(Verification::Incompatible);
    }
    let executable = LaunchFile::read(&options.executable).ok_or(Verification::Unconfirmed)?;
    let bundle = match options.arguments.as_slice() {
      [] => None,
      [bundle] if options.executable.file_stem().is_some_and(|name| name == "node") => {
        let bundle = Path::new(bundle);
        if bundle.file_name().is_none_or(|name| name != "zcode.cjs") {
          return Err(Verification::Incompatible);
        }
        let bundle = if bundle.is_absolute() {
          bundle.to_owned()
        } else {
          options.directory.join(bundle)
        };
        Some(LaunchFile::read(&bundle).ok_or(Verification::Unconfirmed)?)
      }
      // Other prefixes can interpret or ignore --version. Their existing
      // app-server operations do not require this feature's attestation.
      _ => return Err(Verification::Incompatible),
    };
    Ok(Self { executable, bundle })
  }

  pub(super) fn matches(&self) -> bool {
    self.executable.matches() && self.bundle.as_ref().is_none_or(LaunchFile::matches)
  }

  pub(super) async fn probe(&self, options: &LaunchOptions, deadline: Duration) -> Probe {
    if !self.matches() {
      return Probe::Complete(Verification::Unconfirmed);
    }
    let Ok(mut child) = configured_command(options)
      .arg("--version")
      .stdin(Stdio::null())
      .stdout(Stdio::piped())
      .stderr(Stdio::null())
      .kill_on_drop(true)
      .spawn()
    else {
      return Probe::Complete(Verification::Unconfirmed);
    };
    let mut stdout = child
      .stdout
      .take()
      .expect("configured CLI version stdout")
      .take(MAX_BANNER + 1);
    let mut buffer = Vec::new();
    let result = tokio::time::timeout(deadline, async {
      let read = stdout.read_to_end(&mut buffer).await;
      drop(stdout);
      if read.is_err() {
        return Verification::Unconfirmed;
      }
      match child.wait().await {
        Ok(status) if status.success() && supports_tool_visibility_banner(&buffer) => Verification::Verified,
        Ok(status) if status.success() => Verification::Incompatible,
        _ => Verification::Unconfirmed,
      }
    })
    .await;
    let outcome = match result {
      Ok(Verification::Verified) => Probe::Complete(Verification::Verified),
      Ok(verification) => {
        reap(&mut child).await;
        Probe::Complete(verification)
      }
      Err(_) => {
        // A failed invocation gives no version evidence. Output that cannot
        // become a supported banner also rules out retry, even without EOF.
        let status = child.try_wait();
        let reaped = reap(&mut child).await;
        match status {
          Ok(Some(status)) if !status.success() => Probe::Complete(Verification::Unconfirmed),
          _ if !can_complete_banner(&buffer) => Probe::Complete(Verification::Incompatible),
          Ok(_) if reaped => Probe::TimedOutReaped,
          _ => Probe::Complete(Verification::Unconfirmed),
        }
      }
    };
    if self.matches() {
      outcome
    } else {
      Probe::Complete(Verification::Unconfirmed)
    }
  }
}

fn can_complete_banner(bytes: &[u8]) -> bool {
  let version = TESTED_TOOL_VISIBILITY_VERSION.as_bytes();
  let (prefix, suffix) = bytes.split_at(bytes.len().min(version.len()));
  version.starts_with(prefix) && matches!(suffix, b"" | b"\r" | b"\n" | b"\r\n")
}

async fn reap(child: &mut tokio::process::Child) -> bool {
  let _ = child.start_kill();
  matches!(tokio::time::timeout(REAP_DEADLINE, child.wait()).await, Ok(Ok(_)))
}

#[cfg(all(test, unix))]
mod tests;
