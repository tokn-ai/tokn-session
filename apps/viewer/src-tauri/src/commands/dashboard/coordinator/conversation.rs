use serde::{Deserialize, Serialize};
use tauri::{Runtime, State, WebviewWindow};
use tokn_coordinator::workspace::{WorkspaceConnection, WorkspaceCoordinatorConversation, WorkspaceError};
use tokn_session_sdk::{
  Client, Error as SdkError, InputDeliveryStatus, InteractionResponse, PermissionDecision,
  viewer::{
    EventPage, EventPageRequest, HistoryWindowMode, PageDirection, RespondSessionInteractionRequest,
    SessionInteractions, SessionInteractionsRequest, ViewerProvider,
  },
};
use uuid::Uuid;

use super::super::{CommandResult, DashboardConnections};

const RECENT_EVENTS: usize = 100;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConversationRequest {
  connection_id: Uuid,
  coordinator_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RespondInteractionRequest {
  connection_id: Uuid,
  coordinator_id: Uuid,
  request_id: Uuid,
  runtime_id: String,
  instance_id: String,
  interaction_id: String,
  response: InteractionResponse,
}

#[derive(Serialize)]
pub(crate) struct CoordinatorConversation {
  coordinator_id: Uuid,
  request_id: Uuid,
  session: CoordinatorSession,
  timeline: CoordinatorTimeline,
}

#[derive(Serialize)]
struct CoordinatorSession {
  session_id: String,
  provider: ViewerProvider,
  title: Option<String>,
  is_running: bool,
}

#[derive(Serialize)]
struct CoordinatorTimeline {
  events: Vec<CoordinatorEvent>,
  total_events: usize,
  has_earlier: bool,
}

// Only the text and display metadata used by the private timeline cross IPC.
#[derive(Serialize)]
struct CoordinatorEvent {
  event_key: String,
  #[serde(rename = "type")]
  event_type: String,
  timestamp: Option<String>,
  role: Option<String>,
  title: String,
  summary: String,
  summary_truncated: bool,
  is_bookkeeping: bool,
}

impl From<EventPage> for CoordinatorTimeline {
  fn from(page: EventPage) -> Self {
    let events: Vec<_> = page.events.into_iter().filter(|event| !event.is_hidden).collect();
    let earlier_events = events.len().saturating_sub(RECENT_EVENTS);
    Self {
      events: events
        .into_iter()
        .skip(earlier_events)
        .map(|event| CoordinatorEvent {
          // A retained window uses its display position, keeping the source generation private.
          event_key: event.slot_key.unwrap_or(event.event_key),
          event_type: event.event_type,
          timestamp: event.timestamp,
          role: event.role,
          title: event.title,
          summary: event.summary,
          summary_truncated: event.summary_truncated,
          is_bookkeeping: event.is_bookkeeping,
        })
        .collect(),
      total_events: page.total_events,
      has_earlier: page.previous_cursor.is_some() || earlier_events > 0,
    }
  }
}

#[derive(Serialize)]
pub(crate) struct CoordinatorInteractionReceipt {
  request_id: Uuid,
  status: InputDeliveryStatus,
  message: String,
}

#[tauri::command]
pub(crate) async fn swarm_coordinator_conversation<R: Runtime>(
  window: WebviewWindow<R>,
  state: State<'_, DashboardConnections>,
  request: ConversationRequest,
) -> CommandResult<Option<CoordinatorConversation>> {
  let label = window.label();
  let connection = state.get(label, request.connection_id)?;
  state
    .request_exclusive(
      label,
      request.connection_id,
      &connection,
      &connection.coordinator_conversation,
      async {
        let workspace = &connection.connection;
        let Some(conversation) = workspace.coordinator_conversation(request.coordinator_id, None).await? else {
          return Ok(None);
        };
        let daemon = coordinator_daemon().await?;
        let page = daemon
          .viewer()
          .load_event_page(EventPageRequest {
            session_key: conversation.session.session_key.clone(),
            window_mode: Some(HistoryWindowMode::Retained),
            cursor: None,
            offset: None,
            direction: PageDirection::Backward,
            limit: None,
          })
          .await
          .map_err(|_| WorkspaceError::CoordinatorUnavailable)?;
        verify_conversation(workspace, &conversation).await?;
        Ok(Some(CoordinatorConversation {
          coordinator_id: conversation.coordinator_id,
          request_id: conversation.request_id,
          session: CoordinatorSession {
            session_id: conversation.session.session_id,
            provider: conversation.session.provider,
            title: conversation.session.title,
            is_running: conversation.session.is_running,
          },
          timeline: page.into(),
        }))
      },
    )
    .await
}

#[tauri::command]
pub(crate) async fn swarm_coordinator_interactions<R: Runtime>(
  window: WebviewWindow<R>,
  state: State<'_, DashboardConnections>,
  request: ConversationRequest,
) -> CommandResult<SessionInteractions> {
  let label = window.label();
  let connection = state.get(label, request.connection_id)?;
  state
    .request_exclusive(
      label,
      request.connection_id,
      &connection,
      &connection.coordinator_interactions,
      async {
        let workspace = &connection.connection;
        let conversation = workspace
          .coordinator_conversation(request.coordinator_id, None)
          .await?
          .ok_or(WorkspaceError::CoordinatorUnavailable)?;
        let daemon = coordinator_daemon().await?;
        let mut interactions = list_interactions(&daemon, &conversation.session.session_key).await?;
        verify_conversation(workspace, &conversation).await?;
        interactions.session_key = conversation.coordinator_id.to_string();
        Ok(interactions)
      },
    )
    .await
}

#[tauri::command]
pub(crate) async fn swarm_respond_coordinator_interaction<R: Runtime>(
  window: WebviewWindow<R>,
  state: State<'_, DashboardConnections>,
  request: RespondInteractionRequest,
) -> CommandResult<CoordinatorInteractionReceipt> {
  let label = window.label();
  let connection = state.get(label, request.connection_id)?;
  state
    .request_exclusive(
      label,
      request.connection_id,
      &connection,
      &connection.coordinator_interactions,
      async {
        if request.request_id.is_nil() || !permits_response(&request.response) {
          return Err(WorkspaceError::CoordinatorChanged);
        }
        let workspace = &connection.connection;
        let conversation = workspace
          .coordinator_conversation(request.coordinator_id, None)
          .await?
          .ok_or(WorkspaceError::CoordinatorUnavailable)?;
        let daemon = coordinator_daemon().await?;
        // The daemon checks the exact callback and runtime for new answers.
        // Retry receipts may remain available after the callback closes.
        let receipt = daemon
          .viewer()
          .respond_session_interaction(RespondSessionInteractionRequest {
            session_key: conversation.session.session_key.clone(),
            request_id: request.request_id.to_string(),
            runtime_id: request.runtime_id,
            instance_id: request.instance_id,
            interaction_id: request.interaction_id,
            child_session_id: None,
            response: request.response,
          })
          .await
          .map_err(|_| WorkspaceError::CoordinatorUnconfirmed)?;
        if Uuid::parse_str(&receipt.request_id).ok() != Some(request.request_id) {
          return Err(WorkspaceError::CoordinatorUnconfirmed);
        }
        verify_conversation(workspace, &conversation).await?;
        Ok(CoordinatorInteractionReceipt {
          request_id: request.request_id,
          status: receipt.status,
          message: receipt.message,
        })
      },
    )
    .await
}

async fn coordinator_daemon() -> Result<Client, WorkspaceError> {
  Client::connect()
    .await
    .map_err(|error| match error {
      SdkError::IncompatibleDaemon { .. } => WorkspaceError::CoordinatorIncompatible,
      _ => WorkspaceError::CoordinatorUnavailable,
    })?
    .ok_or(WorkspaceError::CoordinatorUnavailable)
}

async fn verify_conversation(
  workspace: &WorkspaceConnection,
  conversation: &WorkspaceCoordinatorConversation,
) -> Result<(), WorkspaceError> {
  let request_id = workspace
    .validate_coordinator_conversation(conversation.coordinator_id, &conversation.session.session_key, None)
    .await?;
  if request_id != conversation.request_id {
    return Err(WorkspaceError::CoordinatorChanged);
  }
  Ok(())
}

async fn list_interactions(daemon: &Client, session_key: &str) -> Result<SessionInteractions, WorkspaceError> {
  let interactions = daemon
    .viewer()
    .list_session_interactions(SessionInteractionsRequest {
      session_key: session_key.to_owned(),
    })
    .await
    .map_err(|_| WorkspaceError::CoordinatorUnavailable)?;
  if interactions.session_key != session_key {
    return Err(WorkspaceError::CoordinatorChanged);
  }
  if interactions.runtime_recovery.is_some() {
    return Err(WorkspaceError::CoordinatorUnavailable);
  }
  Ok(interactions)
}

fn permits_response(response: &InteractionResponse) -> bool {
  matches!(
    response,
    InteractionResponse::Answers { .. }
      | InteractionResponse::Permission {
        decision: PermissionDecision::AllowOnce | PermissionDecision::Deny,
      }
      | InteractionResponse::Reject
  )
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;
  use tokn_session_sdk::viewer::EventSummary;
  use tokn_viewer_core::{model::HistoryStatus, models::SessionModelState};

  fn page(events: Vec<EventSummary>, previous_cursor: Option<String>, total_events: usize) -> EventPage {
    EventPage {
      current_model: SessionModelState::unknown(),
      events,
      next_cursor: None,
      previous_cursor,
      total_events,
      history_status: HistoryStatus::Complete,
      follow_error: None,
      attention_revision: None,
      outstanding_questions: Vec::new(),
    }
  }

  #[test]
  fn coordinator_timeline_does_not_forward_related_session_locators() {
    let events = serde_json::from_value(json!([
      {
        "event_key": "window.v1.private.event.v1.3", "slot_key": "event.v1.3",
        "provider": "grok", "type": "agent_activity", "title": "Started work", "summary": "Assigned work",
        "summary_truncated": false, "is_hidden": false, "is_bookkeeping": false,
        "agent_activity": {"kind": "spawn", "target_session_id": "unrelated local locator"}
      },
      {
        "event_key": "event.v1.4", "provider": "grok", "type": "message", "title": "Placeholder", "summary": "Hidden row",
        "summary_truncated": false, "is_hidden": true, "is_bookkeeping": false
      },
    ]))
    .unwrap();
    let page = page(events, Some("events.v1.2".into()), 3);
    let display = serde_json::to_value(CoordinatorTimeline::from(page)).unwrap();
    assert_eq!(display["events"].as_array().unwrap().len(), 1);
    assert_eq!(display["events"][0]["event_key"], "event.v1.3");
    assert!(display["events"][0].get("slot_key").is_none());
    assert!(display["events"][0].get("agent_activity").is_none());
    assert!(display.get("previous_cursor").is_none());
    assert_eq!(display["has_earlier"], true);
  }

  #[test]
  fn coordinator_timeline_keeps_newest_visible_window() {
    let events = (0..RECENT_EVENTS + 3)
      .map(|position| {
        serde_json::from_value(json!({
          "event_key": position.to_string(), "provider": "grok", "type": "message",
          "title": "", "summary": "", "summary_truncated": false, "is_hidden": position == 1,
          "is_bookkeeping": false
        }))
        .unwrap()
      })
      .collect();
    let timeline = CoordinatorTimeline::from(page(events, None, RECENT_EVENTS + 3));
    assert!(timeline.has_earlier);
    assert_eq!(timeline.events.len(), RECENT_EVENTS);
    assert_eq!(timeline.events[0].event_key, "3");
  }

  #[test]
  fn coordinator_permission_actions_are_limited_to_one_use_or_denial() {
    for decision in [PermissionDecision::AllowOnce, PermissionDecision::Deny] {
      assert!(permits_response(&InteractionResponse::Permission { decision }));
    }
    assert!(!permits_response(&InteractionResponse::Permission {
      decision: PermissionDecision::AllowAlways,
    }));
    assert!(!permits_response(&InteractionResponse::Dialog {
      value: None,
      confirmed: Some(true),
      cancelled: false,
    }));
  }
}
