//! Direct editing through a ZCode app-server owned by this command.
use std::{collections::BTreeMap, path::Path, time::Duration};
use tokio::sync::broadcast;
use tokn_interaction_core::{
  Command, ErrorKind, ExecutionState, InteractionAdapter, InteractionRequest, Operation, Provider, Reply, RuntimeEvent,
  RuntimeEventKind, SessionState, SessionTarget, session_ownership::SessionOwnership,
};
use tokn_session_core::SessionRef;
use tokn_session_storage::{SessionPaths, find_executable};
use tokn_session_tools::{ToolId, ToolStore, bundled_tool_dir, launch_path};
use tokn_session_zcode::ZCodeSessionSource;
use tokn_zcode_adapter::{LaunchOptions, TurnProgress, TurnResult, ZCodeAdapter};
use uuid::Uuid;

const START_TIMEOUT: Duration = Duration::from_secs(90);
const RUN_TIMEOUT: Duration = Duration::from_secs(30 * 60);

pub(super) async fn edit(
  session: &SessionRef,
  request_id: Uuid,
  executor: Option<&str>,
  expected_message_id: String,
  text: String,
) -> Result<String, String> {
  tokn_interaction_core::validate_edit_last_message(&text, &expected_message_id).map_err(|error| error.message)?;
  let paths = SessionPaths::discover()?;
  let ownership = SessionOwnership::new(Some(paths.viewer_dir().join("session-leases")))?;
  let _session_lease = ownership.acquire(Provider::ZCode, &session.id)?;
  let database = session
    .path
    .canonicalize()
    .map_err(|_| "The saved ZCode database is unavailable")?;
  let database_path = database
    .to_str()
    .filter(|_| database.is_file())
    .ok_or("Invalid ZCode database file path")?;
  let source = ZCodeSessionSource::new(Some(database.clone()));
  let header = source.session_header_exact(&session.id)?;
  if header.id != session.id || header.path != database {
    return Err("The selected ZCode session changed. Reload its history before editing".into());
  }
  let independent = match header.agent_role.as_deref() {
    Some("fork" | "workflow_parent") => true,
    None | Some("interactive") => header.parent_session_id.is_none(),
    _ => false,
  };
  if !independent {
    return Err("ZCode auxiliary sessions cannot be edited directly".into());
  }
  let directory = header
    .cwd
    .as_deref()
    .and_then(canonical_workspace)
    .ok_or("The ZCode session has no available working directory")?;
  if session.cwd.as_deref().and_then(canonical_workspace).as_deref() != Some(&directory) {
    return Err("The selected ZCode working directory changed. Reload its history before editing".into());
  }
  let store = ToolStore::new(paths.tools_dir());
  let tool = ToolId::ZCode;
  let executable = match executor {
    Some(executor) => {
      let path = Path::new(executor);
      let explicit_path = path.components().count() > 1;
      let program = if explicit_path {
        std::path::absolute(path).map_err(|_| "Could not resolve the configured ZCode executable")?
      } else {
        path.to_owned()
      };
      find_executable(&program, std::env::var_os("PATH").as_deref())
        .ok_or("The configured ZCode executable is unavailable")?
    }
    None => launch_path(tool, &store, bundled_tool_dir().as_deref())?
      .ok_or("ZCode is unavailable. Set TOKN_SESSION_ZCODE_EXECUTABLE or pass --executor")?,
  };
  let _executor_lease = store.acquire(tool, &executable)?;
  // Both aliases feed the same native setting. Set both to the verified path
  // so neither ambient environment order nor a local profile can redirect it.
  let environment = BTreeMap::from([
    ("ZCODE_SESSION_DB_PATH".into(), database_path.into()),
    ("ZCODE_SESSION_DB".into(), database_path.into()),
  ]);
  let adapter = ZCodeAdapter::launch(LaunchOptions {
    runtime_id: format!("cli-zcode-{request_id}"),
    executable,
    arguments: Vec::new(),
    directory,
    history_path: database,
    environment,
  })
  .await
  .map_err(|error| error.message)?;
  let result = edit_and_wait(&adapter, &session.id, request_id, expected_message_id, text).await;
  // Keep both the native session lease and the launcher lease through reaping.
  let closed = adapter.close().await;
  match (result, closed) {
    (Ok(message), Ok(())) => Ok(message),
    (Ok(message), Err(error)) => Err(format!(
      "{message}. Could not close the ZCode runtime: {}",
      error.message
    )),
    (Err(error), _) => Err(error),
  }
}

