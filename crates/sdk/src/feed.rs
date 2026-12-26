//! Subscribe before opening history. Each complete revision is applied to a
//! fresh persistent view, so consumers can retain an earlier page safely.
use crate::{Client, Error, Event, Events, Session, Uuid};
use std::time::Duration;
use tokio::time::Instant;
pub use tokn_session_service::delivery::UpdateLevel;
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
  client: Client,
  stream: Events,
  request: OpenSessionRequest,
  view: SessionView,
  renew_at: Instant,
}

const RENEW_AFTER: Duration = Duration::from_secs(30);

impl Session {
  /// Read an immutable window through the same subscription used by follow.
  /// Pass either cursor from the returned state to move in that direction.
  /// The daemon lease is released before this method returns.
  pub async fn read_window(&self, level: UpdateLevel, cursor: Option<&str>) -> Result<SessionView, Error> {
    let request = OpenSessionRequest::window(
      Uuid::new_v4().to_string(),
      self.session_key().await?,
      level,
      cursor.map(str::to_owned),
    );
    self.initial_window(&request, false).await
  }

  async fn initial_window(&self, request: &OpenSessionRequest, follow: bool) -> Result<SessionView, Error> {
    let viewer = self.client.viewer();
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

  pub async fn follow(&self, level: UpdateLevel) -> Result<SessionFeed, Error> {
    let prefix = Uuid::new_v4().to_string();
    let mut stream = Events::new(self.client.local_daemon()?.scoped_event_stream(&prefix).await?);
    if !matches!(stream.next().await?, Some(Event::Ready)) {
      return Err(InvalidRevision.into());
    }
    let mut request = OpenSessionRequest::window(format!("{prefix}:timeline"), self.session_key().await?, level, None);
    let view = self.initial_window(&request, true).await?;
    request.scope = view.state().scope.clone();
    Ok(SessionFeed {
      client: self.client.clone(),
      stream,
      request,
      view,
      renew_at: Instant::now() + RENEW_AFTER,
    })
  }
}

impl SessionFeed {
  pub fn view(&self) -> &SessionView {
    &self.view
  }

  async fn open(&mut self, request: OpenSessionRequest) -> Result<(), Error> {
    let delta = self.client.viewer().open_session(request.clone()).await?;
    let view = SessionView::for_request(Some(&self.view), &request, delta)?;
    self.request.scope = view.state().scope.clone();
    self.view = view;
    self.renew_at = Instant::now() + RENEW_AFTER;
    Ok(())
  }

  async fn move_to(&mut self, cursor: Option<String>) -> Result<(), Error> {
    let mut request = OpenSessionRequest::window(
      self.request.subscription_id.clone(),
      self.request.session_key.clone(),
      self.request.level,
      cursor,
    );
    if request.history_cursor.is_some() {
      request.resume = Some(self.view.cursor().clone());
    }
    self.open(request).await
  }

  /// Replace the expanded activity groups on a Steps subscription. An empty
  /// list collapses all groups. The old view stays usable until the response
  /// validates against it, including when the request is cancelled.
  pub async fn set_expanded_groups(&mut self, group_keys: &[String]) -> Result<(), Error> {
    if self.request.level != UpdateLevel::Steps {
      return Err(Error::InvalidRequest(
        "Work groups can be expanded on a Steps feed".into(),
      ));
    }
    if group_keys.len() > MAX_EXPANDED_GROUPS {
      return Err(Error::InvalidRequest(format!(
        "Expand at most {MAX_EXPANDED_GROUPS} work groups at once"
      )));
    }
    let mut request = self.request.clone();
    request.scope.get_or_insert_default().group_keys = group_keys.to_vec();
    request.resume = Some(self.view.cursor().clone());
    self.open(request).await
  }

  fn item_request(&self, event_key: &str) -> SessionItemRequest {
    SessionItemRequest {
      session_key: self.request.session_key.clone(),
      event_key: event_key.to_owned(),
    }
  }

  /// Read the full normalized body of a visible item without its provider envelope.
  pub async fn load_detail(&self, event_key: &str) -> Result<EventDetail, Error> {
    self
      .client
      .viewer()
      .load_session_details(self.item_request(event_key))
      .await
  }

  /// Inspect a visible item, including native records when enabled by the host.
  pub async fn inspect(&self, event_key: &str) -> Result<EventDetail, Error> {
    self
      .client
      .viewer()
      .inspect_session_event(self.item_request(event_key))
      .await
  }

  pub async fn load_earlier(&mut self) -> Result<bool, Error> {
    let Some(cursor) = self.view.state().previous_cursor.clone() else {
      return Ok(false);
    };
    self.move_to(Some(cursor)).await?;
    Ok(true)
  }

  /// Move one overlapping page toward the live edge.
  pub async fn load_newer(&mut self) -> Result<bool, Error> {
    let Some(cursor) = self.view.state().next_cursor.clone() else {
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
    loop {
      let event = tokio::select! {
        biased;
        _ = tokio::time::sleep_until(self.renew_at) => {
          let id = &self.request.subscription_id;
          let renewal = self.client.viewer().renew_session_subscriptions(std::slice::from_ref(id)).await?;
          self.renew_at = Instant::now() + RENEW_AFTER;
          if renewal.renewed_ids.contains(id) { continue; }
          self.open(self.request.clone()).await?;
          return Ok(Some(&self.view));
        }
        event=self.stream.next() => event?,
      };
      match event {
        None => return Ok(None),
        Some(Event::SessionUpdated(delta)) if delta.subscription_id == self.request.subscription_id => {
          if delta.session_key != self.request.session_key || delta.level != self.request.level {
            return Err(InvalidRevision.into());
          }
          if self.view.already_applied(&delta) {
            continue;
          }
          // A reset received in the queue may predate an acknowledged open.
          // Only an explicit open can install a new source generation.
          if !delta.snapshot
            && let Ok(view) = SessionView::project(Some(&self.view), *delta)
          {
            self.request.scope = view.state().scope.clone();
            self.view = view;
          } else {
            self.open(self.request.clone()).await?;
          }
        }
        Some(Event::HistoryReset { session_key })
          if session_key.as_ref().is_none_or(|k| k == &self.request.session_key) =>
        {
          self.open(self.request.clone()).await?;
        }
        _ => continue,
      }
      return Ok(Some(&self.view));
    }
  }

  pub async fn close(self) -> Result<(), Error> {
    self.client.viewer().release_session(self.request.release()).await?;
    Ok(())
  }
}
