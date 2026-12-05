use crate::TestResult;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::broadcast;
use tokn_interaction_core::RuntimeEvent;

const CAPACITY: usize = 256;

/// Independent fixture queues for the raw coordinator and the interaction service.
pub struct SplitEventRings {
  coordinator: broadcast::Sender<RuntimeEvent>,
  service: broadcast::Sender<RuntimeEvent>,
  subscriptions: AtomicUsize,
}

impl Default for SplitEventRings {
  fn default() -> Self {
    Self {
      coordinator: broadcast::channel(CAPACITY).0,
      service: broadcast::channel(CAPACITY).0,
      subscriptions: AtomicUsize::new(0),
    }
  }
}

impl SplitEventRings {
  pub fn subscribe(&self) -> broadcast::Receiver<RuntimeEvent> {
    // RuntimeCoordinator subscribes before registering the adapter with
    // InteractionService. A change to that ordering needs a fixture update.
    match self.subscriptions.fetch_add(1, Ordering::Relaxed) {
      0 => self.coordinator.subscribe(),
      1 => self.service.subscribe(),
      _ => panic!("Unexpected subscription to the fixture adapter"),
    }
  }

  pub fn forward(&self, event: RuntimeEvent) -> bool {
    let _ = self.coordinator.send(event.clone());
    self.service.send(event).is_ok()
  }

  /// Call on a current-thread runtime so the coordinator cannot read its
  /// queued events until the burst has overrun its cursor.
  pub fn overflow_coordinator(&self, witness: &RuntimeEvent) -> TestResult {
    assert_eq!(
      tokio::runtime::Handle::current().runtime_flavor(),
      tokio::runtime::RuntimeFlavor::CurrentThread
    );
    let mut coordinator = self.coordinator.subscribe();
    let mut service = self.service.subscribe();
    assert_eq!(self.coordinator.receiver_count(), 2);
    assert_eq!(self.service.receiver_count(), 2);
    for _ in 0..=CAPACITY {
      self.coordinator.send(witness.clone())?;
    }
    assert!(matches!(
      coordinator.try_recv(),
      Err(broadcast::error::TryRecvError::Lagged(1))
    ));
    assert!(matches!(service.try_recv(), Err(broadcast::error::TryRecvError::Empty)));
    Ok(())
  }
}
