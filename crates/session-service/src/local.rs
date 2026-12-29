//! A trusted local selection. The CLI opens the same reader and transaction
//! stream as an indexed host, without starting an index or a background scan.
use crate::{HistoryResolver, journal::History, reader::SessionReader};
use crate::{
  reading::CommittedWindow,
  server::HistoryServer,
  subscription::{Connection, SessionSubscription},
};
use std::{path::PathBuf, sync::Arc};
use tokio::sync::watch;
use tokn_session_core::{AgentEvent, Provider, SessionHeader, SessionHistoryStatus};
use tokn_session_engine::{Events, RecordEdit};
use tokn_session_source::SourceEntry;
use tokn_session_source::catalog::SessionCatalog;

#[derive(Clone)]
pub struct LocalSession {
  entry: SourceEntry,
  root: PathBuf,
  lookup: Option<HistoryResolver>,
}

impl LocalSession {
  pub fn provider(&self) -> Provider {
    self.entry.provider
  }

  pub fn resolve(provider: Provider, root: Option<PathBuf>, selector: &str) -> Result<Self, String> {
    let header = SessionCatalog::resolve_session(provider, root.clone(), selector)?;
    Self::selected(provider, root, header)
  }

  pub fn selected(provider: Provider, root: Option<PathBuf>, header: SessionHeader) -> Result<Self, String> {
    let entry = SourceEntry::new(provider, header)?;
    let root = match root {
      Some(root) => root,
      None => entry.root()?,
    };
    Ok(Self {
      entry,
      root,
      lookup: None,
    })
  }

  pub fn with_history_resolver(mut self, lookup: HistoryResolver) -> Self {
    self.lookup = Some(lookup);
    self
  }

  /// Freeze a forward scan for an explicit full report. It does not start
  /// a watcher or widen any live window. Only the journal survives the scan.
  pub fn report(self) -> Result<SessionReport, String> {
    let snapshot = SessionReader::open_report(self.entry, self.root, self.lookup.as_ref())?.snapshot;
    Ok(SessionReport {
      header: snapshot.entry.header,
      history_source: snapshot.history_source,
      history_status: snapshot.history_status,
      history: snapshot.records,
    })
  }

  /// A single task owns the frame decoder through every commit. Slow
  /// terminals only retain the latest revision and the view being read.
  pub async fn follow(&self) -> Result<LocalFollow, String> {
    let service = HistoryServer::selected(self.entry.clone(), self.root.clone(), self.lookup.clone())?;
    let mut subscription = SessionSubscription::follow(&Connection::Embedded(service.clone()), &self.entry.key).await?;
    let initial = subscription.next_window().await?;
    let (send, updates) = watch::channel(Ok(initial));
    tokio::spawn(async move {
      loop {
        let update = tokio::select! {
          _ = send.closed() => return,
          result = subscription.next_window() => result,
        };
        let failed = update.is_err();
        if send.send(update).is_err() || failed {
          return;
        }
      }
    });
    Ok(LocalFollow { service, updates })
  }
}

pub struct LocalFollow {
  service: Arc<HistoryServer>,
  updates: watch::Receiver<Result<CommittedWindow, String>>,
}

impl LocalFollow {
  pub fn latest(&mut self) -> Result<CommittedWindow, String> {
    self.updates.borrow_and_update().clone()
  }

  pub fn current(&self) -> Result<CommittedWindow, String> {
    self.updates.borrow().clone()
  }

  pub fn changed(&self) -> bool {
    self.updates.has_changed().unwrap_or(false)
  }

  pub fn disconnected(&self) -> bool {
    self.updates.has_changed().is_err()
  }

  pub async fn refresh(&self) {
    self.service.invalidate().await;
  }
}

/// One committed source revision. Observations and logical items are two
/// views of the same journal and can be streamed without retaining the past.
pub struct SessionReport {
  pub header: SessionHeader,
  pub history_source: crate::model::HistorySource,
  pub history_status: SessionHistoryStatus,
  history: History,
}

