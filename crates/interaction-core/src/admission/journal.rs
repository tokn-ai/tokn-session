//! Durable, private SDK message admission receipts.
//!
//! Each UUID is retained until the owner explicitly removes the journal.
//! Once reserved, an unknown native outcome cannot become eligible to send again.
use super::{InputDeliveryStatus, SubmitSessionInputResponse};
use crate::ReceiptAdmission;
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, TransactionBehavior, limits::Limit, params};
use sha2::{Digest, Sha256};
use std::{
  fs::{self, File, Metadata, OpenOptions},
  io::{self, Read},
  path::{Path, PathBuf},
  time::{Duration, Instant},
};
use uuid::Uuid;

const APPLICATION_ID: u32 = u32::from_be_bytes(*b"TKIR");
const SCHEMA_VERSION: u32 = 1;
// A first writer may hold the sidecar across database initialization and
// several durable writes, including full disk flushes on macOS.
const SIDECAR_LOCK_WAIT: Duration = Duration::from_secs(2);
const SQLITE_BUSY_WAIT: Duration = Duration::from_millis(250);
const SCHEMA: &str = "CREATE TABLE input_receipts (
  request_id BLOB PRIMARY KEY CHECK(length(request_id) = 16),
  scope BLOB NOT NULL CHECK(length(scope) = 32),
  fingerprint BLOB NOT NULL CHECK(length(fingerprint) = 32),
  outcome INTEGER NOT NULL CHECK(outcome BETWEEN 0 AND 3)
) STRICT, WITHOUT ROWID";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum JournalError {
  Conflict,
  Unavailable,
  Full,
}

impl JournalError {
  // Exhaustion before reading prior evidence cannot establish NotSent.
  fn before_observing_receipt(self) -> Self {
    match self {
      Self::Full => Self::Unavailable,
      other => other,
    }
  }
}

impl From<rusqlite::Error> for JournalError {
  fn from(error: rusqlite::Error) -> Self {
    if error.sqlite_error_code() == Some(ErrorCode::DiskFull) {
      Self::Full
    } else {
      Self::Unavailable
    }
  }
}

impl From<io::Error> for JournalError {
  fn from(_: io::Error) -> Self {
    Self::Unavailable
  }
}

fn write_error(error: io::Error) -> JournalError {
  match error.kind() {
    io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => JournalError::Full,
    _ => JournalError::Unavailable,
  }
}

#[derive(Clone)]
pub(super) struct MessageReceiptJournal {
  path: PathBuf,
}

#[derive(Clone, Copy, Eq, PartialEq)]
#[repr(u8)]
enum Outcome {
  Reserved = 0,
  Accepted = 1,
  NotSent = 2,
  Unknown = 3,
}

impl Outcome {
  fn decode(value: u8) -> Result<Self, JournalError> {
    match value {
      0 => Ok(Self::Reserved),
      1 => Ok(Self::Accepted),
      2 => Ok(Self::NotSent),
      3 => Ok(Self::Unknown),
      _ => Err(JournalError::Unavailable),
    }
  }

  fn terminal(status: InputDeliveryStatus) -> Result<Self, JournalError> {
    match status {
      InputDeliveryStatus::Accepted => Ok(Self::Accepted),
      InputDeliveryStatus::NotSent => Ok(Self::NotSent),
      InputDeliveryStatus::Unknown => Ok(Self::Unknown),
      InputDeliveryStatus::Pending => Err(JournalError::Conflict),
    }
  }

  fn response(self, request_id: &str) -> SubmitSessionInputResponse {
    let (status, message) = match self {
      Self::Accepted => (InputDeliveryStatus::Accepted, "Agent accepted the input."),
      Self::NotSent => (InputDeliveryStatus::NotSent, "The input was not sent."),
      Self::Reserved | Self::Unknown => (
        InputDeliveryStatus::Unknown,
        "The original input may have been sent. Check the conversation before sending a new message.",
      ),
    };
    SubmitSessionInputResponse {
      request_id: request_id.to_owned(),
      status,
      message: message.into(),
      model_result: None,
    }
  }
}

struct Identity {
  id: Uuid,
  scope: [u8; 32],
  fingerprint: [u8; 32],
}

impl Identity {
  fn new(request_id: &str, scope: &str, fingerprint: &[u8; 32]) -> Result<Self, JournalError> {
    let id = Uuid::parse_str(request_id).map_err(|_| JournalError::Conflict)?;
    let mut digest = Sha256::new();
    digest.update(b"tokn-sdk-input-target-v1\0");
    digest.update(scope.as_bytes());
    Ok(Self {
      id,
      scope: digest.finalize().into(),
      fingerprint: *fingerprint,
    })
  }

