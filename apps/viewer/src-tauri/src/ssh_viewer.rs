//! Native SSH connection lifetimes, shared by the viewer's command and event paths.
use serde::Serialize;
use serde_json::Value;
use std::{
  collections::HashMap,
  sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
  },
  time::Duration,
};
use tauri::{AppHandle, Emitter, EventTarget, State, WebviewWindow};
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;
use tokn_viewer_connection::{SshPrompt, SshPromptKind, SshViewer, validate_alias, validate_ssh_prompt_answer};
use uuid::Uuid;
use zeroize::Zeroizing;

const MAX_CONNECTIONS: usize = 8;

#[derive(Default)]
pub struct SshConnections {
  connections: Mutex<HashMap<Uuid, Arc<Connection>>>,
  shutdown: CancellationToken,
}

struct Connection {
  alias: String,
  tunnel: Mutex<Option<Arc<SshViewer>>>,
  pending_prompt: Mutex<Option<PendingPrompt>>,
  cancel: CancellationToken,
  subscribed: AtomicBool,
  ready: watch::Sender<bool>,
}

impl Connection {
  fn close(&self) {
    self.cancel.cancel();
    self.pending_prompt.lock().unwrap().take();
    self.close_tunnel();
  }

  fn close_tunnel(&self) {
    if let Some(tunnel) = self.tunnel.lock().unwrap().take() {
      tunnel.close();
    }
  }

  fn active_tunnel(&self) -> Result<Arc<SshViewer>, String> {
    self
      .tunnel
      .lock()
      .unwrap()
      .clone()
      .ok_or_else(|| "SSH connection is reconnecting".into())
  }

  fn begin_prompt(
    &self,
    window_label: &str,
    prompt_id: Uuid,
    kind: SshPromptKind,
  ) -> Result<(PromptLease<'_>, oneshot::Receiver<Zeroizing<String>>), String> {
    let mut pending = self.pending_prompt.lock().unwrap();
    if self.cancel.is_cancelled() {
      return Err("SSH connection is closed".into());
    }
    if pending.is_some() {
      return Err("Another SSH prompt is already open".into());
    }
    let (sender, answer) = oneshot::channel();
    *pending = Some(PendingPrompt {
      window_label: window_label.to_owned(),
      prompt_id,
      kind,
      sender,
    });
    Ok((
      PromptLease {
        pending: &self.pending_prompt,
        prompt_id,
      },
      answer,
    ))
  }

  fn answer_prompt(&self, window_label: &str, prompt_id: Uuid, answer: Zeroizing<String>) -> Result<(), String> {
    let mut pending = self.pending_prompt.lock().unwrap();
    if self.cancel.is_cancelled() {
      return Err("SSH connection is closed".into());
    }
    let prompt = pending
      .as_ref()
      .filter(|prompt| prompt.prompt_id == prompt_id && prompt.window_label == window_label)
      .ok_or("SSH prompt is no longer open")?;
    validate_ssh_prompt_answer(prompt.kind, &answer)?;
    pending
      .take()
      .unwrap()
      .sender
      .send(answer)
      .map_err(|_| "SSH prompt is no longer open".into())
  }
}

impl Drop for Connection {
  fn drop(&mut self) {
    self.close();
  }
}

struct PendingPrompt {
  window_label: String,
  prompt_id: Uuid,
  kind: SshPromptKind,
  sender: oneshot::Sender<Zeroizing<String>>,
}

struct PromptLease<'a> {
  pending: &'a Mutex<Option<PendingPrompt>>,
  prompt_id: Uuid,
}

impl Drop for PromptLease<'_> {
  fn drop(&mut self) {
    // OpenSSH can close an askpass helper before the user responds, such as
    // after a hardware key has been touched. Retire only that helper's prompt.
    let mut pending = self.pending.lock().unwrap();
    if pending
      .as_ref()
      .is_some_and(|prompt| prompt.prompt_id == self.prompt_id)
    {
      pending.take();
    }
  }
}

impl SshConnections {
  fn get(&self, id: Uuid) -> Result<Arc<Connection>, String> {
    self
      .connections
      .lock()
      .unwrap()
      .get(&id)
      .cloned()
      .ok_or_else(|| "SSH connection is closed".into())
  }

  fn remove(&self, id: Uuid) {
    if let Some(connection) = self.connections.lock().unwrap().remove(&id) {
      connection.close();
    }
  }

  pub fn shutdown(&self) {
    self.shutdown.cancel();
    for (_, connection) in self.connections.lock().unwrap().drain() {
      connection.close();
    }
  }
}

#[derive(Clone, Serialize)]
struct ConnectionState {
  connection_id: Uuid,
  state: &'static str,
}

