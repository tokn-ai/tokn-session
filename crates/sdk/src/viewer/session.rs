use super::ViewerClient;
use crate::{Error, InputReceipt};

pub use tokn_interaction_core::admission::SessionInputReceiptLookup;
pub use tokn_viewer_core::{
  images::{ImageTarget, ReleaseImageUploadRequest, UploadImageChunkRequest, UploadImageChunkResponse},
  interactions::{
    RespondSessionInteractionRequest, SessionInteraction, SessionInteractions, SessionInteractionsRequest,
  },
  model::{
    SessionInputStatus, SessionInputStatusRequest, SessionQuestionAnswer, SessionQuestionStatus,
    SessionQuestionStatusRequest, SubmitSessionQuestionAnswersRequest,
  },
  models::{
    ListSessionModelsRequest, ListSessionModelsResponse, ModelInputMode, SessionModelStatus, SessionModelStatusRequest,
  },
  session_supervisor::{
    CancelSessionTurnRequest, SessionControlRequest, SessionControlStatus, SessionTransport, SetSessionControlRequest,
  },
  workspace::{
    CreateProjectSessionRequest, ListSessionCreationModelsRequest, ManagedSessionDialog, ManagedSessionDialogResponse,
    ManagedSessionRequest, ManagedSessionSnapshot, ManagedSessionStatus, ProjectWorkspaceSnapshot,
    RegisterProjectRequest, RegisteredProject, SessionCreationError, SessionCreationModelSelection,
    SessionCreationModels, SessionCreationOptions, SessionCreationOptionsRequest, SessionCreationProvider,
    SessionCreationRuntime,
  },
};