  fn outcome(&self, connection: &Connection) -> Result<Option<Outcome>, JournalError> {
    let row = connection
      .query_row(
        "SELECT scope, fingerprint, outcome FROM input_receipts WHERE request_id = ?1",
        params![self.id.as_bytes()],
        |row| {
          Ok((
            row.get::<_, [u8; 32]>(0)?,
            row.get::<_, [u8; 32]>(1)?,
            row.get::<_, u8>(2)?,
          ))
        },
      )
      .optional()?;
    let Some((scope, fingerprint, outcome)) = row else {
      return Ok(None);
    };
    if scope != self.scope || fingerprint != self.fingerprint {
      return Err(JournalError::Conflict);
    }
    Outcome::decode(outcome).map(Some)
  }
}

impl MessageReceiptJournal {
  /// Use an absolute database path in a dedicated private directory.
  pub(super) fn new(path: PathBuf) -> Self {
    Self { path }
  }

  /// Read an exact existing receipt. An interrupted reservation remains Unknown.
  ///
  /// A read never creates a database. SQLite may recover its own interrupted
  /// transaction after the existing file's app ID and schema version are authenticated.
  pub(super) fn lookup(
    &self,
    request_id: &str,
    scope: &str,
    fingerprint: &[u8; 32],
  ) -> Result<Option<SubmitSessionInputResponse>, JournalError> {
    let identity = Identity::new(request_id, scope, fingerprint)?;
    let Some(database) = self.open(false)? else {
      return Ok(None);
    };
    let outcome = identity.outcome(&database.connection)?;
    database.verify()?;
    Ok(outcome.map(|outcome| outcome.response(request_id)))
  }

  /// Claim a request before native dispatch. Only a durably committed insert
  /// returns New. A crash after commit conservatively leaves an Unknown receipt.
  pub(super) fn reserve(
    &self,
    request_id: &str,
    scope: &str,
    fingerprint: &[u8; 32],
  ) -> Result<ReceiptAdmission<SubmitSessionInputResponse>, JournalError> {
    let identity = Identity::new(request_id, scope, fingerprint)?;
    let mut database = self.open(true)?.ok_or(JournalError::Unavailable)?;
    let transaction = database
      .connection
      .transaction_with_behavior(TransactionBehavior::Immediate)
      .map_err(|error| JournalError::from(error).before_observing_receipt())?;
    if let Some(previous) = identity
      .outcome(&transaction)
      .map_err(JournalError::before_observing_receipt)?
    {
      drop(transaction);
      database.verify().map_err(JournalError::before_observing_receipt)?;
      return Ok(ReceiptAdmission::Replay(previous.response(request_id)));
    }
    transaction.execute(
      "INSERT INTO input_receipts (request_id, scope, fingerprint, outcome) VALUES (?1, ?2, ?3, ?4)",
      params![
        identity.id.as_bytes(),
        identity.scope,
        identity.fingerprint,
        Outcome::Reserved as u8
      ],
    )?;
    transaction.commit()?;
    database.sync_and_verify()?;
    Ok(ReceiptAdmission::New)
  }

  /// Settle a previously reserved identity. Repeating the same terminal state
  /// is harmless. A conflicting terminal state cannot erase the prior evidence.
  pub(super) fn complete(
    &self,
    request_id: &str,
    scope: &str,
    fingerprint: &[u8; 32],
    response: &SubmitSessionInputResponse,
  ) -> Result<(), JournalError> {
    let identity = Identity::new(request_id, scope, fingerprint)?;
    if Uuid::parse_str(&response.request_id).ok() != Some(identity.id) {
      return Err(JournalError::Conflict);
    }
    let outcome = Outcome::terminal(response.status)?;
    let mut database = self.open(false)?.ok_or(JournalError::Unavailable)?;
    let transaction = database
      .connection
      .transaction_with_behavior(TransactionBehavior::Immediate)?;
    match identity.outcome(&transaction)? {
      Some(previous) if previous == outcome => {
        drop(transaction);
        return database.verify();
      }
      Some(Outcome::Reserved) => {}
      _ => return Err(JournalError::Conflict),
    }
    transaction.execute(
      "UPDATE input_receipts SET outcome = ?2 WHERE request_id = ?1",
      params![identity.id.as_bytes(), outcome as u8],
    )?;
    transaction.commit()?;
    database.sync_and_verify()
  }

