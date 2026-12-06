use crate::DaemonError;
use axum::body::Bytes;
use reqwest::Response;
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Deserialize)]
pub struct DaemonEvent {
  pub event: String,
  pub payload: Value,
}

/// A bounded reader for the private daemon's newline-delimited event stream.
pub struct DaemonEvents {
  response: Response,
  records: EventRecords,
}

impl DaemonEvents {
  pub(crate) fn new(response: Response) -> Self {
    Self {
      response,
      records: EventRecords::default(),
    }
  }

  pub async fn next(&mut self) -> Result<Option<DaemonEvent>, DaemonError> {
    loop {
      if let Some(event) = self.records.next()? {
        return Ok(Some(event));
      }
      let Some(chunk) = self
        .response
        .chunk()
        .await
        .map_err(|_| stream_error("Lost the daemon event stream"))?
      else {
        return if self.records.partial.is_empty() {
          Ok(None)
        } else {
          Err(stream_error("Daemon event stream ended mid-record"))
        };
      };
      self.records.chunk = chunk;
    }
  }
}

#[derive(Default)]
struct EventRecords {
  chunk: Bytes,
  partial: Vec<u8>,
}

impl EventRecords {
  fn next(&mut self) -> Result<Option<DaemonEvent>, DaemonError> {
    if self.chunk.is_empty() {
      return Ok(None);
    }
    let end = self.chunk.iter().position(|byte| *byte == b'\n');
    let bytes = self.chunk.split_to(end.map_or(self.chunk.len(), |offset| offset + 1));
    if self.partial.len().saturating_add(bytes.len()) > tokn_viewer_core::service_protocol::MAX_RETAINED_WINDOW_BYTES {
      return Err(stream_error("Daemon event exceeds the size limit"));
    }
    self.partial.extend_from_slice(&bytes);
    if end.is_none() {
      return Ok(None);
    }
    let event =
      serde_json::from_slice(&self.partial).map_err(|_| stream_error("Invalid JSON in daemon event stream"))?;
    self.partial.clear();
    Ok(Some(event))
  }
}

fn stream_error(message: &str) -> DaemonError {
  DaemonError::Unavailable(message.into())
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  #[test]
  fn reads_frames_across_chunk_and_utf8_boundaries() {
    let mut records = EventRecords::default();
    let mut events = Vec::new();
    let bytes = "{\"event\":\"ready\",\"payload\":{}}\n{\"event\":\"change\",\"payload\":\"雪\"}\n";
    for chunk in bytes.as_bytes().chunks(2) {
      records.chunk = Bytes::copy_from_slice(chunk);
      while let Some(event) = records.next().unwrap() {
        events.push((event.event, event.payload));
      }
    }
    assert_eq!(
      events,
      vec![("ready".into(), json!({})), ("change".into(), json!("雪"))]
    );
    records.chunk = Bytes::from_static(b"invalid\n");
    assert!(records.next().is_err());
  }
}
