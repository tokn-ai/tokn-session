//! Bounded owned JSON-RPC stdio transport for ACP adapters.
//! Provider launch policy, envelopes and native errors remain in each adapter.
use crate::{AdapterFuture, InteractionError};
use serde_json::{Value, json};
use std::{
  collections::HashMap,
  process::Stdio,
  sync::{
    Mutex, Weak,
    atomic::{AtomicU64, Ordering},
  },
  time::Duration,
};
use tokio::{
  io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader},
  process::{Child, ChildStdin, ChildStdout, Command},
  sync::{Mutex as AsyncMutex, oneshot, watch},
  task::JoinHandle,
};

const FRAME_LIMIT: usize = 16 * 1024 * 1024;
const OUTBOUND_LIMIT: usize = 36 * 1024 * 1024;
const IN_FLIGHT_LIMIT: usize = 32;
const WRITE_TIMEOUT: Duration = Duration::from_secs(3);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const EOF_TIMEOUT: Duration = Duration::from_secs(3);

/// Adapter-owned envelope dispatch and disconnect projection.
pub trait FrameHandler: Send + Sync + 'static {
  fn handle_frame(&self, frame: Value) -> AdapterFuture<'_, Result<(), InteractionError>>;
  fn disconnected(&self, reason: &str);
}

type Pending = Mutex<HashMap<u64, oneshot::Sender<Value>>>;

pub struct AcpStdio {
  error_mapper: fn(&Value, bool) -> InteractionError,
  child: AsyncMutex<Child>,
  writer: AsyncMutex<Option<ChildStdin>>,
  pending: Pending,
  terminal: watch::Sender<bool>,
  counter: AtomicU64,
  reader: Mutex<Option<JoinHandle<()>>>,
}

struct Registration<'a>(&'a Pending, u64);

impl Drop for Registration<'_> {
  fn drop(&mut self) {
    self.0.lock().unwrap().remove(&self.1);
  }
}

impl Drop for AcpStdio {
  fn drop(&mut self) {
    if let Some(task) = self.reader.get_mut().unwrap().take() {
      task.abort();
    }
  }
}

impl AcpStdio {
  /// Spawn a provider-prepared command. The transport always owns private stdio.
  pub fn launch(
    mut command: Command,
    error_mapper: fn(&Value, bool) -> InteractionError,
  ) -> Result<(Self, ChildStdout), InteractionError> {
    let mut child = command
      .stdin(Stdio::piped())
      .stdout(Stdio::piped())
      // Native diagnostics can include credentials, paths and user input.
      .stderr(Stdio::null())
      .kill_on_drop(true)
      .spawn()
      .map_err(|_| InteractionError::unavailable("Could not launch the configured ACP executable"))?;
    let stdin = child.stdin.take().expect("configured ACP stdin");
    let stdout = child.stdout.take().expect("configured ACP stdout");
    let (terminal, _) = watch::channel(false);
    Ok((
      Self {
        error_mapper,
        child: AsyncMutex::new(child),
        writer: AsyncMutex::new(Some(stdin)),
        pending: Mutex::new(HashMap::new()),
        terminal,
        counter: AtomicU64::new(1),
        reader: Mutex::new(None),
      },
      stdout,
    ))
  }

  pub fn start_reader<H: FrameHandler>(&self, stdout: ChildStdout, inner: Weak<H>) {
    let mut terminal = self.terminal.subscribe();
    *self.reader.lock().unwrap() = Some(tokio::spawn(async move {
      let mut reader = FrameReader(BufReader::new(stdout));
      loop {
        let frame = tokio::select! {
          frame = reader.read() => frame,
          _ = terminal.changed() => {
            if let Some(inner) = inner.upgrade() {
              inner.disconnected("Agent closed the ACP connection");
            }
            // Keep stdout open during EOF shutdown so native cleanup can finish.
            let _ = tokio::io::copy(&mut reader.0, &mut tokio::io::sink()).await;
            break;
          }
        };
        let Some(inner) = inner.upgrade() else { break };
        match frame {
          Ok(Some(frame)) => {
            if let Err(error) = inner.handle_frame(frame).await {
              inner.disconnected(&error.message);
              break;
            }
          }
          Ok(None) => {
            inner.disconnected("Agent closed the ACP connection");
            break;
          }
          Err(()) => {
            inner.disconnected("Agent returned an invalid or oversized ACP frame");
            break;
          }
        }
      }
    }));
  }

