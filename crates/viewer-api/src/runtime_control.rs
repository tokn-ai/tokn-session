//! Runtime management commands shared by the hosted API and the local daemon.
use axum::http::StatusCode;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use tokn_viewer_core::ViewerService;

type CommandError = (StatusCode, String);

#[derive(Clone, Copy)]
pub enum RuntimeControlCommand {
  Profiles,
  List,
  Start,
  Close,
  RestartWorker,
}

impl RuntimeControlCommand {
  pub fn parse(command: &str) -> Option<Self> {
    match command {
      "get_rpc_runtime_profiles" => Some(Self::Profiles),
      "list_rpc_runtimes" => Some(Self::List),
      "start_rpc_runtime" => Some(Self::Start),
      "close_rpc_runtime" => Some(Self::Close),
      "restart_rpc_session_worker" => Some(Self::RestartWorker),
      _ => None,
    }
  }

  pub async fn invoke(self, service: &ViewerService, payload: Value) -> Result<Value, CommandError> {
    match self {
      Self::Profiles => response(service.get_rpc_runtime_profiles().await),
      Self::List => response(service.list_rpc_runtimes().await),
      Self::Start => response(service.start_rpc_runtime(request(payload)?).await),
      Self::Close => response(service.close_rpc_runtime(request(payload)?).await),
      Self::RestartWorker => response(service.restart_rpc_session_worker(request(payload)?).await),
    }
  }
}

fn request<T: DeserializeOwned>(mut payload: Value) -> Result<T, CommandError> {
  let request = payload.as_object_mut().and_then(|object| object.remove("request"));
  serde_json::from_value(request.unwrap_or(Value::Null))
    .map_err(|_| (StatusCode::BAD_REQUEST, "Invalid runtime request".into()))
}