impl ViewerClient<'_> {
  /// Read the current composer and attachment capabilities of an existing session.
  pub async fn get_session_input_status(
    &self,
    request: SessionInputStatusRequest,
  ) -> Result<SessionInputStatus, Error> {
    self.client.request("get_session_input_status", request).await
  }

  /// Read the answerable questions associated with a recorded request.
  pub async fn get_session_question_status(
    &self,
    request: SessionQuestionStatusRequest,
  ) -> Result<SessionQuestionStatus, Error> {
    self.client.request("get_session_question_status", request).await
  }

  /// Submit answers to an observed question request.
  pub async fn submit_session_question_answers(
    &self,
    request: SubmitSessionQuestionAnswersRequest,
  ) -> Result<InputReceipt, Error> {
    self.client.request("submit_session_question_answers", request).await
  }

  /// List the pending native interactions visible to this Viewer connection.
  pub async fn list_session_interactions(
    &self,
    request: SessionInteractionsRequest,
  ) -> Result<SessionInteractions, Error> {
    self.client.request("list_session_interactions", request).await
  }

  /// Answer a native interaction on its observed session and runtime instance.
  pub async fn respond_session_interaction(
    &self,
    request: RespondSessionInteractionRequest,
  ) -> Result<InputReceipt, Error> {
    self.client.request("respond_session_interaction", request).await
  }

  /// Read the current control status, including available live output.
  pub async fn get_session_control(&self, request: SessionControlRequest) -> Result<SessionControlStatus, Error> {
    self.client.request("get_session_control", request).await
  }

  /// Set the control transport on this session.
  pub async fn set_session_control(&self, request: SetSessionControlRequest) -> Result<SessionControlStatus, Error> {
    self.client.request("set_session_control", request).await
  }

  /// Request cancellation of the session's current turn.
  pub async fn cancel_session_turn(&self, request: CancelSessionTurnRequest) -> Result<InputReceipt, Error> {
    self.client.request("cancel_session_turn", request).await
  }

  /// Inspect a stored message receipt using its original payload fingerprint.
  pub async fn lookup_session_input_receipt(&self, request: SessionInputReceiptLookup) -> Result<InputReceipt, Error> {
    self.client.request("lookup_session_input_receipt", request).await
  }

  /// Inspect a local interaction reply using its exact fingerprint.
  pub async fn lookup_session_interaction_receipt(
    &self,
    request: SessionInputReceiptLookup,
  ) -> Result<InputReceipt, Error> {
    self.client.request("lookup_session_interaction_receipt", request).await
  }

  /// Inspect the result of a local cancellation without dispatching Stop again.
  pub async fn lookup_session_cancel_receipt(&self, request: CancelSessionTurnRequest) -> Result<InputReceipt, Error> {
    self.client.request("lookup_session_cancel_receipt", request).await
  }

  /// Read the model state and model-selection capabilities of this session.
  pub async fn get_session_model_status(
    &self,
    request: SessionModelStatusRequest,
  ) -> Result<SessionModelStatus, Error> {
    self.client.request("get_session_model_status", request).await
  }

  /// List the models offered by the session's current runtime.
  pub async fn list_session_models(
    &self,
    request: ListSessionModelsRequest,
  ) -> Result<ListSessionModelsResponse, Error> {
    self.client.request("list_session_models", request).await
  }

  /// Upload one chunk of a session or project image selected by the Viewer.
  pub async fn upload_image_chunk(&self, request: UploadImageChunkRequest) -> Result<UploadImageChunkResponse, Error> {
    self.client.request("upload_image_chunk", request).await
  }

  /// Release a staged upload through its original target and upload ID.
  pub async fn release_image_upload(&self, request: ReleaseImageUploadRequest) -> Result<(), Error> {
    self.client.request("release_image_upload", request).await
  }

  /// Read the providers and launch plans offered for one project.
  pub async fn get_session_creation_options(
    &self,
    request: SessionCreationOptionsRequest,
  ) -> Result<SessionCreationOptions, Error> {
    self.client.request("get_session_creation_options", request).await
  }

  /// List model choices for the exact provider and launch plan in a draft.
  pub async fn list_session_creation_models(
    &self,
    request: ListSessionCreationModelsRequest,
  ) -> Result<SessionCreationModels, Error> {
    self.client.request("list_session_creation_models", request).await
  }

  /// Read registered projects and their current discovery status.
  pub async fn list_registered_projects(&self) -> Result<ProjectWorkspaceSnapshot, Error> {
    self.client.projects().await
  }

  /// Register a project folder using the Viewer request's optional display name.
  pub async fn register_project(&self, request: RegisterProjectRequest) -> Result<RegisteredProject, Error> {
    self.client.request("register_project", request).await
  }

  /// Read a managed session with its full Viewer history summary when available.
  pub async fn get_managed_session(
    &self,
    request: ManagedSessionRequest,
  ) -> Result<Option<ManagedSessionSnapshot>, Error> {
    self.client.request("get_managed_session", request).await
  }

  /// Stop an in-flight launch or the current turn of a managed session.
  pub async fn stop_managed_session(&self, request: ManagedSessionRequest) -> Result<ManagedSessionSnapshot, Error> {
    self.client.request("stop_managed_session", request).await
  }

  /// Resume a managed session through its provider's supported workflow.
  pub async fn resume_managed_session(&self, request: ManagedSessionRequest) -> Result<ManagedSessionSnapshot, Error> {
    self.client.request("resume_managed_session", request).await
  }

  /// Answer the current managed session dialog.
  pub async fn respond_managed_session_dialog(
    &self,
    request: ManagedSessionDialogResponse,
  ) -> Result<ManagedSessionSnapshot, Error> {
    self.client.request("respond_managed_session_dialog", request).await
  }

  /// Submit a Viewer draft with its retained request ID and selected launch plan.
  /// The inner result preserves the host's creation outcome. A connection loss
  /// remains a transport error so the caller can recover the original draft.
  pub async fn create_project_session(
    &self,
    request: CreateProjectSessionRequest,
  ) -> Result<Result<ManagedSessionSnapshot, SessionCreationError>, Error> {
    self.client.request("create_project_session", request).await
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::{Client, DaemonError, Provider, SDK_PROTOCOL_VERSION, viewer::run};
  use serde_json::{Value, json};
  use std::{
    future::ready,
    sync::{
      Arc,
      atomic::{AtomicUsize, Ordering},
    },
  };

  const REQUEST_ID: &str = "e05acf1e-f4cf-4050-8083-31ef8f242642";

  #[test]
  fn sdk_handshake_reports_stale_and_missing_protocol() {
    let older_protocol = SDK_PROTOCOL_VERSION - 1;
    for (reply, reported) in [
      (Ok(json!({"protocol_version": older_protocol})), Some(older_protocol)),
      (
        Err(DaemonError::Rejected {
          status: 404,
          message: "Unknown Viewer API route".into(),
        }),
        None,
      ),
    ] {
      run(async {
        let result = Client::connect_remote(move |command, payload| {
          assert_eq!((command, payload), ("sdk_info", json!({})));
          ready(reply.clone())
        })
        .await;
        assert!(matches!(
          result,
          Err(Error::IncompatibleDaemon {
            expected: SDK_PROTOCOL_VERSION,
            actual,
          }) if actual == reported
        ));
      });
    }
  }

  #[test]
  fn exact_receipt_reads_send_only_the_saved_identity() {
    for command in [
      "lookup_session_input_receipt",
      "lookup_session_interaction_receipt",
      "lookup_session_cancel_receipt",
    ] {
      run(async {
        let client = Client::connect_remote(move |method, payload| {
          ready(if method == "sdk_info" {
            Ok(json!({"protocol_version": SDK_PROTOCOL_VERSION}))
          } else {
            assert_eq!(method, command);
            let mut expected = json!({"session_key": "verified-session", "request_id": REQUEST_ID});
            if command != "lookup_session_cancel_receipt" {
              expected["fingerprint"] = json!(vec![13_u8; 32]);
            }
            assert_eq!(payload, json!({"request": expected}));
            Ok(json!({"request_id": REQUEST_ID, "status": "unknown", "message": "Receipt unavailable"}))
          })
        })
        .await
        .unwrap();
        let viewer = client.viewer();
        let lookup = || SessionInputReceiptLookup {
          session_key: "verified-session".into(),
          request_id: REQUEST_ID.into(),
          fingerprint: [13; 32],
        };
        let result = match command {
          "lookup_session_input_receipt" => viewer.lookup_session_input_receipt(lookup()).await,
          "lookup_session_interaction_receipt" => viewer.lookup_session_interaction_receipt(lookup()).await,
          _ => {
            viewer
              .lookup_session_cancel_receipt(CancelSessionTurnRequest {
                session_key: "verified-session".into(),
                request_id: REQUEST_ID.into(),
              })
              .await
          }
        };
        assert_eq!(result.unwrap().status, crate::InputDeliveryStatus::Unknown);
      });
    }
  }

  #[test]
  fn viewer_creation_preserves_launch_draft_and_full_session_summary() {
    let snapshot = json!({
      "revision": 4,
      "request_id": REQUEST_ID,
      "project_id": "project",
      "provider": "codex",
      "status": "running",
      "session_id": "native-session",
      "session_key": "verified-session",
      "session": {
        "session_key": "verified-session",
        "session_id": "native-session",
        "provider": "codex",
        "title": "Native conversation",
        "preview": "First assistant reply",
        "project": "Fixture project",
        "project_order_ms": 1000,
        "project_key": "fixture-project",
        "cwd": null,
        "updated_at_ms": 1000,
        "timestamp": "2026-01-01T00:00:00Z",
        "parent_session_id": null,
        "is_subagent": false,
        "agent_path": "/root",
        "agent_nickname": null,
        "agent_role": null,
        "child_count": 1,
        "message_count": 2,
        "event_count": 3,
        "history_status": "complete",
        "has_unread": true,
        "has_unread_descendant": false,
        "unread_final_count": 1,
        "unread_descendant_count": 0,
        "is_running": true,
        "has_running_descendant": true,
        "question_attention": {"required_count": 1, "available_count": 1}
      },
      "message": "History is available.",
      "last_turn_error": null,
      "pending_dialog": null,
      "creation_input_state": "accepted",
      "creation_phase": "ready"
    });
    let created = create_via_mock(Ok(json!({"Ok": snapshot}))).unwrap().unwrap();
    assert_eq!(serde_json::to_value(created).unwrap(), snapshot);
  }

  #[test]
  fn viewer_creation_distinguishes_host_rejection_from_unknown_delivery() {
    for may_have_started in [false, true] {
      let rejected = create_via_mock(Ok(json!({"Err": {
        "message": "The host could not confirm creation.",
        "may_have_started": may_have_started
      }})))
      .unwrap()
      .unwrap_err();
      assert_eq!(rejected.message, "The host could not confirm creation.");
      assert_eq!(rejected.may_have_started, may_have_started);
    }

    let unknown = create_via_mock(Err(DaemonError::DeliveryUnknown("Lost response".into()))).unwrap_err();
    assert!(matches!(unknown, Error::Daemon(DaemonError::DeliveryUnknown(message)) if message == "Lost response"));
  }

  fn create_via_mock(
    reply: Result<Value, DaemonError>,
  ) -> Result<Result<ManagedSessionSnapshot, SessionCreationError>, Error> {
    run(async {
      let calls = Arc::new(AtomicUsize::new(0));
      let transport_calls = calls.clone();
      let client = Client::connect_remote(move |command, payload| {
        let reply = match transport_calls.fetch_add(1, Ordering::SeqCst) {
          0 => {
            assert_eq!((command, payload), ("sdk_info", json!({})));
            Ok(json!({"protocol_version": SDK_PROTOCOL_VERSION}))
          }
          1 => {
            assert_eq!(command, "create_project_session");
            assert_eq!(
              payload,
              json!({"request": {
                "request_id": REQUEST_ID,
                "project_id": "project",
                "prompt": "Draft prompt",
                "image_ids": [],
                "provider": "codex",
                "runtime_profile_id": "profile",
                "runtime_revision": 9,
                "runtime_plan_id": "plan",
                "model": {
                  "model_provider": "model-provider",
                  "model_id": "chosen-model",
                  "catalog_revision": "catalog-revision",
                  "runtime_profile_id": "profile",
                  "runtime_revision": 9,
                  "runtime_plan_id": "plan"
                }
              }})
            );
            reply.clone()
          }
          _ => panic!("The SDK must submit the draft only once"),
        };
        ready(reply)
      })
      .await
      .unwrap();
      let result = client
        .viewer()
        .create_project_session(CreateProjectSessionRequest {
          request_id: REQUEST_ID.into(),
          project_id: "project".into(),
          prompt: "Draft prompt".into(),
          image_ids: Vec::new(),
          provider: Provider::Codex,
          runtime_profile_id: Some("profile".into()),
          runtime_revision: Some(9),
          runtime_plan_id: Some("plan".into()),
          coordinator_tools: None,
          model: Some(SessionCreationModelSelection {
            model_provider: Some("model-provider".into()),
            model_id: "chosen-model".into(),
            catalog_revision: "catalog-revision".into(),
            runtime_profile_id: Some("profile".into()),
            runtime_revision: Some(9),
            runtime_plan_id: Some("plan".into()),
          }),
        })
        .await;
      assert_eq!(calls.load(Ordering::SeqCst), 2);
      result
    })
  }
}
