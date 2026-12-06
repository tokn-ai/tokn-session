use serde::{Deserialize, Serialize};
use serde_json::json;
use tauri::{Runtime, State, WebviewWindow};
use tokn_coordinator::workspace::{WorkspaceConnection, WorkspaceCoordinatorConversation, WorkspaceError};
use tokn_session_daemon::DaemonClient;
use tokn_viewer_core::{
  interactions::{InteractionResponse, PermissionDecision, SessionInteractions},
  model::ViewerProvider,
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
#[derive(Deserialize, Serialize)]
struct CoordinatorEvent {
  event_key: String,
  #[serde(skip_serializing)]
  slot_key: Option<String>,
  #[serde(rename = "type")]
  event_type: String,
  timestamp: Option<String>,
  role: Option<String>,
  title: String,
  summary: String,
  summary_truncated: bool,
  #[serde(skip_serializing)]
  is_hidden: bool,
  is_bookkeeping: bool,
}

#[derive(Deserialize)]
struct RecentEventPage {
  events: Vec<CoordinatorEvent>,
  previous_cursor: Option<String>,
  total_events: usize,
}

impl From<RecentEventPage> for CoordinatorTimeline {
  fn from(page: RecentEventPage) -> Self {
    let mut events: Vec<_> = page.events.into_iter().filter(|event| !event.is_hidden).collect();
    let earlier_events = events.len().saturating_sub(RECENT_EVENTS);
    events.drain(..earlier_events);
    for event in &mut events {
      // Only the display position is needed, so keep the source generation private.
      if let Some(slot) = event.slot_key.take() {
        event.event_key = slot;
      }
    }
    Self {
      events,
      total_events: page.total_events,
      has_earlier: page.previous_cursor.is_some() || earlier_events > 0,
    }
  }
}

#[derive(Deserialize, Serialize)]
pub(crate) struct CoordinatorInteractionReceipt {
  request_id: Uuid,
  status: InteractionDelivery,
  message: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum InteractionDelivery {
  Accepted,
  NotSent,
  Unknown,
  Pending,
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
        let page: RecentEventPage = daemon
          .call(
            "load_event_page",
            json!({"request": {
              "session_key": conversation.session.session_key,
              "window_mode": "retained",
              "direction": "backward",
            }}),
          )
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
        let daemon = coordinator_daemon().await?;
        let workspace = &connection.connection;
        let conversation = workspace
          .coordinator_conversation(request.coordinator_id, None)
          .await?
          .ok_or(WorkspaceError::CoordinatorUnavailable)?;
        // The daemon checks the exact callback and runtime for new answers.
        // Retry receipts may remain available after the callback closes.
        let receipt: CoordinatorInteractionReceipt = daemon
          .call(
            "respond_session_interaction",
            json!({"request": {
              "session_key": conversation.session.session_key,
              "request_id": request.request_id,
              "runtime_id": request.runtime_id,
              "instance_id": request.instance_id,
              "interaction_id": request.interaction_id,
              "response": request.response,
            }}),
          )
          .await
          .map_err(|_| WorkspaceError::CoordinatorUnconfirmed)?;
        if receipt.request_id != request.request_id {
          return Err(WorkspaceError::CoordinatorUnconfirmed);
        }
        verify_conversation(workspace, &conversation).await?;
        Ok(receipt)
      },
    )
    .await
}

async fn coordinator_daemon() -> Result<DaemonClient, WorkspaceError> {
  tokn_session_daemon::discover()
    .await
    .map_err(|_| WorkspaceError::CoordinatorUnavailable)?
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

async fn list_interactions(daemon: &DaemonClient, session_key: &str) -> Result<SessionInteractions, WorkspaceError> {
  let interactions: SessionInteractions = daemon
    .call(
      "list_session_interactions",
      json!({"request": {"session_key": session_key}}),
    )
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

  #[test]
  fn coordinator_timeline_does_not_forward_related_session_locators() {
    let page: RecentEventPage = serde_json::from_value(json!({
      "events": [{
        "event_key": "window.v1.private.event.v1.3", "slot_key": "event.v1.3",
        "type": "agent_activity", "title": "Started work", "summary": "Assigned work",
        "summary_truncated": false, "is_hidden": false, "is_bookkeeping": false,
        "agent_activity": { "target": { "session_key": "unrelated local locator" } }
      }, {
        "event_key": "event.v1.4", "type": "message", "title": "Placeholder", "summary": "Hidden row",
        "summary_truncated": false, "is_hidden": true, "is_bookkeeping": false
      }],
      "previous_cursor": "events.v1.2",
      "total_events": 3
    }))
    .unwrap();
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
      .map(|position| CoordinatorEvent {
        event_key: position.to_string(),
        slot_key: None,
        event_type: "message".into(),
        timestamp: None,
        role: None,
        title: String::new(),
        summary: String::new(),
        summary_truncated: false,
        is_hidden: position == 1,
        is_bookkeeping: false,
      })
      .collect();
    let timeline = CoordinatorTimeline::from(RecentEventPage {
      events,
      previous_cursor: None,
      total_events: RECENT_EVENTS + 3,
    });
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
