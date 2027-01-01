use super::*;
use std::{fs, future::pending, time::Duration};
use tokio::sync::oneshot;

fn runtime() -> tokio::runtime::Runtime {
  tokio::runtime::Builder::new_current_thread()
    .enable_all()
    .build()
    .unwrap()
}

#[tokio::test]
async fn hidden_tools_preserve_existing_durable_receipts_and_fence_changed_policies() {
  let directory = tempfile::tempdir().unwrap();
  let path = directory.path().join("journal/receipts.sqlite3");
  let target = "verified session identity";
  let mut request = request("prompt");
  request.delivery = Some(crate::DeliveryMode::Queue);
  let old_fingerprint: [u8; 32] = Sha256::digest(br#"["session-input-v2","prompt",[],null,"queue"]"#).into();
  let old_receipt_fingerprint = receipt_fingerprint(&old_fingerprint, false);
  let store = MessageReceiptJournal::new(path.clone());
  store
    .reserve(&request.request_id, target, &old_receipt_fingerprint)
    .unwrap();
  store
    .complete(
      &request.request_id,
      target,
      &old_receipt_fingerprint,
      &receipt(&request.request_id, InputDeliveryStatus::Accepted, "accepted"),
    )
    .unwrap();

  let broker = InputBroker::with_message_receipt_journal(path);
  assert_eq!(
    broker.message_receipt(target, &request).await.unwrap().unwrap().status,
    InputDeliveryStatus::Accepted,
  );
  request.hidden_tools = HiddenTools::new(["WebSearch"]).unwrap();
  assert_eq!(
    broker
      .submit_custom(target, request, async {
        panic!("a changed tool policy must not dispatch")
      })
      .await
      .status,
    InputDeliveryStatus::NotSent,
  );
}

#[test]
fn durable_begin_and_retry_wait_for_the_same_committed_reservation() {
  let directory = tempfile::tempdir().unwrap();
  let broker = InputBroker::with_message_receipt_journal(directory.path().join("journal/receipts.sqlite3"));
  let runtime = tokio::runtime::Builder::new_current_thread()
    .enable_all()
    .max_blocking_threads(1)
    .build()
    .unwrap();
  runtime.block_on(async {
    let (blocking_started, entered) = oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    // Hold the only blocking worker so the broker can reserve its memory lane
    // and cannot reach the durable commit yet.
    let worker = tokio::task::spawn_blocking(move || {
      blocking_started.send(()).unwrap();
      blocked.recv().unwrap();
    });
    entered.await.unwrap();
    let input = request("local reservation");
    let mut alias = input.clone();
    alias.request_id = uuid::Uuid::parse_str(&input.request_id).unwrap().simple().to_string();
    let target = "verified target";
    let mut first = Box::pin(broker.begin_custom(target, input.clone(), pending()));
    let mut retry =
      Box::pin(broker.begin_custom(target, alias, async { panic!("the pending retry must not dispatch") }));
    let mut observed = Box::pin(broker.message_receipt(target, &input));
    tokio::select! {
      biased;
      _ = &mut first => panic!("begin published an uncommitted reservation"),
      _ = &mut retry => panic!("retry published an uncommitted reservation"),
      _ = &mut observed => panic!("lookup published an uncommitted reservation"),
      _ = tokio::task::yield_now() => {}
    }
    assert!(broker.retained_message_receipt(target, &input).is_none());
    release.send(()).unwrap();
    worker.await.unwrap();
    let (first, retry, observed) =
      tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(first, retry, observed) })
        .await
        .unwrap();
    assert_eq!(first.status, InputDeliveryStatus::Pending);
    assert_eq!(retry.status, InputDeliveryStatus::Pending);
    assert_eq!(observed.unwrap().unwrap().status, InputDeliveryStatus::Pending);
  });
}

