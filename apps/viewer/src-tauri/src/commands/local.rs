//! The daemon validates and executes each command. Keep the native IPC names as
//! an explicit allowlist so a webview can never select a private daemon method.
use crate::local_viewer::LocalViewer;
use serde_json::{Value, json};
use tauri::{
  AppHandle, State,
  ipc::{InvokeBody, Request},
};
use tokn_session_sdk::{InputReceipt, InputReceiptLookup, Message, Uuid};
use tokn_viewer_core::{model::SubmitSessionInputRequest, workspace::SessionCreationError};

#[tauri::command]
pub async fn initialize_local_viewer(app: AppHandle, state: State<'_, LocalViewer>) -> Result<(), String> {
  state.service(&app).await.map(|_| ())
}

fn payload(request: &Request<'_>) -> Result<Value, String> {
  match request.body() {
    InvokeBody::Json(value) => Ok(value.clone()),
    InvokeBody::Raw(_) => Err("Expected a JSON Viewer request".into()),
  }
}

macro_rules! daemon_commands {
  ($($name:ident),+ $(,)?) => {
    $(
      #[tauri::command]
      pub async fn $name(app: AppHandle, state: State<'_, LocalViewer>, request: Request<'_>) -> Result<Value, String> {
        let payload = payload(&request)?;
        state.service(&app).await?.invoke(stringify!($name), payload).await
      }
    )+
  }
}

daemon_commands!(
  list_sessions,
  list_session_children,
  open_session_list,
  renew_session_lists,
  release_session_list,
  open_session,
  release_session,
  renew_session_subscriptions,
  subscribe_background_updates,
  renew_background_subscriptions,
  load_event_page,
  load_event_detail,
  load_trajectory_event_page,
  acknowledge_session_attention,
  update_session_view,
  load_session_details,
  inspect_session_event,
  get_session_index_progress,
  retry_session_index,
  get_relay_status,
  configure_relay,
  get_machine_settings,
  get_tool_inventory,
  get_session_input_status,
  get_session_question_status,
  submit_session_question_answers,
  list_session_interactions,
  respond_session_interaction,
  get_session_control,
  set_session_control,
  cancel_session_turn,
  get_session_model_status,
  list_session_models,
  load_session_image,
  upload_image_chunk,
  release_image_upload,
  get_session_creation_options,
  list_session_creation_models,
  list_registered_projects,
  register_project,
  get_managed_session,
  stop_managed_session,
  resume_managed_session,
  respond_managed_session_dialog,
  get_rpc_runtime_profiles,
  validate_rpc_runtime_profile,
  save_rpc_runtime_profile,
  delete_rpc_runtime_profile,
  list_rpc_runtimes,
  start_rpc_runtime,
  close_rpc_runtime,
  restart_rpc_session_worker,
);

fn session_message(request: SubmitSessionInputRequest) -> Result<(String, Message), String> {
  let request_id = Uuid::parse_str(&request.request_id).map_err(|_| "Invalid session input request ID")?;
  Ok((
    request.session_key,
    Message {
      request_id,
      text: request.text,
      delivery: request.delivery,
      image_ids: request.image_ids,
      model_selection: request.model_selection,
      hidden_tools: request.hidden_tools,
    },
  ))
}

#[tauri::command]
pub async fn prepare_session_input_receipt(
  app: AppHandle,
  state: State<'_, LocalViewer>,
  request: SubmitSessionInputRequest,
) -> Result<InputReceiptLookup, String> {
  let (session_key, message) = session_message(request)?;
  state
    .session_client(&app)
    .await?
    .session_by_key(session_key)
    .prepare_input_receipt(&message)
    .await
    .map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn submit_session_input(
  app: AppHandle,
  state: State<'_, LocalViewer>,
  request: SubmitSessionInputRequest,
) -> Result<InputReceipt, String> {
  let (session_key, message) = session_message(request)?;
  state
    .session_client(&app)
    .await?
    .session_by_key(session_key)
    .send(&message)
    .await
    .map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn lookup_session_input_receipt(
  app: AppHandle,
  state: State<'_, LocalViewer>,
  request: InputReceiptLookup,
) -> Result<InputReceipt, String> {
  state
    .session_client(&app)
    .await?
    .session_by_key(request.session_key())
    .lookup_input_receipt(&request)
    .await
    .map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn create_project_session(
  app: AppHandle,
  state: State<'_, LocalViewer>,
  request: Value,
) -> Result<Value, SessionCreationError> {
  let client = state.service(&app).await.map_err(|message| SessionCreationError {
    message,
    may_have_started: false,
  })?;
  client
    .call("create_project_session", json!({ "request": request }))
    .await
    .map_err(uncertain_creation)?
}

fn uncertain_creation(message: String) -> SessionCreationError {
  SessionCreationError {
    message,
    may_have_started: true,
  }
}
