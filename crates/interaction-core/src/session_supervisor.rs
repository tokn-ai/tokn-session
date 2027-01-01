//! Per-session admission gates shared by input, binding and configuration.
//! The runtime manager independently holds native ownership across requests.
use std::{
  collections::HashMap,
  sync::{Arc, Mutex, Weak},
};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

#[derive(Clone, Default)]
pub struct SessionCoordinator {
  gates: Arc<Mutex<HashMap<String, Weak<AsyncMutex<()>>>>>,
}

impl SessionCoordinator {
  pub async fn gate(&self, scope: &str) -> OwnedMutexGuard<()> {
    let gate = {
      let mut gates = self.gates.lock().unwrap_or_else(|error| error.into_inner());
      gates.retain(|_, gate| gate.strong_count() > 0);
      match gates.get(scope).and_then(Weak::upgrade) {
        Some(gate) => gate,
        None => {
          let gate = Arc::new(AsyncMutex::new(()));
          gates.insert(scope.to_owned(), Arc::downgrade(&gate));
          gate
        }
      }
    };
    gate.lock_owned().await
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[tokio::test]
  async fn concurrent_actions_share_only_their_own_session_gate() {
    let coordinator = SessionCoordinator::default();
    let guard = coordinator.gate("first").await;
    let other = coordinator.clone();
    let waiting = other.gate("first");
    tokio::pin!(waiting);
    tokio::select! {
      biased;
      _ = &mut waiting => panic!("a second action entered the same session"),
      _ = other.gate("second") => {}
    }
    drop(guard);
    drop(waiting.await);
    drop(coordinator.gate("third").await);
    assert_eq!(coordinator.gates.lock().unwrap().len(), 1);
  }
}
