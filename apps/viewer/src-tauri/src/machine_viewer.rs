//! Native SSH and WSL connection lifetimes, shared by the viewer's command and event paths.
use crate::device_preferences::MachineSelection;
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
#[cfg(not(windows))]
use tauri::EventTarget;
use tauri::{AppHandle, Emitter, State, WebviewWindow};
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;
#[cfg(not(windows))]
use tokn_viewer_connection::SshPrompt;
#[cfg(not(windows))]
use tokn_viewer_connection::SshViewer as RemoteViewer;
#[cfg(windows)]
use tokn_viewer_connection::WslViewer as RemoteViewer;
use tokn_viewer_connection::{SshPromptKind, validate_alias, validate_distribution, validate_ssh_prompt_answer};
use uuid::Uuid;
use zeroize::Zeroizing;

const MAX_CONNECTIONS: usize = 8;

#[derive(Default)]
pub struct MachineConnections {
  connections: Mutex<HashMap<Uuid, Arc<Connection>>>,
  shutdown: CancellationToken,
}

struct Connection {
  destination: String,
  transport: Mutex<Option<Arc<RemoteViewer>>>,
  pending_prompt: Mutex<Option<PendingPrompt>>,
  cancel: CancellationToken,
  subscribed: AtomicBool,
  ready: watch::Sender<bool>,
}

impl Connection {
  fn close(&self) {
    self.cancel.cancel();
    self.pending_prompt.lock().unwrap().take();
    self.close_transport();
  }

  fn close_transport(&self) {
    if let Some(transport) = self.transport.lock().unwrap().take() {
      transport.close();
    }
  }

  fn active_transport(&self) -> Result<Arc<RemoteViewer>, String> {
    self
      .transport
      .lock()
      .unwrap()
      .clone()
      .ok_or_else(|| "Machine connection is reconnecting".into())
  }

