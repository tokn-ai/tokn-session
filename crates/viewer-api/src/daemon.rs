//! Private native-client API of the per-user daemon. The Hub connector uses a
//! separate listener with the hosted router and its own credential.
use super::*;
use axum::body::Body;
use serde::{Serialize, de::DeserializeOwned};
use tokn_viewer_core::{relay::RelaySettings, relay_settings};

/// Version of the typed SDK contract served by the private listener.
pub const SDK_PROTOCOL_VERSION: u32 = 34;

#[derive(Clone, Copy, serde::Deserialize, Serialize)]
pub struct SdkInfo {
  pub protocol_version: u32,
}

#[derive(Clone, serde::Deserialize, Serialize)]
pub struct HostedEndpoint {
  pub port: u16,
  pub token: String,
}

pub fn router(
  service: ViewerService,
  events: broadcast::Sender<ViewerEvent>,
  token: String,
  shutdown: CancellationToken,
  hosted: HostedEndpoint,
) -> Router {
  let state = ApiState {
    service,
    events,
    token: Some(Arc::new(token)),
    requests: Arc::new(Semaphore::new(16)),
    subscribers: Arc::new(Semaphore::new(32)),
    shutdown,
  };
  Router::new()
    .route("/api/v1/events", get(desktop_events))
    .route(
      "/api/v1/sdk_info",
      post(|| async {
        Json(SdkInfo {
          protocol_version: SDK_PROTOCOL_VERSION,
        })
      }),
    )
    .route("/api/v1/get_hosted_endpoint", post(move || async move { Json(hosted) }))
    .route(
      "/api/v1/stop_daemon",
      post(|State(state): State<ApiState>| async move {
        state.shutdown.cancel();
        Json(Value::Null)
      }),
    )
    .route(
      "/api/v1/{command}",
      post(|State(state), Path(command), Json(payload)| async move {
        serve_command(state, command, payload, Audience::Local).await
      }),
    )
    .layer(DefaultBodyLimit::max(1024 * 1024))
    .layer(middleware::from_fn_with_state(state.clone(), local_auth))
    .with_state(state)
}

async fn local_auth(state: State<ApiState>, request: Request, next: Next) -> Response {
  if request.headers().contains_key(header::ORIGIN) {
    return error(StatusCode::FORBIDDEN, "The daemon accepts native client requests only").into_response();
  }
  if state.shutdown.is_cancelled() {
    return error(StatusCode::SERVICE_UNAVAILABLE, "The daemon is shutting down").into_response();
  }
  authenticate(state, request, next).await
}

async fn desktop_events(State(state): State<ApiState>) -> Result<Response, ApiError> {
  let permit = state
    .subscribers
    .try_acquire_owned()
    .map_err(|_| error(StatusCode::TOO_MANY_REQUESTS, "Too many daemon event subscribers"))?;
  let mut events = state.events.subscribe();
  let stream = async_stream::stream! {
    let _permit = permit;
    yield Ok::<_, Infallible>(b"{\"event\":\"ready\",\"payload\":{}}\n".to_vec());
    loop {
      let received = tokio::select! {
        biased;
        _ = state.shutdown.cancelled() => break,
        event = events.recv() => event,
      };
      let Ok(event) = received else { break };
      if event.event == "session-subscription-invalidated" {
        continue;
      }
      for event in event.for_local_viewer() {
        let Ok(mut record) = serde_json::to_vec(&event) else { return };
        record.push(b'\n');
        yield Ok(record);
      }
    }
  };
  Ok(
    (
      [(header::CONTENT_TYPE, "application/x-ndjson")],
      Body::from_stream(stream),
    )
      .into_response(),
  )
}

fn invalid(message: impl Into<String>) -> ApiError {
  error(StatusCode::BAD_REQUEST, message)
}

fn argument<T: DeserializeOwned>(payload: &Value, field: &str) -> Result<T, ApiError> {
  serde_json::from_value(payload.get(field).cloned().unwrap_or(Value::Null))
    .map_err(|_| invalid(format!("Invalid {field}")))
}

fn encode(value: impl Serialize) -> Result<Value, ApiError> {
  serde_json::to_value(value).map_err(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "Could not encode daemon response"))
}

