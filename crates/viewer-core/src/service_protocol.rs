//! Local, versioned snapshot/follow protocol. Each JSON frame is prefixed by
//! a big-endian u32 length. Snapshots commit atomically after their last frame.
use std::net::SocketAddr;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokn_session_core::{Provider, SessionHeader};

use crate::RelayRecord;

pub const PROTOCOL_VERSION: u32 = 3;
pub const DEFAULT_SERVICE_ENDPOINT: &str = "tcp://127.0.0.1:5557";
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
/// Bound record encoding before assembling a separately bounded wire frame.
pub const MAX_NORMALIZED_RECORD_BYTES: usize = MAX_FRAME_BYTES;
/// Catalog clients currently retain the entire decoded response.
pub const MAX_CATALOG_PAYLOAD_BYTES: usize = 128 * 1024 * 1024;
/// Clients retain the selected window, including live appends.
pub const MAX_RETAINED_WINDOW_BYTES: usize = 128 * 1024 * 1024;
/// Legacy readers that still materialize a complete source/selected range.
/// Streaming readers must bound records and work instead of source length.
pub const MAX_MATERIALIZED_SOURCE_BYTES: usize = 128 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CatalogEntry {
  pub key: String,
  pub provider: Provider,
  pub header: SessionHeader,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Request {
  pub version: u32,
  #[serde(flatten)]
  pub action: Action,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Action {
  Catalog,
  Follow {
    session_key: String,
  },
  FollowWindow {
    session_key: String,
    retain_from: Option<usize>,
    before_event: Option<usize>,
  },
  /// Viewer-only follower that rolls forward as new turns arrive.
  FollowLatest {
    session_key: String,
  },
  /// A one-shot read under the active follower's generation.
  ReadWindow {
    session_key: String,
    generation: String,
    seek: WindowSeek,
  },
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowSeek {
  Before(usize),
  At(usize),
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Frame {
  Hello {
    version: u32,
    native: bool,
    providers: Vec<Provider>,
  },
  Header {
    entry: CatalogEntry,
  },
  CatalogEnd {
    warnings: Vec<String>,
  },
  Page {
    anchor: usize,
    next: Option<usize>,
  },
  Begin {
    generation: String,
    revision: String,
    reset: bool,
    header: SessionHeader,
  },
  Window {
    /// Generation-scoped anchor; positive values need not imply older history.
    event_offset: usize,
    has_earlier: bool,
    model_baseline: Option<tokn_session_core::ModelObservation>,
  },
  Record {
    edit: tokn_session_engine::RecordEdit,
    record: Box<RelayRecord>,
  },
  /// The embedded Viewer already verified the page's common session identity.
  /// It can move compact records without individual Relay envelopes.
  #[serde(skip)]
  DisplayBatch {
    rows: Vec<(tokn_session_core::NormalizedRecord, usize)>,
  },
  /// Local readers can share immutable payloads across adjacent pages.
  /// This variant can neither enter nor leave a socket.
  #[serde(skip)]
  Retained {
    events: Box<tokn_session_engine::Events>,
  },
  Commit {
    generation: String,
    revision: String,
  },
  Heartbeat,
  Error {
    message: String,
  },
}

#[test]
fn sharing_a_retained_window_never_adds_a_socket_frame() {
  let frame = Frame::DisplayBatch { rows: Vec::new() };
  assert!(serde_json::to_vec(&frame).is_err());
  assert!(serde_json::from_str::<Frame>(r#"{"type":"display_batch","rows":[]}"#).is_err());
  let frame = Frame::Retained { events: Box::default() };
  assert!(serde_json::to_vec(&frame).is_err());
  assert!(serde_json::from_str::<Frame>(r#"{"type":"retained","events":[]}"#).is_err());
}

/// An unauthenticated local service must never accidentally expose sessions
/// on a LAN. Remote access and authentication are deliberately not inferred.
pub fn local_endpoint(endpoint: &str) -> Result<SocketAddr, String> {
  let address: SocketAddr = endpoint
    .strip_prefix("tcp://")
    .ok_or("Relay endpoint must use tcp:// with a numeric loopback address")?
    .parse()
    .map_err(|_| "Invalid Relay endpoint; use tcp://127.0.0.1:5557")?;
  if !address.ip().is_loopback() {
    return Err("Relay snapshot service only permits loopback addresses".into());
  }
  Ok(address)
}

pub async fn read_frame<T: serde::de::DeserializeOwned>(reader: &mut (impl AsyncRead + Unpin)) -> Result<T, String> {
  read_sized_frame(reader).await.map(|(frame, _)| frame)
}

pub(crate) async fn read_sized_frame<T: serde::de::DeserializeOwned>(
  reader: &mut (impl AsyncRead + Unpin),
) -> Result<(T, usize), String> {
  let length = reader.read_u32().await.map_err(|err| err.to_string())? as usize;
  if length == 0 || length > MAX_FRAME_BYTES {
    return Err("Relay frame exceeds the protocol size limit".into());
  }
  let mut bytes = vec![0; length];
  reader.read_exact(&mut bytes).await.map_err(|err| err.to_string())?;
  serde_json::from_slice(&bytes)
    .map(|frame| (frame, length))
    .map_err(|err| format!("Invalid Relay frame: {err}"))
}

pub async fn write_frame(writer: &mut (impl AsyncWrite + Unpin), value: &impl Serialize) -> Result<(), String> {
  let bytes = serde_json::to_vec(value).map_err(|err| err.to_string())?;
  if bytes.len() > MAX_FRAME_BYTES {
    return Err("Relay record exceeds the protocol size limit".into());
  }
  writer
    .write_u32(bytes.len() as u32)
    .await
    .map_err(|err| err.to_string())?;
  writer.write_all(&bytes).await.map_err(|err| err.to_string())?;
  writer.flush().await.map_err(|err| err.to_string())
}