#[test]
fn durable_input_reservation_survives_runtime_loss_without_replay() {
  for queue in [false, true] {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("journal/receipts.sqlite3");
    let target = "verified session identity";
    let mut input = request("private original prompt");
    input.delivery = queue.then_some(crate::DeliveryMode::Queue);
    let mut alias = input.clone();
    alias.request_id = uuid::Uuid::parse_str(&input.request_id).unwrap().simple().to_string();
    let mut changed = alias.clone();
    changed.text = "conflicting private prompt".into();
    let control = request("volatile control");

    let first_runtime = runtime();
    first_runtime.block_on(async {
      let broker = InputBroker::with_message_receipt_journal(path.clone());
      let (dispatched, entered) = oneshot::channel();
      let store = MessageReceiptJournal::new(path.clone());
      let original = input.clone();
      let dispatch = async move {
        let reserved = tokio::task::spawn_blocking(move || {
          store.lookup(&original.request_id, target, &request_fingerprint(&original, false))
        })
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        assert_eq!(reserved.status, InputDeliveryStatus::Unknown);
        dispatched.send(()).unwrap();
        pending().await
      };
      let begin = if queue {
        broker.begin_native_queue(target, input.clone(), dispatch).await
      } else {
        broker.begin_custom(target, input.clone(), dispatch).await
      };
      assert_eq!(begin.status, InputDeliveryStatus::Pending);
      tokio::time::timeout(Duration::from_secs(5), entered)
        .await
        .unwrap()
        .unwrap();

      let receipt = broker
        .message_receipt_by_fingerprint(target, &alias.request_id, &input_fingerprint(&input))
        .await
        .unwrap()
        .unwrap();
      assert_eq!(receipt.status, InputDeliveryStatus::Pending);
      assert_eq!(receipt.request_id, alias.request_id);
      let duplicate = if queue {
        broker
          .submit_native_queue(target, alias.clone(), async {
            panic!("a spelling alias must not dispatch")
          })
          .await
      } else {
        broker
          .submit_custom(target, alias.clone(), async {
            panic!("a spelling alias must not dispatch")
          })
          .await
      };
      assert_eq!(duplicate.status, InputDeliveryStatus::Pending);
      assert_eq!(duplicate.request_id, alias.request_id);
      assert!(broker.begin_configuration_change(target).is_err());
      assert_eq!(
        broker
          .submit_control(target, control.clone(), async { Ok(Admission::Accepted) })
          .await
          .status,
        InputDeliveryStatus::Accepted
      );
      assert!(
        broker
          .message_receipt_by_fingerprint(target, &control.request_id, &input_fingerprint(&control))
          .await
          .unwrap()
          .is_none()
      );
    });
    drop(first_runtime);

    runtime().block_on(async {
      let broker = InputBroker::with_message_receipt_journal(path);
      assert!(broker.retained_control_receipt(target, &control).is_none());
      assert_eq!(
        broker.message_receipt(target, &changed).await.unwrap().unwrap().status,
        InputDeliveryStatus::NotSent
      );
      let conflicting = async { panic!("the request ID is reserved for the original input") };
      let mismatch = if queue {
        broker.submit_native_queue(target, changed.clone(), conflicting).await
      } else {
        broker.submit_custom(target, changed.clone(), conflicting).await
      };
      assert_eq!(mismatch.status, InputDeliveryStatus::NotSent);
      assert!(
        broker
          .message_receipt_by_fingerprint(target, &input.request_id, &input_fingerprint(&changed))
          .await
          .unwrap()
          .is_none()
      );
      assert_eq!(
        broker.message_receipt(target, &input).await.unwrap().unwrap().status,
        InputDeliveryStatus::Unknown
      );
      let replay = async { panic!("an abandoned durable reservation must never replay") };
      let receipt = if queue {
        broker.begin_native_queue(target, alias.clone(), replay).await
      } else {
        broker.begin_custom(target, alias.clone(), replay).await
      };
      assert_eq!(receipt.status, InputDeliveryStatus::Unknown);
      assert_eq!(receipt.request_id, alias.request_id);
    });
  }
}