/// These operations apply only to the local machine. Hosted clients continue
/// to use the explicit HTTP command surface and its session/share projections.
pub(super) async fn local_command(state: &ApiState, command: &str, payload: &Value) -> Option<Result<Value, ApiError>> {
  macro_rules! request {
    ($field:literal) => {
      match argument(payload, $field) {
        Ok(value) => value,
        Err(error) => return Some(Err(error)),
      }
    };
  }
  macro_rules! call {
    ($method:ident) => {
      state
        .service
        .$method(request!("request"))
        .await
        .map_err(invalid)
        .and_then(encode)
    };
  }
  Some(match command {
    "get_session_creation_options" => call!(get_session_creation_options),
    "set_opencode_runtime_extensions" => call!(set_opencode_runtime_extensions),
    "compare_opencode_runtime_extensions" => call!(compare_opencode_runtime_extensions),
    "list_opencode_runtime_mcp_servers" => encode(
      state
        .service
        .list_opencode_runtime_mcp_servers(request!("request"))
        .await,
    ),
    "save_grok_runtime_profile" => call!(save_grok_runtime_profile),
    "set_grok_web_policy" => call!(set_grok_web_policy),
    "save_codex_runtime_profile" => call!(save_codex_runtime_profile),
    "set_codex_web_search_policy" => call!(set_codex_web_search_policy),
    "set_codex_view_image_policy" => call!(set_codex_view_image_policy),
    "set_codex_mcp_servers" => call!(set_codex_mcp_servers),
    "compare_codex_mcp_servers" => call!(compare_codex_mcp_servers),
    "set_codex_subagents" => call!(set_codex_subagents),
    "compare_codex_subagents" => call!(compare_codex_subagents),
    "grok_project_subagent_configuration" => encode(
      state
        .service
        .grok_project_subagent_configuration(request!("request"))
        .await,
    ),
    "set_grok_project_subagent_configuration" => encode(
      state
        .service
        .set_grok_project_subagent_configuration(request!("request"))
        .await,
    ),
    "compare_grok_project_subagent_configuration" => encode(
      state
        .service
        .compare_grok_project_subagent_configuration(request!("request"))
        .await,
    ),
    "attach_session" => encode(state.service.attach_session(request!("request")).await),
    "submit_bound_input" => call!(submit_bound_input),
    "begin_sdk_session_input" => call!(begin_sdk_session_input),
    "get_session_input_receipt" => call!(get_session_input_receipt),
    "lookup_session_input_receipt" => call!(lookup_session_input_receipt),
    "list_session_mcp_servers" => encode(state.service.list_session_mcp_servers(request!("request")).await),
    "get_codex_mcp_server_status" => encode(state.service.get_codex_mcp_server_status(request!("request")).await),
    "session_mcp_capabilities" => encode(state.service.session_mcp_capabilities(request!("request")).await),
    "session_mcp_configuration" => encode(state.service.session_mcp_configuration(request!("request")).await),
    "set_session_mcp_configuration" => encode(state.service.set_session_mcp_configuration(request!("request")).await),
    "prepare_session_mcp_apply" => encode(state.service.prepare_session_mcp_apply(request!("request")).await),
    "apply_session_mcp_configuration" => {
      encode(state.service.apply_session_mcp_configuration(request!("request")).await)
    }
    "get_session_mcp_apply_receipt" => encode(state.service.get_session_mcp_apply_receipt(request!("request")).await),
    "compare_session_mcp_configuration" => encode(
      state
        .service
        .compare_session_mcp_configuration(request!("request"))
        .await,
    ),
    "replace_session_mcp_servers" => encode(state.service.replace_session_mcp_servers(request!("request")).await),
    "get_session_mcp_replacement_receipt" => encode(
      state
        .service
        .get_session_mcp_replacement_receipt(request!("request"))
        .await,
    ),
    "get_session_grok_subagents" => encode(state.service.get_session_grok_subagents(request!("request")).await),
    "set_session_grok_subagents" => encode(state.service.set_session_grok_subagents(request!("request")).await),
    "compare_session_grok_subagents" => encode(state.service.compare_session_grok_subagents(request!("request")).await),
    "get_session_zcode_subagent_configuration" => encode(
      state
        .service
        .get_session_zcode_subagent_configuration(request!("request"))
        .await,
    ),
    "set_session_zcode_subagent_configuration" => encode(
      state
        .service
        .set_session_zcode_subagent_configuration(request!("request"))
        .await,
    ),
    "compare_session_zcode_subagent_configuration" => encode(
      state
        .service
        .compare_session_zcode_subagent_configuration(request!("request"))
        .await,
    ),
    "session_subagent_capabilities" => encode(state.service.session_subagent_capabilities(request!("request")).await),
    "list_session_subagents" => encode(state.service.list_session_subagents(request!("request")).await),
    "cancel_session_subagent" => encode(state.service.cancel_session_subagent(request!("request")).await),
    "get_subagent_cancellation_receipt" => encode(state.service.get_subagent_cancellation_receipt(request!("request"))),
    "list_session_creation_models" => call!(list_session_creation_models),
    "get_managed_session" => call!(get_managed_session),
    "get_managed_session_receipt" => call!(get_managed_session_receipt),
    "stop_managed_session" => call!(stop_managed_session),
    "resume_managed_session" => call!(resume_managed_session),
    "respond_managed_session_dialog" => call!(respond_managed_session_dialog),
    "create_project_session" => encode(state.service.create_project_session(request!("request")).await),
    "create_session_with_mcp" => encode(state.service.create_session_with_mcp(request!("request")).await),
    "create_session_with_extensions" => encode(state.service.create_session_with_extensions(request!("request")).await),
    "get_prepared_session_receipt" => call!(get_prepared_session_receipt),
    "get_prepared_session_with_extensions_receipt" => call!(get_prepared_session_with_extensions_receipt),
    "list_sdk_session_interactions" => call!(list_sdk_session_interactions),
    "list_sdk_child_interactions" => encode(state.service.list_sdk_child_interactions(request!("request")).await),
    "list_session_app_tool_calls" => encode(state.service.list_session_app_tool_calls(request!("request")).await),
    "respond_session_app_tool_call" => encode(state.service.respond_session_app_tool_call(request!("request")).await),
    "get_session_app_tool_receipt" => encode(state.service.get_session_app_tool_receipt(request!("request")).await),
    "get_sdk_session_interaction_receipt" => state
      .service
      .get_sdk_session_interaction_receipt(request!("request"))
      .map_err(invalid)
      .and_then(encode),
    "respond_sdk_session_interaction" => call!(respond_sdk_session_interaction),
    "get_runtime_instance_status" => {
      let instance: String = request!("instance_id");
      state.service.runtime_instance_status(&instance).map_err(invalid)
    }
    "get_tool_inventory" => tokio::task::spawn_blocking(|| {
      let configured = tokn_viewer_core::rpc_profiles::RpcProfileStore::local_executables().map_err(invalid)?;
      encode(tokn_session_tools::host_inventory(&configured).map_err(invalid)?)
    })
    .await
    .unwrap_or_else(|_| Err(error(StatusCode::INTERNAL_SERVER_ERROR, "Tool inventory interrupted"))),
    "list_reader_runtimes" => encode(state.service.list_runtimes().await),
    "restart_reader_runtime" => call!(restart_runtime),
    "register_project" => {
      let service = state.service.clone();
      let request = request!("request");
      let events = state.events.clone();
      tokio::task::spawn_blocking(move || {
        let project = encode(service.register_project(request).map_err(invalid)?)?;
        let _ = events.send(ViewerEvent::new("registered-projects-changed", project.clone()));
        Ok(project)
      })
      .await
      .unwrap_or_else(|_| {
        Err(error(
          StatusCode::INTERNAL_SERVER_ERROR,
          "Project registration interrupted",
        ))
      })
    }
    "configure_relay" => {
      let service = state.service.clone();
      let settings = request!("settings");
      // Keep the disk write and live configuration under one lock even if the caller exits.
      tokio::spawn(async move { configure_relay(&service, settings).await })
        .await
        .unwrap_or_else(|_| {
          Err(error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Reader configuration interrupted",
          ))
        })
    }
    _ => return None,
  })
}

async fn configure_relay(service: &ViewerService, settings: RelaySettings) -> Result<Value, ApiError> {
  let _guard = service.relay.configure_lock.lock().await;
  let saved = settings.clone();
  tokio::task::spawn_blocking(move || {
    relay_settings::save(
      &relay_settings::native_path(&tokn_session_storage::SessionPaths::discover()?)?,
      &saved,
    )
  })
  .await
  .map_err(|_| {
    error(
      StatusCode::INTERNAL_SERVER_ERROR,
      "Saving reader settings was interrupted",
    )
  })?
  .map_err(invalid)?;
  service.relay.configure(settings).map_err(invalid)?;
  let _ = service.request_session_index_retry();
  encode(service.relay.status())
}
