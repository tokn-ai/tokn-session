//! The manager is memory-only until a viewer explicitly accesses a Hub.
use std::sync::atomic::{AtomicBool, Ordering};
use tokn_hub_remote::RemoteManager;
use tokn_session_storage::SessionPaths;

pub struct NativeRemote {
  remote: RemoteManager,
  stopped: AtomicBool,
}

impl NativeRemote {
  pub fn new(paths: &SessionPaths) -> Self {
    Self {
      remote: RemoteManager::new(paths.desktop_client_dir()),
      stopped: AtomicBool::new(false),
    }
  }

  pub async fn list_connections(&self) -> Vec<tokn_hub_remote::ConnectionInfo> {
    self.remote.list_connections().await
  }

  pub fn manager(&self) -> Result<&RemoteManager, String> {
    if self.stopped.load(Ordering::Acquire) {
      return Err("Remote machine services are shutting down".into());
    }
    Ok(&self.remote)
  }

  pub async fn shutdown(&self) {
    self.stopped.store(true, Ordering::Release);
    self.remote.close_all().await;
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[tokio::test]
  async fn unused_and_shutdown_remote_services_do_not_create_storage() {
    let home = tempfile::tempdir().unwrap();
    let paths = SessionPaths::from_home(home.path());
    let remote = NativeRemote::new(&paths);
    assert!(remote.list_connections().await.is_empty());
    remote.shutdown().await;
    assert!(remote.list_connections().await.is_empty());
    assert!(remote.manager().is_err());
    assert!(!paths.root().exists());
  }

  #[tokio::test]
  async fn desktop_device_is_separate_from_the_installed_cli_viewer() {
    let home = tempfile::tempdir().unwrap();
    let paths = SessionPaths::from_home(home.path());
    let remote = NativeRemote::new(&paths);
    let hub = "https://hub.example";
    let desktop = remote.manager().unwrap().status(hub).await.unwrap();
    let installed = RemoteManager::new(paths.hub_dir()).status(hub).await.unwrap();
    assert_ne!(desktop.device_public_key, installed.device_public_key);
    assert!(paths.desktop_client_dir().join("client-noise.key").exists());
  }
}
