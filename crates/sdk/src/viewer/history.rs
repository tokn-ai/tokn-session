use super::ViewerClient;
use crate::{Error, SessionDelta};
use serde_json::json;

pub use tokn_viewer_core::{
  background::{
    BackgroundScope, BackgroundSubscriptionRenewal, BackgroundUpdateLevel, BackgroundUpdatesRequest,
    BackgroundUpdatesSubscription,
  },
  delivery::SessionDetailsRequest,
  images::{ImageVariant, LoadSessionImageRequest, SessionImage},
  model::{
    AcknowledgeSessionAttentionRequest, AcknowledgeSessionAttentionResponse, EventDetail, EventPage, EventPageRequest,
    EventSummary, HistoryWindowMode, ListSessionChildrenRequest, ListSessionChildrenResponse, ListSessionsRequest,
    ListSessionsResponse, LoadEventDetailRequest, LoadTrajectoryEventPageRequest, PageDirection, SessionActivityFilter,
    SessionOrder, SessionQuery, SessionSummary, SessionViewRequest, TrajectoryEventPage, ViewerProvider,
  },
  session_list::{OpenSessionListRequest, SessionListEntry, SessionListSubscriptionRequest, SessionListUpdate},
  updates::{
    HistoryScope, OpenSessionRequest, OrderEdit, OrderEdits, ResourceDelta, SessionReleaseRequest,
    SessionReleaseResponse, SessionResume, SessionSubscriptionRenewal, UpdateLevel, UpdateScope,
  },
};

impl ViewerClient<'_> {
  /// Read a page of indexed sessions with the full Viewer query and pagination.
  pub async fn list_sessions(&self, request: ListSessionsRequest) -> Result<ListSessionsResponse, Error> {
    self.client.request("list_sessions", request).await
  }

  pub async fn list_session_children(
    &self,
    request: ListSessionChildrenRequest,
  ) -> Result<ListSessionChildrenResponse, Error> {
    self.client.request("list_session_children", request).await
  }

  /// Open a live list and obtain its baseline or changes since a retained cursor.
  pub async fn open_session_list(&self, request: OpenSessionListRequest) -> Result<SessionListUpdate, Error> {
    self.client.request("open_session_list", request).await
  }

  pub async fn renew_session_lists(&self, ids: &[String]) -> Result<SessionSubscriptionRenewal, Error> {
    self.client.command("renew_session_lists", json!({ "ids": ids })).await
  }

  pub async fn release_session_list(&self, request: SessionListSubscriptionRequest) -> Result<bool, Error> {
    self.client.request("release_session_list", request).await
  }

  /// Open a session projection and obtain its baseline or changes from a retained revision.
  pub async fn open_session(&self, request: OpenSessionRequest) -> Result<SessionDelta, Error> {
    self.client.request("open_session", request).await
  }

  pub async fn release_session(&self, request: SessionReleaseRequest) -> Result<SessionReleaseResponse, Error> {
    self.client.request("release_session", request).await
  }

  pub async fn renew_session_subscriptions(&self, ids: &[String]) -> Result<SessionSubscriptionRenewal, Error> {
    self
      .client
      .command("renew_session_subscriptions", json!({ "ids": ids }))
      .await
  }

  /// Register background activity interests without opening a history window.
  pub async fn subscribe_background_updates(
    &self,
    request: BackgroundUpdatesRequest,
  ) -> Result<BackgroundUpdatesSubscription, Error> {
    self.client.request("subscribe_background_updates", request).await
  }

  pub async fn renew_background_subscriptions(&self, ids: &[String]) -> Result<BackgroundSubscriptionRenewal, Error> {
    self
      .client
      .command("renew_background_subscriptions", json!({ "ids": ids }))
      .await
  }

  pub async fn load_event_page(&self, request: EventPageRequest) -> Result<EventPage, Error> {
    self.client.request("load_event_page", request).await
  }

  pub async fn load_event_detail(&self, request: LoadEventDetailRequest) -> Result<EventDetail, Error> {
    self.client.request("load_event_detail", request).await
  }

  pub async fn load_trajectory_event_page(
    &self,
    request: LoadTrajectoryEventPageRequest,
  ) -> Result<TrajectoryEventPage, Error> {
    self.client.request("load_trajectory_event_page", request).await
  }

  /// Acknowledge the exact attention revision accepted by the Viewer.
  pub async fn acknowledge_session_attention(
    &self,
    request: AcknowledgeSessionAttentionRequest,
  ) -> Result<AcknowledgeSessionAttentionResponse, Error> {
    self.client.request("acknowledge_session_attention", request).await
  }

  pub async fn update_session_view(&self, request: SessionViewRequest) -> Result<(), Error> {
    self.client.request("update_session_view", request).await
  }

  /// Read the tool display projection, which omits its native payload.
  pub async fn load_session_details(&self, request: SessionDetailsRequest) -> Result<EventDetail, Error> {
    self.client.request("load_session_details", request).await
  }

  pub async fn inspect_session_event(&self, request: LoadEventDetailRequest) -> Result<EventDetail, Error> {
    self.client.request("inspect_session_event", request).await
  }

  pub async fn load_session_image(&self, request: LoadSessionImageRequest) -> Result<SessionImage, Error> {
    self.client.request("load_session_image", request).await
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::{Client, viewer::run};
  use std::future::ready;

  #[test]
  fn viewer_subscription_commands_preserve_request_and_reply_shapes() {
    run(async {
      let client = Client::connect_remote(|command, payload| {
        let response = match command {
          "sdk_info" => json!({"protocol_version": tokn_session_daemon::SDK_PROTOCOL_VERSION}),
          "renew_session_lists" => {
            assert_eq!(payload, json!({"ids": ["list"]}));
            json!({"renewed_ids": ["list"], "missing_ids": []})
          }
          "renew_session_subscriptions" => {
            assert_eq!(payload, json!({"ids": ["session"]}));
            json!({"renewed_ids": [], "missing_ids": ["session"]})
          }
          "renew_background_subscriptions" => {
            assert_eq!(payload, json!({"ids": ["background"]}));
            json!({"renewed": true})
          }
          "subscribe_background_updates" => {
            assert_eq!(
              payload,
              json!({"request": {"subscription_id": "background", "scope": "sidebar", "level": "messages",
                "session_keys": [], "unsubscribe": true}})
            );
            json!({"subscription_id": "background", "unsubscribed": true})
          }
          _ => panic!("unexpected Viewer command {command}"),
        };
        ready(Ok(response))
      })
      .await
      .unwrap();
      let viewer = client.viewer();

      let lists = viewer.renew_session_lists(&["list".into()]).await.unwrap();
      assert_eq!(lists.renewed_ids, ["list"]);
      let sessions = viewer.renew_session_subscriptions(&["session".into()]).await.unwrap();
      assert_eq!(sessions.missing_ids, ["session"]);
      let background = viewer
        .renew_background_subscriptions(&["background".into()])
        .await
        .unwrap();
      assert!(background.renewed);
      let unsubscribe = viewer
        .subscribe_background_updates(BackgroundUpdatesRequest {
          subscription_id: "background".into(),
          scope: BackgroundScope::Sidebar,
          level: BackgroundUpdateLevel::Messages,
          session_keys: vec![],
          unsubscribe: true,
        })
        .await
        .unwrap();
      assert_eq!(
        serde_json::to_value(unsubscribe).unwrap(),
        json!({"subscription_id": "background", "unsubscribed": true})
      );
    });
  }
}
