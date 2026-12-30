//! Desktop owns a subscription to the daemon. Dropping it only disconnects this Viewer.
use serde_json::json;
use std::time::Duration;
use tauri::{AppHandle, Emitter};
use tokio::sync::{Mutex, OnceCell, watch};
use tokio_util::sync::CancellationToken;
use tokn_session_daemon::{DaemonClient, DaemonEvents};
use tokn_session_sdk::Client;

#[derive(Default)]
pub struct LocalViewer {
  connection: OnceCell<Connection>,
  api_client: Mutex<Option<(DaemonClient, Client)>>,
  closed: CancellationToken,
}

struct Connection {
  client: watch::Receiver<Option<DaemonClient>>,
  events: tokio::task::JoinHandle<()>,
}

impl Drop for Connection {
  fn drop(&mut self) {
    self.events.abort();
  }
}

impl LocalViewer {
  /// The inventory can also see a daemon started from the CLI before this Viewer connected.
  async fn existing(&self) -> Result<Option<DaemonClient>, String> {
    if let Some(client) = self.connection.get().and_then(|state| state.client.borrow().clone()) {
      return Ok(Some(client));
    }
    tokn_session_daemon::discover().await
  }

  pub fn clients(&self) -> Result<watch::Receiver<Option<DaemonClient>>, String> {
    Ok(self.connection.get().ok_or("Local Viewer disconnected")?.client.clone())
  }

  pub async fn service(&self, app: &AppHandle) -> Result<DaemonClient, String> {
    tokio::select! {
      biased;
      _ = self.closed.cancelled() => Err("Local Viewer is closing".into()),
      result = self.connect(app) => result,
    }
  }

  /// Use the same daemon as the Viewer's event subscription, and check the
  /// SDK contract once for each instance.
  pub async fn api_client(&self, app: &AppHandle) -> Result<Client, String> {
    let daemon = self.service(app).await?;
    self.client_for(daemon).await
  }

  /// Inspect an already running daemon without starting it.
  pub async fn existing_api_client(&self) -> Result<Option<Client>, String> {
    match self.existing().await? {
      Some(daemon) => self.client_for(daemon).await.map(Some),
      None => Ok(None),
    }
  }

  async fn client_for(&self, daemon: DaemonClient) -> Result<Client, String> {
    let mut cached = self.api_client.lock().await;
    if let Some((_, client)) = cached.as_ref().filter(|(previous, _)| previous.same_instance(&daemon)) {
      return Ok(client.clone());
    }
    let client = Client::from_daemon(daemon.clone())
      .await
      .map_err(|error| error.to_string())?;
    *cached = Some((daemon, client.clone()));
    Ok(client)
  }

  async fn connect(&self, app: &AppHandle) -> Result<DaemonClient, String> {
    let connection = self
      .connection
      .get_or_try_init(|| async {
        let client = tokn_session_daemon::ensure().await?;
        let response = client.event_stream().await.map_err(|error| error.to_string())?;
        let (sender, client) = watch::channel(Some(client));
        let app = app.clone();
        let closed = self.closed.clone();
        let events = tokio::spawn(async move {
          tokio::select! {
            biased;
            _ = closed.cancelled() => {}
            _ = forward_events(app, sender, response) => {}
          }
        });
        Ok::<_, String>(Connection { client, events })
      })
      .await?;
    // The event reader refreshes discovery after a broken stream. A caller
    // can wait for its replacement before dispatch, so mutations are sent once.
    let mut client = connection.client.clone();
    if client.borrow().is_none() {
      // Foreground work can start a new daemon after an explicit stop.
      // Passive event reconnection alone never launches a background process.
      tokn_session_daemon::ensure().await?;
    }
    let connected = client.wait_for(|client| client.is_some());
    let current = tokio::time::timeout(Duration::from_secs(10), connected)
      .await
      .map_err(|_| "The local daemon is reconnecting")?
      .map_err(|_| "Local Viewer disconnected")?;
    current
      .as_ref()
      .cloned()
      .ok_or_else(|| "Local Viewer disconnected".into())
  }

  pub async fn shutdown(&self) {
    self.closed.cancel();
  }
}

async fn forward_events(app: AppHandle, client: watch::Sender<Option<DaemonClient>>, mut response: DaemonEvents) {
  loop {
    while let Ok(Some(record)) = response.next().await {
      if record.event == "ready" {
        continue;
      }
      if record.event == "reader-status" {
        crate::runtime_management::changed(&app);
      }
      let _ = app.emit(&record.event, record.payload);
    }

    client.send_replace(None);
    let mut delay = Duration::from_millis(200);
    loop {
      tokio::time::sleep(delay).await;
      if let Ok(Some(next)) = tokn_session_daemon::discover().await
        && let Ok(events) = next.event_stream().await
      {
        response = events;
        client.send_replace(Some(next));
        // A stream gap may cover the last delta to a now-idle session or list.
        crate::runtime_management::changed(&app);
        let _ = app.emit("transport-reconnected", json!({}));
        let _ = app.emit("registered-projects-changed", json!({}));
        let _ = app.emit("history-changed", json!({"session_key": null, "reset": true}));
        let _ = app.emit(
          "session-index-changed",
          json!({"attention_session_keys": [], "updated_session_keys": []}),
        );
        break;
      }
      delay = (delay * 2).min(Duration::from_secs(5));
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[tokio::test]
  async fn closing_an_unused_viewer_does_not_start_a_daemon() {
    let viewer = LocalViewer::default();
    viewer.shutdown().await;
    assert!(viewer.connection.get().is_none());
    assert!(viewer.closed.is_cancelled());
  }
}
