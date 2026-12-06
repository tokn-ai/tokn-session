use std::time::Duration;
use tokio::time::{Instant, sleep_until, timeout};

use crate::{Client, Error, Event, Events, Uuid};

const INITIAL_RETRY: Duration = Duration::from_millis(250);
const MAX_RETRY: Duration = Duration::from_secs(5);
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
// The daemon's upstream broadcasts can skip a hint while its stream stays open.
const REFRESH_INTERVAL: Duration = Duration::from_secs(15);

/// A locally observed session needs a read or has lost its event stream.
pub enum SessionObservation {
  /// The stream is subscribed. Read a new baseline from this exact daemon.
  Ready(Client),
  /// A change hint for the pinned session. Read any affected data again.
  Changed { client: Client, event: Event },
  /// Read another baseline to recover any change hints skipped by the daemon.
  Refresh(Client),
  /// The last baseline may be stale. A replacement stream will emit Ready.
  Stale,
}

/// Passively observe one local session, before or after its native key is published.
///
/// The observer subscribes before asking callers to read. It preserves the exact
/// target across socket loss and never starts a daemon or mutates a session.
/// Dropping it closes the subscription.
pub struct SessionObserver {
  request_id: Option<Uuid>,
  session_key: Option<String>,
  connection: Option<Connection>,
  retry_at: Option<Instant>,
  retry_delay: Duration,
  stale_reported: bool,
}

struct Connection {
  client: Client,
  events: Events,
  refresh_at: Instant,
}

impl SessionObserver {
  /// Observe creation by UUID until a verified native key is available.
  pub fn for_creation(request_id: Uuid) -> Self {
    Self::new(Some(request_id), None)
  }

  /// Observe a session whose exact native key is already known.
  pub fn for_session(session_key: impl Into<String>) -> Self {
    Self::new(None, Some(session_key.into()))
  }

  fn new(request_id: Option<Uuid>, session_key: Option<String>) -> Self {
    Self {
      request_id,
      session_key,
      connection: None,
      retry_at: None,
      retry_delay: INITIAL_RETRY,
      stale_reported: false,
    }
  }

  pub fn session_key(&self) -> Option<&str> {
    self.session_key.as_deref()
  }

  /// Associate the exact key from a verified creation receipt. A different
  /// session requires a new observer.
  pub fn pin_session(&mut self, session_key: &str) -> Result<(), Error> {
    match self.session_key.as_deref() {
      Some(current) if current == session_key => Ok(()),
      None if !session_key.is_empty() => {
        self.session_key = Some(session_key.to_owned());
        Ok(())
      }
      _ => Err(Error::InvalidRequest("The observed session key changed.".into())),
    }
  }

  /// Reconnect after a read fails because the daemon connection or instance
  /// was lost. Handle a rejected request or invalid session separately.
  pub fn refresh_failed(&mut self) {
    if self.connection.is_some() {
      self.disconnect();
    }
  }

  /// Wait for the next observation. Local disconnects retry with bounded
  /// backoff. A protocol mismatch returns the SDK error to the caller.
  /// The caller can cancel the wait and call this again with the same target.
  pub async fn next(&mut self) -> Result<SessionObservation, Error> {
    loop {
      if let Some(connection) = &mut self.connection {
        let event = tokio::select! {
          biased;
          _ = sleep_until(connection.refresh_at) => {
            connection.refresh_at = Instant::now() + REFRESH_INTERVAL;
            return Ok(SessionObservation::Refresh(connection.client.clone()));
          }
          event = connection.events.next() => event,
        };
        match event {
          Ok(Some(event)) if matches_session(self.request_id, self.session_key.as_deref(), &event) => {
            return Ok(SessionObservation::Changed {
              client: connection.client.clone(),
              event,
            });
          }
          Ok(Some(_)) => {
            tokio::task::consume_budget().await;
            continue;
          }
          Ok(None) | Err(_) => self.disconnect(),
        }
      }

      if let Some(retry_at) = self.retry_at {
        if !self.stale_reported {
          self.stale_reported = true;
          return Ok(SessionObservation::Stale);
        }
        sleep_until(retry_at).await;
      }

      match timeout(OPEN_TIMEOUT, open()).await {
        Ok(Ok(Some(connection))) => {
          let client = connection.client.clone();
          self.connection = Some(connection);
          self.retry_at = None;
          self.retry_delay = INITIAL_RETRY;
          self.stale_reported = false;
          return Ok(SessionObservation::Ready(client));
        }
        Ok(Err(error @ Error::IncompatibleDaemon { .. })) => return Err(error),
        _ => self.disconnect(),
      }
    }
  }

  fn disconnect(&mut self) {
    self.connection = None;
    self.retry_at = Some(Instant::now() + self.retry_delay);
    self.retry_delay = (self.retry_delay * 2).min(MAX_RETRY);
  }
}

fn matches_session(request_id: Option<Uuid>, session_key: Option<&str>, event: &Event) -> bool {
  match event {
    Event::ManagedSessionChanged(snapshot) => request_id.map_or_else(
      || session_key.is_some_and(|key| snapshot.session_key.as_deref() == Some(key)),
      |id| snapshot.request_id == id,
    ),
    Event::SessionNotification(notice) => session_key == Some(notice.session_key.as_str()),
    Event::InteractionsChanged { session_key: changed }
    | Event::AppToolCallsChanged { session_key: changed }
    | Event::HistoryChanged { session_key: changed } => {
      session_key.is_some_and(|key| changed.as_deref().is_none_or(|changed| key == changed))
    }
    Event::RuntimesChanged => session_key.is_some(),
    Event::Ready => false,
  }
}

async fn open() -> Result<Option<Connection>, Error> {
  let Some(client) = Client::connect().await? else {
    return Ok(None);
  };
  let mut events = client.events().await?;
  // The daemon emits Ready after it establishes the broadcast receiver.
  match events.next().await? {
    Some(Event::Ready) => Ok(Some(Connection {
      client,
      events,
      refresh_at: Instant::now() + REFRESH_INTERVAL,
    })),
    _ => Err(Error::InvalidResponse(
      "The daemon event stream did not open a subscription.".into(),
    )),
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  #[test]
  fn scope_retains_the_exact_creation_and_session_identities() {
    let request_id = Uuid::new_v4();
    let mut observer = SessionObserver::for_creation(request_id);
    let creation = |id| {
      Event::ManagedSessionChanged(
        serde_json::from_value(json!({
          "request_id": id, "project_id": "project", "revision": 1,
          "provider": "codex", "status": "running",
        }))
        .unwrap(),
      )
    };

    let matches =
      |observer: &SessionObserver, event: Event| matches_session(observer.request_id, observer.session_key(), &event);
    assert!(matches(&observer, creation(request_id)));
    assert!(!matches(&observer, creation(Uuid::new_v4())));
    assert!(!matches(&observer, Event::RuntimesChanged));
    assert!(!matches(&observer, Event::HistoryChanged { session_key: None }));

    assert!(observer.pin_session("native").is_ok());
    assert!(observer.pin_session("native").is_ok());
    assert!(observer.pin_session("native-sibling").is_err());
    assert!(matches(
      &observer,
      Event::HistoryChanged {
        session_key: Some("native".into())
      }
    ));
    assert!(!matches(
      &observer,
      Event::HistoryChanged {
        session_key: Some("native-sibling".into())
      }
    ));
    assert!(matches(&observer, Event::InteractionsChanged { session_key: None }));
    assert!(matches(&observer, Event::RuntimesChanged));
  }
}