fn canonical_workspace(path: &str) -> Option<std::path::PathBuf> {
  let path = Path::new(path);
  path
    .is_absolute()
    .then(|| path.canonicalize().ok())
    .flatten()
    .filter(|path| path.is_dir())
}

async fn edit_and_wait(
  adapter: &ZCodeAdapter,
  session_id: &str,
  request_id: Uuid,
  expected_message_id: String,
  text: String,
) -> Result<String, String> {
  if !adapter.descriptor().capabilities.supports(Operation::EditLastMessage) {
    return Err("This ZCode app-server does not expose same-session editing".into());
  }
  let target = adapter
    .resume_session(session_id)
    .await
    .map_err(|error| error.message)?
    .target;
  let state = adapter.execute(request(&target, Uuid::new_v4(), Command::State)).await;
  if !matches!(
    state,
    Ok(Reply::State(SessionState {
      status: ExecutionState::Idle | ExecutionState::Stopped,
      ..
    }))
  ) {
    return Err(
      "ZCode's resumed session could not be verified as idle. Wait for active work to finish before editing".into(),
    );
  }
  let mut events = adapter.subscribe();
  let pending = adapter
    .execute(request(&target, Uuid::new_v4(), Command::PendingInteractions))
    .await;
  if !matches!(pending, Ok(Reply::Interactions(interactions)) if interactions.is_empty()) {
    return Err("ZCode's resumed session has unresolved questions or permissions, or could not verify them".into());
  }
  let reply = adapter
    .execute(request(
      &target,
      request_id,
      Command::EditLastMessage {
        text,
        expected_message_id,
      },
    ))
    .await;
  match reply {
    Ok(Reply::Acknowledged) => {}
    Err(error) if error.kind != ErrorKind::Uncertain => return Err(error.message),
    // A lost acknowledgement can race native acceptance. Keep the owned
    // process alive while looking for the exact input, without resubmitting.
    _ => {}
  }
  let command_id = request_id.to_string();
  let outcome = tokio::select! {
    result = wait_for_replacement(&mut events, &target, &command_id) => result,
    _ = tokio::signal::ctrl_c() => Err("Interrupted while waiting for the edited ZCode turn"),
  };
  match outcome {
    Ok(TurnResult::Success) => Ok("Edited the last ZCode user message and completed its replacement turn".into()),
    Ok(TurnResult::Interrupted) => {
      Err("The edited ZCode turn was interrupted. Check the saved session before trying again".into())
    }
    Ok(TurnResult::Failed) => Err("The edited ZCode turn failed. Check the saved session before trying again".into()),
    Ok(TurnResult::Unknown) => {
      Err("ZCode ended the edited turn with an unknown outcome. Check the session before trying again".into())
    }
    Err(reason) => {
      let stopped = adapter
        .execute(request(&target, Uuid::new_v4(), Command::CancelTurn))
        .await;
      let detail = if matches!(stopped, Ok(Reply::Acknowledged)) {
        "the CLI stopped the owned ZCode session"
      } else {
        "the CLI is closing the owned ZCode runtime"
      };
      Err(format!(
        "{reason}. {detail}. Check the saved session before trying again"
      ))
    }
  }
}

fn request(target: &SessionTarget, request_id: Uuid, command: Command) -> InteractionRequest {
  InteractionRequest {
    request_id: request_id.to_string(),
    target: target.clone(),
    command,
  }
}