fn response<T: Serialize>(result: Result<T, String>) -> Result<Value, CommandError> {
  let value = result.map_err(|error| (StatusCode::BAD_REQUEST, error))?;
  serde_json::to_value(value).map_err(|_| {
    (
      StatusCode::INTERNAL_SERVER_ERROR,
      "Could not encode runtime response".into(),
    )
  })
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::{HostedEndpoint, SDK_PROTOCOL_VERSION, SdkInfo, ViewerAccess, ViewerApi};
  use axum::{
    body::Body,
    http::{Request, header},
  };
  use http_body_util::BodyExt;
  use tokio::sync::broadcast;
  use tokio_util::sync::CancellationToken;
  use tower::ServiceExt;

  fn local_access() -> ViewerAccess {
    ViewerAccess::Local {
      token: "test-token".into(),
      hosted: HostedEndpoint {
        port: 1,
        token: "hosted-only".into(),
      },
    }
  }

  #[tokio::test]
  async fn private_daemon_routes_require_native_credentials_and_stop_at_shutdown() {
    let directory = tempfile::tempdir().unwrap();
    let service = ViewerService::native(directory.path().join("index.sqlite")).unwrap();
    let shutdown = CancellationToken::new();
    let api = ViewerApi::new(service.clone(), broadcast::channel(8).0, shutdown.clone());
    let app = api.router(local_access());
    let ask = |command: &str, auth: &str, origin: bool| {
      let mut request = Request::post(format!("/api/v1/{command}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, auth);
      if origin {
        request = request.header(header::ORIGIN, "https://example.test");
      }
      app.clone().oneshot(request.body(Body::from("{}")).unwrap())
    };
    assert_eq!(
      ask("list_rpc_runtimes", "Bearer wrong", false).await.unwrap().status(),
      StatusCode::UNAUTHORIZED
    );
    assert_eq!(
      ask("list_rpc_runtimes", "Bearer test-token", true)
        .await
        .unwrap()
        .status(),
      StatusCode::FORBIDDEN
    );
    for command in [
      "sdk_info",
      "set_opencode_runtime_extensions",
      "compare_opencode_runtime_extensions",
      "list_opencode_runtime_mcp_servers",
      "save_grok_runtime_profile",
      "set_grok_web_policy",
      "save_codex_runtime_profile",
      "set_codex_web_search_policy",
      "set_codex_view_image_policy",
      "set_codex_mcp_servers",
      "compare_codex_mcp_servers",
      "set_codex_subagents",
      "compare_codex_subagents",
      "grok_project_subagent_configuration",
      "set_grok_project_subagent_configuration",
      "compare_grok_project_subagent_configuration",
      "begin_sdk_session_input",
      "get_session_input_receipt",
      "lookup_session_interaction_receipt",
      "lookup_session_cancel_receipt",
      "prepare_session_input_receipt",
      "lookup_session_input_receipt",
      "get_prepared_session_receipt",
      "get_prepared_session_with_extensions_receipt",
      "get_managed_session_receipt",
      "list_sdk_session_interactions",
      "list_sdk_child_interactions",
      "list_session_app_tool_calls",
      "respond_session_app_tool_call",
      "get_session_app_tool_receipt",
      "respond_sdk_session_interaction",
      "get_sdk_session_interaction_receipt",
      "attach_session",
      "create_session_with_mcp",
      "create_session_with_extensions",
      "list_session_mcp_servers",
      "get_codex_mcp_server_status",
      "session_mcp_capabilities",
      "session_mcp_configuration",
      "set_session_mcp_configuration",
      "compare_session_mcp_configuration",
      "prepare_session_mcp_apply",
      "apply_session_mcp_configuration",
      "get_session_mcp_apply_receipt",
      "replace_session_mcp_servers",
      "get_session_mcp_replacement_receipt",
      "get_session_grok_subagents",
      "set_session_grok_subagents",
      "compare_session_grok_subagents",
      "get_session_zcode_subagent_configuration",
      "set_session_zcode_subagent_configuration",
      "compare_session_zcode_subagent_configuration",
      "session_subagent_capabilities",
      "list_session_subagents",
      "cancel_session_subagent",
      "get_subagent_cancellation_receipt",
      "get_hosted_endpoint",
      "get_tool_inventory",
      "stop_daemon",
      "configure_relay",
      "register_project",
    ] {
      assert_eq!(
        ask(command, "Bearer hosted-only", false).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
      );
    }
    assert_eq!(
      ask("unknown", "Bearer test-token", false).await.unwrap().status(),
      StatusCode::NOT_FOUND
    );
    let info = ask("sdk_info", "Bearer test-token", false).await.unwrap();
    assert_eq!(info.status(), StatusCode::OK);
    let body: SdkInfo = serde_json::from_slice(&info.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body.protocol_version, SDK_PROTOCOL_VERSION);
    for command in [
      "get_session_input_receipt",
      "lookup_session_interaction_receipt",
      "lookup_session_cancel_receipt",
      "prepare_session_input_receipt",
      "lookup_session_input_receipt",
      "list_sdk_session_interactions",
      "respond_sdk_session_interaction",
      "get_sdk_session_interaction_receipt",
      "list_session_app_tool_calls",
      "respond_session_app_tool_call",
      "get_session_app_tool_receipt",
      "get_session_zcode_subagent_configuration",
      "set_session_zcode_subagent_configuration",
      "compare_session_zcode_subagent_configuration",
      "session_subagent_capabilities",
      "list_session_subagents",
      "cancel_session_subagent",
      "get_subagent_cancellation_receipt",
    ] {
      assert_eq!(
        ask(command, "Bearer test-token", false).await.unwrap().status(),
        StatusCode::BAD_REQUEST
      );
    }
    assert_eq!(
      ask("compare_opencode_runtime_extensions", "Bearer test-token", false)
        .await
        .unwrap()
        .status(),
      StatusCode::BAD_REQUEST,
    );
    let request = Request::post("/api/v1/list_opencode_runtime_mcp_servers")
      .header(header::CONTENT_TYPE, "application/json")
      .header(header::AUTHORIZATION, "Bearer test-token")
      .body(Body::from(
        r#"{"request":{"runtime_id":"missing-runtime","expected_instance_id":"missing-instance"}}"#,
      ))
      .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response: Value = serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(response["Err"]["kind"], "stale_target");
    let attach = Request::post("/api/v1/attach_session")
      .header(header::CONTENT_TYPE, "application/json")
      .header(header::AUTHORIZATION, "Bearer test-token")
      .body(Body::from(r#"{"request":{"session_key":"invalid"}} "#))
      .unwrap();
    let attachment = app.clone().oneshot(attach).await.unwrap();
    assert_eq!(attachment.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(&attachment.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["Err"]["kind"], "invalid_request");
    let response = ask("list_rpc_runtimes", "Bearer test-token", false).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(
      body,
      serde_json::to_value(service.list_rpc_runtimes().await.unwrap()).unwrap()
    );
    let unsupported_launch = Request::post("/api/v1/create_project_session")
      .header(header::CONTENT_TYPE, "application/json")
      .header(header::AUTHORIZATION, "Bearer test-token")
      .body(Body::from(
        serde_json::json!({"request": {
          "request_id": "759b28b2-9f61-4bd2-9b40-99cbf365706d",
          "project_id": "fixture",
          "provider": "grok",
          "prompt": "Test admission",
          "initial_mcp_servers": [],
        }})
        .to_string(),
      ))
      .unwrap();
    assert_eq!(
      app.clone().oneshot(unsupported_launch).await.unwrap().status(),
      StatusCode::BAD_REQUEST
    );
    let hosted = api.router(ViewerAccess::Hosted {
      token: Some("hosted-only".into()),
      origins: vec![],
      instance_id: None,
    });
    for command in [
      "set_opencode_runtime_extensions",
      "compare_opencode_runtime_extensions",
      "list_opencode_runtime_mcp_servers",
      "save_grok_runtime_profile",
      "set_grok_web_policy",
      "save_codex_runtime_profile",
      "set_codex_web_search_policy",
      "set_codex_view_image_policy",
      "set_codex_mcp_servers",
      "compare_codex_mcp_servers",
      "set_codex_subagents",
      "compare_codex_subagents",
      "grok_project_subagent_configuration",
      "set_grok_project_subagent_configuration",
      "compare_grok_project_subagent_configuration",
      "begin_sdk_session_input",
      "get_session_input_receipt",
      "lookup_session_interaction_receipt",
      "lookup_session_cancel_receipt",
      "get_prepared_session_receipt",
      "get_prepared_session_with_extensions_receipt",
      "get_managed_session_receipt",
      "list_sdk_session_interactions",
      "list_sdk_child_interactions",
      "list_session_app_tool_calls",
      "respond_session_app_tool_call",
      "get_session_app_tool_receipt",
      "respond_sdk_session_interaction",
      "get_sdk_session_interaction_receipt",
      "attach_session",
      "create_session_with_mcp",
      "create_session_with_extensions",
      "list_session_mcp_servers",
      "get_codex_mcp_server_status",
      "session_mcp_capabilities",
      "session_mcp_configuration",
      "set_session_mcp_configuration",
      "compare_session_mcp_configuration",
      "prepare_session_mcp_apply",
      "apply_session_mcp_configuration",
      "get_session_mcp_apply_receipt",
      "replace_session_mcp_servers",
      "get_session_mcp_replacement_receipt",
      "get_session_grok_subagents",
      "set_session_grok_subagents",
      "compare_session_grok_subagents",
      "get_session_zcode_subagent_configuration",
      "set_session_zcode_subagent_configuration",
      "compare_session_zcode_subagent_configuration",
      "session_subagent_capabilities",
      "list_session_subagents",
      "cancel_session_subagent",
      "get_subagent_cancellation_receipt",
      "get_hosted_endpoint",
      "get_tool_inventory",
      "register_project",
      "submit_bound_input",
      "get_runtime_instance_status",
      "stop_daemon",
    ] {
      let request = Request::post(format!("/api/v1/{command}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, "Bearer hosted-only")
        .body(Body::from("{}"))
        .unwrap();
      assert_eq!(
        hosted.clone().oneshot(request).await.unwrap().status(),
        StatusCode::NOT_FOUND
      );
    }
    shutdown.cancel();
    assert_eq!(
      ask("list_rpc_runtimes", "Bearer test-token", false)
        .await
        .unwrap()
        .status(),
      StatusCode::SERVICE_UNAVAILABLE
    );
  }

  #[cfg(unix)]
  #[tokio::test]
  async fn private_api_starts_an_agent_on_the_same_service_as_settings() {
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokn_viewer_core::rpc_runtime::RpcCloseRuntimeRequest;

    let directory = tempfile::tempdir().unwrap();
    let executable = directory.path().join("pi-fixture");
    std::fs::write(
      &executable,
      r#"#!/bin/sh
while IFS= read -r request; do
  id=$(printf '%s' "$request" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  type=$(printf '%s' "$request" | sed -n 's/.*"type":"\([^"]*\)".*/\1/p')
  case "$type" in
    get_state) data='{"sessionId":"pi-native","isStreaming":false,"isCompacting":false,"pendingMessageCount":0}' ;;
    get_commands) data='{"commands":[]}' ;;
    *) data='{}' ;;
  esac
  printf '{"type":"response","id":"%s","command":"%s","success":true,"data":%s}\n' "$id" "$type" "$data"
done
"#,
    )
    .unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    let service = ViewerService::native(directory.path().join("index.sqlite")).unwrap();
    let profiles = service
      .save_rpc_runtime_profile(
        serde_json::from_value(json!({
          "expected_revision": 0,
          "profile": {
            "name": "Pi fixture", "provider": "pi", "mode": "managed",
            "executable": executable, "working_directory": directory.path()
          }
        }))
        .unwrap(),
      )
      .await
      .unwrap();
    let shutdown = CancellationToken::new();
    let router = ViewerApi::new(service.clone(), broadcast::channel(8).0, shutdown.clone()).router(local_access());
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
      .await
      .unwrap();
    let address = listener.local_addr().unwrap();
    let stop = shutdown.clone();
    let serving = tokio::spawn(async move {
      axum::serve(listener, router)
        .with_graceful_shutdown(stop.cancelled_owned())
        .await
        .unwrap();
    });
    let body = json!({"request":{
      "request_id": "9e7a30aa-62cc-4f6f-91d8-7bf0d66efe36",
      "profile_id": profiles.profiles[0].profile_id,
      "expected_revision": profiles.revision
    }})
    .to_string();
    let request = format!(
      "POST /api/v1/start_rpc_runtime HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer test-token\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
      body.len()
    );
    let mut connection = tokio::net::TcpStream::connect(address).await.unwrap();
    connection.write_all(request.as_bytes()).await.unwrap();
    let mut reply = String::new();
    tokio::time::timeout(
      std::time::Duration::from_secs(10),
      connection.read_to_string(&mut reply),
    )
    .await
    .unwrap()
    .unwrap();
    let (headers, body) = reply.split_once("\r\n\r\n").unwrap();
    assert!(headers.starts_with("HTTP/1.1 200 OK"), "{reply}");
    let runtime: Value = serde_json::from_str(body).unwrap();
    let inventory = service.list_rpc_runtimes().await.unwrap();
    assert_eq!(inventory.runtimes.len(), 1);
    assert_eq!(
      inventory.runtimes[0].instance_id,
      runtime["instance_id"].as_str().unwrap()
    );
    service
      .close_rpc_runtime(RpcCloseRuntimeRequest {
        request_id: "f17b3d6a-b464-45aa-b4f2-7ca730063b44".into(),
        runtime_id: inventory.runtimes[0].runtime_id.clone(),
        expected_instance_id: inventory.runtimes[0].instance_id.clone(),
      })
      .await
      .unwrap();
    assert!(service.list_rpc_runtimes().await.unwrap().runtimes.is_empty());
    shutdown.cancel();
    serving.await.unwrap();
    service.shutdown_managed_sessions().await;
  }
}
