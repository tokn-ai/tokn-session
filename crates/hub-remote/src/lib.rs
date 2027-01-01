//! Direct native app connections: the app owns keys and decrypts host content.
mod direct;
mod directory;
pub use direct::{TransportKind, TransportState};
mod exchange;
mod pinned_relay;
pub use exchange::Exchange;
pub use pinned_relay::PinnedRelay;
pub mod persistence;
mod private;
pub use tokn_hub_client_core::private::Access as PrivateAccess;
mod session;
pub mod store;
mod stream;
pub use store::{ClientStore, SavedHost};

use serde::Serialize;
use serde_json::{Value, json};
use std::{collections::HashMap, path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::{Mutex, Semaphore};
use tokio_util::sync::CancellationToken;
pub use tokn_hub_client_core::presence::{MachinePresence, PresenceResult};
use tokn_hub_client_core::{protocol, secure::NoiseIdentity};
use url::Url;
use uuid::Uuid;

/// Callback receives event name and an envelope scoped to one connection.
pub type EventSink = Arc<dyn Fn(&str, Value) + Send + Sync>;

#[derive(Serialize)]
pub struct ClientStatus {
  pub hub_url: String,
  pub device_public_key: String,
  pub hosts: Vec<SavedHost>,
  pub selected_host_id: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct ConnectionInfo {
  pub connection_id: String,
  pub endpoint: String,
  pub host_id: String,
  pub host_public_key: String,
  pub transport: TransportState,
}

struct Connection {
  info: ConnectionInfo,
  endpoint: Url,
  identity: Arc<NoiseIdentity>,
  cancellation: CancellationToken,
  requests: Arc<Semaphore>,
  listening: std::sync::atomic::AtomicBool,
  sink: EventSink,
  direct: direct::DirectRoute,
}

#[derive(Clone)]
pub struct RemoteManager {
  state_dir: PathBuf,
  connections: Arc<Mutex<HashMap<String, Arc<Connection>>>>,
}

impl RemoteManager {
  pub fn new(state_dir: PathBuf) -> Self {
    Self {
      state_dir,
      connections: Arc::new(Mutex::new(HashMap::new())),
    }
  }

  async fn stored(&self, hub_url: &str) -> Result<(Url, ClientStore, Arc<NoiseIdentity>), String> {
    let hub = canonical_hub(hub_url)?;
    let state_dir = self.state_dir.clone();
    let hub_copy = hub.clone();
    let (store, identity) = tokio::task::spawn_blocking(move || {
      let store = ClientStore::load_or_create(&state_dir, &hub_copy)?;
      // The store initializes fresh bundles under its ownership lock. Loading
      // afterward must never regenerate an identity that disappeared meanwhile.
      let identity = Arc::new(NoiseIdentity::load(&store.identity_file())?);
      Ok::<_, String>((store, identity))
    })
    .await
    .map_err(|error| format!("Load remembered device: {error}"))??;
    Ok((hub, store, identity))
  }

  pub async fn status(&self, hub_url: &str) -> Result<ClientStatus, String> {
    let (hub, store, identity) = self.stored(hub_url).await?;
    tokio::task::spawn_blocking(move || {
      Ok(ClientStatus {
        hub_url: hub.origin().ascii_serialization(),
        device_public_key: identity.public_key(),
        hosts: store.hosts()?,
        selected_host_id: store.selected_host()?,
      })
    })
    .await
    .map_err(|error| error.to_string())?
  }

  /// Advisory routing availability; this neither opens a host nor changes trust.
  pub async fn presence(&self, hub_url: &str, host_ids: &[String]) -> Result<PresenceResult, String> {
    directory::presence(hub_url, host_ids).await
  }

  pub async fn open(
    &self,
    hub_url: &str,
    host_id: &str,
    host_public_key: Option<&str>,
    sink: EventSink,
  ) -> Result<ConnectionInfo, String> {
    validate_host(host_id)?;
    // A retained pin detects key substitution. Only the current roster entitles
    // this device to open the machine, even if the pin is still on disk.
    let access = self.private_access(hub_url, None, None, false).await?;
    let host = access
      .roster
      .into_iter()
      .flat_map(|roster| roster.machines)
      .find(|machine| machine.host_id == host_id)
      .ok_or("This machine is not available to this device")?;
    let (hub, store, identity) = self.stored(hub_url).await?;
    if host_public_key.is_some_and(|key| key != host.host_public_key) {
      return Err("Machine key does not match its remembered identity".into());
    }
    let info = ConnectionInfo {
      connection_id: Uuid::new_v4().to_string(),
      endpoint: format!("{}/machines/{}", hub.origin().ascii_serialization(), host_id),
      host_id: host.host_id.clone(),
      host_public_key: host.host_public_key.clone(),
      transport: TransportState::default(),
    };
    let connection = Connection {
      endpoint: secure_endpoint(&hub, host_id)?,
      info: info.clone(),
      identity,
      cancellation: CancellationToken::new(),
      requests: Arc::new(Semaphore::new(protocol::MAX_REQUESTS)),
      listening: std::sync::atomic::AtomicBool::new(false),
      sink,
      direct: direct::DirectRoute::default(),
    };
    let health = connection.request("health", json!({})).await?;
    if health.get("version").and_then(Value::as_u64) != Some(protocol::VIEWER_API_VERSION) {
      return Err("Machine uses an unsupported viewer API version. Update the machine's viewer.".into());
    }
    let connection = Arc::new(connection);
    store.select_host(host_id)?;
    let mut connections = self.connections.lock().await;
    if connections.len() >= 16 {
      return Err("Too many open machine connections".into());
    }
    connections.insert(info.connection_id.clone(), connection.clone());
    drop(connections);
    connection.runtime_changed();
    tokio::spawn(direct::upgrade(connection));
    Ok(info)
  }

  async fn connection(&self, connection_id: &str) -> Result<Arc<Connection>, String> {
    self
      .connections
      .lock()
      .await
      .get(connection_id)
      .cloned()
      .ok_or("Machine connection is closed".into())
  }

  /// Active registrations only; this does not load identities, probe hosts, or
  /// infer stream health from the selected physical carrier.
  pub async fn list_connections(&self) -> Vec<ConnectionInfo> {
    let connections = self.connections.lock().await;
    let mut result: Vec<_> = connections
      .values()
      .map(|connection| ConnectionInfo {
        transport: connection.direct.changes.borrow().clone(),
        ..connection.info.clone()
      })
      .collect();
    result.sort_by(|a, b| a.connection_id.cmp(&b.connection_id));
    result
  }

  pub async fn request(&self, connection_id: &str, command: &str, payload: Value) -> Result<Value, String> {
    self.connection(connection_id).await?.request(command, payload).await
  }

  pub async fn listen(&self, connection_id: &str) -> Result<(), String> {
    let connection = self.connection(connection_id).await?;
    connection.transport_event(connection.direct.changes.borrow().clone());
    if connection.listening.swap(true, std::sync::atomic::Ordering::AcqRel) {
      return Ok(());
    }
    let (ready, result) = tokio::sync::oneshot::channel();
    tokio::spawn(stream::pump(connection, ready));
    result.await.map_err(|_| "Live connection stopped")?
  }

  pub async fn close(&self, connection_id: &str) {
    let connection = { self.connections.lock().await.remove(connection_id) };
    if let Some(connection) = connection {
      connection.cancellation.cancel();
      connection.direct.close().await;
      connection.runtime_changed();
    }
  }

  pub async fn close_all(&self) {
    let connections: Vec<_> = self
      .connections
      .lock()
      .await
      .drain()
      .map(|(_, connection)| connection)
      .collect();
    for connection in connections {
      connection.cancellation.cancel();
      connection.direct.close().await;
      connection.runtime_changed();
    }
  }
}

impl Connection {
  fn runtime_changed(&self) {
    (self.sink)("hub-client-runtime-changed", json!({}));
  }

  fn transport_event(&self, transport: TransportState) {
    (self.sink)(
      "hub-client-transport",
      json!({"connection_id":self.info.connection_id,"transport":transport}),
    );
  }

  async fn exchange(&self, method: &str, path: &str, body: &[u8]) -> Result<Exchange, String> {
    let session = self.direct.session(self).await?;
    Exchange::open(&session, method, path, body).await
  }

  fn state(&self, state: &str) {
    (self.sink)(
      "hub-client-state",
      json!({"connection_id":self.info.connection_id,"state":state}),
    );
  }
  fn event(&self, event: &str, payload: Value) {
    (self.sink)(
      "hub-client-event",
      json!({"connection_id":self.info.connection_id,"event":event,"payload":payload}),
    );
  }

  async fn request(&self, command: &str, payload: Value) -> Result<Value, String> {
    if command == "events" {
      return Err("Use the live event listener for event streams".into());
    }
    if command.is_empty() || command.len() > 64 || !command.bytes().all(|ch| ch.is_ascii_lowercase() || ch == b'_') {
      return Err("Invalid viewer command".into());
    }
    let method = if command == "health" { "GET" } else { "POST" };
    let path = format!("/api/v1/{command}");
    if !protocol::allowed_route(method, &path, true) && !protocol::runtime_management_route(method, &path) {
      return Err("Viewer route is unavailable".into());
    }
    let body = if method == "GET" {
      Vec::new()
    } else {
      serde_json::to_vec(&payload).map_err(|error| error.to_string())?
    };
    if body.len() > protocol::MAX_BODY {
      return Err("Viewer request exceeds size limit".into());
    }
    let _permit = self
      .requests
      .clone()
      .try_acquire_owned()
      .map_err(|_| "Too many concurrent viewer requests")?;
    let response = tokio::select! {
      _ = self.cancellation.cancelled() => return Err("Machine disconnected".into()),
      response = tokio::time::timeout(Duration::from_secs(120), async {
        let exchange = self.exchange(method, &path, &body).await?;
        exchange.json().await
      }) => response.map_err(|_| "Machine request timed out; delivery may be uncertain and requests are not retried")?,
    }?;
    Ok(response)
  }
}

#[cfg(test)]
mod inventory_tests {
  use super::*;

  fn connection(id: &str) -> Arc<Connection> {
    let identity = Arc::new(NoiseIdentity::generate().unwrap());
    Arc::new(Connection {
      info: ConnectionInfo {
        connection_id: id.into(),
        endpoint: "https://hub.example/machines/example".into(),
        host_id: "example".into(),
        host_public_key: identity.public_key(),
        transport: TransportState::default(),
      },
      endpoint: Url::parse("wss://hub.example/hub/v1/secure/example").unwrap(),
      identity,
      cancellation: CancellationToken::new(),
      requests: Arc::new(Semaphore::new(1)),
      listening: std::sync::atomic::AtomicBool::new(false),
      sink: Arc::new(|_, _| {}),
      direct: direct::DirectRoute::default(),
    })
  }

  #[tokio::test]
  async fn inventory_is_memory_only_and_uses_current_transport_not_open_snapshot() {
    let directory = tempfile::tempdir().unwrap();
    let missing = directory.path().join("never-created");
    let manager = RemoteManager::new(missing.clone());
    assert!(manager.list_connections().await.is_empty());
    assert!(!missing.exists());
    let connection = connection("known-connection");
    connection.direct.changes.send_replace(TransportState {
      kind: TransportKind::Direct,
      reason: None,
    });
    manager
      .connections
      .lock()
      .await
      .insert(connection.info.connection_id.clone(), connection.clone());
    let inventory = manager.list_connections().await;
    assert_eq!(inventory.len(), 1);
    assert_eq!(inventory[0].connection_id, "known-connection");
    assert_eq!(inventory[0].transport.kind, TransportKind::Direct);
    assert_eq!(connection.info.transport.kind, TransportKind::Relay);
    manager.close("known-connection").await;
    assert!(manager.list_connections().await.is_empty());
    assert!(connection.cancellation.is_cancelled());
    assert!(!missing.exists());
  }
}

pub fn canonical_hub(value: &str) -> Result<Url, String> {
  let url = Url::parse(value.trim()).map_err(|_| "Enter a valid Hub URL")?;
  if url.path() != "/"
    || !url.username().is_empty()
    || url.password().is_some()
    || url.query().is_some()
    || url.fragment().is_some()
  {
    return Err("Hub URL must be an origin without credentials, path, query or fragment".into());
  }
  let local = match url.host() {
    Some(url::Host::Domain("localhost")) => true,
    Some(url::Host::Ipv4(address)) => address.is_loopback(),
    Some(url::Host::Ipv6(address)) => address.is_loopback(),
    _ => false,
  };
  if url.scheme() != "https" && !(url.scheme() == "http" && local) {
    return Err("Hub requires HTTPS; HTTP is available only on loopback".into());
  }
  Ok(url)
}

fn secure_endpoint(hub: &Url, host_id: &str) -> Result<Url, String> {
  let mut endpoint = hub.clone();
  endpoint
    .set_scheme(if hub.scheme() == "https" { "wss" } else { "ws" })
    .map_err(|_| "Invalid Hub scheme")?;
  endpoint.set_path(&format!("/hub/v1/secure/{host_id}"));
  Ok(endpoint)
}

fn validate_host(value: &str) -> Result<(), String> {
  if !protocol::valid_host_uuid(value) {
    return Err("Enter a canonical machine UUID".into());
  }
  Ok(())
}
