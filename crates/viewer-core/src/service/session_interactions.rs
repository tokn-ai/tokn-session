//! Select the authenticated client's callback policy at the Viewer boundary.
use super::*;
use tokn_interaction_core::InteractionError;
use tokn_session_service::interaction::{
  Audience, RespondSessionInteractionRequest, SessionInteractions, SessionInteractionsRequest,
  SubmitSessionInputResponse,
};

impl ViewerService {
  pub async fn list_session_interactions(
    &self,
    request: SessionInteractionsRequest,
  ) -> Result<SessionInteractions, String> {
    self
      .session_service()
      .pending_interactions(request, Audience::Viewer)
      .await
  }
  pub async fn list_sdk_session_interactions(
    &self,
    request: SessionInteractionsRequest,
  ) -> Result<SessionInteractions, String> {
    self
      .session_service()
      .pending_interactions(request, Audience::PrivateSdk)
      .await
  }
  pub async fn list_sdk_child_interactions(
    &self,
    request: SessionInteractionsRequest,
  ) -> Result<SessionInteractions, InteractionError> {
    self.session_service().child_interactions(request).await
  }
  pub async fn respond_session_interaction(
    &self,
    request: RespondSessionInteractionRequest,
  ) -> Result<SubmitSessionInputResponse, String> {
    self.session_service().respond(request, Audience::Viewer).await
  }
  pub async fn respond_sdk_session_interaction(
    &self,
    request: RespondSessionInteractionRequest,
  ) -> Result<SubmitSessionInputResponse, String> {
    self.session_service().respond(request, Audience::PrivateSdk).await
  }
  pub fn get_sdk_session_interaction_receipt(
    &self,
    request: RespondSessionInteractionRequest,
  ) -> Result<SubmitSessionInputResponse, String> {
    self.session_service().interaction_receipt(request)
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use tokn_interaction_core::PermissionDecision;
  use tokn_session_service::{
    interaction::{InputDeliveryStatus, InputTarget},
    testing::interaction_control_request,
  };

  struct Repository(PathBuf);

  impl ViewerRepository for Repository {
    fn list_session_headers(&self, provider: ViewerProvider) -> Result<Vec<SessionHeader>, String> {
      if provider == ViewerProvider::ZCode {
        tokn_session_zcode::ZCodeSessionSource::new(Some(self.0.clone())).list_session_headers()
      } else {
        Ok(Vec::new())
      }
    }

    fn session_header_exact(&self, _: ViewerProvider, _: &Path, id: &str) -> Result<SessionHeader, String> {
      tokn_session_zcode::ZCodeSessionSource::new(Some(self.0.clone())).session_header_exact(id)
    }

    fn load_fixture(&self, _: &SessionLocator) -> Result<Fixture, String> {
      panic!("interaction inspection must not parse saved messages");
    }
  }

  #[tokio::test]
  async fn inspection_and_stale_responses_never_activate_a_runtime() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("db.sqlite");
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
      .execute_batch(include_str!("../../tests/fixtures/zcode/root_session.sql"))
      .unwrap();
    let header = tokn_session_zcode::ZCodeSessionSource::new(Some(path.clone()))
      .session_header_exact("sess_zcode")
      .unwrap();
    let key = encode_session_key(&locator_for_header(ViewerProvider::ZCode, &header)).unwrap();
    let service = ViewerService::new(Arc::new(Repository(path)));
    service.refresh_provider_catalog(ViewerProvider::ZCode).unwrap();
    let pending = service
      .list_session_interactions(SessionInteractionsRequest {
        session_key: key.clone(),
      })
      .await
      .unwrap();
    assert!(pending.runtime_id.is_none());
    assert!(pending.interactions.is_empty());
    let response = service
      .respond_session_interaction(RespondSessionInteractionRequest {
        session_key: key,
        request_id: uuid::Uuid::new_v4().to_string(),
        runtime_id: "stale-runtime".into(),
        instance_id: "stale-instance".into(),
        interaction_id: "perm_one".into(),
        child_session_id: None,
        response: tokn_interaction_core::InteractionResponse::Permission {
          decision: PermissionDecision::AllowOnce,
        },
      })
      .await
      .unwrap();
    assert_eq!(response.status, InputDeliveryStatus::NotSent);
    assert!(service.list_rpc_runtimes().await.unwrap().runtimes.is_empty());
    service.shutdown_managed_sessions().await;
  }

  struct QoderRepository(PathBuf);

  impl ViewerRepository for QoderRepository {
    fn list_session_headers(&self, provider: ViewerProvider) -> Result<Vec<SessionHeader>, String> {
      if provider == ViewerProvider::Qoder {
        Ok(vec![tokn_session_qoder::read_session_header_exact(
          &self.0,
          "11111111-1111-4111-8111-111111111111",
        )?])
      } else {
        Ok(Vec::new())
      }
    }

    fn session_header_exact(&self, _: ViewerProvider, path: &Path, id: &str) -> Result<SessionHeader, String> {
      tokn_session_qoder::read_session_header_exact(path, id)
    }