  pub fn is_live(&self) -> bool {
    !*self.terminal.borrow()
  }

  pub fn terminate(&self) {
    self.terminal.send_replace(true);
    self.pending.lock().unwrap().clear();
  }

  pub fn accept_reply(&self, id: &Value, frame: Value) {
    if let Some(reply) = id.as_u64().and_then(|id| self.pending.lock().unwrap().remove(&id)) {
      let _ = reply.send(frame);
    }
  }

  pub async fn call(&self, method: &str, params: Value, mutation: bool) -> Result<Value, InteractionError> {
    self.call_with_timeout(method, params, mutation, REQUEST_TIMEOUT).await
  }

  pub async fn call_with_timeout(
    &self,
    method: &str,
    params: Value,
    mutation: bool,
    deadline: Duration,
  ) -> Result<Value, InteractionError> {
    self.call_with_dispatch(method, params, mutation, deadline, None).await
  }

  pub async fn call_with_dispatch(
    &self,
    method: &str,
    params: Value,
    mutation: bool,
    deadline: Duration,
    dispatch: Option<tokio::sync::OwnedMutexGuard<()>>,
  ) -> Result<Value, InteractionError> {
    let mut terminal = self.terminal.subscribe();
    if *terminal.borrow_and_update() {
      return Err(InteractionError::unavailable("ACP is disconnected"));
    }
    let id = self.counter.fetch_add(1, Ordering::Relaxed);
    let (sender, receiver) = oneshot::channel();
    {
      let mut pending = self.pending.lock().unwrap();
      if pending.len() >= IN_FLIGHT_LIMIT {
        return Err(InteractionError::unavailable("ACP has too many pending requests"));
      }
      pending.insert(id, sender);
    }
    let _registration = Registration(&self.pending, id);
    self
      .send(
        json!({"jsonrpc":"2.0","id": id, "method": method, "params": params}),
        mutation,
      )
      .await?;
    drop(dispatch); // Permit Stop only after the complete prompt frame was written.
    let lost = || {
      if mutation {
        InteractionError::uncertain("ACP did not confirm whether the request took effect")
      } else {
        InteractionError::unavailable("ACP did not reply to the ACP request")
      }
    };
    let mut reply = tokio::time::timeout(deadline, async {
      tokio::select! {
        biased;
        response = receiver => response.map_err(|_| lost()),
        _ = terminal.changed() => Err(lost()),
      }
    })
    .await
    .map_err(|_| lost())??;
    if let Some(error) = reply.get("error") {
      return Err((self.error_mapper)(error, mutation));
    }
    reply
      .as_object_mut()
      .and_then(|reply| reply.remove("result"))
      .ok_or_else(lost)
  }

  pub async fn send(&self, frame: Value, mutation: bool) -> Result<(), InteractionError> {
    let mut bytes = serde_json::to_vec(&frame).map_err(|_| InteractionError::invalid("Invalid ACP request"))?;
    if bytes.len() >= OUTBOUND_LIMIT {
      return Err(InteractionError::invalid("ACP request exceeds the 36 MiB frame limit"));
    }
    bytes.push(b'\n');
    let mut writer = tokio::time::timeout(WRITE_TIMEOUT, self.writer.lock())
      .await
      .map_err(|_| InteractionError::unavailable("ACP writer is busy"))?;
    if writer.is_none() || !self.is_live() {
      return Err(InteractionError::unavailable("ACP is disconnected"));
    }
    // A caller cancelling its future must not leave a partially written frame in the pipe.
    // The frame is owned by this scope until completion; a cancelled write closes the pipe.
    let mut write = WriteGuard {
      writer: &mut writer,
      transport: self,
      complete: false,
    };
    let pipe = write.writer.as_mut().expect("checked ACP stdin");
    if matches!(
      tokio::time::timeout(WRITE_TIMEOUT, pipe.write_all(&bytes)).await,
      Ok(Ok(()))
    ) {
      write.complete = true;
      Ok(())
    } else if mutation {
      Err(InteractionError::uncertain("Could not finish writing a ACP mutation"))
    } else {
      Err(InteractionError::unavailable("Could not write to the ACP"))
    }
  }