  fn open(&self, create: bool) -> Result<Option<Database>, JournalError> {
    if !self.path.is_absolute() {
      return Err(JournalError::Unavailable);
    }
    let parent = self.path.parent().ok_or(JournalError::Unavailable)?;
    let name = self.path.file_name().ok_or(JournalError::Unavailable)?;
    if let Some(directory) = metadata(parent)? {
      validate_directory(&directory)?;
    } else if !create {
      return Ok(None);
    }
    if !create && metadata(&self.path)?.is_none() {
      validate_sidecars(&self.path, false)?;
      return Ok(None);
    }

    // SQLite POSIX locks can be discarded by closing a separate fd in the
    // same process. This sidecar lock also serializes our raw header checks.
    let lock = lock_database(&parent.join(".receipt-journal.lock"))?;
    let directory = fs::canonicalize(parent)?;
    let directory_identity = metadata(parent)?.ok_or(JournalError::Unavailable)?;
    validate_directory(&directory_identity)?;
    verify_path(&directory, &directory_identity, validate_directory)?;
    let path = directory.join(name);
    let file_identity = match metadata(&path)? {
      Some(identity) => identity,
      None if create => {
        validate_sidecars(&path, false)?;
        initialize(&path)?;
        metadata(&path)?.ok_or(JournalError::Unavailable)?
      }
      None => {
        validate_sidecars(&path, false)?;
        return Ok(None);
      }
    };
    validate_file(&file_identity)?;
    validate_sidecars(&path, true)?;
    verify_header(&path, &file_identity)?;
    let connection = open_sqlite(&path).map_err(JournalError::before_observing_receipt)?;
    verify_schema(&connection).map_err(JournalError::before_observing_receipt)?;
    let database = Database {
      connection,
      path,
      file_identity,
      directory_identity,
      _lock: lock,
    };
    database.verify().map_err(JournalError::before_observing_receipt)?;
    Ok(Some(database))
  }
}

struct Database {
  connection: Connection,
  path: PathBuf,
  file_identity: Metadata,
  directory_identity: Metadata,
  _lock: JournalLock,
}

impl Database {
  fn verify(&self) -> Result<(), JournalError> {
    self._lock.verify()?;
    verify_path(
      self.path.parent().ok_or(JournalError::Unavailable)?,
      &self.directory_identity,
      validate_directory,
    )?;
    verify_path(&self.path, &self.file_identity, validate_file)?;
    validate_sidecars(&self.path, true)
  }

  fn sync_and_verify(&self) -> Result<(), JournalError> {
    sync_parent(&self.path)?;
    // Sync publishing the dedicated directory as well. Retrying after an
    // interrupted initialization may find an already-created database.
    sync_parent(self.path.parent().ok_or(JournalError::Unavailable)?)?;
    self.verify()
  }
}

struct JournalLock {
  file: File,
  path: PathBuf,
  identity: Metadata,
}

impl JournalLock {
  fn verify(&self) -> Result<(), JournalError> {
    verify_path(&self.path, &self.identity, validate_file)
  }
}

impl Drop for JournalLock {
  fn drop(&mut self) {
    // Do not let a native process inheriting an open file description delay unlock.
    let _ = self.file.unlock();
  }
}

fn lock_database(path: &Path) -> Result<JournalLock, JournalError> {
  let deadline = Instant::now() + SIDECAR_LOCK_WAIT;
  loop {
    match tokn_session_storage::try_acquire_private_lock(path).map_err(|_| JournalError::Unavailable)? {
      Some(file) => {
        let identity = file.metadata()?;
        let lock = JournalLock {
          file,
          path: path.to_owned(),
          identity,
        };
        lock.verify()?;
        return Ok(lock);
      }
      None if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
      None => return Err(JournalError::Unavailable),
    }
  }
}

fn initialize(path: &Path) -> Result<(), JournalError> {
  let parent = path.parent().ok_or(JournalError::Unavailable)?;
  let temporary = tempfile::NamedTempFile::new_in(parent).map_err(write_error)?;
  let mut connection = open_sqlite(temporary.path())?;
  let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
  transaction.execute(SCHEMA, [])?;
  transaction.pragma_update(None, "application_id", APPLICATION_ID)?;
  transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
  transaction.commit()?;
  connection.close().map_err(|(_, error)| JournalError::from(error))?;
  temporary.as_file().sync_all().map_err(write_error)?;
  match temporary.persist_noclobber(path) {
    Ok(file) => {
      file.sync_all().map_err(write_error)?;
      sync_parent(path)?;
      sync_parent(parent)
    }
    Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
    Err(error) => Err(write_error(error.error)),
  }
}

fn open_sqlite(path: &Path) -> Result<Connection, JournalError> {
  let connection = Connection::open_with_flags(
    path,
    OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW | OpenFlags::SQLITE_OPEN_NO_MUTEX,
  )?;
  connection.busy_timeout(SQLITE_BUSY_WAIT)?;
  connection.set_limit(Limit::SQLITE_LIMIT_LENGTH, 8192)?;
  connection.pragma_update(None, "trusted_schema", false)?;
  connection.pragma_update(None, "synchronous", "FULL")?;
  #[cfg(target_os = "macos")]
  connection.pragma_update(None, "fullfsync", true)?;
  Ok(connection)
}

