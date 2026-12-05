use serde::Deserialize;
use serde_json::{Value, json};
use tokn_viewer_core::{
  delivery::SessionDetailsRequest,
  model::{EventPageRequest, ListSessionChildrenRequest, ListSessionsRequest, LoadEventDetailRequest, PageDirection},
};

use crate::{Client, Error, Session};

pub use tokn_interaction_core::{
  ModelIdentity,
  managed_sessions::{ModelStateSource, SessionModelState},
};
pub use tokn_session_core::model::{
  ModelIdentity as ResponseModelIdentity, ModelObservation, ModelOrigin, ResponseFastMode, ResponseMetadata,
};
pub use tokn_viewer_core::{
  model::{
    HistoryStatus, ListSessionChildrenResponse as SessionChildrenPage, ListSessionsResponse as SessionPage,
    OutstandingQuestion, QuestionAttention, SessionActivityFilter, SessionOrder, SessionQuery, SessionSummary,
    SourceError, ToolOutputPreview, ToolOutputSection, ViewerProvider as HistoryProvider,
  },
  workspace::{ProjectDiscoveryState, ProjectOrigin, ProjectWorkspaceSnapshot as ProjectCatalog},
};

/// A page of recent normalized timeline rows, in chronological order.
#[derive(Debug, Deserialize)]
pub struct HistoryPage {
  pub current_model: SessionModelState,
  pub events: Vec<HistoryEntry>,
  #[serde(rename = "previous_cursor")]
  pub older_cursor: Option<String>,
  pub total_events: usize,
  pub history_status: HistoryStatus,
  /// A follow failure when the daemon is serving its last available history.
  pub follow_error: Option<String>,
  pub outstanding_questions: Vec<OutstandingQuestion>,
}

#[derive(Debug, Deserialize)]
pub struct HistoryEntry {
  pub event_key: String,
  #[serde(rename = "type")]
  pub kind: String,
  pub timestamp: Option<String>,
  pub phase: Option<String>,
  pub role: Option<String>,
  pub title: String,
  pub summary: String,
  pub summary_truncated: bool,
  pub response_metadata: Option<ResponseMetadata>,
  pub is_hidden: bool,
  pub is_bookkeeping: bool,
}

/// Details of one normalized event or grouped timeline item.
#[derive(Debug, Deserialize)]
pub struct HistoryEvent {
  pub event_key: String,
  /// The normalized payload. Its shape follows the timeline entry's `kind`.
  pub event: Value,
  pub is_hidden: bool,
  pub tool_output: Option<ToolOutputPreview>,
}

impl Client {
  /// List the daemon's registered and discovered launch folders.
  pub async fn projects(&self) -> Result<ProjectCatalog, Error> {
    self.command("list_registered_projects", json!({})).await
  }

  /// Browse indexed history, including sessions launched outside the daemon.
  /// Pass the same query with each next cursor. Providers still building their
  /// catalog appear in `pending_providers`.
  pub async fn list_sessions(
    &self,
    query: &SessionQuery,
    cursor: Option<&str>,
    limit: usize,
  ) -> Result<SessionPage, Error> {
    self
      .request(
        "list_sessions",
        ListSessionsRequest {
          query: query.clone(),
          cursor: cursor.map(str::to_owned),
          limit: Some(limit),
          ..Default::default()
        },
      )
      .await
  }
}

impl Session {
  /// List indexed direct child sessions. Each returned key opens a separate
  /// session handle through `Client::session_by_key`.
  pub async fn children(&self, cursor: Option<&str>, limit: usize) -> Result<SessionChildrenPage, Error> {
    self
      .client
      .request(
        "list_session_children",
        ListSessionChildrenRequest {
          parent_session_key: self.session_key().await?,
          cursor: cursor.map(str::to_owned),
          offset: None,
          limit: Some(limit),
        },
      )
      .await
  }

  /// Read the latest page, or pass this session's `older_cursor` to read
  /// earlier rows. Refresh from the latest page if the provider rewrites history.
  pub async fn history(&self, older_cursor: Option<&str>, limit: usize) -> Result<HistoryPage, Error> {
    self
      .client
      .request(
        "load_event_page",
        EventPageRequest {
          session_key: self.session_key().await?,
          window_mode: None,
          cursor: older_cursor.map(str::to_owned),
          offset: None,
          direction: PageDirection::Backward,
          limit: Some(limit),
        },
      )
      .await
  }

  /// Read the normalized payload behind a row from this session's history.
  pub async fn history_event(&self, event_key: &str) -> Result<HistoryEvent, Error> {
    self
      .client
      .request(
        "load_session_details",
        SessionDetailsRequest::Tool {
          request: LoadEventDetailRequest {
            session_key: self.session_key().await?,
            event_key: event_key.to_owned(),
          },
        },
      )
      .await
  }
}