#[derive(Clone, Serialize)]
struct ConnectionEvent {
  connection_id: Uuid,
  event: String,
  payload: Value,
}

#[derive(Clone, Serialize)]
struct PromptEvent {
  connection_id: Uuid,
  prompt_id: Uuid,
  text: String,
  kind: SshPromptKind,
}

async fn request_prompt(
  window: WebviewWindow,
  connection: Arc<Connection>,
  connection_id: Uuid,
  prompt: SshPrompt,
) -> Result<String, String> {
  let prompt_id = Uuid::new_v4();
  let (_lease, answer) = connection.begin_prompt(window.label(), prompt_id, prompt.kind)?;
  window
    .emit_to(
      EventTarget::webview_window(window.label()),
      "ssh-viewer-prompt",
      PromptEvent {
        connection_id,
        prompt_id,
        text: prompt.text,
        kind: prompt.kind,
      },
    )
    .map_err(|_| "Could not show the SSH login prompt")?;
  tokio::select! {
    biased;
    _ = connection.cancel.cancelled() => Err("SSH connection is closed".into()),
    result = answer => {
      let mut answer = result.map_err(|_| "SSH prompt is no longer open")?;
      Ok(std::mem::take(&mut *answer))
    }
  }
}

async fn connect(connection: &Connection) -> Result<Arc<SshViewer>, String> {
  tokio::select! {
    biased;
    _ = connection.cancel.cancelled() => Err("SSH connection is closed".into()),
    result = SshViewer::connect(&connection.alias) => result.map(Arc::new),
  }
}

fn publish_tunnel(connection: &Connection, tunnel: Arc<SshViewer>) -> Result<(), String> {
  let mut current = connection.tunnel.lock().unwrap();
  if connection.cancel.is_cancelled() {
    tunnel.close();
    return Err("SSH connection is closed".into());
  }
  *current = Some(tunnel);
  Ok(())
}

