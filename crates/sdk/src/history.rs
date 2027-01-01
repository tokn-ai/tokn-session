use serde_json::json;
use tokn_session_service::model::{ListSessionChildrenRequest, ListSessionsRequest};

use crate::{Client, Error, Session};

pub use tokn_interaction_core::{
  ModelIdentity,
  managed_sessions::{ModelStateSource, SessionModelState},
};
pub use tokn_session_core::model::{
  ModelIdentity as ResponseModelIdentity, ModelObservation, ModelOrigin, ResponseFastMode, ResponseMetadata,
};
pub use tokn_session_service::model::{
  EventDetail, HistorySource, HistoryStatus, ListSessionChildrenResponse as SessionChildrenPage,
  ListSessionsResponse as SessionPage, OutstandingQuestion, ProjectContext, Provider as HistoryProvider,
  QuestionAttention, SessionActivityFilter, SessionContext, SessionOrder, SessionQuery, SessionSummary, SourceError,
  TimelineItem, ToolOutputPreview, ToolOutputSection,
};
pub use tokn_viewer_core::workspace::{
  ProjectDiscoveryState, ProjectOrigin, ProjectWorkspaceSnapshot as ProjectCatalog,
};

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
      .viewer()
      .list_sessions(ListSessionsRequest {
        query: query.clone(),
        cursor: cursor.map(str::to_owned),
        limit: Some(limit),
        ..Default::default()
      })
      .await
  }
}

impl Session {
  /// Read the admitted session's identity and project metadata through the
  /// local daemon. No provider runtime is started and unread state is retained.
  pub async fn context(&self) -> Result<SessionContext, Error> {
    self
      .client
      .request("get_session_context", self.session_key().await?)
      .await
  }

  /// List indexed direct child sessions. Each returned key opens a separate
  /// session handle through `Client::session_by_key`.
  pub async fn children(&self, cursor: Option<&str>, limit: usize) -> Result<SessionChildrenPage, Error> {
    self
      .client
      .viewer()
      .list_session_children(ListSessionChildrenRequest {
        parent_session_key: self.session_key().await?,
        cursor: cursor.map(str::to_owned),
        offset: None,
        limit: Some(limit),
      })
      .await
  }
}
