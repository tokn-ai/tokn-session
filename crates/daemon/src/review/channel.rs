use super::{Decision, SessionPaths};
use same_file::Handle;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::{
  fs::File,
  io,
  path::{Path, PathBuf},
  sync::Arc,
  time::Duration,
};
use tokio::{
  io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
  sync::Semaphore,
};
use tokio_util::sync::CancellationToken;
use tokn_session_storage::{acquire_private_lock, read_private_json, runtime_control, update_private_json};
use tokn_viewer_core::CodexHumanCommandApproval;

#[cfg(unix)]
#[path = "unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "windows.rs"]
mod platform;

const REGISTRATION: &str = "desktop-review.json";
const MAX_REQUEST: usize = 256 * 1024;
const MAGIC: &[u8; 8] = b"TOKNREV1";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewPrompt {
  pub command: String,
  pub cwd: String,
  pub reason: Option<String>,
  pub environment_id: Option<String>,
  pub additional_permissions: Option<serde_json::Value>,
}

impl From<CodexHumanCommandApproval> for ReviewPrompt {
  fn from(request: CodexHumanCommandApproval) -> Self {
    Self {
      command: request.command,
      cwd: request.cwd,
      reason: request.reason,
      environment_id: request.environment_id,
      additional_permissions: request.additional_permissions,
    }
  }
}

/// These roots come from this running installation. A peer cannot nominate
/// its own path, and copying/renaming another executable does not match.
pub(super) fn installed_reviewers(daemon: &Path, desktop_binary: bool) -> Vec<Handle> {
  let Some(bin_dir) = daemon.parent() else {
    return Vec::new();
  };
  let filename = if cfg!(windows) {
    "tokn-session-viewer.exe"
  } else {
    "tokn-session-viewer"
  };
  let sibling = bin_dir.join(filename);
  // Desktop can self-launch the daemon even from a renamed portable bundle.
  let mut candidates = vec![sibling];
  if desktop_binary {
    candidates.push(daemon.to_owned());
  }
  #[cfg(target_os = "macos")]
  {
    const BUNDLE_BINARY: &str = "Tokn Sessions.app/Contents/MacOS/tokn-session-viewer";
    candidates.push(Path::new("/Applications").join(BUNDLE_BINARY));
    if let Some(home) = dirs::home_dir() {
      candidates.push(home.join("Applications").join(BUNDLE_BINARY));
    }
  }
  #[cfg(target_os = "linux")]
  candidates.extend(["/usr/bin", "/usr/local/bin"].map(|dir| Path::new(dir).join(filename)));
  #[cfg(windows)]
  {
    for dir in [
      std::env::var_os("ProgramFiles").map(PathBuf::from),
      dirs::data_local_dir(),
    ]
    .into_iter()
    .flatten()
    {
      candidates.push(dir.join("Tokn Sessions").join(filename));
    }
  }
  // Hold the actual installed files across requests, including concurrent upgrades.
  candidates
    .iter()
    .filter_map(|path| Handle::from_path(path).ok())
    .collect()
}

pub(super) async fn ask(paths: &SessionPaths, trusted: &[Handle], prompt: ReviewPrompt) -> io::Result<Decision> {
  let pid = read_private_json::<u32>(&paths.viewer_dir().join(REGISTRATION), 64)
    .map_err(io::Error::other)?
    .ok_or_else(|| io::Error::other("Desktop is closed"))?;
  let mut stream = platform::connect(paths).await?;
  // Verify the live kernel peer BEFORE sending any command or sensitive fields.
  let (peer_pid, image) = platform::reviewer_peer(&stream)?;
  if peer_pid != pid || !trusted.contains(&Handle::from_path(image)?) {
    return Err(io::Error::other("Unrecognized native reviewer"));
  }
  exchange(&mut stream, prompt).await
}

async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(stream: &mut S, prompt: ReviewPrompt) -> io::Result<Decision> {
  let encoded = serde_json::to_vec(&prompt)?;
  if encoded.len() > MAX_REQUEST {
    return Err(io::Error::other("Oversized review"));
  }
  stream.write_all(MAGIC).await?;
  stream.write_u32(encoded.len() as u32).await?;
  stream.write_all(&encoded).await?;
  match stream.read_u8().await? {
    b'A' => Ok(Decision::AllowOnce),
    b'C' => Ok(Decision::Cancel),
    _ => Ok(Decision::Decline),
  }
}

