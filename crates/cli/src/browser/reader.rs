use super::ensure_browsable_history;
use std::sync::Arc;
use tokio::runtime::Runtime;
use tokn_session_service::{
  local::{LocalFollow, LocalSession},
  reading::{CommittedWindow, ReadingWindow},
};

pub(super) struct Reading<'a> {
  runtime: &'a Runtime,
  selection: LocalSession,
  follow: LocalFollow,
  pub tail: CommittedWindow,
  pub window: ReadingWindow,
  stopped: bool,
}

impl<'a> Reading<'a> {
  pub fn open(runtime: &'a Runtime, selection: LocalSession) -> Result<Self, String> {
    let mut follow = runtime.block_on(crate::reading::with_history(runtime, selection.clone()).follow())?;
    let tail = follow.latest()?;
    ensure_browsable_history(&tail.display)?;
    let window = tail.live_view();
    Ok(Self {
      runtime,
      selection,
      follow,
      tail,
      window,
      stopped: false,
    })
  }

  pub fn live(&self) -> bool {
    Arc::ptr_eq(&self.tail.display, &self.window.view.display)
  }

  pub fn control_state(&self) -> Result<tokn_session_engine::SessionState, String> {
    let latest = self.follow.current()?;
    ensure_browsable_history(&latest.display)?;
    Ok(latest.display.state.clone())
  }

  pub fn latest(&mut self) -> Result<CommittedWindow, String> {
    let latest = self.follow.latest()?;
    ensure_browsable_history(&latest.display)?;
    if latest.display.reference.id != self.tail.display.reference.id
      || latest.display.reference.path != self.tail.display.reference.path
    {
      return Err("The saved session selection changed. Reopen the session before continuing.".into());
    }
    Ok(latest)
  }

  pub fn update(&mut self, selection: Option<usize>) -> Option<Result<bool, String>> {
    if self.stopped || !(self.follow.changed() || self.follow.disconnected()) {
      return None;
    }
    let was_live = self.live();
    let latest = match self.latest() {
      Ok(latest) => latest,
      Err(error) => {
        self.stopped = true;
        return Some(Err(format!("{error}. Press r to reconnect")));
      }
    };
    let reset = latest.info.generation != self.tail.info.generation;
    let follow_live = was_live && selection.is_none_or(|position| position >= latest.info.event_offset);
    if follow_live || reset {
      self.window = latest.live_view();
      self.tail = latest;
      return Some(Ok(reset));
    }
    let result = latest.read(self.selection.provider(), &self.window.cursor, Some(&self.window));
    self.tail = latest;
    match result {
      Ok((window, false)) => {
        self.window = window;
        Some(Ok(false))
      }
      Ok((_, true)) => None,
      Err(error) => Some(Err(error)),
    }
  }

  pub fn refresh(&mut self) -> Result<(), String> {
    if self.stopped || self.follow.disconnected() {
      *self = Self::open(self.runtime, self.selection.clone())?;
    } else {
      self.runtime.block_on(self.follow.refresh());
    }
    Ok(())
  }

  pub fn jump(&mut self) -> Result<(), String> {
    self.tail = self.latest()?;
    self.window = self.tail.live_view();
    Ok(())
  }

  pub fn earlier(&mut self) -> Result<(), String> {
    if let Some(cursor) = self.window.previous_cursor() {
      self.window = self.tail.read(self.selection.provider(), &cursor, None)?.0;
    }
    Ok(())
  }

  pub fn later(&mut self) -> Result<(), String> {
    if let Some(next) = self.window.next_cursor(&self.tail.info.generation) {
      self.window = self.tail.read(self.selection.provider(), &next, None)?.0;
    } else {
      self.jump()?;
    }
    Ok(())
  }
}
