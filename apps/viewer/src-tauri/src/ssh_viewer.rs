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
use tauri::{AppHandle, Emitter, State};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tokn_viewer_connection::{SshViewer, validate_alias};
use uuid::Uuid;

const MAX_CONNECTIONS: usize = 8;

#[derive(Default)]
pub struct SshConnections {
  connections: Mutex<HashMap<Uuid, Arc<Connection>>>,
  shutdown: CancellationToken,
}

struct Connection {
  alias: String,
  tunnel: Mutex<Option<Arc<SshViewer>>>,
  cancel: CancellationToken,
  subscribed: AtomicBool,
  ready: watch::Sender<bool>,
}

impl Connection {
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
}

impl Drop for Connection {
  fn drop(&mut self) {
    self.cancel.cancel();
    self.close_tunnel();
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
      connection.cancel.cancel();
      connection.close_tunnel();
    }
  }

  pub fn shutdown(&self) {
    self.shutdown.cancel();
    for (_, connection) in self.connections.lock().unwrap().drain() {
      connection.cancel.cancel();
      connection.close_tunnel();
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
  state: State<'_, SshConnections>,
  alias: String,
  connection_id: Uuid,
) -> Result<(), String> {
  validate_alias(&alias)?;
  let connection = Arc::new(Connection {
    alias,
    tunnel: Mutex::new(None),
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
  let result = connect(&connection)
    .await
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
