use std::time::Duration;
use tokio::time::{Instant, sleep_until, timeout};

use crate::{
  Client, DaemonError, Error, Event, MessageDeliveryMode, SessionView, UpdateLevel, Uuid,
  feed::{SessionStream, SessionWindow},
};

const INITIAL_RETRY: Duration = Duration::from_millis(250);
const MAX_RETRY: Duration = Duration::from_secs(5);
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
// The daemon's upstream broadcasts can skip a hint while its stream stays open.
const REFRESH_INTERVAL: Duration = Duration::from_secs(15);

/// State of a local session and its passive connection to the daemon.
pub enum SessionObservation {
  /// Read creation and control state from this newly subscribed daemon.
  Ready(Client),
  /// The first live window after pinning or reconnecting, or a new revision.
  Window(SessionView),
  /// A control or activity hint for this creation or session.
  Changed { client: Client, event: Event },
  /// Refresh control state in case the daemon skipped a hint.
  Refresh(Client),
  /// The last baseline may be stale. A replacement stream will emit Ready.
  Stale,
}

/// Passively observe one local session, before or after its native key is published.
///
/// The observer subscribes before asking callers to read. It preserves the exact
/// target across socket loss and never starts a daemon or mutates a session.
/// Call `close` to release the window promptly. Abandoned leases expire.
pub struct SessionObserver {
  request_id: Option<Uuid>,
  session_key: Option<String>,
  level: UpdateLevel,
  message_delivery: MessageDeliveryMode,
  connection: Option<Connection>,
  retry_at: Option<Instant>,
  retry_delay: Duration,
  stale_reported: bool,
}

struct Connection {
  stream: SessionStream,
  window: Option<SessionWindow>,
  refresh_at: Instant,
}

impl SessionObserver {
  /// Observe creation by UUID until a verified native key is available.
  pub fn for_creation(request_id: Uuid, level: UpdateLevel) -> Self {
    Self::new(Some(request_id), None, level)
  }

  /// Observe a session whose exact native key is already known.
  pub fn for_session(session_key: impl Into<String>, level: UpdateLevel) -> Self {
    Self::new(None, Some(session_key.into()), level)
  }

  fn new(request_id: Option<Uuid>, session_key: Option<String>, level: UpdateLevel) -> Self {
    Self {
      request_id,
      session_key,
      level,
      message_delivery: MessageDeliveryMode::Streaming,
      connection: None,
      retry_at: None,
      retry_delay: INITIAL_RETRY,
      stale_reported: false,
    }
  }

  /// Configure assistant text delivery before observing. The setting persists
  /// across daemon reconnections.
  pub fn with_message_delivery(mut self, mode: MessageDeliveryMode) -> Self {
    if self.message_delivery != mode {
      self.connection = None;
      self.message_delivery = mode;
    }
    self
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
        match connection
          .next(
            self.request_id,
            self.session_key.as_deref(),
            self.level,
            self.message_delivery,
          )
          .await
        {
          Ok(Some(observation)) => return Ok(observation),
          Err(error) if !disconnected(&error) => return Err(error),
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
          let client = connection.stream.client.clone();
          self.connection = Some(connection);
          self.retry_at = None;
          self.retry_delay = INITIAL_RETRY;
          self.stale_reported = false;
          return Ok(SessionObservation::Ready(client));
        }
        Ok(Err(error)) if !disconnected(&error) => return Err(error),
        _ => self.disconnect(),
      }
    }
  }

  /// Stop observing and release the live window on the current daemon.
  pub async fn close(self) -> Result<(), Error> {
    if let Some(Connection {
      stream,
      window: Some(window),
      ..
    }) = self.connection
    {
      stream.close(window).await?;
    }
    Ok(())
  }

  fn disconnect(&mut self) {
    self.connection = None;
    self.retry_at = Some(Instant::now() + self.retry_delay);
    self.retry_delay = (self.retry_delay * 2).min(MAX_RETRY);
  }
}

impl Connection {
  async fn next(
    &mut self,
    request_id: Option<Uuid>,
    session_key: Option<&str>,
    level: UpdateLevel,
    message_delivery: MessageDeliveryMode,
  ) -> Result<Option<SessionObservation>, Error> {
    if let Some(key) = session_key
      && self.window.is_none()
    {
      let window = self.stream.open_window(key.to_owned(), level, message_delivery).await?;
      let view = window.view.clone();
      self.window = Some(window);
      return Ok(Some(SessionObservation::Window(view)));
    }

    let next = self.stream.next_matching(
      self.window.as_mut(),
      |view| SessionObservation::Window(view.clone()),
      |client, event| {
        matches_session(request_id, session_key, &event).then(|| SessionObservation::Changed {
          client: client.clone(),
          event,
        })
      },
    );
    tokio::select! {
      biased;
      _ = sleep_until(self.refresh_at) => {
        self.refresh_at = Instant::now() + REFRESH_INTERVAL;
        Ok(Some(SessionObservation::Refresh(self.stream.client.clone())))
      }
      event = next => event,
    }
  }
}