pub struct DesktopListener {
  listener: platform::Listener,
  paths: SessionPaths,
  owner: File,
}

impl DesktopListener {
  /// Call within the desktop runtime during setup.
  pub fn bind(paths: &SessionPaths) -> Result<Self, String> {
    let dir = paths.viewer_dir();
    let owner = acquire_private_lock(&dir.join("desktop-review-owner.lock"))?;
    let listener = platform::Listener::bind(paths).map_err(|error| error.to_string())?;
    update_private_json(&dir.join(REGISTRATION), 64, |_| Ok(std::process::id()))?;
    Ok(Self {
      listener,
      paths: paths.clone(),
      owner,
    })
  }

  pub async fn serve<F, Fut>(mut self, shutdown: CancellationToken, review: F) -> io::Result<()>
  where
    F: Fn(ReviewPrompt, CancellationToken) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Decision> + Send + 'static,
  {
    let review = Arc::new(review);
    let capacity = Arc::new(Semaphore::new(16));
    let stopped = shutdown.child_token();
    let _cancel_tasks = stopped.clone().drop_guard();
    loop {
      let stream = tokio::select! {
        biased;
        _ = stopped.cancelled() => return Ok(()),
        stream = self.listener.accept() => stream?,
      };
      let Ok(slot) = capacity.clone().try_acquire_owned() else {
        continue;
      };
      let Some(daemon_pid) = runtime_control::read_from(&self.paths)
        .ok()
        .flatten()
        .map(|owner| owner.pid)
      else {
        continue;
      };
      // A crash can leave a registration on disk, and the OS can reuse its PID.
      // An abandoned publication cannot authorize a new native dialog.
      if platform::requester_pid(&stream).ok() != Some(daemon_pid)
        || !matches!(runtime_control::RuntimeControlOwner::try_acquire(&self.paths), Ok(None))
      {
        continue;
      }
      let cancel = stopped.child_token();
      let review = review.clone();
      tokio::spawn(async move {
        let _slot = slot;
        let _ = present(stream, cancel, |prompt, token| review(prompt, token)).await;
      });
    }
  }
}

impl Drop for DesktopListener {
  fn drop(&mut self) {
    let _ = std::fs::remove_file(self.paths.viewer_dir().join(REGISTRATION));
    self.listener.unpublish();
    let _ = self.owner.unlock();
  }
}

async fn present<S, F, Fut>(mut stream: S, cancelled: CancellationToken, review: F) -> io::Result<()>
where
  S: AsyncRead + AsyncWrite + Unpin,
  F: FnOnce(ReviewPrompt, CancellationToken) -> Fut,
  Fut: Future<Output = Decision>,
{
  let _cancel_on_drop = cancelled.clone().drop_guard();
  let header = async {
    let mut magic = [0; 8];
    stream.read_exact(&mut magic).await?;
    let length = stream.read_u32().await? as usize;
    if &magic != MAGIC || length > MAX_REQUEST {
      return Err(io::Error::other("Invalid native review frame"));
    }
    let mut request = vec![0; length];
    stream.read_exact(&mut request).await?;
    Ok(serde_json::from_slice(&request)?)
  };
  let prompt = tokio::select! {
    biased;
    _ = cancelled.cancelled() => return Ok(()),
    result = tokio::time::timeout(Duration::from_secs(5), header) => result??,
  };
  // EOF (or any extra byte) retires the review. No native decision is cached.
  let decision = tokio::select! {
    biased;
    _ = cancelled.cancelled() => return Ok(()),
    _ = stream.read_u8() => return Ok(()),
    decision = review(prompt, cancelled.clone()) => decision,
  };
  stream
    .write_u8(match decision {
      Decision::AllowOnce => b'A',
      Decision::Decline => b'D',
      Decision::Cancel => b'C',
    })
    .await
}

#[cfg(test)]
mod tests {
  use super::*;
  use tokio::sync::oneshot;
  use tokn_session_storage::runtime_control::RuntimeControlOwner;

  fn prompt() -> ReviewPrompt {
    ReviewPrompt {
      command: "printf '%s' 'review me'".into(),
      cwd: "/workspace/project".into(),
      reason: None,
      environment_id: None,
      additional_permissions: None,
    }
  }

