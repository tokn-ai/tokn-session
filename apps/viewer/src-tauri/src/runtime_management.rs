//! Native-global inventory of desktop viewer services.
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager};
pub use tokn_viewer_core::runtimes::RuntimeRestartBroker;
use tokn_viewer_core::runtimes::{
  RestartResult, RuntimeExecutionKind, RuntimeInfo, RuntimeInventory, RuntimeKind, RuntimeOwnership,
  RuntimeRestartRequest,
};

pub fn changed(app: &AppHandle) {
  let _ = app.emit("viewer-runtimes-changed", serde_json::json!({}));
}

pub fn now_ms() -> i64 {
  SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
    .unwrap_or(0)
}

/// Only the public origin is inventory metadata. Never forward userinfo,
/// query parameters, fragments, or credential-bearing route components.
pub fn public_endpoint(value: &str) -> Option<String> {
  let url = url::Url::parse(value).ok()?;
  matches!(url.scheme(), "http" | "https" | "ws" | "wss").then(|| url.origin().ascii_serialization())
}

pub async fn inventory(app: &AppHandle) -> Result<RuntimeInventory, String> {
  let mut runtimes = match app
    .state::<crate::local_viewer::LocalViewer>()
    .existing_api_client()
    .await?
  {
    Some(client) => client
      .viewer()
      .list_reader_runtimes()
      .await
      .map_err(|error| error.to_string())?,
    None => vec![uninitialized_reader()],
  };
  runtimes.extend(app.state::<crate::local_host::LocalHost>().runtime_inventory().await);
  for connection in app
    .state::<crate::native_remote::NativeRemote>()
    .list_connections()
    .await
  {
    runtimes.push(RuntimeInfo {
      runtime_id: format!("hub:{}", connection.connection_id),
      instance_id: connection.connection_id,
      name: "Hub machine connection".into(),
      kind: RuntimeKind::HubConnection,
      execution_kind: RuntimeExecutionKind::External,
      ownership: RuntimeOwnership::External,
      status: "open".into(),
      pid: None,
      started_at_ms: None,
      session_key: None,
      session_id: None,
      project_id: None,
      working_directory: None,
      endpoint: public_endpoint(&connection.endpoint),
      detail: Some(format!(
        "Registered machine {}; {} carrier. Manage the connection from Machines.",
        connection.host_id,
        match connection.transport.kind {
          tokn_hub_remote::TransportKind::Direct => "direct",
          tokn_hub_remote::TransportKind::Relay => "encrypted relay",
        }
      )),
      last_error: connection.transport.reason,
      can_restart: false,
      restart_disabled_reason: Some("Remote processes are not owned by this viewer".into()),
    });
  }
  Ok(RuntimeInventory { version: 1, runtimes })
}

fn uninitialized_reader() -> RuntimeInfo {
  RuntimeInfo {
    runtime_id: "reader".into(),
    instance_id: "reader:uninitialized".into(),
    name: "Session reader / Relay".into(),
    kind: RuntimeKind::Reader,
    execution_kind: RuntimeExecutionKind::Embedded,
    ownership: RuntimeOwnership::Daemon,
    status: "stopped".into(),
    pid: None,
    started_at_ms: None,
    session_key: None,
    session_id: None,
    project_id: None,
    working_directory: None,
    endpoint: None,
    detail: Some("The local daemon is stopped".into()),
    last_error: None,
    can_restart: false,
    restart_disabled_reason: Some("Open the local machine to start its session reader".into()),
  }
}

pub async fn restart(app: AppHandle, request: RuntimeRestartRequest) -> RestartResult {
  let broker = app.state::<RuntimeRestartBroker>().inner().clone();
  let action_request = request.clone();
  let action_app = app.clone();
  broker
    .restart(request, move || async move {
      changed(&action_app);
      let result = if action_request.runtime_id == "hosting" {
        action_app
          .state::<crate::local_host::LocalHost>()
          .restart(action_app.clone(), &action_request.expected_instance_id)
          .await
      } else if action_request.runtime_id == "reader" {
        match action_app
          .state::<crate::local_viewer::LocalViewer>()
          .existing_api_client()
          .await?
        {
          Some(client) => client
            .viewer()
            .restart_reader_runtime(action_request)
            .await
            .map_err(|error| error.to_string()),
          None => Err("The local daemon is stopped".into()),
        }
      } else {
        Err("This runtime cannot be restarted by the viewer".into())
      };
      changed(&action_app);
      result
    })
    .await
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn inventory_endpoints_never_contain_credentials_or_routes() {
    assert_eq!(
      public_endpoint("https://user:secret@hub.example/private?token=secret#secret"),
      Some("https://hub.example".into())
    );
    assert!(public_endpoint("file:///private/token").is_none());
    let reader = uninitialized_reader();
    assert!(!reader.can_restart);
    assert!(reader.pid.is_none());
  }
}