  #[cfg(any(not(windows), test))]
  fn begin_prompt(
    &self,
    window_label: &str,
    prompt_id: Uuid,
    kind: SshPromptKind,
  ) -> Result<(PromptLease<'_>, oneshot::Receiver<Zeroizing<String>>), String> {
    let mut pending = self.pending_prompt.lock().unwrap();
    if self.cancel.is_cancelled() {
      return Err("Machine connection is closed".into());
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
      return Err("Machine connection is closed".into());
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

#[cfg(any(not(windows), test))]
struct PromptLease<'a> {
  pending: &'a Mutex<Option<PendingPrompt>>,
  prompt_id: Uuid,
}

#[cfg(any(not(windows), test))]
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

impl MachineConnections {
  fn get(&self, id: Uuid) -> Result<Arc<Connection>, String> {
    self
      .connections
      .lock()
      .unwrap()
      .get(&id)
      .cloned()
      .ok_or_else(|| "Machine connection is closed".into())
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

#[cfg(not(windows))]
#[derive(Clone, Serialize)]
struct PromptEvent {
  connection_id: Uuid,
  prompt_id: Uuid,
  text: String,
  kind: SshPromptKind,
}

#[cfg(not(windows))]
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
    _ = connection.cancel.cancelled() => Err("Machine connection is closed".into()),
    result = answer => {
      let mut answer = result.map_err(|_| "SSH prompt is no longer open")?;
      Ok(std::mem::take(&mut *answer))
    }
  }
}

async fn connect(connection: &Connection) -> Result<Arc<RemoteViewer>, String> {
  tokio::select! {
    biased;
    _ = connection.cancel.cancelled() => Err("Machine connection is closed".into()),
    result = RemoteViewer::connect(&connection.destination) => result.map(Arc::new),
  }
}

fn publish_transport(connection: &Connection, transport: Arc<RemoteViewer>) -> Result<(), String> {
  let mut current = connection.transport.lock().unwrap();
  if connection.cancel.is_cancelled() {
    transport.close();
    return Err("Machine connection is closed".into());
  }
  *current = Some(transport);
  Ok(())
}

#[tauri::command]
pub fn machine_viewer_transport() -> Option<&'static str> {
  if cfg!(windows) {
    Some("wsl")
  } else if cfg!(unix) {
    Some("ssh")
  } else {
    None
  }
}

#[tauri::command]
pub async fn wsl_distributions() -> Result<Vec<String>, String> {
  #[cfg(windows)]
  return tokn_viewer_connection::distributions().await;
  #[cfg(not(windows))]
  Err("WSL connections require Windows Desktop".into())
}

fn destination(machine: MachineSelection) -> Result<String, String> {
  match machine {
    MachineSelection::Ssh { alias } if cfg!(unix) => {
      validate_alias(&alias)?;
      Ok(alias)
    }
    MachineSelection::Wsl { distribution } if cfg!(windows) => {
      validate_distribution(&distribution)?;
      Ok(distribution)
    }
    _ => Err("This connection type is unavailable on this platform".into()),
  }
}

#[tauri::command(rename_all = "snake_case")]
pub async fn machine_viewer_open(
  window: WebviewWindow,
  state: State<'_, MachineConnections>,
  machine: MachineSelection,
  connection_id: Uuid,
) -> Result<(), String> {
  let connection = Arc::new(Connection {
    destination: destination(machine)?,
    transport: Mutex::new(None),
    pending_prompt: Mutex::new(None),
    cancel: state.shutdown.child_token(),
    subscribed: AtomicBool::new(false),
    ready: watch::channel(false).0,
  });
  {
    let mut connections = state.connections.lock().unwrap();
    if state.shutdown.is_cancelled() {
      return Err("Machine connections are shutting down".into());
    }
    if connections.len() >= MAX_CONNECTIONS {
      return Err("Too many machine connections are open".into());
    }
    if connections.contains_key(&connection_id) {
      return Err("Machine connection ID is already in use".into());
    }
    connections.insert(connection_id, connection.clone());
  }
  #[cfg(not(windows))]
  let opened = {
    let prompt_connection = connection.clone();
    let prompt = move |prompt| request_prompt(window.clone(), prompt_connection.clone(), connection_id, prompt);
    tokio::select! {
      biased;
      _ = connection.cancel.cancelled() => Err("Machine connection is closed".into()),
      result = RemoteViewer::connect_with_prompt(&connection.destination, prompt) => result.map(Arc::new),
    }
  };
  #[cfg(windows)]
  let opened = {
    drop(window);
    connect(&connection).await
  };
  let result = opened.and_then(|transport| publish_transport(&connection, transport));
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
  state: State<'_, MachineConnections>,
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
pub async fn machine_viewer_request(
  state: State<'_, MachineConnections>,
  connection_id: Uuid,
  command: String,
  payload: Value,
) -> Result<Value, String> {
  state
    .get(connection_id)?
    .active_transport()?
    .request(&command, payload)
    .await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn machine_viewer_listen(
  app: AppHandle,
  state: State<'_, MachineConnections>,
  connection_id: Uuid,
  subscription_prefix: String,
) -> Result<(), String> {
  let connection = state.get(connection_id)?;
  if Uuid::parse_str(&subscription_prefix).is_err() {
    return Err("Invalid viewer subscription prefix".into());
  }
  let mut ready = connection.ready.subscribe();
  if !connection.subscribed.load(Ordering::Acquire) {
    let transport = connection.active_transport()?;
    if !connection.subscribed.swap(true, Ordering::AcqRel) {
      tokio::spawn(follow(
        app,
        connection_id,
        connection.clone(),
        transport,
        subscription_prefix,
      ));
    }
  }
  tokio::select! {
    _ = connection.cancel.cancelled() => Err("Machine connection is closed".into()),
    result = tokio::time::timeout(Duration::from_secs(25), ready.wait_for(|ready| *ready)) => {
      match result {
        Ok(Ok(_)) => Ok(()),
        _ => Err("The machine did not initialize its live event stream".into()),
      }
    }
  }
}

#[tauri::command(rename_all = "snake_case")]
pub async fn machine_viewer_close(state: State<'_, MachineConnections>, connection_id: Uuid) -> Result<(), String> {
  state.remove(connection_id);
  Ok(())
}

async fn follow(
  app: AppHandle,
  connection_id: Uuid,
  connection: Arc<Connection>,
  mut transport: Arc<RemoteViewer>,
  subscription_prefix: String,
) {
  let emit_state = |state| app.emit("machine-viewer-state", ConnectionState { connection_id, state });
  let emit_event = |event, payload| {
    app.emit(
      "machine-viewer-event",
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
    let result = transport
      .subscribe(
        &subscription_prefix,
        |event| {
          if connection.cancel.is_cancelled() {
            return Err("Machine connection is closed".into());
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
    connection.close_transport();
    let _ = emit_state("reconnecting");
    // Reconnecting installs a channel for future commands. In-flight commands
    // stay bound to the original channel and are never resubmitted.
    if let Err(error) = result {
      eprintln!("Machine viewer event stream ended: {error}");
    }
    loop {
      tokio::select! {
        _ = connection.cancel.cancelled() => return,
        _ = tokio::time::sleep(retry_delay) => {},
      }
      if let Ok(replacement) = connect(&connection).await {
        if publish_transport(&connection, replacement.clone()).is_err() {
          return;
        }
        transport = replacement;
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
  fn only_the_platform_transport_can_open_a_native_machine() {
    assert!(destination(MachineSelection::Local).is_err());
    assert_eq!(
      destination(MachineSelection::Ssh { alias: "build".into() }).is_ok(),
      cfg!(unix)
    );
    assert_eq!(
      destination(MachineSelection::Wsl {
        distribution: "Ubuntu".into()
      })
      .is_ok(),
      cfg!(windows)
    );
    assert!(
      destination(MachineSelection::Wsl {
        distribution: "-e".into()
      })
      .is_err()
    );
  }

  #[test]
  fn native_prompt_answers_are_scoped_and_consumed_once() {
    let connection = Connection {
      destination: "build-server".into(),
      transport: Mutex::new(None),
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
