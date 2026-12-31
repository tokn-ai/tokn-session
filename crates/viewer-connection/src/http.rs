use crate::ViewerEvent;
#[cfg(unix)]
use reqwest::{
  Client,
  header::{AUTHORIZATION, HeaderMap, HeaderValue},
};
use reqwest::{Response, StatusCode, header::ACCEPT};
use serde_json::{Value, json};
#[cfg(unix)]
use std::path::Path;
use std::{fmt, time::Duration};
use tokn_session_storage::viewer_host::{VIEWER_PROTOCOL_VERSION, ViewerHostHealth};

const API: &str = "/api/v1";
const RESPONSE_LIMIT: usize = 64 * 1024 * 1024;
const EVENT_LIMIT: usize = 2 * 1024 * 1024;
const EVENT_NAME_LIMIT: usize = 96;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const HEALTH_TIMEOUT: Duration = Duration::from_secs(8);
const STREAM_OPEN_TIMEOUT: Duration = Duration::from_secs(15);
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(45);

/// HTTP/SSE stays the same regardless of how the socket reaches the host.
pub(super) enum HttpViewer {
  #[cfg(unix)]
  Unix(Client),
  #[cfg(any(windows, test))]
  Wsl { port: u16, token: String },
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum VerifyError {
  Unavailable(String),
  Incompatible { remote: u32 },
}

impl fmt::Display for VerifyError {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::Unavailable(message) => formatter.write_str(message),
      Self::Incompatible { remote } => write!(
        formatter,
        "The running remote Tokn supervisor uses viewer protocol {remote}. This client requires protocol {VIEWER_PROTOCOL_VERSION}. Use a compatible client or finish active agent work before changing the remote service version."
      ),
    }
  }
}