#[tokio::test]
async fn durable_completed_outcomes_are_passive_and_do_not_store_private_payloads() {
  let directory = tempfile::tempdir().unwrap();
  let path = directory.path().join("journal/receipts.sqlite3");
  let broker = InputBroker::with_message_receipt_journal(path.clone());
  let target = "private source path";
  let accepted = request("private accepted text");
  let denied = request("private rejected text");
  let diagnostic = "private provider diagnostic";
  assert_eq!(
    broker
      .submit_custom(target, accepted.clone(), async { Ok(Admission::Started) })
      .await
      .status,
    InputDeliveryStatus::Accepted
  );
  assert_eq!(
    broker
      .submit_custom(target, denied.clone(), async move {
        Err(DeliveryError::not_sent(diagnostic))
      })
      .await
      .status,
    InputDeliveryStatus::NotSent
  );
  drop(broker);

  let reopened = InputBroker::with_message_receipt_journal(path.clone());
  for (input, status) in [
    (&accepted, InputDeliveryStatus::Accepted),
    (&denied, InputDeliveryStatus::NotSent),
  ] {
    let digest = input_fingerprint(input);
    let receipt = reopened
      .message_receipt_by_fingerprint(target, &input.request_id, &digest)
      .await
      .unwrap()
      .unwrap();
    assert_eq!(receipt.status, status);
    assert!(!receipt.message.contains(diagnostic));
    assert!(
      reopened
        .message_receipt_by_fingerprint("different verified session", &input.request_id, &digest)
        .await
        .unwrap()
        .is_none()
    );
    assert_eq!(
      reopened
        .submit_custom(target, input.clone(), async {
          panic!("the durable terminal receipt must not dispatch")
        })
        .await
        .status,
      status
    );
  }
  let contents = fs::read(path).unwrap();
  for value in [target, &accepted.text, &denied.text, diagnostic] {
    assert!(!contents.windows(value.len()).any(|window| window == value.as_bytes()));
  }
}

#[tokio::test]
async fn durable_reservation_and_terminal_storage_faults_fail_closed() {
  let directory = tempfile::tempdir().unwrap();
  let path = directory.path().join("journal/receipts.sqlite3");
  drop(tokn_session_storage::acquire_private_lock(&directory.path().join("journal/test.lock")).unwrap());
  let target = "verified target";
  let input = request("first");
  fs::create_dir(&path).unwrap();
  let unusable = InputBroker::with_message_receipt_journal(path.clone());
  assert!(unusable.message_receipt(target, &input).await.is_err());
  assert_eq!(
    unusable
      .begin_custom(target, input.clone(), async {
        panic!("bad durable storage must prevent dispatch")
      })
      .await
      .status,
    InputDeliveryStatus::Unknown
  );
  assert!(unusable.message_receipt(target, &input).await.is_err());
  assert!(unusable.begin_configuration_change(target).is_ok());

  fs::remove_dir(&path).unwrap();
  let broker = InputBroker::with_message_receipt_journal(path.clone());
  let backup = directory.path().join("saved-reservation.sqlite3");
  let receipt = broker
    .submit_custom(target, input.clone(), {
      let path = path.clone();
      let backup = backup.clone();
      async move {
        fs::rename(&path, backup).unwrap();
        fs::create_dir(&path).unwrap();
        Ok(Admission::Accepted)
      }
    })
    .await;
  assert_eq!(receipt.status, InputDeliveryStatus::Unknown);
  assert!(broker.begin_configuration_change(target).is_err());
  fs::remove_dir(&path).unwrap();
  fs::rename(backup, &path).unwrap();
  let restarted = InputBroker::with_message_receipt_journal(path);
  assert_eq!(
    restarted
      .submit_custom(target, input, async {
        panic!("failed checkpoint leaves a durable reservation")
      })
      .await
      .status,
    InputDeliveryStatus::Unknown
  );
}

#[tokio::test]
async fn durable_unknown_outlives_volatile_receipt_eviction() {
  let directory = tempfile::tempdir().unwrap();
  let path = directory.path().join("journal/receipts.sqlite3");
  let broker = InputBroker::with_message_receipt_journal(path);
  broker.state.lock().unwrap().receipts = ReceiptLedger::new(1);
  let target = "verified target";
  let interrupted = request("input with uncertain response");
  let newer = request("new input");
  assert_eq!(
    broker
      .submit_custom(target, interrupted.clone(), async {
        Err(DeliveryError::uncertain("fixture"))
      })
      .await
      .status,
    InputDeliveryStatus::Unknown
  );
  assert_eq!(
    broker
      .submit_custom(target, newer, async { Ok(Admission::Accepted) })
      .await
      .status,
    InputDeliveryStatus::Accepted
  );
  assert!(broker.retained_message_receipt(target, &interrupted).is_none());
  assert!(broker.begin_configuration_change(target).is_err());
  assert_eq!(
    broker
      .message_receipt(target, &interrupted)
      .await
      .unwrap()
      .unwrap()
      .status,
    InputDeliveryStatus::Unknown
  );
  assert_eq!(
    broker
      .submit_custom(target, interrupted, async {
        panic!("the durable uncertain input remains reserved")
      })
      .await
      .status,
    InputDeliveryStatus::Unknown
  );
}
