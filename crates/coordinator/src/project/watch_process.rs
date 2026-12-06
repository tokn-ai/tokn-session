use std::fs::File;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use tokio::sync::oneshot;
use tokio::time::{Instant, sleep};
use tokn_session_storage::try_acquire_private_lock;

const CHECK_INTERVAL: Duration = Duration::from_millis(50);

pub(super) struct Lease(File);

impl Drop for Lease {
  fn drop(&mut self) {
    // A concurrently forked child can briefly retain the descriptor.
    let _ = self.0.unlock();
  }
}

pub(super) fn try_lease(path: &Path) -> Result<Option<Lease>> {
  try_acquire_private_lock(path)
    .map(|lock| lock.map(Lease))
    .map_err(anyhow::Error::msg)
}

pub(super) async fn wait_for_lease(path: &Path, duration: Duration) -> Result<Lease> {
  let deadline = Instant::now() + duration;
  loop {
    if let Some(lease) = try_lease(path)? {
      return Ok(lease);
    }
    ensure!(Instant::now() < deadline, "The local watcher is busy");
    sleep(CHECK_INTERVAL).await;
  }
}

pub(super) async fn spawn_detached(
  mut command: Command,
  startup: Duration,
  ready: impl Fn() -> Result<bool>,
) -> Result<()> {
  command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
  tokn_session_daemon::configure_background_process(&mut command).map_err(anyhow::Error::msg)?;
  let mut child = command.spawn().context("Could not start the local watcher")?;
  let (signal, mut exited) = oneshot::channel();
  // The caller can close its window while the detached observer is starting.
  std::thread::spawn(move || {
    let _ = child.wait();
    let _ = signal.send(());
  });
  let deadline = Instant::now() + startup;
  loop {
    let running = matches!(exited.try_recv(), Err(oneshot::error::TryRecvError::Empty));
    if ready()? {
      return Ok(());
    }
    ensure!(running, "The local watcher exited before reporting readiness");
    ensure!(Instant::now() < deadline, "The local watcher did not report readiness");
    sleep(CHECK_INTERVAL).await;
  }
}
