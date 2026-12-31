//! The terminal can read a thread the running daemon already follows.
//! No client operation here starts a host or attaches to a native thread.
use super::*;
use std::sync::{Arc, Mutex, Weak};
use tokio::{runtime::Handle, sync::watch};
use tokn_session_service::HistoryResolver;
use tokn_session_source::{
  codex::{self, Batch, Thread, ThreadTurnsPage},
  identity::encode_session_key,
};
use tokn_viewer_core::codex_history::{Read, Reply, Request as HistoryRequest};

struct Host {
  client: DaemonClient,
  runtime: Handle,
  session_key: String,
}

impl Host {
  fn read(&self, read: Read) -> Result<Reply, DaemonError> {
    let request = HistoryRequest {
      session_key: self.session_key.clone(),
      read,
    };
    self.runtime.block_on(
      self
        .client
        .call_checked("read_managed_codex_history", json!({"request":request})),
    )
  }
}

struct RemoteThread {
  host: Host,
  stream: String,
  revision: watch::Sender<u64>,
}

impl DaemonClient {
  /// Install on a single local selection. Polls check ownership even while
  /// the local file is unchanged.
  pub fn history_resolver(runtime: Handle) -> HistoryResolver {
    let previous: Mutex<Weak<RemoteThread>> = Mutex::default();
    Arc::new(move |locator| {
      if locator.provider != tokn_viewer_core::model::ViewerProvider::Codex {
        return Ok(None);
      }
      // Re-read the private registration when a daemon starts or restarts
      // during a terminal follow. Each connection verifies its own endpoint.
      let Some(endpoint) = read_from(&SessionPaths::discover()?)? else {
        return Ok(None);
      };
      let host = Host {
        client: DaemonClient::new(endpoint),
        runtime: runtime.clone(),
        session_key: encode_session_key(locator)?,
      };
      let (stream, revision) = match host.read(Read::Owner) {
        Ok(Reply::Unowned) => return Ok(None),
        // Stale registrations must not prevent an offline open. Once this
        // reader has selected a native stream, a connection error cannot
        // authorize a switch to a different history generation.
        Err(DaemonError::Unavailable(_))
          if previous
            .lock()
            .map_err(|_| "Codex reader lock poisoned")?
            .strong_count()
            == 0 =>
        {
          return Ok(None);
        }
        Ok(Reply::Owner { stream, revision }) => (stream, revision),
        Ok(_) => return Err("Invalid Codex history owner".into()),
        Err(error) => return Err(error.to_string()),
      };
      let mut previous = previous.lock().map_err(|_| "Codex reader lock poisoned")?;
      if let Some(thread) = previous
        .upgrade()
        .filter(|t| t.stream == stream && t.host.session_key == host.session_key)
      {
        thread.revision.send_if_modified(|last| {
          let changed = *last != revision;
          *last = revision;
          changed
        });
        return codex::history(locator.clone(), thread).map(Some);
      }
      let thread = Arc::new(RemoteThread {
        host,
        stream,
        revision: watch::channel(revision).0,
      });
      *previous = Arc::downgrade(&thread);
      codex::history(locator.clone(), thread).map(Some)
    })
  }
}

impl Thread for RemoteThread {
  fn changes(&self) -> watch::Receiver<u64> {
    self.revision.subscribe()
  }

  fn events_after(&self, after: Option<u64>) -> Result<Batch, String> {
    let revision = *self.revision.borrow();
    if after == Some(revision) {
      return Ok(Batch {
        context: None,
        initial_turn: None,
        revision,
        requires_page: false,
        events: Vec::new(),
      });
    }
    let request = Read::Events {
      stream: self.stream.clone(),
      after,
    };
    let Reply::Events {
      context,
      initial_turn,
      revision,
      requires_page,
      events,
    } = self.host.read(request).map_err(|e| e.to_string())?
    else {
      return Err("Codex history owner changed".into());
    };
    Ok(Batch {
      context,
      initial_turn: initial_turn.map(|turn| turn.into_bytes().into()),
      revision,
      requires_page,
      events: events.into_iter().map(|text| text.into_bytes().into()).collect(),
    })
  }

  fn turns(&self, cursor: Option<&str>, limit: usize) -> Result<ThreadTurnsPage, String> {
    let request = Read::Turns {
      stream: self.stream.clone(),
      cursor: cursor.map(str::to_owned),
      limit,
    };
    let Reply::Turns { page } = self.host.read(request).map_err(|e| e.to_string())? else {
      return Err("Codex history owner changed".into());
    };
    Ok(page)
  }
}
