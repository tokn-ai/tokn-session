use super::*;
use std::{
  process::{Command, Stdio},
  sync::{Arc, Barrier},
};

const SCOPE: &str = "private native route /fictional/project";
const FINGERPRINT: [u8; 32] = [12; 32];
const CRASH_PATH: &str = "TOKN_INPUT_JOURNAL_TEST_ROLLBACK_PATH";
const ABRUPT_EXIT: i32 = 43;

fn journal(home: &Path) -> MessageReceiptJournal {
  MessageReceiptJournal::new(home.join("input-receipts/receipts.sqlite3"))
}

#[test]
fn exact_receipt_survives_reopen_without_storing_diagnostics() {
  let home = tempfile::tempdir().unwrap();
  let store = journal(home.path());
  let id = Uuid::new_v4().to_string();
  assert!(store.lookup(&id, SCOPE, &FINGERPRINT).unwrap().is_none());
  assert!(!store.path.parent().unwrap().exists());
  assert!(matches!(
    store.reserve(&id, SCOPE, &FINGERPRINT).unwrap(),
    ReceiptAdmission::New
  ));
  drop(store);

  let reopened = journal(home.path());
  let unresolved = reopened.lookup(&id, SCOPE, &FINGERPRINT).unwrap().unwrap();
  assert_eq!(unresolved.status, InputDeliveryStatus::Unknown);
  assert!(
    matches!(reopened.reserve(&id, SCOPE, &FINGERPRINT).unwrap(), ReceiptAdmission::Replay(previous)
    if previous.status == InputDeliveryStatus::Unknown)
  );
  assert_eq!(
    reopened.lookup(&id, "different", &FINGERPRINT).unwrap_err(),
    JournalError::Conflict
  );
  assert_eq!(
    reopened.reserve(&id, SCOPE, &[99; 32]).unwrap_err(),
    JournalError::Conflict
  );

  let mut accepted = Outcome::Accepted.response(&id);
  accepted.message = "private provider diagnostic with path and user prompt".into();
  reopened.complete(&id, SCOPE, &FINGERPRINT, &accepted).unwrap();
  reopened.complete(&id, SCOPE, &FINGERPRINT, &accepted).unwrap();
  accepted.status = InputDeliveryStatus::NotSent;
  assert_eq!(
    reopened.complete(&id, SCOPE, &FINGERPRINT, &accepted),
    Err(JournalError::Conflict)
  );
  drop(reopened);

  let reopened = journal(home.path());
  let known = reopened.lookup(&id, SCOPE, &FINGERPRINT).unwrap().unwrap();
  assert_eq!(known.status, InputDeliveryStatus::Accepted);
  assert_eq!(known.request_id, id);
  assert_eq!(known.message, "Agent accepted the input.");
  assert!(known.model_result.is_none());
  let bytes = fs::read(reopened.path).unwrap();
  for private in [SCOPE, accepted.message.as_str()] {
    assert!(!bytes.windows(private.len()).any(|slice| slice == private.as_bytes()));
  }
}

#[test]
fn concurrent_reservations_return_one_new_and_one_unknown() {
  let home = tempfile::tempdir().unwrap();
  let id = Uuid::new_v4().to_string();
  let barrier = Arc::new(Barrier::new(2));
  let submit = || {
    let store = journal(home.path());
    let id = id.clone();
    let barrier = barrier.clone();
    std::thread::spawn(move || {
      barrier.wait();
      store.reserve(&id, SCOPE, &FINGERPRINT)
    })
  };
  let first = submit();
  let second = submit();
  let first = first.join();
  let second = second.join();
  let results = [first.unwrap().unwrap(), second.unwrap().unwrap()];
  assert_eq!(
    results
      .iter()
      .filter(|receipt| matches!(receipt, ReceiptAdmission::New))
      .count(),
    1
  );
  assert!(
    results
      .iter()
      .any(|receipt| matches!(receipt, ReceiptAdmission::Replay(previous)
    if previous.status == InputDeliveryStatus::Unknown))
  );
}

#[test]
fn a_reservation_waits_for_a_held_sidecar_past_the_sqlite_busy_timeout() {
  let home = tempfile::tempdir().unwrap();
  let store = journal(home.path());
  let path = store.path.parent().unwrap().join(".receipt-journal.lock");
  let holder = lock_database(&path).unwrap();
  let (contended, wait_for_contention) = std::sync::mpsc::channel();
  let writer = std::thread::spawn(move || {
    assert!(tokn_session_storage::try_acquire_private_lock(&path).unwrap().is_none());
    contended.send(()).unwrap();
    store.reserve(&Uuid::new_v4().to_string(), SCOPE, &FINGERPRINT)
  });
  wait_for_contention.recv().unwrap();
  std::thread::sleep(SQLITE_BUSY_WAIT + Duration::from_millis(100));
  drop(holder);
  assert!(matches!(writer.join().unwrap().unwrap(), ReceiptAdmission::New));
}

#[test]
fn corrupt_or_foreign_state_is_never_replaced() {
  let home = tempfile::tempdir().unwrap();
  let store = journal(home.path());
  let id = Uuid::new_v4().to_string();
  assert!(matches!(
    store.reserve(&id, SCOPE, &FINGERPRINT).unwrap(),
    ReceiptAdmission::New
  ));
  let mut bytes = fs::read(&store.path).unwrap();
  bytes[68] ^= 0xff;
  fs::write(&store.path, &bytes).unwrap();
  assert_eq!(
    store.reserve(&id, SCOPE, &FINGERPRINT).unwrap_err(),
    JournalError::Unavailable
  );
  assert_eq!(
    store.lookup(&id, SCOPE, &FINGERPRINT).unwrap_err(),
    JournalError::Unavailable
  );
  assert_eq!(fs::read(&store.path).unwrap(), bytes);

  bytes[68] ^= 0xff;
  fs::write(&store.path, bytes).unwrap();
  let connection = open_sqlite(&store.path.canonicalize().unwrap()).unwrap();
  connection
    .execute("CREATE TABLE foreign_state (data TEXT)", [])
    .unwrap();
  drop(connection);
  assert_eq!(
    store.lookup(&id, SCOPE, &FINGERPRINT).unwrap_err(),
    JournalError::Unavailable
  );
  assert_eq!(
    store.reserve(&id, SCOPE, &FINGERPRINT).unwrap_err(),
    JournalError::Unavailable
  );
}

