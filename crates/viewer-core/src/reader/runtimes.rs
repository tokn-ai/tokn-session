use super::*;
use crate::runtimes::{RuntimeExecutionKind, RuntimeInfo, RuntimeKind};

impl ViewerReader {
  pub fn runtime_info(&self) -> RuntimeInfo {
    let state = self.state.lock().unwrap();
    let reason = self
      .closed
      .load(Ordering::Acquire)
      .then(|| "The session reader is shutting down".to_owned());
    RuntimeInfo {
      runtime_id: "reader".into(),
      instance_id: state.instance_id.clone(),
      name: "Session reader".into(),
      kind: RuntimeKind::Reader,
      execution_kind: RuntimeExecutionKind::Embedded,
      ownership: self.owner,
      status: state.phase.as_str().into(),
      pid: None,
      started_at_ms: state.started_at_ms,
      session_key: None,
      session_id: None,
      project_id: None,
      working_directory: None,
      endpoint: None,
      detail: Some("Provider histories share an in-process session reader".into()),
      last_error: state.error.clone(),
      can_restart: reason.is_none(),
      restart_disabled_reason: reason,
    }
  }

  pub async fn restart_runtime(self: &Arc<Self>, expected_instance_id: &str) -> Result<(), String> {
    let _operation = self.configure_lock.lock().await;
    let info = self.runtime_info();
    if info.instance_id != expected_instance_id {
      return Err("The session reader changed. Refresh runtimes before restarting it.".into());
    }
    if !info.can_restart {
      return Err(
        info
          .restart_disabled_reason
          .unwrap_or_else(|| "This reader cannot be restarted".into()),
      );
    }
    let settings = self.status().settings;
    self.configure_inner(settings, true, Some(expected_instance_id))?;
    Ok(())
  }
}
