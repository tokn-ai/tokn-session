use std::{
  collections::{HashMap, VecDeque},
  future::Future,
  path::{Path, PathBuf},
  sync::{Arc, Mutex},
};

use serde::{Deserialize, Serialize};
use tauri::{Runtime, State, WebviewWindow};
use tokio_util::sync::CancellationToken;
use tokn_coordinator::workspace::{
  WorkspaceConnection, WorkspaceError, WorkspaceFeedbackReceipt, WorkspaceLocalWorktree, WorkspaceReviewDocument,
  WorkspaceReviewHistory, WorkspaceReviewPin, WorkspaceSnapshot,
};
use uuid::Uuid;

pub(crate) mod coordinator;
pub(crate) mod dispatch;
pub(crate) mod integration_completion;
pub(crate) mod review_action;

type CommandResult<T> = Result<T, &'static str>;
const MAX_PENDING_REVIEW_CANCELLATIONS: usize = 16;

#[derive(Default)]
pub(crate) struct DashboardConnections {
  windows: Mutex<HashMap<String, Slot>>,
}

struct Slot {
  connection_id: Uuid,
  cancel: CancellationToken,
  connected: Option<Arc<Connected>>,
}

struct Connected {
  connection: WorkspaceConnection,
  cancel: CancellationToken,
  watch: tokio::sync::Mutex<()>,
  inspection: tokio::sync::Mutex<()>,
  review_reads: ReviewReads,
  review_action_reads: tokio::sync::Mutex<()>,
  review_action_mutations: tokio::sync::Mutex<()>,
  integration_reads: tokio::sync::Mutex<()>,
  integration_mutations: tokio::sync::Mutex<()>,
  feedback: tokio::sync::Mutex<()>,
  dispatch: tokio::sync::Mutex<()>,
  coordinator: tokio::sync::Mutex<()>,
  coordinator_observations: ReviewReads,
  coordinator_interactions: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct ReviewReads(Mutex<ReviewReadState>);

#[derive(Default)]
struct ReviewReadState {
  active: Option<(Uuid, CancellationToken)>,
  cancelled_before_start: VecDeque<Uuid>,
}

struct ReviewRead<'a> {
  reads: &'a ReviewReads,
  id: Uuid,
  cancel: CancellationToken,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OpenRequest {
  profile_dir: String,
  port: u16,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WatchRequest {
  connection_id: Uuid,
  after: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InspectWorktreeRequest {
  connection_id: Uuid,
  job: Uuid,
  state_dir: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReviewHistoryRequest {
  connection_id: Uuid,
  request_id: Uuid,
  job: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InspectReviewRequest {
  connection_id: Uuid,
  request_id: Uuid,
  job: Uuid,
  pin: WorkspaceReviewPin,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SendReviewFeedbackRequest {
  connection_id: Uuid,
  job: Uuid,
  request_id: Uuid,
  pin: WorkspaceReviewPin,
  note: String,
  route_to_worker: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReviewFeedbackStatusRequest {
  connection_id: Uuid,
  job: Uuid,
  request_id: Uuid,
  pin: WorkspaceReviewPin,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CancelReviewReadRequest {
  connection_id: Uuid,
  request_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CloseRequest {
  connection_id: Uuid,
}

#[derive(Serialize)]
pub(crate) struct OpenedWorkspace {
  connection_id: Uuid,
  snapshot: WorkspaceSnapshot,
}

impl ReviewReads {
  fn begin(&self, id: Uuid) -> CommandResult<ReviewRead<'_>> {
    if id.is_nil() {
      return Err("protocol_error");
    }
    let mut state = self.0.lock().map_err(|_| "unavailable")?;
    if let Some(position) = state
      .cancelled_before_start
      .iter()
      .position(|cancelled| *cancelled == id)
    {
      state.cancelled_before_start.remove(position);
      return Err("cancelled");
    }
    if let Some((active_id, cancel)) = &state.active {
      if !cancel.is_cancelled() {
        return Err("busy");
      }
      if *active_id == id {
        return Err("cancelled");
      }
    }
    let cancel = CancellationToken::new();
    state.active = Some((id, cancel.clone()));
    Ok(ReviewRead {
      reads: self,
      id,
      cancel,
    })
  }

  fn cancel(&self, id: Uuid) -> CommandResult<()> {
    if id.is_nil() {
      return Err("protocol_error");
    }
    let mut state = self.0.lock().map_err(|_| "unavailable")?;
    if let Some((active, cancel)) = &state.active
      && *active == id
    {
      cancel.cancel();
    } else if !state.cancelled_before_start.contains(&id) {
      // A panel's close can arrive before its read is scheduled.
      if state.cancelled_before_start.len() == MAX_PENDING_REVIEW_CANCELLATIONS {
        state.cancelled_before_start.pop_front();
      }
      state.cancelled_before_start.push_back(id);
    }
    Ok(())
  }
}

impl ReviewRead<'_> {
  async fn read<T>(
    &self,
    connection_cancel: &CancellationToken,
    request: impl Future<Output = Result<T, WorkspaceError>>,
  ) -> CommandResult<T> {
    let result = tokio::select! {
      biased;
      _ = connection_cancel.cancelled() => return Err("closed"),
      _ = self.cancel.cancelled() => return Err("cancelled"),
      result = request => result.map_err(error_code),
    };
    if connection_cancel.is_cancelled() {
      return Err("closed");
    }
    if self.cancel.is_cancelled() {
      return Err("cancelled");
    }
    result
  }
}

impl Drop for ReviewRead<'_> {
  fn drop(&mut self) {
    let Ok(mut state) = self.reads.0.lock() else { return };
    if state.active.as_ref().is_some_and(|(id, _)| *id == self.id) {
      state.active = None;
    }
  }
}

impl DashboardConnections {
  fn begin(&self, window: &str) -> CommandResult<(Uuid, CancellationToken)> {
    let connection_id = Uuid::new_v4();
    let cancel = CancellationToken::new();
    let mut windows = self.windows.lock().map_err(|_| "unavailable")?;
    if let Some(previous) = windows.insert(
      window.to_owned(),
      Slot {
        connection_id,
        cancel: cancel.clone(),
        connected: None,
      },
    ) {
      previous.cancel.cancel();
    }
    Ok((connection_id, cancel))
  }

  fn establish(&self, window: &str, id: Uuid, connection: WorkspaceConnection) -> CommandResult<()> {
    let mut windows = self.windows.lock().map_err(|_| "unavailable")?;
    let slot = windows
      .get_mut(window)
      .filter(|slot| slot.connection_id == id)
      .ok_or("closed")?;
    slot.connected = Some(Arc::new(Connected {
      connection,
      cancel: slot.cancel.clone(),
      watch: tokio::sync::Mutex::new(()),
      inspection: tokio::sync::Mutex::new(()),
      review_reads: ReviewReads::default(),
      review_action_reads: tokio::sync::Mutex::new(()),
      review_action_mutations: tokio::sync::Mutex::new(()),
      integration_reads: tokio::sync::Mutex::new(()),
      integration_mutations: tokio::sync::Mutex::new(()),
      feedback: tokio::sync::Mutex::new(()),
      dispatch: tokio::sync::Mutex::new(()),
      coordinator: tokio::sync::Mutex::new(()),
      coordinator_observations: ReviewReads::default(),
      coordinator_interactions: tokio::sync::Mutex::new(()),
    }));
    Ok(())
  }

  fn get(&self, window: &str, id: Uuid) -> CommandResult<Arc<Connected>> {
    self
      .windows
      .lock()
      .map_err(|_| "unavailable")?
      .get(window)
      .filter(|slot| slot.connection_id == id)
      .and_then(|slot| slot.connected.clone())
      .ok_or("closed")
  }

  async fn read<T>(
    &self,
    window: &str,
    id: Uuid,
    cancel: &CancellationToken,
    request: impl Future<Output = Result<T, WorkspaceError>>,
  ) -> CommandResult<T> {
    let result = tokio::select! {
      biased;
      _ = cancel.cancelled() => return Err("closed"),
      result = request => result.map_err(error_code),
    };
    // A profile switch may have completed in the same scheduler turn as a read.
    self.get(window, id)?;
    result
  }

  async fn read_review<T>(
    &self,
    window: &str,
    connection_id: Uuid,
    connection: &Connected,
    request_id: Uuid,
    request: impl Future<Output = Result<T, WorkspaceError>>,
  ) -> CommandResult<T> {
    let read = connection.review_reads.begin(request_id)?;
    let result = read.read(&connection.cancel, request).await;
    self.get(window, connection_id)?;
    if matches!(result, Err("access_revoked")) {
      self.close(window, Some(connection_id));
    }
    result
  }

  async fn request_exclusive<T>(
    &self,
    window: &str,
    id: Uuid,
    connection: &Connected,
    lock: &tokio::sync::Mutex<()>,
    request: impl Future<Output = Result<T, WorkspaceError>>,
  ) -> CommandResult<T> {
    let _request = lock.try_lock().map_err(|_| "busy")?;
    let result = self.read(window, id, &connection.cancel, request).await;
    if matches!(result, Err("access_revoked")) {
      self.close(window, Some(id));
    }
    result
  }

  fn close(&self, window: &str, id: Option<Uuid>) {
    let Ok(mut windows) = self.windows.lock() else { return };
    if windows
      .get(window)
      .is_some_and(|slot| id.is_none_or(|id| id == slot.connection_id))
      && let Some(slot) = windows.remove(window)
    {
      slot.cancel.cancel();
    }
  }

  pub(crate) fn close_window(&self, window: &str) {
    self.close(window, None);
  }

  pub(crate) fn close_all(&self) {
    if let Ok(mut windows) = self.windows.lock() {
      for (_, slot) in windows.drain() {
        slot.cancel.cancel();
      }
    }
  }
}

#[tauri::command]
pub(crate) async fn swarm_open<R: Runtime>(
  window: WebviewWindow<R>,
  state: State<'_, DashboardConnections>,
  request: OpenRequest,
) -> CommandResult<OpenedWorkspace> {
  let profile = profile_directory(&request.profile_dir)?;
  let label = window.label();
  let (connection_id, cancel) = state.begin(label)?;
  let opened = tokio::select! {
    biased;
    _ = cancel.cancelled() => Err("closed"),
    result = WorkspaceConnection::open(&profile, request.port) => result.map_err(error_code),
  };
  match opened {
    Ok((connection, snapshot)) => {
      state.establish(label, connection_id, connection)?;
      Ok(OpenedWorkspace {
        connection_id,
        snapshot,
      })
    }
    Err(error) => {
      state.close(label, Some(connection_id));
      Err(error)
    }
  }
}

#[tauri::command]
pub(crate) async fn swarm_watch<R: Runtime>(
  window: WebviewWindow<R>,
  state: State<'_, DashboardConnections>,
  request: WatchRequest,
) -> CommandResult<Option<WorkspaceSnapshot>> {
  let label = window.label();
  let connection = state.get(label, request.connection_id)?;
  let _watch = connection.watch.try_lock().map_err(|_| "busy")?;
  let result = state
    .read(
      label,
      request.connection_id,
      &connection.cancel,
      connection.connection.watch(request.after),
    )
    .await;
  if matches!(result, Err("access_revoked" | "protocol_error")) {
    state.close(label, Some(request.connection_id));
  }
  result
}

#[tauri::command]
pub(crate) async fn swarm_inspect_worktree<R: Runtime>(
  window: WebviewWindow<R>,
  state: State<'_, DashboardConnections>,
  request: InspectWorktreeRequest,
) -> CommandResult<WorkspaceLocalWorktree> {
  let label = window.label();
  let connection = state.get(label, request.connection_id)?;
  let _inspection = connection.inspection.try_lock().map_err(|_| "busy")?;
  let state_dir = request
    .state_dir
    .as_deref()
    .map(|input| local_directory(input).ok_or("invalid_state_dir"))
    .transpose()?;
  let result = state
    .read(
      label,
      request.connection_id,
      &connection.cancel,
      connection
        .connection
        .inspect_worktree(request.job, state_dir.as_deref()),
    )
    .await;
  if matches!(result, Err("access_revoked")) {
    state.close(label, Some(request.connection_id));
  }
  result
}

#[tauri::command]
pub(crate) async fn swarm_review_history<R: Runtime>(
  window: WebviewWindow<R>,
  state: State<'_, DashboardConnections>,
  request: ReviewHistoryRequest,
) -> CommandResult<WorkspaceReviewHistory> {
  let label = window.label();
  let connection = state.get(label, request.connection_id)?;
  state
    .read_review(
      label,
      request.connection_id,
      &connection,
      request.request_id,
      connection.connection.review_history(request.job),
    )
    .await
}

#[tauri::command]
pub(crate) async fn swarm_inspect_review<R: Runtime>(
  window: WebviewWindow<R>,
  state: State<'_, DashboardConnections>,
  request: InspectReviewRequest,
) -> CommandResult<WorkspaceReviewDocument> {
  let label = window.label();
  let connection = state.get(label, request.connection_id)?;
  state
    .read_review(
      label,
      request.connection_id,
      &connection,
      request.request_id,
      connection.connection.inspect_review(request.job, request.pin),
    )
    .await
}

#[tauri::command]
pub(crate) async fn swarm_send_review_feedback<R: Runtime>(
  window: WebviewWindow<R>,
  state: State<'_, DashboardConnections>,
  request: SendReviewFeedbackRequest,
) -> CommandResult<WorkspaceFeedbackReceipt> {
  let label = window.label();
  let connection = state.get(label, request.connection_id)?;
  state
    .request_exclusive(
      label,
      request.connection_id,
      &connection,
      &connection.feedback,
      connection.connection.send_review_feedback(
        request.job,
        request.request_id,
        request.pin,
        request.note,
        request.route_to_worker,
      ),
    )
    .await
}

#[tauri::command]
pub(crate) async fn swarm_review_feedback_status<R: Runtime>(
  window: WebviewWindow<R>,
  state: State<'_, DashboardConnections>,
  request: ReviewFeedbackStatusRequest,
) -> CommandResult<Option<WorkspaceFeedbackReceipt>> {
  let label = window.label();
  let connection = state.get(label, request.connection_id)?;
  state
    .request_exclusive(
      label,
      request.connection_id,
      &connection,
      &connection.feedback,
      connection
        .connection
        .review_feedback_status(request.job, request.request_id, request.pin),
    )
    .await
}

#[tauri::command]
pub(crate) async fn swarm_cancel_review_read<R: Runtime>(
  window: WebviewWindow<R>,
  state: State<'_, DashboardConnections>,
  request: CancelReviewReadRequest,
) -> CommandResult<()> {
  state
    .get(window.label(), request.connection_id)?
    .review_reads
    .cancel(request.request_id)
}

#[tauri::command]
pub(crate) async fn swarm_close<R: Runtime>(
  window: WebviewWindow<R>,
  state: State<'_, DashboardConnections>,
  request: CloseRequest,
) -> CommandResult<()> {
  state.close(window.label(), Some(request.connection_id));
  Ok(())
}

fn profile_directory(input: &str) -> CommandResult<PathBuf> {
  local_directory(input.trim()).ok_or("invalid_profile")
}

fn local_directory(input: &str) -> Option<PathBuf> {
  let path = if let Some(relative) = input.strip_prefix("~/") {
    dirs::home_dir()?.join(relative)
  } else {
    Path::new(input).to_owned()
  };
  if path.is_absolute() { Some(path) } else { None }
}

fn error_code(error: WorkspaceError) -> &'static str {
  match error {
    WorkspaceError::InvalidProfile => "invalid_profile",
    WorkspaceError::AccessRevoked => "access_revoked",
    WorkspaceError::Unavailable => "unavailable",
    WorkspaceError::CursorReset => "cursor_reset",
    WorkspaceError::ProtocolError => "protocol_error",
    WorkspaceError::NotLocalRunner => "not_local_runner",
    WorkspaceError::InvalidStateDir => "invalid_state_dir",
    WorkspaceError::ReviewUnavailable => "review_unavailable",
    WorkspaceError::ReviewChanged => "review_changed",
    WorkspaceError::ForgeUnavailable => "forge_unavailable",
    WorkspaceError::ReviewActionAccountChanged => "review_action_account_changed",
    WorkspaceError::ReviewActionUnavailable => "review_action_unavailable",
    WorkspaceError::ReviewActionUnconfirmed => "review_action_unconfirmed",
    WorkspaceError::IntegrationChanged => "integration_changed",
    WorkspaceError::IntegrationNotAssignee => "integration_not_assignee",
    WorkspaceError::IntegrationUnavailable => "integration_unavailable",
    WorkspaceError::IntegrationUnconfirmed => "integration_unconfirmed",
    WorkspaceError::IntegrationWrongParent => "integration_wrong_parent",
    WorkspaceError::InvalidFeedback => "invalid_feedback",
    WorkspaceError::FeedbackRejected => "feedback_rejected",
    WorkspaceError::DispatchChanged => "dispatch_changed",
    WorkspaceError::DispatchUnassigned => "dispatch_unassigned",
    WorkspaceError::DispatchTargetUnavailable => "dispatch_target_unavailable",
    WorkspaceError::DispatchRequestUnavailable => "dispatch_request_unavailable",
    WorkspaceError::DispatchUnconfirmed => "dispatch_unconfirmed",
    WorkspaceError::DispatchObserverUnavailable => "dispatch_observer_unavailable",
    WorkspaceError::CoordinatorUnavailable => "coordinator_unavailable",
    WorkspaceError::CoordinatorIncompatible => "coordinator_incompatible",
    WorkspaceError::CoordinatorChanged => "coordinator_changed",
    WorkspaceError::CoordinatorTaskChanged => "coordinator_task_changed",
    WorkspaceError::InvalidCoordinatorOutcome => "invalid_coordinator_outcome",
    WorkspaceError::CoordinatorRequestUnavailable => "coordinator_request_unavailable",
    WorkspaceError::CoordinatorUnconfirmed => "coordinator_unconfirmed",
    WorkspaceError::CoordinatorStartConflict => "coordinator_start_conflict",
    WorkspaceError::CoordinatorStartChanged => "coordinator_start_changed",
    WorkspaceError::CoordinatorStartTargetUnavailable => "coordinator_start_target_unavailable",
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::{Value, json};
  use tauri::Manager;

  #[test]
  fn window_scopes_and_replacement_cancel_only_the_selected_handle() {
    let state = DashboardConnections::default();
    let (main_id, main) = state.begin("main").unwrap();
    let (peer_id, peer) = state.begin("peer").unwrap();
    state.close("peer", Some(main_id));
    assert!(!peer.is_cancelled());

    let (next_id, next) = state.begin("main").unwrap();
    assert!(main.is_cancelled());
    assert!(!next.is_cancelled());
    state.close("main", Some(main_id));
    state.close("main", Some(peer_id));
    assert!(!next.is_cancelled());
    state.close("main", Some(next_id));
    assert!(next.is_cancelled());
    assert!(!peer.is_cancelled());

    state.close_all();
    assert!(peer.is_cancelled());
  }

  #[test]
  fn profile_and_state_folders_accept_only_absolute_or_home_relative_paths() {
    assert_eq!(local_directory("profiles/reviewer"), None);
    assert_eq!(local_directory("  "), None);
    if let Some(home) = dirs::home_dir() {
      assert_eq!(
        profile_directory("  ~/profiles/reviewer  "),
        Ok(home.join("profiles/reviewer"))
      );
      let state = home.join("runner state ");
      assert_eq!(local_directory("~/runner state "), Some(state.clone()));
      assert_eq!(local_directory(state.to_str().unwrap()), Some(state));
    }
  }

  #[tokio::test]
  async fn profile_switch_or_window_close_cancels_an_in_flight_read() {
    for replace in [false, true] {
      let state = DashboardConnections::default();
      let (connection_id, cancel) = state.begin("main").unwrap();
      let (started, ready) = tokio::sync::oneshot::channel();
      let read = state.read("main", connection_id, &cancel, async {
        started.send(()).unwrap();
        std::future::pending::<Result<(), WorkspaceError>>().await
      });
      let disconnect = async {
        ready.await.unwrap();
        if replace {
          state.begin("main").unwrap();
        } else {
          state.close_window("main");
        }
      };
      let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(1), async {
        tokio::join!(read, disconnect)
      })
      .await
      .expect("disconnection cancels a pending read");
      assert_eq!(result, Err("closed"));
    }
  }

  #[tokio::test]
  async fn a_profile_switch_discards_a_result_that_resolves_in_the_same_poll() {
    let state = DashboardConnections::default();
    let (connection_id, cancel) = state.begin("main").unwrap();
    let result = state
      .read("main", connection_id, &cancel, async {
        state.begin("main").unwrap();
        Ok("private result from previous profile")
      })
      .await;
    assert_eq!(result, Err("closed"));
  }

  #[test]
  fn one_review_owns_the_connection_and_old_cleanup_cannot_cancel_it() {
    let reads = ReviewReads::default();
    let first_id = Uuid::new_v4();
    let second_id = Uuid::new_v4();
    let first = reads.begin(first_id).unwrap();
    assert!(matches!(reads.begin(second_id), Err("busy")));
    drop(first);

    let second = reads.begin(second_id).unwrap();
    reads.cancel(first_id).unwrap();
    reads.cancel(first_id).unwrap();
    assert!(!second.cancel.is_cancelled());
    reads.cancel(second_id).unwrap();
    assert!(second.cancel.is_cancelled());
    assert!(matches!(reads.begin(second_id), Err("cancelled")));

    let replacement = reads.begin(Uuid::new_v4()).unwrap();
    drop(second);
    assert!(matches!(reads.begin(Uuid::new_v4()), Err("busy")));
    reads.cancel(second_id).unwrap();
    assert!(!replacement.cancel.is_cancelled());
    drop(replacement);
    assert!(reads.begin(Uuid::new_v4()).is_ok());
  }

  #[test]
  fn early_cancellations_remain_distinct_across_active_and_later_reads() {
    let reads = ReviewReads::default();
    let first_closed = Uuid::new_v4();
    let second_closed = Uuid::new_v4();
    reads.cancel(first_closed).unwrap();
    let active = reads.begin(Uuid::new_v4()).unwrap();
    reads.cancel(second_closed).unwrap();
    reads.cancel(first_closed).unwrap();
    assert_eq!(reads.0.lock().unwrap().cancelled_before_start.len(), 2);
    assert!(matches!(reads.begin(first_closed), Err("cancelled")));
    assert!(!active.cancel.is_cancelled());
    drop(active);

    let next = reads.begin(Uuid::new_v4()).unwrap();
    assert!(matches!(reads.begin(second_closed), Err("cancelled")));
    assert!(!next.cancel.is_cancelled());
  }

  #[tokio::test]
  async fn cancelling_the_request_or_closing_its_connection_drops_the_pending_review() {
    struct NotifyOnDrop<'a>(&'a std::sync::atomic::AtomicBool);

    impl Drop for NotifyOnDrop<'_> {
      fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
      }
    }

    for close_connection in [false, true] {
      let reads = ReviewReads::default();
      let connection = CancellationToken::new();
      let id = Uuid::new_v4();
      let (started, ready) = tokio::sync::oneshot::channel();
      let dropped = std::sync::atomic::AtomicBool::new(false);
      let read = async {
        reads
          .begin(id)
          .unwrap()
          .read(&connection, async {
            let _guard = NotifyOnDrop(&dropped);
            started.send(()).unwrap();
            std::future::pending::<Result<(), WorkspaceError>>().await
          })
          .await
      };
      let stop = async {
        ready.await.unwrap();
        if close_connection {
          connection.cancel();
        } else {
          reads.cancel(id).unwrap();
        }
      };
      let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(1), async { tokio::join!(read, stop) })
        .await
        .expect("cancellation drops a pending review");
      assert_eq!(result, Err(if close_connection { "closed" } else { "cancelled" }));
      assert!(dropped.load(std::sync::atomic::Ordering::Relaxed));
      assert!(reads.begin(Uuid::new_v4()).is_ok());
    }
  }

  #[tokio::test]
  async fn cancellation_discards_private_review_content_resolved_in_the_same_poll() {
    let reads = ReviewReads::default();
    let connection = CancellationToken::new();
    let id = Uuid::new_v4();
    let result = reads
      .begin(id)
      .unwrap()
      .read(&connection, async {
        reads.cancel(id).unwrap();
        Ok("fixture private patch")
      })
      .await;
    assert_eq!(result, Err("cancelled"));
    assert!(!connection.is_cancelled());
  }

  #[test]
  fn dashboard_ipc_uses_typed_requests_and_rejects_unknown_connections() {
    let app = tauri::test::mock_builder()
      .manage(DashboardConnections::default())
      .invoke_handler(tauri::generate_handler![
        swarm_open,
        swarm_watch,
        dispatch::swarm_preview_dispatch,
        dispatch::swarm_confirm_dispatch,
        dispatch::swarm_dispatch_status,
        coordinator::swarm_private_coordinator,
        coordinator::swarm_preview_coordinator_start,
        coordinator::swarm_confirm_coordinator_start,
        coordinator::swarm_coordinator_start_status,
        coordinator::swarm_send_coordinator_task,
        coordinator::swarm_coordinator_task_status,
        coordinator::conversation::swarm_observe_coordinator_conversation,
        coordinator::conversation::swarm_cancel_coordinator_conversation_observation,
        coordinator::conversation::swarm_coordinator_interactions,
        coordinator::conversation::swarm_respond_coordinator_interaction,
        swarm_inspect_worktree,
        swarm_review_history,
        swarm_inspect_review,
        review_action::swarm_preview_review_action,
        review_action::swarm_confirm_review_action,
        review_action::swarm_review_action_status,
        integration_completion::swarm_preview_integration_completion,
        integration_completion::swarm_confirm_integration_completion,
        integration_completion::swarm_integration_completion_status,
        swarm_send_review_feedback,
        swarm_review_feedback_status,
        swarm_cancel_review_read,
        swarm_close
      ])
      .build(tauri::test::mock_context(tauri::test::noop_assets()))
      .unwrap();
    let window = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
      .build()
      .unwrap();
    let peer = tauri::WebviewWindowBuilder::new(&app, "peer", Default::default())
      .build()
      .unwrap();
    let invoke_body = |window, command: &str, body: Value| {
      tauri::test::get_ipc_response(
        window,
        tauri::webview::InvokeRequest {
          cmd: command.into(),
          callback: tauri::ipc::CallbackFn(0),
          error: tauri::ipc::CallbackFn(1),
          url: if cfg!(windows) {
            "http://tauri.localhost"
          } else {
            "tauri://localhost"
          }
          .parse()
          .unwrap(),
          body: tauri::ipc::InvokeBody::Json(body),
          headers: Default::default(),
          invoke_key: tauri::test::INVOKE_KEY.to_owned(),
        },
      )
      .map(|body| body.deserialize::<Value>().unwrap())
    };
    let invoke = |window, command: &str, request: Value| invoke_body(window, command, json!({ "request": request }));
    let observe = |window, request: Value| {
      invoke_body(
        window,
        "swarm_observe_coordinator_conversation",
        json!({ "request": request, "updates": "__CHANNEL__:2" }),
      )
    };
    let unknown = Uuid::new_v4();
    let job = Uuid::new_v4();
    let watch = Uuid::new_v4();
    assert_eq!(
      invoke(
        &window,
        "swarm_open",
        json!({ "profile_dir": "relative/name", "port": 7668 })
      ),
      Err(json!("invalid_profile"))
    );
    assert_eq!(
      invoke(&window, "swarm_watch", json!({ "connection_id": unknown, "after": 6 })),
      Err(json!("closed"))
    );
    let selection = json!({
      "task": "prepare-export", "provider": "grok", "board_revision": 2,
      "checkout": { "kind": "prepared", "revision": 5 }
    });
    assert_eq!(
      invoke(
        &window,
        "swarm_preview_dispatch",
        json!({ "connection_id": unknown, "selection": selection })
      ),
      Err(json!("closed"))
    );
    for command in ["swarm_confirm_dispatch", "swarm_dispatch_status"] {
      assert_eq!(
        invoke(
          &window,
          command,
          json!({ "connection_id": unknown, "task": "prepare-export", "request_id": job }),
        ),
        Err(json!("closed"))
      );
    }
    let rejected = invoke(
      &window,
      "swarm_confirm_dispatch",
      json!({
        "connection_id": unknown, "task": "prepare-export", "request_id": job,
        "target_fingerprint": "browser cannot supply native proof"
      }),
    );
    assert!(rejected.is_err());
    assert_ne!(rejected, Err(json!("closed")));
    assert_eq!(
      invoke(
        &window,
        "swarm_private_coordinator",
        json!({ "connection_id": unknown })
      ),
      Err(json!("closed"))
    );
    let coordinator_selection = json!({
      "provider": "grok", "checkout_path": "/fixture/local/checkout",
      "base": "refs/heads/dev", "tools_enabled": false, "board_revision": 2
    });
    assert_eq!(
      invoke(
        &window,
        "swarm_preview_coordinator_start",
        json!({ "connection_id": unknown, "selection": coordinator_selection })
      ),
      Err(json!("closed"))
    );
    let start_request = json!({ "request_id": job, "first_message": "Plan the export." });
    assert_eq!(
      invoke(
        &window,
        "swarm_confirm_coordinator_start",
        json!({ "connection_id": unknown, "start_request": start_request })
      ),
      Err(json!("closed"))
    );
    assert_eq!(
      invoke(
        &window,
        "swarm_coordinator_start_status",
        json!({ "connection_id": unknown, "request_id": job })
      ),
      Err(json!("closed"))
    );
    let mut forged_start = start_request;
    forged_start["checkout_path"] = json!("/fixture/another/checkout");
    let rejected = invoke(
      &window,
      "swarm_confirm_coordinator_start",
      json!({ "connection_id": unknown, "start_request": forged_start }),
    );
    assert!(rejected.is_err());
    assert_ne!(rejected, Err(json!("closed")));
    let task_request = json!({
      "coordinator_id": job, "task": "prepare-export", "board_revision": 2,
      "request_id": Uuid::new_v4(), "outcome": "Review the export flow"
    });
    assert_eq!(
      invoke(
        &window,
        "swarm_send_coordinator_task",
        json!({ "connection_id": unknown, "task_request": task_request })
      ),
      Err(json!("closed"))
    );
    assert_eq!(
      invoke(
        &window,
        "swarm_coordinator_task_status",
        json!({ "connection_id": unknown, "coordinator_id": job, "request_id": job })
      ),
      Err(json!("closed"))
    );
    let mut forged = task_request;
    forged["native_session_id"] = json!("arbitrary session");
    let rejected = invoke(
      &window,
      "swarm_send_coordinator_task",
      json!({ "connection_id": unknown, "task_request": forged }),
    );
    assert!(rejected.is_err());
    assert_ne!(rejected, Err(json!("closed")));
    assert_eq!(
      invoke(
        &window,
        "swarm_coordinator_interactions",
        json!({ "connection_id": unknown, "coordinator_id": job })
      ),
      Err(json!("closed"))
    );
    let forged = invoke(
      &window,
      "swarm_coordinator_interactions",
      json!({ "connection_id": unknown, "coordinator_id": job, "session_key": "arbitrary session" }),
    );
    assert!(forged.is_err());
    assert_ne!(forged, Err(json!("closed")));
    assert_eq!(
      observe(
        &window,
        json!({ "connection_id": unknown, "coordinator_id": job, "watch_id": watch })
      ),
      Err(json!("closed"))
    );
    assert_eq!(
      invoke(
        &window,
        "swarm_cancel_coordinator_conversation_observation",
        json!({ "connection_id": unknown, "watch_id": watch })
      ),
      Err(json!("closed"))
    );
    let forged = observe(
      &window,
      json!({
        "connection_id": unknown, "coordinator_id": job, "watch_id": watch,
        "session_key": "arbitrary session"
      }),
    );
    assert!(forged.is_err());
    assert_ne!(forged, Err(json!("closed")));
    let response = json!({
      "connection_id": unknown, "coordinator_id": job, "request_id": Uuid::new_v4(),
      "runtime_id": "runtime", "instance_id": "instance", "interaction_id": "dialog",
      "response": { "type": "permission", "decision": "allow_once" }
    });
    assert_eq!(
      invoke(&window, "swarm_respond_coordinator_interaction", response.clone()),
      Err(json!("closed"))
    );
    let mut forged = response;
    forged["session_key"] = json!("arbitrary session");
    let rejected = invoke(&window, "swarm_respond_coordinator_interaction", forged);
    assert!(rejected.is_err());
    assert_ne!(rejected, Err(json!("closed")));
    assert_eq!(
      invoke(
        &window,
        "swarm_inspect_worktree",
        json!({ "connection_id": unknown, "job": job })
      ),
      Err(json!("closed"))
    );
    let invalid_job = invoke(
      &window,
      "swarm_inspect_worktree",
      json!({ "connection_id": unknown, "job": "not a UUID" }),
    );
    assert!(invalid_job.is_err());
    assert_ne!(invalid_job, Err(json!("closed")));

    let read_id = Uuid::new_v4();
    let pin = json!({"epoch":1,"base_sha":"a".repeat(40),"head_sha":"b".repeat(40)});
    assert_eq!(
      invoke(
        &window,
        "swarm_review_history",
        json!({ "connection_id": unknown, "request_id": read_id, "job": job })
      ),
      Err(json!("closed"))
    );
    assert_eq!(
      invoke(
        &window,
        "swarm_inspect_review",
        json!({ "connection_id": unknown, "request_id": read_id, "job": job, "pin": pin })
      ),
      Err(json!("closed"))
    );
    let invalid_pin = invoke(
      &window,
      "swarm_inspect_review",
      json!({ "connection_id": unknown, "request_id": read_id, "job": job, "pin": { "epoch": 1 } }),
    );
    assert!(invalid_pin.is_err());
    assert_ne!(invalid_pin, Err(json!("closed")));
    let review_link = json!({
      "repository": "org/repo", "number": 17, "base_branch": "dev", "head_branch": "fixture/revision"
    });
    assert_eq!(
      invoke(
        &window,
        "swarm_preview_review_action",
        json!({ "connection_id": unknown, "job": job, "pin": pin, "link": review_link, "action": "approve" }),
      ),
      Err(json!("closed"))
    );
    let review_action_request = json!({
      "job": job, "request_id": read_id, "pin": pin, "link": review_link, "action": "squash_merge"
    });
    for command in ["swarm_confirm_review_action", "swarm_review_action_status"] {
      assert_eq!(
        invoke(
          &window,
          command,
          json!({ "connection_id": unknown, "action_request": review_action_request })
        ),
        Err(json!("closed"))
      );
      let mut no_number = review_action_request.clone();
      no_number["link"].as_object_mut().unwrap().remove("number");
      let missing_number = invoke(
        &window,
        command,
        json!({ "connection_id": unknown, "action_request": no_number }),
      );
      assert!(missing_number.is_err());
      assert_ne!(missing_number, Err(json!("closed")));
    }
    let mut discover = review_action_request.clone();
    discover.as_object_mut().unwrap().remove("request_id");
    assert_eq!(
      invoke(
        &window,
        "swarm_review_action_status",
        json!({ "connection_id": unknown, "action_request": discover })
      ),
      Err(json!("closed"))
    );
    let missing_request_id = invoke(
      &window,
      "swarm_confirm_review_action",
      json!({ "connection_id": unknown, "action_request": discover }),
    );
    assert!(missing_request_id.is_err());
    assert_ne!(missing_request_id, Err(json!("closed")));
    let mut direct_merge = review_action_request.clone();
    direct_merge["action"] = json!("merge");
    let invalid_action = invoke(
      &window,
      "swarm_confirm_review_action",
      json!({ "connection_id": unknown, "action_request": direct_merge }),
    );
    assert!(invalid_action.is_err());
    assert_ne!(invalid_action, Err(json!("closed")));
    let completion_selection = json!({
      "task": "prepare-export", "board_revision": 4, "link": review_link,
      "pin": {
        "job": job, "epoch": pin["epoch"], "base_sha": pin["base_sha"],
        "head_sha": pin["head_sha"], "merge_commit": "c".repeat(40)
      }
    });
    for command in [
      "swarm_preview_integration_completion",
      "swarm_integration_completion_status",
    ] {
      assert_eq!(
        invoke(
          &window,
          command,
          json!({ "connection_id": unknown, "selection": completion_selection })
        ),
        Err(json!("closed"))
      );
      let mut without_merge = completion_selection.clone();
      without_merge["pin"].as_object_mut().unwrap().remove("merge_commit");
      let rejected = invoke(
        &window,
        command,
        json!({ "connection_id": unknown, "selection": without_merge }),
      );
      assert!(rejected.is_err());
      assert_ne!(rejected, Err(json!("closed")));
    }
    let completion_request = json!({ "selection": completion_selection, "request_id": read_id });
    assert_eq!(
      invoke(
        &window,
        "swarm_confirm_integration_completion",
        json!({ "connection_id": unknown, "completion_request": completion_request }),
      ),
      Err(json!("closed"))
    );
    let without_confirmation = invoke(
      &window,
      "swarm_confirm_integration_completion",
      json!({ "connection_id": unknown, "completion_request": { "selection": completion_selection } }),
    );
    assert!(without_confirmation.is_err());
    assert_ne!(without_confirmation, Err(json!("closed")));
    let mut forged_completion = completion_request.clone();
    forged_completion["selection"]["completed_by"] = json!(Uuid::new_v4());
    let forged = invoke(
      &window,
      "swarm_confirm_integration_completion",
      json!({ "connection_id": unknown, "completion_request": forged_completion }),
    );
    assert!(forged.is_err());
    assert_ne!(forged, Err(json!("closed")));
    assert_eq!(
      invoke(
        &window,
        "swarm_send_review_feedback",
        json!({
          "connection_id": unknown, "request_id": read_id, "job": job, "pin": pin,
          "note": "Fixture review note", "route_to_worker": true
        })
      ),
      Err(json!("closed"))
    );
    assert_eq!(
      invoke(
        &window,
        "swarm_review_feedback_status",
        json!({ "connection_id": unknown, "request_id": read_id, "job": job, "pin": pin })
      ),
      Err(json!("closed"))
    );
    let status_with_note = invoke(
      &window,
      "swarm_review_feedback_status",
      json!({
        "connection_id": unknown, "request_id": read_id, "job": job, "pin": pin, "note": "Unexpected note"
      }),
    );
    assert!(status_with_note.is_err());
    assert_ne!(status_with_note, Err(json!("closed")));
    assert_eq!(
      invoke(
        &window,
        "swarm_cancel_review_read",
        json!({ "connection_id": unknown, "request_id": read_id })
      ),
      Err(json!("closed"))
    );

    let state = app.state::<DashboardConnections>();
    let (main_id, main) = state.begin("main").unwrap();
    let (_, peer_cancel) = state.begin("peer").unwrap();
    assert_eq!(
      invoke(
        &peer,
        "swarm_confirm_integration_completion",
        json!({ "connection_id": main_id, "completion_request": completion_request }),
      ),
      Err(json!("closed"))
    );
    assert_eq!(
      invoke(
        &peer,
        "swarm_confirm_review_action",
        json!({ "connection_id": main_id, "action_request": review_action_request }),
      ),
      Err(json!("closed"))
    );
    assert_eq!(
      observe(
        &peer,
        json!({ "connection_id": main_id, "coordinator_id": job, "watch_id": watch })
      ),
      Err(json!("closed"))
    );
    assert_eq!(
      invoke(
        &peer,
        "swarm_cancel_coordinator_conversation_observation",
        json!({ "connection_id": main_id, "watch_id": watch })
      ),
      Err(json!("closed"))
    );
    assert_eq!(
      invoke(
        &peer,
        "swarm_confirm_dispatch",
        json!({ "connection_id": main_id, "task": "prepare-export", "request_id": job }),
      ),
      Err(json!("closed"))
    );
    assert_eq!(
      invoke(
        &peer,
        "swarm_send_review_feedback",
        json!({
          "connection_id": main_id, "request_id": read_id, "job": job, "pin": pin,
          "note": "Fixture review note", "route_to_worker": true
        })
      ),
      Err(json!("closed"))
    );
    assert_eq!(
      invoke(
        &peer,
        "swarm_inspect_worktree",
        json!({ "connection_id": main_id, "job": job, "state_dir": "~/runner-state" })
      ),
      Err(json!("closed"))
    );
    assert_eq!(
      invoke(
        &peer,
        "swarm_cancel_review_read",
        json!({ "connection_id": main_id, "request_id": read_id })
      ),
      Err(json!("closed"))
    );
    assert!(!main.is_cancelled() && !peer_cancel.is_cancelled());
    assert_eq!(
      invoke(&window, "swarm_close", json!({ "connection_id": unknown })),
      Ok(Value::Null)
    );
  }
}
