//! Desktop owns a subscription to the daemon. Dropping it only disconnects this Viewer.
use reqwest::Response;
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;
use tauri::{AppHandle, Emitter};
use tokio::sync::{OnceCell, watch};
use tokio_util::sync::CancellationToken;
use tokn_session_daemon::DaemonClient;

#[derive(Default)]
pub struct LocalViewer {
  connection: OnceCell<Connection>,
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
  pub async fn existing(&self) -> Result<Option<DaemonClient>, String> {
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

  async fn connect(&self, app: &AppHandle) -> Result<DaemonClient, String> {
    let connection = self
      .connection
      .get_or_try_init(|| async {
        let client = tokn_session_daemon::ensure().await?;
        let response = client.events().await?;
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

async fn forward_events(app: AppHandle, client: watch::Sender<Option<DaemonClient>>, mut response: Response) {
  loop {
    let mut records = EventRecords::default();
    while let Ok(Some(chunk)) = response.chunk().await {
      if records
        .receive(&chunk, |record| {
          if record.event == "ready" {
            return;
          }
          if record.event == "relay-status" {
            crate::runtime_management::changed(&app);
          }
          let _ = app.emit(&record.event, record.payload);
        })
        .is_err()
      {
        break;
      }
    }

    client.send_replace(None);
    let mut delay = Duration::from_millis(200);
    loop {
      tokio::time::sleep(delay).await;
      if let Ok(Some(next)) = tokn_session_daemon::discover().await
        && let Ok(events) = next.events().await
      {
        response = events;
        client.send_replace(Some(next));
        // A stream gap may cover the last delta to a now-idle session or list.
        crate::runtime_management::changed(&app);
        let _ = app.emit("transport-reconnected", json!({}));
        let _ = app.emit("registered-projects-changed", json!({}));
        let _ = app.emit("relay-changed", json!({"session_key": null, "reset": true}));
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

#[derive(Deserialize)]
struct EventRecord {
  event: String,
  payload: Value,
}

#[derive(Default)]
struct EventRecords {
  partial: Vec<u8>,
}

impl EventRecords {
  fn receive(&mut self, chunk: &[u8], mut emit: impl FnMut(EventRecord)) -> Result<(), ()> {
    for bytes in chunk.split_inclusive(|byte| *byte == b'\n') {
      if self.partial.len().saturating_add(bytes.len()) > tokn_viewer_core::service_protocol::MAX_RETAINED_WINDOW_BYTES
      {
        return Err(());
      }
      self.partial.extend_from_slice(bytes);
      if bytes.last() == Some(&b'\n') {
        let record = serde_json::from_slice(&self.partial).map_err(|_| ())?;
        self.partial.clear();
        emit(record);
      }
    }
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn event_frames_span_chunks_and_utf8_boundaries() {
    let mut stream = EventRecords::default();
    let mut events = Vec::new();
    let mut bytes = br#"{"event":"ready","payload":{}}"#.to_vec();
    bytes.extend_from_slice("\n{\"event\":\"change\",\"payload\":\"雪\"}\n".as_bytes());
    for chunk in bytes.chunks(2) {
      stream
        .receive(chunk, |record| events.push((record.event, record.payload)))
        .unwrap();
    }
    assert_eq!(
      events,
      vec![("ready".into(), json!({})), ("change".into(), json!("雪"))]
    );
    assert!(stream.receive(b"invalid\n", |_| {}).is_err());
  }

  #[tokio::test]
  async fn closing_an_unused_viewer_does_not_start_a_daemon() {
    let viewer = LocalViewer::default();
    viewer.shutdown().await;
    assert!(viewer.connection.get().is_none());
    assert!(viewer.closed.is_cancelled());
  }
}