#[tauri::command]
pub fn ssh_viewer_supported() -> bool {
  cfg!(unix)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn ssh_viewer_open(
  window: WebviewWindow,
  state: State<'_, SshConnections>,
  alias: String,
  connection_id: Uuid,
) -> Result<(), String> {
  validate_alias(&alias)?;
  let connection = Arc::new(Connection {
    alias,
    tunnel: Mutex::new(None),
    pending_prompt: Mutex::new(None),
    cancel: state.shutdown.child_token(),
    subscribed: AtomicBool::new(false),
    ready: watch::channel(false).0,
  });
  {
    let mut connections = state.connections.lock().unwrap();
    if state.shutdown.is_cancelled() {
      return Err("SSH connections are shutting down".into());
    }
    if connections.len() >= MAX_CONNECTIONS {
      return Err("Too many SSH connections are open".into());
    }
    if connections.contains_key(&connection_id) {
      return Err("SSH connection ID is already in use".into());
    }
    connections.insert(connection_id, connection.clone());
  }
  let prompt_connection = connection.clone();
  let prompt = move |prompt| request_prompt(window.clone(), prompt_connection.clone(), connection_id, prompt);
  let result = tokio::select! {
    biased;
    _ = connection.cancel.cancelled() => Err("SSH connection is closed".into()),
    result = SshViewer::connect_with_prompt(&connection.alias, prompt) => result.map(Arc::new),
  }
  .and_then(|tunnel| publish_tunnel(&connection, tunnel));
  if result.is_err() {
    // A canceled open cannot remove a successor using the same ID.
    let mut connections = state.connections.lock().unwrap();
    if connections
      .get(&connection_id)
      .is_some_and(|open| Arc::ptr_eq(open, &connection))
    {
      connections.remove(&connection_id);
    }
  }
  result
}

#[tauri::command(rename_all = "snake_case")]
pub fn ssh_viewer_answer(
  window: WebviewWindow,
  state: State<'_, SshConnections>,
  connection_id: Uuid,
  prompt_id: Uuid,
  answer: String,
) -> Result<(), String> {
  let answer = Zeroizing::new(answer);
  state
    .get(connection_id)?
    .answer_prompt(window.label(), prompt_id, answer)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn ssh_viewer_request(
  state: State<'_, SshConnections>,
  connection_id: Uuid,
  command: String,
  payload: Value,
) -> Result<Value, String> {
  state
    .get(connection_id)?
    .active_tunnel()?
    .request(&command, payload)
    .await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn ssh_viewer_listen(
  app: AppHandle,
  state: State<'_, SshConnections>,
  connection_id: Uuid,
  subscription_prefix: String,
) -> Result<(), String> {
  let connection = state.get(connection_id)?;
  if Uuid::parse_str(&subscription_prefix).is_err() {
    return Err("Invalid viewer subscription prefix".into());
  }
  let mut ready = connection.ready.subscribe();
  if !connection.subscribed.load(Ordering::Acquire) {
    let tunnel = connection.active_tunnel()?;
    if !connection.subscribed.swap(true, Ordering::AcqRel) {
      tokio::spawn(follow(
        app,
        connection_id,
        connection.clone(),
        tunnel,
        subscription_prefix,
      ));
    }
  }
  tokio::select! {
    _ = connection.cancel.cancelled() => Err("SSH connection is closed".into()),
    result = tokio::time::timeout(Duration::from_secs(25), ready.wait_for(|ready| *ready)) => {
      match result {
        Ok(Ok(_)) => Ok(()),
        _ => Err("The SSH host did not initialize its live event stream".into()),
      }
    }
  }
}

#[tauri::command(rename_all = "snake_case")]
pub async fn ssh_viewer_close(state: State<'_, SshConnections>, connection_id: Uuid) -> Result<(), String> {
  state.remove(connection_id);
  Ok(())
}

async fn follow(
  app: AppHandle,
  connection_id: Uuid,
  connection: Arc<Connection>,
  mut tunnel: Arc<SshViewer>,
  subscription_prefix: String,
) {
  let emit_state = |state| app.emit("ssh-viewer-state", ConnectionState { connection_id, state });
  let emit_event = |event, payload| {
    app.emit(
      "ssh-viewer-event",
      ConnectionEvent {
        connection_id,
        event,
        payload,
      },
    )
  };
  let mut was_ready = false;
  let mut retry_delay = Duration::from_secs(1);
  loop {
    let result = tunnel
      .subscribe(
        &subscription_prefix,
        |event| {
          if connection.cancel.is_cancelled() {
            return Err("SSH connection is closed".into());
          }
          if event.event == "ready" {
            emit_state("connected").map_err(|error| error.to_string())?;
            if was_ready {
              emit_event("transport-reconnected".into(), serde_json::json!({})).map_err(|error| error.to_string())?;
            }
            was_ready = true;
            retry_delay = Duration::from_secs(1);
            connection.ready.send_replace(true);
          } else {
            emit_event(event.event, event.payload).map_err(|error| error.to_string())?;
          }
          Ok(())
        },
        connection.cancel.clone(),
      )
      .await;
    if connection.cancel.is_cancelled() {
      return;
    }
    connection.ready.send_replace(false);
    connection.close_tunnel();
    let _ = emit_state("reconnecting");
    // Reconnecting installs a channel for future commands. In-flight commands
    // stay bound to the original channel and are never resubmitted.
    if let Err(error) = result {
      eprintln!("SSH viewer event stream ended: {error}");
    }
    loop {
      tokio::select! {
        _ = connection.cancel.cancelled() => return,
        _ = tokio::time::sleep(retry_delay) => {},
      }
      if let Ok(replacement) = connect(&connection).await {
        if publish_tunnel(&connection, replacement.clone()).is_err() {
          return;
        }
        tunnel = replacement;
        break;
      }
      retry_delay = (retry_delay * 2).min(Duration::from_secs(20));
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn native_prompt_answers_are_scoped_and_consumed_once() {
    let connection = Connection {
      alias: "build-server".into(),
      tunnel: Mutex::new(None),
      pending_prompt: Mutex::new(None),
      cancel: CancellationToken::new(),
      subscribed: AtomicBool::new(false),
      ready: watch::channel(false).0,
    };
    let first_id = Uuid::new_v4();
    let (first, mut answer) = connection
      .begin_prompt("main", first_id, SshPromptKind::Confirm)
      .unwrap();
    let submit =
      |window, prompt_id, text: &str| connection.answer_prompt(window, prompt_id, Zeroizing::new(text.into()));
    assert!(submit("main", Uuid::new_v4(), "yes").is_err());
    assert!(submit("other", first_id, "yes").is_err());
    assert!(submit("main", first_id, "maybe").is_err());
    submit("main", first_id, "yes").unwrap();
    assert_eq!(answer.try_recv().ok().as_deref().map(String::as_str), Some("yes"));
    assert!(submit("main", first_id, "yes").is_err());

    let second_id = Uuid::new_v4();
    let (second, mut answer) = connection
      .begin_prompt("main", second_id, SshPromptKind::Input)
      .unwrap();
    drop(first);
    assert!(matches!(answer.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
    drop(second);
    assert!(matches!(answer.try_recv(), Err(oneshot::error::TryRecvError::Closed)));
    assert!(submit("main", second_id, "discarded").is_err());
  }
}