  #[tokio::test]
  async fn one_native_connection_returns_only_its_own_decision() {
    let home = tempfile::tempdir().unwrap();
    let paths = SessionPaths::from_home(home.path());
    let owner = RuntimeControlOwner::acquire(&paths)
      .unwrap()
      .publish(10000, "x".repeat(43))
      .unwrap();
    let listener = DesktopListener::bind(&paths).unwrap();
    assert!(DesktopListener::bind(&paths).is_err());
    let stopped = CancellationToken::new();
    let task = tokio::spawn(listener.serve(stopped.clone(), |request, _| async move {
      assert_eq!(request.command, prompt().command);
      Decision::AllowOnce
    }));
    // Even a connected local program that holds the published Desktop PID
    // cannot receive the command unless its executable matches the install.
    assert!(ask(&paths, &[], prompt()).await.is_err());
    let installed = [Handle::from_path(std::env::current_exe().unwrap()).unwrap()];
    assert_eq!(ask(&paths, &installed, prompt()).await.unwrap(), Decision::AllowOnce);
    // A same-user client with access to the socket cannot prompt when its
    // kernel PID differs from the owner in the daemon registration.
    let endpoint = paths.viewer_dir().join("daemon-control.json");
    let published = read_private_json::<serde_json::Value>(&endpoint, 1024)
      .unwrap()
      .unwrap();
    update_private_json::<serde_json::Value>(&endpoint, 1024, |value| {
      let mut value = value.unwrap();
      value["pid"] = serde_json::json!(std::process::id().saturating_add(1));
      Ok(value)
    })
    .unwrap();
    assert!(ask(&paths, &installed, prompt()).await.is_err());
    drop(owner);
    update_private_json(&endpoint, 1024, |_| Ok(published)).unwrap();
    assert!(ask(&paths, &installed, prompt()).await.is_err());
    stopped.cancel();
    task.await.unwrap().unwrap();
    assert!(ask(&paths, &installed, prompt()).await.is_err());
  }

  #[tokio::test]
  async fn disconnect_retires_the_native_dialog() {
    let (mut requester, desktop) = tokio::io::duplex(4096);
    let (start, started) = oneshot::channel();
    let task = tokio::spawn(present(desktop, CancellationToken::new(), |_, cancel| async move {
      start.send(cancel).unwrap();
      std::future::pending::<Decision>().await
    }));
    let inflight = tokio::spawn(async move { exchange(&mut requester, prompt()).await });
    let cancel = started.await.unwrap();
    assert!(!cancel.is_cancelled());
    inflight.abort();
    tokio::time::timeout(Duration::from_secs(2), cancel.cancelled())
      .await
      .unwrap();
    task.await.unwrap().unwrap();
  }

  #[tokio::test]
  async fn an_invalid_response_declines_and_eof_cannot_approve() {
    for reply in [Some(b'Y'), None] {
      let (mut requester, mut desktop) = tokio::io::duplex(4096);
      let task = tokio::spawn(async move {
        let mut magic = [0; 8];
        desktop.read_exact(&mut magic).await.unwrap();
        assert_eq!(&magic, MAGIC);
        let size = desktop.read_u32().await.unwrap() as usize;
        desktop.read_exact(&mut vec![0; size]).await.unwrap();
        if let Some(reply) = reply {
          desktop.write_u8(reply).await.unwrap();
        }
      });
      assert_eq!(
        exchange(&mut requester, prompt()).await.unwrap_or(Decision::Decline),
        Decision::Decline
      );
      task.await.unwrap();
    }
  }

  #[test]
  fn installed_reviewer_is_pinned_before_any_agent_starts() {
    let install = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let filename = if cfg!(windows) {
      "tokn-session-viewer.exe"
    } else {
      "tokn-session-viewer"
    };
    let reviewer = install.path().join(filename);
    let imposter = other.path().join(filename);
    std::fs::write(&reviewer, b"installed").unwrap();
    std::fs::write(&imposter, b"same name").unwrap();
    let installed = installed_reviewers(&install.path().join("tokn-session"), false);
    assert!(installed.contains(&Handle::from_path(&reviewer).unwrap()));
    assert!(!installed.contains(&Handle::from_path(&imposter).unwrap()));
    // Replacing an installed entry after capture needs a fresh daemon.
    std::fs::rename(&reviewer, install.path().join("previous")).unwrap();
    std::fs::copy(imposter, &reviewer).unwrap();
    assert!(!installed.contains(&Handle::from_path(reviewer).unwrap()));
  }
}