    fn load_fixture(&self, _: &SessionLocator) -> Result<Fixture, String> {
      panic!("Qoder interaction inspection must not parse saved messages");
    }
  }

  #[tokio::test]
  async fn qoder_saved_permission_inspection_is_read_only_and_old_instance_response_is_not_sent() {
    let directory = tempfile::tempdir().unwrap();
    let id = "11111111-1111-4111-8111-111111111111";
    let path = directory.path().join(format!("{id}.jsonl"));
    std::fs::write(&path, include_str!("../../tests/fixtures/qoder/root_session.jsonl")).unwrap();
    let header = tokn_session_qoder::read_session_header_exact(&path, id).unwrap();
    let key = encode_session_key(&locator_for_header(ViewerProvider::Qoder, &header)).unwrap();
    let service = ViewerService::new(Arc::new(QoderRepository(path)));
    service.refresh_provider_catalog(ViewerProvider::Qoder).unwrap();
    let pending = service
      .list_session_interactions(SessionInteractionsRequest {
        session_key: key.clone(),
      })
      .await
      .unwrap();
    assert!(pending.runtime_id.is_none());
    assert!(pending.interactions.is_empty());
    let response = service
      .respond_session_interaction(RespondSessionInteractionRequest {
        session_key: key,
        request_id: uuid::Uuid::new_v4().to_string(),
        runtime_id: "old-runtime".into(),
        instance_id: "old-instance".into(),
        interaction_id: "old-permission".into(),
        child_session_id: None,
        response: tokn_interaction_core::InteractionResponse::Permission {
          decision: PermissionDecision::AllowOnce,
        },
      })
      .await
      .unwrap();
    assert_eq!(response.status, InputDeliveryStatus::NotSent);
    assert!(service.list_rpc_runtimes().await.unwrap().runtimes.is_empty());
    service.shutdown_managed_sessions().await;
  }

  #[tokio::test]
  async fn retained_native_response_is_read_only_after_acknowledgement_disconnect() {
    use crate::model::SessionLocator;
    use std::time::Duration;
    use tokio::sync::Notify;

    let root = tempfile::tempdir().unwrap();
    let service = ViewerService::native_daemon(&root.path().join("index.sqlite"), None).unwrap();
    let locator = SessionLocator {
      version: 1,
      provider: ViewerProvider::OpenCode,
      session_id: "fixture-session".into(),
      source_path: root.path().join("missing-history.db"),
    };
    let request = RespondSessionInteractionRequest {
      session_key: encode_session_key(&locator).unwrap(),
      request_id: uuid::Uuid::new_v4().to_string(),
      runtime_id: "fixture-runtime".into(),
      instance_id: "retired-instance".into(),
      interaction_id: "permission".into(),
      child_session_id: None,
      response: tokn_interaction_core::InteractionResponse::Permission {
        decision: PermissionDecision::AllowOnce,
      },
    };
    let lookup = || {
      service
        .get_sdk_session_interaction_receipt(request.clone())
        .unwrap()
        .status
    };
    assert_eq!(lookup(), InputDeliveryStatus::Unknown);

    let broker = service.input_broker.clone();
    let message = interaction_control_request(&request, &request.session_key).unwrap();
    let target = InputTarget {
      provider: locator.provider,
      session_id: locator.session_id,
      session_file: locator.source_path,
    };
    let delivery_started = Arc::new(Notify::new());
    let deliver = Arc::new(Notify::new());
    let caller = tokio::spawn({
      let delivery_started = delivery_started.clone();
      let deliver = deliver.clone();
      async move {
        broker
          .submit_control(&target.identity(), message, async move {
            delivery_started.notify_one();
            deliver.notified().await;
            Ok(crate::input::Admission::Accepted)
          })
          .await
      }
    });
    tokio::time::timeout(Duration::from_secs(2), delivery_started.notified())
      .await
      .unwrap();
    assert_eq!(lookup(), InputDeliveryStatus::Pending);
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    deliver.notify_one();
    tokio::time::timeout(Duration::from_secs(2), async {
      while lookup() == InputDeliveryStatus::Pending {
        tokio::task::yield_now().await;
      }
    })
    .await
    .unwrap();
    assert_eq!(lookup(), InputDeliveryStatus::Accepted);
    let wrong_answer = RespondSessionInteractionRequest {
      response: tokn_interaction_core::InteractionResponse::Permission {
        decision: PermissionDecision::Deny,
      },
      ..request.clone()
    };
    let wrong_instance = RespondSessionInteractionRequest {
      instance_id: "replacement-instance".into(),
      ..request.clone()
    };
    let wrong_child = RespondSessionInteractionRequest {
      child_session_id: Some("unrelated-child".into()),
      ..request
    };
    for wrong in [wrong_answer, wrong_instance, wrong_child] {
      assert_eq!(
        service.get_sdk_session_interaction_receipt(wrong).unwrap().status,
        InputDeliveryStatus::Unknown
      );
    }
    assert!(service.list_rpc_runtimes().await.unwrap().runtimes.is_empty());
  }
}
