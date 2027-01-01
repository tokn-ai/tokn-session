use super::*;
use crate::runtimes::{RuntimeInfo, RuntimeRestartRequest};

impl ViewerService {
  pub async fn list_runtimes(&self) -> Vec<RuntimeInfo> {
    if self.session_scope.is_some() {
      return Vec::new();
    }
    vec![self.reader.runtime_info()]
  }

  pub(crate) fn session_workers(&self) -> Vec<RuntimeInfo> {
    self.sessions.managed.list_workers(self.runtime_owner)
  }

  pub async fn restart_runtime(&self, request: RuntimeRestartRequest) -> Result<(), String> {
    if self.session_scope.is_some() {
      return Err("Runtime management is unavailable in a session share".into());
    }
    uuid::Uuid::parse_str(&request.request_id).map_err(|_| "Invalid runtime restart request ID")?;
    if request.runtime_id == "reader" {
      self.reader.restart_runtime(&request.expected_instance_id).await
    } else {
      Err("Unknown viewer service".into())
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[tokio::test]
  async fn reader_inventory_identifies_its_owning_host() {
    use crate::runtimes::RuntimeOwnership;
    let directory = tempfile::tempdir().unwrap();
    let standalone = ViewerService::native(directory.path().join("standalone.sqlite")).unwrap();
    let daemon = ViewerService::native_daemon(directory.path().join("daemon.sqlite"), None).unwrap();
    assert_eq!(standalone.list_runtimes().await[0].ownership, RuntimeOwnership::Viewer);
    assert_eq!(daemon.list_runtimes().await[0].ownership, RuntimeOwnership::Daemon);
  }
}
