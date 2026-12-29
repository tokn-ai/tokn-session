//! Subscribe before opening history. Each complete revision is applied to a
//! fresh persistent view, so consumers can retain an earlier page safely.
use crate::{Client, Error, Event, Events, Session, Uuid};
use std::time::Duration;
use tokio::time::Instant;
pub use tokn_session_service::delivery::{MessageDeliveryMode, UpdateLevel};
pub use tokn_session_service::replica::{ItemKind, SessionDelta, SessionItem, SessionView, SourceNotice, ViewState};
use tokn_session_service::{
  delivery::{MAX_EXPANDED_GROUPS, OpenSessionRequest},
  model::{EventDetail, SessionItemRequest},
  replica::InvalidRevision,
};

impl From<InvalidRevision> for Error {
  fn from(error: InvalidRevision) -> Self {
    Error::InvalidResponse(error.to_string())
  }
}

/// A private daemon subscription. Call next while following the session and
/// close when finished. Abandoned subscriptions expire on the host.
pub struct SessionFeed {
  stream: SessionStream,
  window: SessionWindow,
}

// A creation observer needs the same scoped stream before a native key
// exists. Pinning the key adds a window without replacing the receiver.
pub(super) struct SessionStream {
  pub(super) client: Client,
  events: Events,
  subscription_id: String,
}

pub(super) struct SessionWindow {
  request: OpenSessionRequest,
  pub(super) view: SessionView,
  renew_at: Instant,
  reopen: bool,
}

const RENEW_AFTER: Duration = Duration::from_secs(30);

impl Session {
  /// Read an immutable window through the same subscription used by follow.
  /// Pass either cursor from the returned state to move in that direction.
  /// The daemon lease is released before this method returns.
  pub async fn read_window(&self, level: UpdateLevel, cursor: Option<&str>) -> Result<SessionView, Error> {
    self
      .read_window_with_delivery(level, cursor, MessageDeliveryMode::Streaming)
      .await
  }

  /// Choose whether an in-progress assistant message is visible in this window.
  pub async fn read_window_with_delivery(
    &self,
    level: UpdateLevel,
    cursor: Option<&str>,
    delivery: MessageDeliveryMode,
  ) -> Result<SessionView, Error> {
    let request = OpenSessionRequest::window(
      Uuid::new_v4().to_string(),
      self.session_key().await?,
      level,
      cursor.map(str::to_owned),
    )
    .with_message_delivery(delivery);
    self.client.initial_window(&request, false).await
  }

  pub async fn follow(&self, level: UpdateLevel) -> Result<SessionFeed, Error> {
    self.follow_with_delivery(level, MessageDeliveryMode::Streaming).await
  }

  /// Follow assistant messages as they stream or only after completion.
  /// Questions, errors and activity stay live under either setting.
  pub async fn follow_with_delivery(
    &self,
    level: UpdateLevel,
    delivery: MessageDeliveryMode,
  ) -> Result<SessionFeed, Error> {
    let stream = SessionStream::subscribe(self.client.clone()).await?;
    let window = stream.open_window(self.session_key().await?, level, delivery).await?;
    Ok(SessionFeed { stream, window })
  }
}

impl Client {
  async fn initial_window(&self, request: &OpenSessionRequest, follow: bool) -> Result<SessionView, Error> {
    let viewer = self.viewer();
    let delta = viewer.open_session(request.clone()).await?;
    let result = SessionView::for_request(None, request, delta).map_err(Error::from);
    if !follow || result.is_err() {
      // Preserve a malformed snapshot error even if cleanup also fails.
      let released = viewer.release_session(request.release()).await;
      let view = result?;
      released?;
      return Ok(view);
    }
    result
  }
}

impl SessionStream {
  pub(super) async fn subscribe(client: Client) -> Result<Self, Error> {
    let prefix = Uuid::new_v4().to_string();
    let mut events = Events::new(client.local_daemon()?.scoped_event_stream(&prefix).await?);
    match events.next().await? {
      Some(Event::Ready) => {}
      None => {
        return Err(crate::DaemonError::Unavailable("The daemon closed the event stream before Ready.".into()).into());
      }
      _ => {
        return Err(Error::InvalidResponse(
          "The daemon did not start the subscription with Ready.".into(),
        ));
      }
    }
    Ok(Self {
      client,
      events,
      subscription_id: format!("{prefix}:timeline"),
    })
  }

  pub(super) async fn open_window(
    &self,
    key: String,
    level: UpdateLevel,
    delivery: MessageDeliveryMode,
  ) -> Result<SessionWindow, Error> {
    let mut request =
      OpenSessionRequest::window(self.subscription_id.clone(), key, level, None).with_message_delivery(delivery);
    let view = self.client.initial_window(&request, true).await?;
    request.scope = view.state().scope.clone();
    Ok(SessionWindow {
      request,
      view,
      renew_at: Instant::now() + RENEW_AFTER,
      reopen: false,
    })
  }