async fn wait_for_replacement(
  events: &mut broadcast::Receiver<RuntimeEvent>,
  target: &SessionTarget,
  command_id: &str,
) -> Result<TurnResult, &'static str> {
  let mut deadline = tokio::time::Instant::now() + START_TIMEOUT;
  let mut turn = None;
  loop {
    let event = tokio::time::timeout_at(deadline, events.recv())
      .await
      .map_err(|_| "ZCode did not confirm the edited turn before the wait deadline")?
      .map_err(|_| "ZCode's live event stream lost the edited turn outcome")?;
    if event.runtime_id != target.runtime_id || event.instance_id != target.instance_id {
      continue;
    }
    if matches!(event.kind, RuntimeEventKind::Disconnected { .. }) {
      return Err("ZCode disconnected before confirming the edited turn outcome");
    }
    if event.session_id != target.session_id {
      continue;
    }
    if matches!(event.kind, RuntimeEventKind::InteractionRequested(_)) {
      return Err("ZCode requested a tool approval or an answer that this CLI edit cannot provide");
    }
    match TurnProgress::from_runtime_event(&event.kind) {
      Some(TurnProgress::Started { turn_id, input_id }) if input_id == command_id => {
        if turn.as_ref().is_some_and(|known| known != &turn_id) {
          return Err("ZCode reported conflicting native turns for the edit");
        }
        if turn.is_none() {
          turn = Some(turn_id);
          deadline = tokio::time::Instant::now() + RUN_TIMEOUT;
        }
      }
      Some(TurnProgress::Finished {
        turn_id,
        input_id,
        result,
      }) => {
        if turn.as_ref() == Some(&turn_id) && input_id.as_deref().is_none_or(|id| id == command_id) {
          return Ok(result);
        }
        if input_id.as_deref() == Some(command_id) {
          return if turn.is_none() {
            Ok(result)
          } else {
            Err("ZCode reported a mismatched native completion for the edit")
          };
        }
      }
      _ => {}
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::{Value, json};
  use tokn_interaction_core::{InteractionKind, PendingInteraction};

  fn target() -> SessionTarget {
    SessionTarget {
      runtime_id: "runtime".into(),
      instance_id: "instance".into(),
      session_id: Some("session".into()),
    }
  }

  fn event(target: &SessionTarget, kind: RuntimeEventKind) -> RuntimeEvent {
    RuntimeEvent {
      runtime_id: target.runtime_id.clone(),
      instance_id: target.instance_id.clone(),
      session_id: target.session_id.clone(),
      sequence: 1,
      kind,
    }
  }

  #[tokio::test]
  async fn waits_for_the_replacement_turn_through_unrelated_completions_and_idle_updates() {
    let target = target();
    let (sender, mut events) = broadcast::channel(8);
    let native = |value: Value| sender.send(event(&target, RuntimeEventKind::Native(value))).unwrap();
    native(json!({"type":"zcode.turn_finished","turn_id":"old","input_id":"old-command","result":"success"}));
    native(json!({"type":"zcode.turn_started","turn_id":"new","input_id":"edit-command"}));
    sender
      .send(event(
        &target,
        RuntimeEventKind::State(SessionState {
          session_id: target.session_id.clone(),
          status: ExecutionState::Idle,
          model: None,
          pending_inputs: None,
          revision: None,
        }),
      ))
      .unwrap();
    let waiting = wait_for_replacement(&mut events, &target, "edit-command");
    tokio::pin!(waiting);
    tokio::select! {
      biased;
      result = &mut waiting => panic!("returned before the replacement completed: {result:?}"),
      () = std::future::ready(()) => {}
    }
    native(json!({"type":"zcode.turn_finished","turn_id":"new","input_id":null,"result":"success"}));
    assert_eq!(waiting.await, Ok(TurnResult::Success));
  }

  #[tokio::test]
  async fn rejects_pending_interactions_and_distinguishes_native_failure() {
    let target = target();
    let (sender, mut events) = broadcast::channel(8);
    sender
      .send(event(
        &target,
        RuntimeEventKind::InteractionRequested(PendingInteraction {
          interaction_id: "question".into(),
          session_id: target.session_id.clone(),
          kind: InteractionKind::Question,
          title: "fixture question".into(),
          questions: Vec::new(),
          native: Value::Null,
        }),
      ))
      .unwrap();
    assert!(
      wait_for_replacement(&mut events, &target, "edit-command")
        .await
        .unwrap_err()
        .contains("requested")
    );
    sender
      .send(event(
        &target,
        RuntimeEventKind::Native(json!({
          "type":"zcode.turn_finished","turn_id":"new","input_id":"edit-command","result":"failed"
        })),
      ))
      .unwrap();
    assert_eq!(
      wait_for_replacement(&mut events, &target, "edit-command").await,
      Ok(TurnResult::Failed)
    );
  }
}
