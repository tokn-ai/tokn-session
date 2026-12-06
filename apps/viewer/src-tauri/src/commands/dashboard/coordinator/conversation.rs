use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauri::{Runtime, State, WebviewWindow, ipc::Channel};
use tokio::time::{Instant, MissedTickBehavior, interval_at};
use tokn_coordinator::workspace::{WorkspaceConnection, WorkspaceCoordinatorConversation, WorkspaceError};
use tokn_session_sdk::{
  Client, Error as SdkError, Event, InputDeliveryStatus, InteractionResponse, PermissionDecision, SessionObservation,
  SessionObserver,
  viewer::{
    EventPage, EventPageRequest, HistoryWindowMode, PageDirection, RespondSessionInteractionRequest,
    SessionInteractions, SessionInteractionsRequest, ViewerProvider,
  },
};
use uuid::Uuid;

use super::super::{CommandResult, DashboardConnections};

const RECENT_EVENTS: usize = 100;
const AUTHORIZATION_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConversationRequest {
  connection_id: Uuid,
  coordinator_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ObserveConversationRequest {
  connection_id: Uuid,
  coordinator_id: Uuid,
  watch_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CancelConversationObservationRequest {
  connection_id: Uuid,
  watch_id: Uuid,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum CoordinatorConversationUpdate {
  Snapshot {
    conversation: Option<CoordinatorConversation>,
    refresh_interactions: bool,
  },
  Stale,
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

#[derive(Clone, Eq, PartialEq, Serialize)]
pub(crate) struct CoordinatorConversation {
  coordinator_id: Uuid,
  request_id: Uuid,
  session: CoordinatorSession,
  timeline: CoordinatorTimeline,
}

#[derive(Clone, Eq, PartialEq, Serialize)]
struct CoordinatorSession {
  session_id: String,
  provider: ViewerProvider,
  title: Option<String>,
  is_running: bool,
}

#[derive(Clone, Eq, PartialEq, Serialize)]
struct CoordinatorTimeline {
  events: Vec<CoordinatorEvent>,
  total_events: usize,
  has_earlier: bool,
}

// Only the text and display metadata used by the private timeline cross IPC.
#[derive(Clone, Eq, PartialEq, Serialize)]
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

/// Keep observation tied to the originating command and its local webview channel.
#[tauri::command]
pub(crate) async fn swarm_observe_coordinator_conversation<R: Runtime>(
  window: WebviewWindow<R>,
  state: State<'_, DashboardConnections>,
  request: ObserveConversationRequest,
  updates: Channel<CoordinatorConversationUpdate>,
) -> CommandResult<()> {
  let label = window.label();
  let connection = state.get(label, request.connection_id)?;
  let observation = match connection.coordinator_observations.begin(request.watch_id) {
    Ok(observation) => observation,
    Err("cancelled") => return Ok(()),
    Err(error) => return Err(error),
  };
  let result = observation
    .read(
      &connection.cancel,
      observe_conversation(&connection.connection, request.coordinator_id, |update| {
        // Check both lifetimes again after the asynchronous authorization.
        state.get(label, request.connection_id).is_ok()
          && !observation.cancel.is_cancelled()
          && updates.send(update).is_ok()
      }),
    )
    .await;
  state.get(label, request.connection_id)?;
  if matches!(result, Err("access_revoked")) {
    state.close(label, Some(request.connection_id));
  }
  match result {
    Err("cancelled") => Ok(()),
    result => result,
  }
}

#[tauri::command]
pub(crate) async fn swarm_cancel_coordinator_conversation_observation<R: Runtime>(
  window: WebviewWindow<R>,
  state: State<'_, DashboardConnections>,
  request: CancelConversationObservationRequest,
) -> CommandResult<()> {
  state
    .get(window.label(), request.connection_id)?
    .coordinator_observations
    .cancel(request.watch_id)
}

async fn observe_conversation(
  workspace: &WorkspaceConnection,
  coordinator_id: Uuid,
  mut publish: impl FnMut(CoordinatorConversationUpdate) -> bool,
) -> Result<(), WorkspaceError> {
  let mut stale = false;
  let request_id = loop {
    match workspace
      .authorize_coordinator_observation(coordinator_id, None, None)
      .await
    {
      Ok(request_id) => break request_id,
      Err(WorkspaceError::Unavailable | WorkspaceError::CursorReset) => {
        if !mark_stale(&mut stale, &mut publish) {
          return Ok(());
        }
        tokio::time::sleep(AUTHORIZATION_INTERVAL).await;
      }
      Err(error) => return Err(error),
    }
  };
  let scope = ConversationScope {
    workspace,
    coordinator_id,
    request_id,
  };
  let mut observer = SessionObserver::for_creation(request_id);
  let mut authorization = interval_at(Instant::now() + AUTHORIZATION_INTERVAL, AUTHORIZATION_INTERVAL);
  authorization.set_missed_tick_behavior(MissedTickBehavior::Delay);
  let mut current = None;
  let mut has_snapshot = false;
  loop {
    let read = scope
      .next(&mut observer, &mut authorization, !stale && current.is_some())
      .await;
    let (conversation, refresh_interactions) = match read {
      Ok(ConversationRead::Snapshot(conversation, refresh)) => (conversation, refresh),
      Ok(ConversationRead::InteractionsChanged) => (current.clone(), true),
      Ok(ConversationRead::Stale) => {
        if !mark_stale(&mut stale, &mut publish) {
          return Ok(());
        }
        continue;
      }
      Err(WorkspaceError::CoordinatorUnavailable) => {
        if !mark_stale(&mut stale, &mut publish) {
          return Ok(());
        }
        observer.refresh_failed();
        continue;
      }
      Err(WorkspaceError::Unavailable | WorkspaceError::CursorReset) => {
        // A project outage allows only this data-free notice. Pause native
        // observation until the same profile and conversation are authorized.
        if !mark_stale(&mut stale, &mut publish) {
          return Ok(());
        }
        observer.refresh_failed();
        loop {
          tokio::time::sleep(AUTHORIZATION_INTERVAL).await;
          match scope.authorize(observer.session_key()).await {
            Ok(()) => break,
            Err(WorkspaceError::Unavailable | WorkspaceError::CursorReset) => {}
            Err(error) => return Err(error),
          }
        }
        continue;
      }
      Err(error) => return Err(error),
    };
    let refresh_interactions = conversation.is_some() && (refresh_interactions || stale || !has_snapshot);
    if !has_snapshot || stale || current != conversation || refresh_interactions {
      if !publish(CoordinatorConversationUpdate::Snapshot {
        conversation: conversation.clone(),
        refresh_interactions,
      }) {
        return Ok(());
      }
      current = conversation;
      has_snapshot = true;
      stale = false;
    }
  }
}

fn mark_stale(stale: &mut bool, publish: &mut impl FnMut(CoordinatorConversationUpdate) -> bool) -> bool {
  let already_stale = std::mem::replace(stale, true);
  already_stale || publish(CoordinatorConversationUpdate::Stale)
}

enum ConversationRead {
  Snapshot(Option<CoordinatorConversation>, bool),
  InteractionsChanged,
  Stale,
}

enum ConversationNotice {
  Snapshot(Client, bool),
  InteractionsChanged(Client),
  Stale,
}

async fn next_conversation_notice(observer: &mut SessionObserver) -> Result<ConversationNotice, SdkError> {
  loop {
    let notice = match observer.next().await? {
      SessionObservation::Ready(client) | SessionObservation::Refresh(client) => {
        ConversationNotice::Snapshot(client, true)
      }
      SessionObservation::Changed { client, event } => match event {
        Event::InteractionsChanged { .. } => ConversationNotice::InteractionsChanged(client),
        Event::ManagedSessionChanged(_) => ConversationNotice::Snapshot(client, true),
        Event::SessionNotification(_) | Event::HistoryChanged { .. } => ConversationNotice::Snapshot(client, false),
        _ => {
          tokio::task::consume_budget().await;
          continue;
        }
      },
      SessionObservation::Stale => ConversationNotice::Stale,
    };
    return Ok(notice);
  }
}

struct ConversationScope<'a> {
  workspace: &'a WorkspaceConnection,
  coordinator_id: Uuid,
  request_id: Uuid,
}

impl ConversationScope<'_> {
  async fn authorize(&self, session_key: Option<&str>) -> Result<(), WorkspaceError> {
    if self
      .workspace
      .authorize_coordinator_observation(self.coordinator_id, session_key, None)
      .await?
      != self.request_id
    {
      return Err(WorkspaceError::CoordinatorChanged);
    }
    Ok(())
  }

  async fn next(
    &self,
    observer: &mut SessionObserver,
    authorization: &mut tokio::time::Interval,
    can_reuse_conversation: bool,
  ) -> Result<ConversationRead, WorkspaceError> {
    let notice = {
      let session_key = observer.session_key().map(str::to_owned);
      let next = next_conversation_notice(observer);
      tokio::pin!(next);
      loop {
        tokio::select! {
          biased;
          _ = authorization.tick() => {
            // A socket loss can hide controls even while the project is slow.
            // A later private update still requires fresh authorization.
            tokio::select! {
              biased;
              result = &mut next => break result.map_err(coordinator_read_error)?,
              result = self.authorize(session_key.as_deref()) => result?,
            }
          }
          result = &mut next => break result.map_err(coordinator_read_error)?,
        }
      }
    };
    let (client, refresh_interactions) = match notice {
      ConversationNotice::Snapshot(client, refresh_interactions) => (client, refresh_interactions),
      ConversationNotice::InteractionsChanged(_) if can_reuse_conversation => {
        self.authorize(observer.session_key()).await?;
        return Ok(ConversationRead::InteractionsChanged);
      }
      ConversationNotice::InteractionsChanged(client) => (client, true),
      ConversationNotice::Stale => return Ok(ConversationRead::Stale),
    };
    let binding = self
      .workspace
      .coordinator_conversation_using(self.coordinator_id, None, &client)
      .await?;
    let conversation = match binding {
      Some(binding) => {
        if binding.request_id != self.request_id {
          return Err(WorkspaceError::CoordinatorChanged);
        }
        observer
          .pin_session(&binding.session.session_key)
          .map_err(|_| WorkspaceError::CoordinatorChanged)?;
        Some(read_conversation(&client, self.workspace, binding).await?)
      }
      None if observer.session_key().is_some() => {
        self.authorize(observer.session_key()).await?;
        return Ok(ConversationRead::Stale);
      }
      None => None,
    };
    Ok(ConversationRead::Snapshot(conversation, refresh_interactions))
  }
}

async fn read_conversation(
  daemon: &Client,
  workspace: &WorkspaceConnection,
  conversation: WorkspaceCoordinatorConversation,
) -> Result<CoordinatorConversation, WorkspaceError> {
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
    .map_err(coordinator_read_error)?;
  verify_conversation(workspace, &conversation).await?;
  Ok(CoordinatorConversation {
    coordinator_id: conversation.coordinator_id,
    request_id: conversation.request_id,
    session: CoordinatorSession {
      session_id: conversation.session.session_id,
      provider: conversation.session.provider,
      title: conversation.session.title,
      is_running: conversation.session.is_running,
    },
    timeline: page.into(),
  })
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
    .map_err(coordinator_read_error)?
    .ok_or(WorkspaceError::CoordinatorUnavailable)
}

fn coordinator_read_error(error: SdkError) -> WorkspaceError {
  match error {
    SdkError::IncompatibleDaemon { .. } => WorkspaceError::CoordinatorIncompatible,
    _ => WorkspaceError::CoordinatorUnavailable,
  }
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