impl SessionReport {
  pub fn observations(&self, mut visit: impl FnMut(&AgentEvent) -> Result<(), String>) -> Result<(), String> {
    if self.history_status == SessionHistoryStatus::SubagentBodyUnavailable {
      return Err(format!(
        "subagent session `{}` body is unavailable because no trigger-turn boundary was recorded",
        self.header.id
      ));
    }
    let mut offset = 0;
    while offset < self.history.len() {
      let rows = self.history.read_batch_until(offset, self.history.len())?;
      offset += rows.len();
      for (row, _, _) in rows {
        for event in &row.record.events {
          visit(event)?;
        }
      }
    }
    Ok(())
  }

  pub fn windows(&self, mut visit: impl FnMut(&Events) -> Result<(), String>) -> Result<(), String> {
    let mut position = 0;
    for end in self.history.forward_ends() {
      let limit = self.history.record_at_event(end);
      let mut transaction = Events::default().transaction();
      while position < limit {
        let rows = self.history.read_batch_until(position, limit)?;
        position += rows.len();
        for (row, _, bytes) in rows {
          transaction = transaction.apply(RecordEdit::Append, row.record, bytes)?;
          if transaction.retained_bytes() > crate::protocol::MAX_RETAINED_WINDOW_BYTES {
            return Err("A single report window exceeds the session memory budget".into());
          }
        }
      }
      visit(&transaction.commit())?;
    }
    Ok(())
  }
}

/// Read-only local diagnostic. Report timings and sizes without row contents.
/// Run the test binary directly to measure RSS without the compiler.
#[tokio::test]
#[ignore = "requires an explicitly selected local Codex source"]
async fn profile_local_codex_open() -> Result<(), String> {
  use std::time::Instant;
  let path = std::env::var("TOKN_PROFILE_PATH").map_err(|_| "Set TOKN_PROFILE_PATH")?;
  let limit: usize = std::env::var("TOKN_PROFILE_PAGES")
    .map_or(Ok(3), |n| n.parse())
    .map_err(|_| "Invalid page count")?;
  let bytes = std::fs::metadata(&path)
    .map_err(|_| "Unable to stat selected source")?
    .len();
  let start = Instant::now();
  let provider = Provider::Codex;
  let selection = LocalSession::resolve(provider, None, &path)?;
  let header = start.elapsed();
  let mut follow = selection.follow().await?;
  let tail = follow.latest()?;
  let mut window = tail.live_view();
  eprintln!(
    "source_bytes={bytes} header_ms={} open_ms={} events={} retained_bytes={}",
    header.as_millis(),
    start.elapsed().as_millis(),
    tail.display.events.len(),
    tail.estimated_bytes
  );
  let mut earlier = 0;
  while earlier < limit
    && let Some(cursor) = window.previous_cursor()
  {
    let start = Instant::now();
    let anchor = window.view.anchor;
    window = tail.read(provider, &cursor, None)?.0;
    assert!(window.view.anchor < anchor);
    let events = &window.view.display.events;
    earlier += 1;
    eprintln!(
      "earlier={earlier} ms={} events={} retained_bytes={}",
      start.elapsed().as_millis(),
      events.len(),
      events.retained_bytes()
    );
  }
  let mut newer = 0;
  while let Some(cursor) = window.next_cursor(&tail.info.generation) {
    let start = Instant::now();
    let anchor = window.view.anchor;
    window = tail.read(provider, &cursor, None)?.0;
    assert!(window.view.anchor > anchor);
    newer += 1;
    let events = &window.view.display.events;
    eprintln!(
      "newer={newer} ms={} events={} retained_bytes={}",
      start.elapsed().as_millis(),
      events.len(),
      events.retained_bytes()
    );
  }
  assert_eq!(
    window.view.start + window.view.display.events.len(),
    tail.info.event_offset + tail.display.events.len()
  );
  assert_eq!(
    tail.estimated_bytes,
    tail.live_view().view.display.events.retained_bytes()
  );
  Ok(())
}
