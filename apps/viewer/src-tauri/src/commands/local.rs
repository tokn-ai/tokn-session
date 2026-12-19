//! The local webview uses typed SDK operations through an explicit IPC surface.
use crate::local_viewer::LocalViewer;
use tauri::{AppHandle, State};
use tokn_session_sdk::{DaemonError, Error, InputReceipt, InputReceiptLookup, Message, SessionDelta, Uuid, viewer::*};
use tokn_viewer_core::model::SubmitSessionInputRequest;

#[tauri::command]
pub async fn initialize_local_viewer(app: AppHandle, state: State<'_, LocalViewer>) -> Result<(), String> {
  state.api_client(&app).await.map(|_| ())
}

macro_rules! viewer_commands {
  ($($name:ident($($arg:ident: $input:ty $(=> $value:expr)?)?) -> $output:ty;)+) => {
    $(
      #[tauri::command]
      pub async fn $name(app: AppHandle, state: State<'_, LocalViewer>, $($arg: $input)?) -> Result<$output, String> {
        state.api_client(&app).await?.viewer()
          .$name($(viewer_commands!(@arg $arg $(=> $value)?))?).await
          .map_err(|error| error.to_string())
      }
    )+
  };
  (@arg $arg:ident => $value:expr) => { $value };
  (@arg $arg:ident) => { $arg };
}

viewer_commands! {
  list_sessions(request: ListSessionsRequest) -> ListSessionsResponse;
  list_session_children(request: ListSessionChildrenRequest) -> ListSessionChildrenResponse;
  open_session_list(request: OpenSessionListRequest) -> SessionListUpdate;
  renew_session_lists(ids: Vec<String> => &ids) -> SessionSubscriptionRenewal;
  release_session_list(request: SessionListSubscriptionRequest) -> bool;
  open_session(request: OpenSessionRequest) -> SessionDelta;
  release_session(request: SessionReleaseRequest) -> SessionReleaseResponse;
  renew_session_subscriptions(ids: Vec<String> => &ids) -> SessionSubscriptionRenewal;
  subscribe_background_updates(request: BackgroundUpdatesRequest) -> BackgroundUpdatesSubscription;
  renew_background_subscriptions(ids: Vec<String> => &ids) -> BackgroundSubscriptionRenewal;
  load_event_page(request: EventPageRequest) -> EventPage;
  load_event_detail(request: LoadEventDetailRequest) -> EventDetail;
  load_trajectory_event_page(request: LoadTrajectoryEventPageRequest) -> TrajectoryEventPage;
  acknowledge_session_attention(request: AcknowledgeSessionAttentionRequest) -> AcknowledgeSessionAttentionResponse;
  update_session_view(request: SessionViewRequest) -> ();
  load_session_details(request: SessionDetailsRequest) -> EventDetail;
  inspect_session_event(request: LoadEventDetailRequest) -> EventDetail;
  get_session_index_progress() -> SessionIndexProgress;
  retry_session_index() -> SessionIndexProgress;
  get_relay_status() -> RelayStatus;
  configure_relay(settings: RelaySettings) -> RelayStatus;
  get_machine_settings() -> MachineSettingsSnapshot;
  get_tool_inventory() -> ToolInventory;

  get_session_input_status(request: SessionInputStatusRequest) -> SessionInputStatus;
  get_session_question_status(request: SessionQuestionStatusRequest) -> SessionQuestionStatus;
  submit_session_question_answers(request: SubmitSessionQuestionAnswersRequest) -> InputReceipt;
  list_session_interactions(request: SessionInteractionsRequest) -> SessionInteractions;
  respond_session_interaction(request: RespondSessionInteractionRequest) -> InputReceipt;
  get_session_control(request: SessionControlRequest) -> SessionControlStatus;
  set_session_control(request: SetSessionControlRequest) -> SessionControlStatus;
  cancel_session_turn(request: CancelSessionTurnRequest) -> InputReceipt;
  get_session_model_status(request: SessionModelStatusRequest) -> SessionModelStatus;
  list_session_models(request: ListSessionModelsRequest) -> ListSessionModelsResponse;
  load_session_image(request: LoadSessionImageRequest) -> SessionImage;
  upload_image_chunk(request: UploadImageChunkRequest) -> UploadImageChunkResponse;
  release_image_upload(request: ReleaseImageUploadRequest) -> ();

  get_session_creation_options(request: SessionCreationOptionsRequest) -> SessionCreationOptions;
  list_session_creation_models(request: ListSessionCreationModelsRequest) -> SessionCreationModels;
  list_registered_projects() -> ProjectWorkspaceSnapshot;
  register_project(request: RegisterProjectRequest) -> RegisteredProject;
  get_managed_session(request: ManagedSessionRequest) -> Option<ManagedSessionSnapshot>;
  stop_managed_session(request: ManagedSessionRequest) -> ManagedSessionSnapshot;
  resume_managed_session(request: ManagedSessionRequest) -> ManagedSessionSnapshot;
  respond_managed_session_dialog(request: ManagedSessionDialogResponse) -> ManagedSessionSnapshot;

  get_rpc_runtime_profiles() -> RpcRuntimeProfilesSnapshot;
  validate_rpc_runtime_profile(request: RpcRuntimeProfileInput) -> RpcProfileValidation;
  save_rpc_runtime_profile(request: RpcSaveProfileRequest) -> RpcRuntimeProfilesSnapshot;
  delete_rpc_runtime_profile(request: RpcRemoveProfileRequest) -> RpcRuntimeProfilesSnapshot;
  list_rpc_runtimes() -> RpcRuntimeInventory;
  start_rpc_runtime(request: RpcStartRuntimeRequest) -> RpcRuntimeInfo;
  close_rpc_runtime(request: RpcCloseRuntimeRequest) -> RpcCloseRuntimeResponse;
  restart_rpc_session_worker(request: RuntimeRestartRequest) -> RuntimeRestartResponse;
}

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
    .api_client(&app)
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
    .api_client(&app)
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
    .api_client(&app)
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
  request: CreateProjectSessionRequest,
) -> Result<ManagedSessionSnapshot, SessionCreationError> {
  let client = state.api_client(&app).await.map_err(|message| SessionCreationError {
    message,
    may_have_started: false,
  })?;
  client
    .viewer()
    .create_project_session(request)
    .await
    .map_err(creation_dispatch_error)?
}

fn creation_dispatch_error(error: Error) -> SessionCreationError {
  SessionCreationError {
    message: error.to_string(),
    may_have_started: !matches!(
      error,
      Error::InvalidRequest(_) | Error::Daemon(DaemonError::InvalidRequest(_) | DaemonError::Unavailable(_))
    ),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn creation_preserves_uncertainty_after_dispatch() {
    let not_sent = creation_dispatch_error(DaemonError::Unavailable("Unavailable".into()).into());
    assert!(!not_sent.may_have_started);

    let lost = creation_dispatch_error(DaemonError::DeliveryUnknown("Response lost".into()).into());
    assert!(lost.may_have_started);
    assert_eq!(lost.message, "Response lost");

    let rejected = creation_dispatch_error(
      DaemonError::Rejected {
        status: 500,
        message: "Could not encode the creation response".into(),
      }
      .into(),
    );
    assert!(rejected.may_have_started);
  }
}