  pub async fn close(&self) -> Result<(), InteractionError> {
    self.terminate();
    self.writer.lock().await.take();
    let mut child = self.child.lock().await;
    let result = match tokio::time::timeout(EOF_TIMEOUT, child.wait()).await {
      Ok(status) => status
        .map(|_| ())
        .map_err(|_| InteractionError::unavailable("Could not reap the ACP child")),
      Err(_) => match tokio::time::timeout(EOF_TIMEOUT, child.kill()).await {
        Ok(status) => status.map_err(|_| InteractionError::unavailable("Could not terminate the ACP child")),
        Err(_) => Err(InteractionError::unavailable("Timed out terminating the ACP child")),
      },
    };
    if let Some(reader) = self.reader.lock().unwrap().take() {
      reader.abort();
    }
    result
  }
}

struct WriteGuard<'a> {
  writer: &'a mut Option<ChildStdin>,
  transport: &'a AcpStdio,
  complete: bool,
}

impl Drop for WriteGuard<'_> {
  fn drop(&mut self) {
    if !self.complete {
      self.writer.take();
      self.transport.terminate();
    }
  }
}

struct FrameReader<R>(BufReader<R>);

impl<R: AsyncRead + Unpin> FrameReader<R> {
  async fn read(&mut self) -> Result<Option<Value>, ()> {
    let mut frame = Vec::new();
    loop {
      let available = self.0.fill_buf().await.map_err(|_| ())?;
      if available.is_empty() {
        return if frame.is_empty() { Ok(None) } else { Err(()) };
      }
      let newline = available.iter().position(|byte| *byte == b'\n');
      let size = newline.unwrap_or(available.len());
      if size > FRAME_LIMIT - frame.len() {
        return Err(());
      }
      frame.extend_from_slice(&available[..size]);
      self.0.consume(size + usize::from(newline.is_some()));
      if newline.is_some() {
        if frame.iter().all(u8::is_ascii_whitespace) {
          frame.clear();
          continue;
        }
        let value: Value = serde_json::from_slice(&frame).map_err(|_| ())?;
        return value.is_object().then_some(Some(value)).ok_or(());
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[tokio::test]
  async fn preserves_adjacent_envelopes_and_rejects_truncated_or_oversized_frames() {
    let bytes = b"\n{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\r\n{\"jsonrpc\":\"2.0\",\"id\":\"native\",\"method\":\"session/request_permission\"}\n";
    let mut reader = FrameReader(BufReader::new(&bytes[..]));
    assert_eq!(reader.read().await.unwrap().unwrap()["id"], 1);
    assert_eq!(reader.read().await.unwrap().unwrap()["id"], "native");
    assert!(reader.read().await.unwrap().is_none());
    for bytes in [&b"{}"[..], b"[{}]\n", b"{}\x01\n"] {
      assert!(FrameReader(BufReader::new(bytes)).read().await.is_err());
    }
    let bytes = vec![b' '; FRAME_LIMIT + 1];
    assert!(FrameReader(BufReader::new(bytes.as_slice())).read().await.is_err());
  }

  #[tokio::test]
  async fn partial_mutation_write_is_uncertain_and_closes_transport_without_replay() {
    let directory = tempfile::tempdir().unwrap();
    let peer = directory
      .path()
      .join(format!("blocked-peer{}", std::env::consts::EXE_SUFFIX));
    let source = directory.path().join("blocked.rs");
    std::fs::write(
      &source,
      "fn main(){std::thread::sleep(std::time::Duration::from_secs(60));}",
    )
    .unwrap();
    assert!(
      std::process::Command::new("rustc")
        .args(["--edition=2024", "-o"])
        .arg(&peer)
        .arg(source)
        .status()
        .unwrap()
        .success()
    );
    let command = Command::new(peer);
    let (transport, _stdout) = AcpStdio::launch(command, |_, mutation| {
      if mutation {
        InteractionError::uncertain("Unknown fixture mutation")
      } else {
        InteractionError::unavailable("Unknown fixture request")
      }
    })
    .unwrap();
    let error = transport
      .send(
        json!({"jsonrpc":"2.0","id":1,"result":{"data":"x".repeat(OUTBOUND_LIMIT / 2)}}),
        true,
      )
      .await
      .unwrap_err();
    assert_eq!(error.kind, crate::ErrorKind::Uncertain);
    assert!(!transport.is_live());
    assert!(transport.writer.lock().await.is_none());
    assert!(
      transport
        .send(json!({"jsonrpc":"2.0","id":2,"result":{}}), true)
        .await
        .is_err()
    );
    transport.close().await.unwrap();
  }
}