#[cfg(unix)]
#[test]
fn rejects_unsafe_modes_links_and_stray_rollback_state() {
  use std::os::unix::fs::{PermissionsExt, symlink};

  let home = tempfile::tempdir().unwrap();
  let store = journal(home.path());
  let id = Uuid::new_v4().to_string();
  assert!(matches!(
    store.reserve(&id, SCOPE, &FINGERPRINT).unwrap(),
    ReceiptAdmission::New
  ));
  assert_eq!(fs::metadata(&store.path).unwrap().permissions().mode() & 0o777, 0o600);
  let parent = store.path.parent().unwrap();
  assert_eq!(fs::metadata(parent).unwrap().permissions().mode() & 0o777, 0o700);

  fs::set_permissions(parent, fs::Permissions::from_mode(0o755)).unwrap();
  assert_eq!(
    store.reserve(&id, SCOPE, &FINGERPRINT).unwrap_err(),
    JournalError::Unavailable
  );
  assert_eq!(fs::metadata(parent).unwrap().permissions().mode() & 0o777, 0o755);
  fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).unwrap();

  let link = parent.join("other.sqlite3");
  fs::hard_link(&store.path, &link).unwrap();
  assert_eq!(
    store.lookup(&id, SCOPE, &FINGERPRINT).unwrap_err(),
    JournalError::Unavailable
  );
  fs::remove_file(&link).unwrap();
  fs::rename(&store.path, &link).unwrap();
  symlink(&link, &store.path).unwrap();
  assert_eq!(
    store.lookup(&id, SCOPE, &FINGERPRINT).unwrap_err(),
    JournalError::Unavailable
  );
  fs::remove_file(&store.path).unwrap();
  fs::rename(&link, parent.join("receipts.sqlite3-journal")).unwrap();
  assert_eq!(
    store.lookup(&id, SCOPE, &FINGERPRINT).unwrap_err(),
    JournalError::Unavailable
  );
  assert_eq!(
    store.reserve(&id, SCOPE, &FINGERPRINT).unwrap_err(),
    JournalError::Unavailable
  );
  assert!(!store.path.exists());
}

#[test]
fn interrupted_sqlite_write_recovers_the_committed_reservation() {
  let home = tempfile::tempdir().unwrap();
  let store = journal(home.path());
  let id = Uuid::from_u128(1).to_string();
  assert!(matches!(
    store.reserve(&id, SCOPE, &FINGERPRINT).unwrap(),
    ReceiptAdmission::New
  ));
  let process = Command::new(std::env::current_exe().unwrap())
    .args([
      "--exact",
      "admission::journal::tests::uncommitted_sqlite_writer",
      "--nocapture",
    ])
    .env(CRASH_PATH, store.path.canonicalize().unwrap())
    .stdin(Stdio::null())
    .output()
    .unwrap();
  assert_eq!(
    process.status.code(),
    Some(ABRUPT_EXIT),
    "{}",
    String::from_utf8_lossy(&process.stderr)
  );
  let rollback = store.path.with_file_name("receipts.sqlite3-journal");
  let mut hot_header = [0; 8];
  File::open(&rollback).unwrap().read_exact(&mut hot_header).unwrap();
  assert_eq!(hot_header, [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7]);
  assert_eq!(
    store.lookup(&id, SCOPE, &FINGERPRINT).unwrap().unwrap().status,
    InputDeliveryStatus::Unknown
  );
  let rolled_back_id = Uuid::from_u128(2).to_string();
  assert!(store.lookup(&rolled_back_id, SCOPE, &FINGERPRINT).unwrap().is_none());
  assert!(!rollback.exists());
}

#[test]
fn uncommitted_sqlite_writer() {
  let Some(path) = std::env::var_os(CRASH_PATH) else {
    return;
  };
  let mut connection = open_sqlite(Path::new(&path)).unwrap();
  connection.pragma_update(None, "cache_size", 2).unwrap();
  let transaction = connection
    .transaction_with_behavior(TransactionBehavior::Immediate)
    .unwrap();
  let owner = Identity::new(&Uuid::from_u128(1).to_string(), SCOPE, &FINGERPRINT).unwrap();
  transaction
    .execute(
      "UPDATE input_receipts SET outcome = ?2 WHERE request_id = ?1",
      params![owner.id.as_bytes(), Outcome::NotSent as u8],
    )
    .unwrap();
  // Force modified SQLite pages to spill while the transaction is still open.
  {
    let mut insert = transaction
      .prepare("INSERT INTO input_receipts (request_id, scope, fingerprint, outcome) VALUES (?1, ?2, ?3, 1)")
      .unwrap();
    for native_id in 2..1024 {
      insert
        .execute(params![
          Uuid::from_u128(native_id).as_bytes(),
          owner.scope,
          owner.fingerprint
        ])
        .unwrap();
    }
  }
  // Terminate the test subprocess without Rust destructors or SQLite cleanup.
  std::process::exit(ABRUPT_EXIT);
}
