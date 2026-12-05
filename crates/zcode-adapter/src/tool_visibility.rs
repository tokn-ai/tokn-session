//! Bind an exact version banner to the configured runtime entrypoint.
use super::{LaunchOptions, transport::configured_command};
use std::{
  fs,
  path::{Path, PathBuf},
  process::Stdio,
  time::{Duration, SystemTime},
};
use tokio::io::AsyncReadExt;
use tokn_zcode_protocol::rpc::supports_tool_visibility_banner;

// The launcher may load the bundled Node CLI before it can print the banner.
const VERSION_DEADLINE: Duration = Duration::from_secs(10);
const REAP_DEADLINE: Duration = Duration::from_secs(1);
const MAX_BANNER: u64 = 64;

pub(super) struct LaunchFiles {
  executable: LaunchFile,
  bundle: Option<LaunchFile>,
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
  fn read(options: &LaunchOptions) -> Option<Self> {
    if !options.executable.is_absolute() {
      return None;
    }
    let executable = LaunchFile::read(&options.executable)?;
    let bundle = match options.arguments.as_slice() {
      [] => None,
      [bundle] if options.executable.file_stem().is_some_and(|name| name == "node") => {
        let bundle = Path::new(bundle);
        if bundle.file_name().is_none_or(|name| name != "zcode.cjs") {
          return None;
        }
        let bundle = if bundle.is_absolute() {
          bundle.to_owned()
        } else {
          options.directory.join(bundle)
        };
        Some(LaunchFile::read(&bundle)?)
      }
      // Other prefixes can interpret or ignore --version. Their existing
      // app-server operations do not require this feature's attestation.
      _ => return None,
    };
    Some(Self { executable, bundle })
  }

  pub(super) fn matches(&self) -> bool {
    self.executable.matches() && self.bundle.as_ref().is_none_or(LaunchFile::matches)
  }
}

pub(super) async fn probe(options: &LaunchOptions) -> Option<LaunchFiles> {
  let files = LaunchFiles::read(options)?;
  let mut child = configured_command(options)
    .arg("--version")
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .kill_on_drop(true)
    .spawn()
    .ok()?;
  let supported = tokio::time::timeout(VERSION_DEADLINE, async {
    let mut stdout = child.stdout.take()?.take(MAX_BANNER + 1);
    let mut buffer = Vec::new();
    let size = stdout.read_to_end(&mut buffer).await.ok()?;
    if size as u64 > MAX_BANNER {
      return None;
    }
    Some(child.wait().await.ok()?.success() && supports_tool_visibility_banner(&buffer))
  })
  .await;
  match supported {
    Ok(Some(true)) if files.matches() => Some(files),
    Ok(Some(_)) => None,
    _ => {
      let _ = child.start_kill();
      let _ = tokio::time::timeout(REAP_DEADLINE, child.wait()).await;
      None
    }
  }
}

#[cfg(all(test, unix))]
mod tests;
