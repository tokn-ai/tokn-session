//! A live tail and independent, generation-checked historical windows.
//! Local and socket readers use the same offsets and commit boundaries.
use crate::cursor::{history_cursor_at, history_seek, parse_history_cursor};
use crate::protocol::WindowSeek;
use crate::reader::SessionReader;
use crate::subscription::{Connection, SessionSubscription};
pub use crate::{
  reader::viewport::{Seek, Viewport},
  window::{Inspection, SessionWindow, encoded_size, metadata_needs_body},
};
use std::sync::{Arc, Mutex, Weak};
use tokn_session_core::Provider;
use tokn_session_source::identity::SessionLocator;

#[derive(Clone, Debug, Default)]
pub struct WindowInfo {
  // Only a live subscription can seek. A retained display pins its immutable
  // pages for inspection without a reference to the mutable follower.
  reader: Option<Weak<Mutex<SessionReader>>>,
  pub revision: String,
  pub event_offset: usize,
  pub has_earlier: bool,
  pub generation: String,
}

#[derive(Clone)]
pub struct CommittedWindow {
  pub display: Arc<SessionWindow>,
  pub info: WindowInfo,
  pub estimated_bytes: usize,
}

impl SessionSubscription {
  /// Advance only after the engine has accepted a complete transaction.
  pub async fn next_window(&mut self) -> Result<CommittedWindow, String> {
    let (snapshot, source) = self.next_display().await?;
    Ok(CommittedWindow {
      info: WindowInfo {
        reader: source.as_ref().map(|s| s.reader.clone()),
        generation: snapshot.generation,
        revision: snapshot.revision,
        event_offset: snapshot.event_offset,
        has_earlier: snapshot.has_earlier,
      },
      estimated_bytes: snapshot.estimated_bytes,
      display: Arc::new(SessionWindow::new(snapshot.loaded, source)),
    })
  }
}

impl WindowInfo {
  pub fn is_local(&self) -> bool {
    self.reader.is_some()
  }

  pub fn for_viewport(&self, view: &Viewport) -> Self {
    Self {
      event_offset: view.start,
      has_earlier: view.has_earlier,
      ..self.clone()
    }
  }

  /// Blocking journal read. The caller already owns the tail's source image.
  pub fn viewport(&self, tail: &SessionWindow, seek: WindowSeek) -> Result<Viewport, String> {
    let reader = self
      .reader
      .as_ref()
      .and_then(Weak::upgrade)
      .ok_or("Session reader unavailable. Refresh before paging")?;
    reader
      .lock()
      .map_err(|_| "Session reader lock poisoned")?
      .viewport(tail, &self.generation, self.event_offset, seek)
  }

  /// Remote readers use the same selection on the host that owns the journal.
  pub async fn remote_viewport(
    &self,
    connection: &Connection,
    key: String,
    locator: &SessionLocator,
    seek: WindowSeek,
  ) -> Result<Viewport, String> {
    let (snapshot, anchor, next) =
      SessionSubscription::read_window(connection, key, self.generation.clone(), seek).await?;
    if snapshot.loaded.reference.id != locator.session_id || snapshot.loaded.reference.path != locator.source_path {
      return Err("Snapshot page does not belong to this session".into());
    }
    Ok(Viewport {
      display: Arc::new(SessionWindow::new(snapshot.loaded, None)),
      start: snapshot.event_offset,
      anchor,
      has_earlier: snapshot.has_earlier,
      next,
    })
  }
}

impl CommittedWindow {
  /// A view is cheap to clone. It holds the live edge or an independent
  /// bounded page. Absolute positions are scoped to the tail generation.
  pub fn live_view(&self) -> ReadingWindow {
    ReadingWindow::at(
      Viewport {
        display: self.display.clone(),
        start: self.info.event_offset,
        anchor: self.info.event_offset,
        has_earlier: self.info.has_earlier,
        next: None,
      },
      &self.info.generation,
    )
  }

  pub fn read(
    &self,
    provider: Provider,
    cursor: &str,
    previous: Option<&ReadingWindow>,
  ) -> Result<(ReadingWindow, bool), String> {
    self.info.read(provider, cursor, previous, |seek| {
      self.info.viewport(&self.display, seek)
    })
  }
}

/// The canonical cursor is the first *visible* item. A page can include
/// earlier rows used only to assemble cross-boundary tool operations.
#[derive(Clone)]
pub struct ReadingWindow {
  pub view: Viewport,
  pub cursor: String,
}

impl ReadingWindow {
  fn at(view: Viewport, generation: &str) -> Self {
    let cursor = format!("at.{}", history_cursor_at(view.anchor, Some(generation)));
    Self { view, cursor }
  }

  pub fn previous_cursor(&self) -> Option<String> {
    self
      .view
      .has_earlier
      .then(|| self.cursor.trim_start_matches("at.").to_owned())
  }

  pub fn next_cursor(&self, generation: &str) -> Option<String> {
    self
      .view
      .next
      .map(|next| format!("next.{}", history_cursor_at(next, Some(generation))))
  }
}

impl WindowInfo {
  /// Reopening a saved window after replacement returns to the live edge.
  /// An explicit move must instead report the stale cursor to its caller.
  pub fn resume<'a>(info: Option<&Self>, cursor: Option<&'a str>) -> Result<Option<&'a str>, String> {
    let Some(saved) = cursor.and_then(|s| s.strip_prefix("at.")) else {
      return Ok(cursor);
    };
    let (generation, _) = parse_history_cursor(saved)?;
    Ok(cursor.filter(|_| info.is_some_and(|i| i.generation.as_bytes() == generation)))
  }

  pub fn read(
    &self,
    provider: Provider,
    cursor: &str,
    previous: Option<&ReadingWindow>,
    load: impl FnOnce(WindowSeek) -> Result<Viewport, String>,
  ) -> Result<(ReadingWindow, bool), String> {
    let seek = history_seek(cursor, &self.generation)?;
    // Append-only sources cannot modify a sealed page without a generation
    // change. Mutable providers may revise an earlier item in place.
    if matches!(provider, Provider::Codex | Provider::Pi)
      && let Some(previous) = previous
      && previous.cursor == cursor
      && previous.view.next.is_some()
    {
      return Ok((previous.clone(), true));
    }
    Ok((ReadingWindow::at(load(seek)?, &self.generation), false))
  }
}
