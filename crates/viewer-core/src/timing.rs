//! Opt-in stage timings for the local session profiler. Output contains only
//! fixed stage names and elapsed microseconds. Concurrent spans can overlap.
use std::{
  io::Write,
  sync::OnceLock,
  time::{Duration, Instant},
};

pub(crate) struct Stage {
  name: &'static str,
  started: Instant,
}

fn enabled() -> bool {
  static ENABLED: OnceLock<bool> = OnceLock::new();
  *ENABLED.get_or_init(|| std::env::var_os("TOKN_VIEWER_PROFILE").is_some_and(|value| value == "1"))
}

#[must_use]
pub(crate) fn stage(name: &'static str) -> Option<Stage> {
  enabled().then(|| Stage {
    name,
    started: Instant::now(),
  })
}

fn report(name: &str, elapsed: Duration) {
  let _ = writeln!(std::io::stderr().lock(), "viewer-stage {name} {}", elapsed.as_micros());
}

impl Drop for Stage {
  fn drop(&mut self) {
    report(self.name, self.started.elapsed());
  }
}

/// Add the work of multiple batches without emitting a line per batch.
pub(crate) struct Total {
  name: &'static str,
  elapsed: Duration,
}

impl Total {
  pub fn new(name: &'static str) -> Self {
    Self {
      name,
      elapsed: Duration::ZERO,
    }
  }

  pub fn measure<T>(&mut self, action: impl FnOnce() -> T) -> T {
    if !enabled() {
      return action();
    }
    let start = Instant::now();
    let result = action();
    self.elapsed += start.elapsed();
    result
  }
}

impl Drop for Total {
  fn drop(&mut self) {
    if !self.elapsed.is_zero() {
      report(self.name, self.elapsed);
    }
  }
}