fn verify_schema(connection: &Connection) -> Result<(), JournalError> {
  if connection.pragma_query_value(None, "application_id", |row| row.get::<_, u32>(0))? != APPLICATION_ID
    || connection.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))? != SCHEMA_VERSION
    || connection.pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0))? != "delete"
  {
    return Err(JournalError::Unavailable);
  }
  let mut statement = connection.prepare("SELECT sql FROM sqlite_schema LIMIT 2")?;
  let mut rows = statement.query([])?;
  if rows
    .next()?
    .is_none_or(|row| row.get::<_, String>(0).ok().as_deref() != Some(SCHEMA))
    || rows.next()?.is_some()
  {
    return Err(JournalError::Unavailable);
  }
  Ok(())
}

fn verify_header(path: &Path, identity: &Metadata) -> Result<(), JournalError> {
  let mut options = OpenOptions::new();
  options.read(true);
  #[cfg(unix)]
  {
    use std::os::unix::fs::OpenOptionsExt;
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
  }
  let mut file = options.open(path)?;
  let opened = file.metadata()?;
  validate_file(&opened)?;
  verify_identity(identity, &opened)?;
  let mut header = [0; 100];
  file.read_exact(&mut header)?;
  if &header[..16] != b"SQLite format 3\0"
    || header[18..20] != [1, 1]
    || header[60..64] != SCHEMA_VERSION.to_be_bytes()
    || header[68..72] != APPLICATION_ID.to_be_bytes()
  {
    return Err(JournalError::Unavailable);
  }
  Ok(())
}

fn metadata(path: &Path) -> Result<Option<Metadata>, JournalError> {
  match fs::symlink_metadata(path) {
    Ok(metadata) => Ok(Some(metadata)),
    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
    Err(error) => Err(error.into()),
  }
}

fn verify_path(
  path: &Path,
  expected: &Metadata,
  validate: fn(&Metadata) -> Result<(), JournalError>,
) -> Result<(), JournalError> {
  let actual = metadata(path)?.ok_or(JournalError::Unavailable)?;
  validate(&actual)?;
  verify_identity(expected, &actual)
}

fn verify_identity(expected: &Metadata, actual: &Metadata) -> Result<(), JournalError> {
  #[cfg(unix)]
  {
    use std::os::unix::fs::MetadataExt;
    if expected.dev() != actual.dev() || expected.ino() != actual.ino() {
      return Err(JournalError::Unavailable);
    }
  }
  let _ = (expected, actual);
  Ok(())
}

fn validate_directory(metadata: &Metadata) -> Result<(), JournalError> {
  if !metadata.is_dir() {
    return Err(JournalError::Unavailable);
  }
  validate_mode(metadata, 0o700)
}

fn validate_file(metadata: &Metadata) -> Result<(), JournalError> {
  if !metadata.is_file() {
    return Err(JournalError::Unavailable);
  }
  #[cfg(unix)]
  {
    use std::os::unix::fs::MetadataExt;
    if metadata.nlink() != 1 {
      return Err(JournalError::Unavailable);
    }
  }
  validate_mode(metadata, 0o600)
}

fn validate_mode(metadata: &Metadata, expected: u32) -> Result<(), JournalError> {
  #[cfg(unix)]
  {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid only reads the process's effective UID.
    if metadata.mode() & 0o777 != expected || metadata.uid() != unsafe { libc::geteuid() } {
      return Err(JournalError::Unavailable);
    }
  }
  let _ = (metadata, expected);
  Ok(())
}

fn validate_sidecars(path: &Path, allow_rollback: bool) -> Result<(), JournalError> {
  for suffix in ["-journal", "-wal", "-shm"] {
    let mut sidecar = path.as_os_str().to_os_string();
    sidecar.push(suffix);
    if let Some(metadata) = metadata(Path::new(&sidecar))? {
      if !allow_rollback || suffix != "-journal" {
        return Err(JournalError::Unavailable);
      }
      validate_file(&metadata)?;
    }
  }
  Ok(())
}

fn sync_parent(path: &Path) -> Result<(), JournalError> {
  #[cfg(unix)]
  File::open(path.parent().ok_or(JournalError::Unavailable)?)?
    .sync_all()
    .map_err(write_error)?;
  let _ = path;
  Ok(())
}

#[cfg(test)]
#[path = "journal_tests.rs"]
mod tests;