impl HttpViewer {
  #[cfg(unix)]
  pub(super) fn unix(socket: &Path, token: &str) -> Result<Self, String> {
    let mut auth =
      HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| "Invalid viewer authorization returned by Tokn")?;
    auth.set_sensitive(true);
    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, auth);
    Client::builder()
      .unix_socket(socket)
      .no_proxy()
      .http1_only()
      .redirect(reqwest::redirect::Policy::none())
      .retry(reqwest::retry::never())
      .default_headers(headers)
      .build()
      .map(Self::Unix)
      .map_err(|_| "Could not initialize the native viewer HTTP client".into())
  }

  /// Both transports serve the same scoped API. The SSH forward is a
  /// private socket. Each WSL TCP connection must prove its identity.
  async fn send(&self, route: &str, payload: Option<&Value>) -> Result<Response, String> {
    let path = format!("{API}/{route}");
    match self {
      #[cfg(unix)]
      Self::Unix(client) => {
        let url = format!("http://127.0.0.1{path}");
        let mut request = match payload {
          Some(value) => client.post(url).json(value),
          None => client.get(url),
        };
        if route == "events" {
          request = request.header(ACCEPT, "text/event-stream");
        }
        request.send().await.map_err(|_| uncertain_command())
      }
      #[cfg(any(windows, test))]
      Self::Wsl { port, token } => {
        let mut request = match payload {
          Some(_) => http::Request::post(path).header(http::header::CONTENT_TYPE, "application/json"),
          None => http::Request::get(path),
        };
        if route == "events" {
          request = request.header(ACCEPT, "text/event-stream");
        }
        let body = payload
          .map(serde_json::to_vec)
          .transpose()
          .map_err(|_| "Invalid viewer request")?
          .unwrap_or_default();
        let request = request.body(body).map_err(|_| "Invalid viewer request")?;
        let connection = tokn_session_loopback::VerifiedConnection::connect(*port, token).await?;
        connection.send(request).await.map_err(|_| uncertain_command())
      }
    }
  }

  pub(super) async fn verify(&self, expected_instance: &str) -> Result<(), VerifyError> {
    let check = async {
      let response = self.send("health", None).await.map_err(|_| {
        VerifyError::Unavailable(match self {
          #[cfg(unix)]
          Self::Unix(_) => "Could not reach the remote Tokn service through SSH".into(),
          #[cfg(any(windows, test))]
          Self::Wsl { .. } => {
            "Could not verify Tokn in WSL. Check localhost forwarding and use a matching Tokn host.".into()
          }
        })
      })?;
      let status = response.status();
      if !status.is_success() {
        let message = match status {
          StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            "The remote Tokn service rejected the connection's authorization".into()
          }
          _ => format!("The remote Tokn readiness check returned HTTP {}", status.as_u16()),
        };
        return Err(VerifyError::Unavailable(message));
      }
      let health = read_response(response, 4096).await.map_err(VerifyError::Unavailable)?;
      verify_health(health, expected_instance)
    };
    tokio::time::timeout(HEALTH_TIMEOUT, check)
      .await
      .map_err(|_| VerifyError::Unavailable("The remote Tokn service did not answer its readiness check".into()))?
  }

  pub(super) async fn request(&self, command: &str, payload: Value) -> Result<Value, String> {
    if command.is_empty()
      || command.len() > 96
      || matches!(command, "health" | "events" | "shared")
      || !command
        .bytes()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
    {
      return Err("Unsupported viewer command".into());
    }
    tokio::time::timeout(REQUEST_TIMEOUT, async {
      let response = self.send(command, Some(&payload)).await?;
      read_response(response, RESPONSE_LIMIT).await
    })
    .await
    .map_err(|_| uncertain_command())?
  }

  pub(super) async fn subscribe(
    &self,
    subscription_prefix: &str,
    mut handler: impl FnMut(ViewerEvent) -> Result<(), String>,
  ) -> Result<(), String> {
    if subscription_prefix.is_empty()
      || subscription_prefix.len() > 64
      || !subscription_prefix
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
      return Err("Invalid viewer subscription prefix".into());
    }
    let payload = json!({ "subscription_prefix": subscription_prefix });
    let open = self.send("events", Some(&payload));
    let mut response = tokio::time::timeout(STREAM_OPEN_TIMEOUT, open)
      .await
      .map_err(|_| "Timed out opening the remote viewer event stream")?
      .map_err(|_| "Could not open the remote viewer event stream")?;
    if !response.status().is_success() {
      return tokio::time::timeout(STREAM_OPEN_TIMEOUT, read_response(response, 4096))
        .await
        .map_err(|_| "Timed out reading the remote viewer event stream error")?
        .map(|_| ());
    }
    if !response
      .headers()
      .get(reqwest::header::CONTENT_TYPE)
      .and_then(|header| header.to_str().ok())
      .is_some_and(|header| header.split(';').next() == Some("text/event-stream"))
    {
      return Err("The remote Tokn service did not return an event stream".into());
    }
    let first_deadline = tokio::time::Instant::now() + STREAM_OPEN_TIMEOUT;
    let mut ready = false;
    let mut decoder = SseDecoder::default();
    loop {
      let deadline = if ready {
        tokio::time::Instant::now() + STREAM_IDLE_TIMEOUT
      } else {
        first_deadline
      };
      let bytes = tokio::time::timeout_at(deadline, response.chunk())
        .await
        .map_err(|_| "The remote viewer event stream timed out")?
        .map_err(|_| "The remote viewer event stream was interrupted")?
        .ok_or("The remote viewer event stream closed")?;
      decoder.push(&bytes, &mut |event| {
        if !ready {
          if event.event != "ready" {
            return Err("The remote viewer event stream did not send its readiness event".into());
          }
          ready = true;
        }
        handler(event)
      })?;
    }
  }
}

fn verify_health(health: Value, expected_instance: &str) -> Result<(), VerifyError> {
  let health = serde_json::from_value::<ViewerHostHealth>(health)
    .map_err(|_| VerifyError::Unavailable("The remote Tokn service returned invalid readiness information".into()))?;
  if health.instance_id != expected_instance {
    return Err(VerifyError::Unavailable(
      "The remote Tokn supervisor changed while opening the connection. Reconnect to try again.".into(),
    ));
  }
  match health.version {
    0 => Err(VerifyError::Unavailable(
      "The remote Tokn service returned an invalid viewer protocol version".into(),
    )),
    VIEWER_PROTOCOL_VERSION => Ok(()),
    remote => Err(VerifyError::Incompatible { remote }),
  }
}

fn uncertain_command() -> String {
  "The viewer command lost its connection. Check the remote state before retrying a change.".into()
}

async fn read_response(mut response: Response, limit: usize) -> Result<Value, String> {
  let status = response.status();
  if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
    return Err("The remote Tokn service rejected the connection's authorization".into());
  }
  let limit = if status.is_success() { limit } else { limit.min(4096) };
  if response.content_length().is_some_and(|size| size > limit as u64) {
    return Err("The remote viewer response exceeds its size limit".into());
  }
  let mut body = Vec::new();
  while let Some(chunk) = response.chunk().await.map_err(|_| uncertain_command())? {
    if chunk.len() > limit - body.len() {
      return Err("The remote viewer response exceeds its size limit".into());
    }
    body.extend_from_slice(&chunk);
  }
  let value = serde_json::from_slice::<Value>(&body);
  if status.is_success() {
    value.map_err(|_| "The remote Tokn service returned an invalid response".into())
  } else {
    Err(
      value
        .ok()
        .and_then(|value| value.get("error").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| format!("The remote Tokn service returned HTTP {}", status.as_u16())),
    )
  }
}