fn disconnected(error: &Error) -> bool {
  matches!(
    error,
    Error::Startup(_) | Error::Daemon(DaemonError::Unavailable(_) | DaemonError::DeliveryUnknown(_))
  )
}

fn matches_session(request_id: Option<Uuid>, session_key: Option<&str>, event: &Event) -> bool {
  match event {
    Event::ManagedSessionChanged(snapshot) => match request_id {
      Some(id) => {
        snapshot.request_id == id
          && session_key
            .zip(snapshot.session_key.as_deref())
            .is_none_or(|(key, changed)| key == changed)
      }
      None => session_key.is_some_and(|key| snapshot.session_key.as_deref() == Some(key)),
    },
    Event::SessionNotification(notice) => session_key == Some(notice.session_key.as_str()),
    Event::InteractionsChanged { session_key: changed }
    | Event::AppToolCallsChanged { session_key: changed }
    | Event::LiveOutputChanged { session_key: changed } => {
      session_key.is_some_and(|key| changed.as_deref().is_none_or(|changed| key == changed))
    }
    Event::RuntimesChanged => session_key.is_some(),
    // Only the scoped window can accept and validate timeline updates.
    Event::Ready | Event::SessionUpdated(_) | Event::HistoryChanged { .. } | Event::HistoryReset { .. } => false,
  }
}

async fn open() -> Result<Option<Connection>, Error> {
  let Some(client) = Client::connect().await? else {
    return Ok(None);
  };
  Ok(Some(Connection {
    stream: SessionStream::subscribe(client).await?,
    window: None,
    refresh_at: Instant::now() + REFRESH_INTERVAL,
  }))
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  #[tokio::test]
  async fn incompatible_daemons_and_rejected_reads_are_not_disconnects() {
    let previous = crate::SDK_PROTOCOL_VERSION - 1;
    let result = Client::connect_remote(move |command, _| async move {
      assert_eq!(command, "sdk_info");
      Ok(json!({"protocol_version": previous}))
    })
    .await;
    let Err(error) = result else {
      panic!("Older protocol accepted")
    };
    assert!(matches!(error, Error::IncompatibleDaemon { actual: Some(version), .. } if version == previous));
    assert!(!disconnected(&error));
    assert!(!disconnected(
      &DaemonError::Rejected {
        status: 400,
        message: "Invalid key".into()
      }
      .into()
    ));
    assert!(disconnected(&DaemonError::Unavailable("Stream closed".into()).into()));
    assert!(disconnected(
      &DaemonError::DeliveryUnknown("Lost response".into()).into()
    ));
  }

  #[test]
  fn scope_retains_the_exact_creation_and_session_identities() {
    let request_id = Uuid::new_v4();
    let mut observer = SessionObserver::for_creation(request_id, UpdateLevel::Messages);
    let creation = |id, key: Option<&str>| {
      Event::ManagedSessionChanged(
        serde_json::from_value(json!({
          "request_id": id, "session_key": key, "project_id": "project", "revision": 1,
          "provider": "codex", "status": "running",
        }))
        .unwrap(),
      )
    };

    let matches =
      |observer: &SessionObserver, event: Event| matches_session(observer.request_id, observer.session_key(), &event);
    assert!(matches(&observer, creation(request_id, None)));
    assert!(!matches(&observer, creation(Uuid::new_v4(), None)));
    assert!(!matches(&observer, Event::RuntimesChanged));
    assert!(!matches(&observer, Event::LiveOutputChanged { session_key: None }));

    assert!(observer.pin_session("native").is_ok());
    assert!(observer.pin_session("native").is_ok());
    assert!(observer.pin_session("native-sibling").is_err());
    assert!(matches(&observer, creation(request_id, Some("native"))));
    assert!(!matches(&observer, creation(request_id, Some("native-sibling"))));
    assert!(!matches(&observer, creation(Uuid::new_v4(), Some("native"))));
    let by_key = SessionObserver::for_session("native", UpdateLevel::Messages);
    assert!(matches(&by_key, creation(request_id, Some("native"))));
    assert!(!matches(&by_key, creation(request_id, Some("native-sibling"))));
    assert!(matches(
      &observer,
      Event::LiveOutputChanged {
        session_key: Some("native".into())
      }
    ));
    assert!(!matches(
      &observer,
      Event::LiveOutputChanged {
        session_key: Some("native-sibling".into())
      }
    ));
    assert!(matches(&observer, Event::InteractionsChanged { session_key: None }));
    assert!(matches(&observer, Event::RuntimesChanged));
  }
}
