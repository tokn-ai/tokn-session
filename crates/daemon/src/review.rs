//! Human checkpoints use a dedicated OS-authenticated channel to native Desktop.
//! Each connection carries one request. Its lifetime is the native RPC request's
//! lifetime, so a stale dialog cannot answer a later request on another runtime.
use tokn_session_storage::SessionPaths;
use tokn_viewer_core::CodexHumanCommandReviewer;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use std::sync::Arc;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use tokn_viewer_core::CodexHumanCommandDecision as Decision;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod channel;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub use channel::{DesktopListener, ReviewPrompt};

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub fn reviewer(paths: &SessionPaths, desktop_binary: bool) -> Option<CodexHumanCommandReviewer> {
  let trusted = Arc::new(channel::installed_reviewers(
    &std::env::current_exe().ok()?,
    desktop_binary,
  ));
  if trusted.is_empty() {
    return None;
  }
  let paths = paths.clone();
  Some(Arc::new(move |approval| {
    let paths = paths.clone();
    let trusted = trusted.clone();
    Box::pin(async move {
      let mut cancellation = approval.cancellation.clone();
      tokio::select! {
        biased;
        _ = cancellation.cancelled() => Decision::Decline,
        result = channel::ask(&paths, &trusted, ReviewPrompt::from(approval)) => result.unwrap_or(Decision::Decline),
      }
    })
  }))
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn reviewer(_: &SessionPaths, _: bool) -> Option<CodexHumanCommandReviewer> {
  None
}