#[derive(Default)]
struct SseDecoder {
  line: Vec<u8>,
  event: Option<String>,
  data: Vec<u8>,
  frame_len: usize,
}

impl SseDecoder {
  fn limit(&self) -> usize {
    match self.event.as_deref() {
      Some("session-updated" | "session-list-updated") => RESPONSE_LIMIT,
      _ => EVENT_LIMIT,
    }
  }

  fn push(&mut self, chunk: &[u8], handler: &mut impl FnMut(ViewerEvent) -> Result<(), String>) -> Result<(), String> {
    // Work with bytes until the entire line arrives, since a UTF-8 character
    // and the CRLF itself can each straddle network chunks.
    for piece in chunk.split_inclusive(|byte| *byte == b'\n') {
      if piece.len() > self.limit().saturating_sub(self.frame_len) {
        return Err("The remote viewer event exceeds its size limit".into());
      }
      self.frame_len += piece.len();
      self.line.extend_from_slice(piece);
      if piece.last() == Some(&b'\n') {
        self.finish_line(handler)?;
        self.line.clear();
      }
    }
    Ok(())
  }

  fn finish_line(&mut self, handler: &mut impl FnMut(ViewerEvent) -> Result<(), String>) -> Result<(), String> {
    let line = &self.line[..self.line.len() - 1];
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    if line.is_empty() {
      if !self.data.is_empty() {
        let payload = serde_json::from_slice(&self.data[..self.data.len() - 1])
          .map_err(|_| "The remote viewer event contained invalid JSON")?;
        handler(ViewerEvent {
          event: self.event.take().unwrap_or_else(|| "message".to_owned()),
          payload,
        })?;
      }
      self.event = None;
      self.data.clear();
      self.frame_len = 0;
    } else if let Some(event) = line.strip_prefix(b"event:") {
      let event = event.strip_prefix(b" ").unwrap_or(event);
      if event.is_empty()
        || event.len() > EVENT_NAME_LIMIT
        || !event
          .iter()
          .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
      {
        return Err("The remote viewer returned an invalid event name".into());
      }
      self.event = Some(String::from_utf8(event.to_vec()).expect("event was checked as ASCII"));
    } else if let Some(data) = line.strip_prefix(b"data:") {
      self.data.extend_from_slice(data.strip_prefix(b" ").unwrap_or(data));
      self.data.push(b'\n');
    }
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn checks_protocol_only_for_the_registered_supervisor() {
    let health = |version, instance_id| json!({"version": version, "instance_id": instance_id});
    let other_version = VIEWER_PROTOCOL_VERSION + 1;
    assert_eq!(
      verify_health(health(VIEWER_PROTOCOL_VERSION, "current"), "current"),
      Ok(())
    );
    assert_eq!(
      verify_health(health(other_version, "current"), "current"),
      Err(VerifyError::Incompatible { remote: other_version })
    );
    for stale in [
      health(other_version, "previous"),
      health(0, "current"),
      json!({"version": other_version}),
    ] {
      assert!(matches!(
        verify_health(stale, "current"),
        Err(VerifyError::Unavailable(_))
      ));
    }
  }

  #[test]
  fn sse_frames_survive_crlf_multiline_and_split_unicode() {
    let mut decoder = SseDecoder::default();
    let mut events = Vec::new();
    let stream = ": keepalive\r\n\r\nevent: ready\r\ndata: {}\r\n\r\n\
      event: session-updated\ndata: {\ndata: \"text\": \"世界\"\ndata: }\n\n";
    for bytes in stream.as_bytes().chunks(1) {
      decoder
        .push(bytes, &mut |event| {
          events.push(event);
          Ok(())
        })
        .unwrap();
    }
    assert_eq!(
      events,
      [
        ViewerEvent {
          event: "ready".into(),
          payload: json!({})
        },
        ViewerEvent {
          event: "session-updated".into(),
          payload: json!({ "text": "世界" })
        },
      ]
    );
  }

  #[test]
  fn sse_bounds_unterminated_data_and_rejects_malformed_json() {
    let mut decoder = SseDecoder::default();
    let mut handler = |_| panic!("malformed or incomplete events must not be delivered");
    decoder.push(b"data: ", &mut handler).unwrap();
    assert!(decoder.push(&vec![b'x'; EVENT_LIMIT], &mut handler).is_err());
    assert!(
      SseDecoder::default()
        .push(b"event: ready\ndata: [\n\n", &mut handler)
        .is_err()
    );
  }
}