  // The feed borrows each update. The observer retains a persistent view
  // and selects control notices on the same stream, even before pinning.
  pub(super) async fn next_matching<'a, T>(
    &mut self,
    window: Option<&'a mut SessionWindow>,
    updated: impl FnOnce(&'a SessionView) -> T,
    notice: impl Fn(&Client, Event) -> Option<T>,
  ) -> Result<Option<T>, Error> {
    let Some(window) = window else {
      while let Some(event) = self.events.next().await? {
        if let Some(value) = notice(&self.client, event) {
          return Ok(Some(value));
        }
        tokio::task::consume_budget().await;
      }
      return Ok(None);
    };
    loop {
      // Persist the need to reopen across cancellation after consuming a reset.
      if window.reopen {
        window.open(&self.client, window.request.clone()).await?;
        return Ok(Some(updated(&window.view)));
      }
      let event = tokio::select! {
        biased;
        _ = tokio::time::sleep_until(window.renew_at) => {
          let id = &window.request.subscription_id;
          let renewal = self.client.viewer().renew_session_subscriptions(std::slice::from_ref(id)).await?;
          window.renew_at = Instant::now() + RENEW_AFTER;
          window.reopen = !renewal.renewed_ids.contains(id);
          continue;
        }
        event = self.events.next() => event?,
      };
      match event {
        None => return Ok(None),
        Some(Event::SessionUpdated(delta)) => {
          if delta.subscription_id != window.request.subscription_id {
            continue;
          }
          if delta.session_key != window.request.session_key || delta.level != window.request.level {
            return Err(InvalidRevision.into());
          }
          if window.view.already_applied(&delta) {
            continue;
          }
          // A queued snapshot may predate an acknowledged open. Only an
          // explicit open can install a new source generation.
          if !delta.snapshot
            && let Ok(view) = SessionView::project(Some(&window.view), *delta)
          {
            window.request.scope = view.state().scope.clone();
            window.view = view;
            return Ok(Some(updated(&window.view)));
          }
          window.reopen = true;
        }
        Some(Event::HistoryReset { session_key }) => {
          window.reopen = session_key.as_ref().is_none_or(|k| k == &window.request.session_key);
        }
        Some(event) => {
          if let Some(value) = notice(&self.client, event) {
            return Ok(Some(value));
          }
          tokio::task::consume_budget().await;
        }
      }
    }
  }

  pub(super) async fn close(self, window: SessionWindow) -> Result<(), Error> {
    self.client.viewer().release_session(window.request.release()).await?;
    Ok(())
  }
}

impl SessionWindow {
  async fn open(&mut self, client: &Client, request: OpenSessionRequest) -> Result<(), Error> {
    let delta = client.viewer().open_session(request.clone()).await?;
    let view = SessionView::for_request(Some(&self.view), &request, delta)?;
    self.request.scope = view.state().scope.clone();
    self.view = view;
    self.reopen = false;
    self.renew_at = Instant::now() + RENEW_AFTER;
    Ok(())
  }
}

impl SessionFeed {
  pub fn view(&self) -> &SessionView {
    &self.window.view
  }

  async fn move_to(&mut self, cursor: Option<String>) -> Result<(), Error> {
    let mut request = OpenSessionRequest::window(
      self.window.request.subscription_id.clone(),
      self.window.request.session_key.clone(),
      self.window.request.level,
      cursor,
    )
    .with_message_delivery(self.window.request.message_delivery());
    if request.history_cursor.is_some() {
      request.resume = Some(self.window.view.cursor().clone());
    }
    self.window.open(&self.stream.client, request).await
  }

  /// Replace the expanded activity groups on a Steps subscription. An empty
  /// list collapses all groups. The old view stays usable until the response
  /// validates against it, including when the request is cancelled.
  pub async fn set_expanded_groups(&mut self, group_keys: &[String]) -> Result<(), Error> {
    if self.window.request.level != UpdateLevel::Steps {
      return Err(Error::InvalidRequest(
        "Work groups can be expanded on a Steps feed".into(),
      ));
    }
    if group_keys.len() > MAX_EXPANDED_GROUPS {
      return Err(Error::InvalidRequest(format!(
        "Expand at most {MAX_EXPANDED_GROUPS} work groups at once"
      )));
    }
    let mut request = self.window.request.clone();
    request.scope.get_or_insert_default().group_keys = group_keys.to_vec();
    request.resume = Some(self.window.view.cursor().clone());
    self.window.open(&self.stream.client, request).await
  }

  fn item_request(&self, event_key: &str) -> SessionItemRequest {
    SessionItemRequest {
      session_key: self.window.request.session_key.clone(),
      event_key: event_key.to_owned(),
    }
  }

  /// Read the full normalized body of a visible item without its provider envelope.
  pub async fn load_detail(&self, event_key: &str) -> Result<EventDetail, Error> {
    self
      .stream
      .client
      .viewer()
      .load_session_details(self.item_request(event_key))
      .await
  }

  /// Inspect a visible item, including native records when enabled by the host.
  pub async fn inspect(&self, event_key: &str) -> Result<EventDetail, Error> {
    self
      .stream
      .client
      .viewer()
      .inspect_session_event(self.item_request(event_key))
      .await
  }

  pub async fn load_earlier(&mut self) -> Result<bool, Error> {
    let Some(cursor) = self.window.view.state().previous_cursor.clone() else {
      return Ok(false);
    };
    self.move_to(Some(cursor)).await?;
    Ok(true)
  }

  /// Move one overlapping page toward the live edge.
  pub async fn load_newer(&mut self) -> Result<bool, Error> {
    let Some(cursor) = self.window.view.state().next_cursor.clone() else {
      return Ok(false);
    };
    self.move_to(Some(cursor)).await?;
    Ok(true)
  }

  /// Leave a pinned historical range and resume following recent turns.
  pub async fn jump_to_latest(&mut self) -> Result<(), Error> {
    self.move_to(None).await
  }

  /// Return the next committed revision. On transport EOF, reconnect the
  /// client and follow again. A gap on a healthy connection reopens the view.
  pub async fn next(&mut self) -> Result<Option<&SessionView>, Error> {
    self
      .stream
      .next_matching(Some(&mut self.window), std::convert::identity, |_, _| None)
      .await
  }

  pub async fn close(self) -> Result<(), Error> {
    self.stream.close(self.window).await
  }
}
