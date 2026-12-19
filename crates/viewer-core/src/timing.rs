//! Opt-in stage timings for the local session profiler. Output contains only
//! fixed stage names and elapsed microseconds. Concurrent spans can overlap.
use std::{io::Write, sync::OnceLock, time::Instant};

pub(crate) struct Stage {
  name: &'static str,
  started: Instant,
}

#[must_use]
pub(crate) fn stage(name: &'static str) -> Option<Stage> {
  static ENABLED: OnceLock<bool> = OnceLock::new();
  ENABLED
    .get_or_init(|| std::env::var_os("TOKN_VIEWER_PROFILE").is_some_and(|value| value == "1"))
    .then(|| Stage {
      name,
      started: Instant::now(),
    })
}

impl Drop for Stage {
  fn drop(&mut self) {
    let elapsed = self.started.elapsed().as_micros();
    let _ = writeln!(std::io::stderr().lock(), "viewer-stage {} {elapsed}", self.name);
  }
}
