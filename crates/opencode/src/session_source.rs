use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

mod blob;
pub use blob::{OpenCodeBlob, media_reference_hash};
mod cache;
mod zcode_branch;
mod zcode_path;
pub use cache::{
  CachedSessionRecords, CompactRecord, CompactSessionRecords, OpenCodeCompactCache, OpenCodeSessionCache,
};

use crate::normalize::OpenCodeNormalizer;
use crate::row::{OpenCodeMessageRow, OpenCodePartRow, OpenCodeSessionEntryRow, OpenCodeSessionRow};
use crate::schema::OpenCodeCapabilities;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, params};
use serde_json::Value;
use tokn_opencode_protocol::rollout::{
  v1::{MessageData, MessageItem, PartData, PartItem, SessionModel},
  v2,
};
use tokn_session_core::{
  LoadedSession, LoadedSessionRecords, NormalizedRecord, Provider, SessionHeader, SessionHeaderCatalog,
  SessionHistoryStatus, SessionRef,
};
use zcode_branch::ActiveBranch;

#[derive(Clone, Copy)]
enum SessionDatabaseFlavor {
  OpenCode,
  ZCode,
}

impl SessionDatabaseFlavor {
  fn name(self) -> &'static str {
    match self {
      Self::OpenCode => "opencode",
      Self::ZCode => "zcode",
    }
  }

  fn provider(self) -> Provider {
    match self {
      Self::OpenCode => Provider::OpenCode,
      Self::ZCode => Provider::ZCode,
    }
  }

  fn supports_soft_delete(self, capabilities: OpenCodeCapabilities) -> bool {
    matches!(self, Self::ZCode) && capabilities.has_session_time_deleted
  }

  fn current_zcode_models(self, connection: &Connection) -> Result<bool, String> {
    if !matches!(self, Self::ZCode) {
      return Ok(false);
    }
    let migrations = crate::schema::table_columns(connection, "schema_migration")?;
    if !migrations.contains("id") {
      return Ok(false);
    }
    connection
      .query_row(
        "select exists(select 1 from schema_migration where id = '0020_provider_model_selection')",
        [],
        |row| row.get(0),
      )
      .map_err(|error| format!("failed to inspect ZCode model selection migration: {error}"))
  }

  fn task_type_projection(self, capabilities: OpenCodeCapabilities) -> &'static str {
    if matches!(self, Self::ZCode) && capabilities.has_session_task_type {
      "task_type"
    } else {
      "null as task_type"
    }
  }

  fn message_order(self, capabilities: OpenCodeCapabilities) -> &'static str {
    if matches!(self, Self::ZCode) && capabilities.has_message_sequence {
      "message.sequence is null, message.sequence, message.time_created, message.rowid"
    } else {
      "message.time_created, message.id"
    }
  }

  fn uses_part_sequence(self, capabilities: OpenCodeCapabilities) -> bool {
    matches!(self, Self::ZCode) && capabilities.has_part_sequence
  }

  fn part_order(self, capabilities: OpenCodeCapabilities) -> &'static str {
    if self.uses_part_sequence(capabilities) {
      "part.sequence is null, part.sequence, part.time_created, part.id"
    } else {
      "part.time_created, part.id"
    }
  }
}

// Entries have their own timestamp order; they do not carry message sequence.
// Merge them without sorting the conversation back into wall-clock/ID order.
fn merge_zcode_entries<T>(messages: Vec<T>, entries: Vec<T>, time: impl Fn(&T) -> Option<i64>) -> Vec<T> {
  let mut merged = Vec::with_capacity(messages.len() + entries.len());
  let mut messages = messages.into_iter().peekable();
  let mut entries = entries.into_iter().peekable();
  while let Some(message) = messages.peek() {
    while entries.peek().is_some_and(|entry| time(entry) <= time(message)) {
      merged.push(entries.next().unwrap());
    }
    merged.push(messages.next().unwrap());
  }
  merged.extend(entries);
  merged
}

pub struct OpenCodeSessionSource {
  session_dir: Option<PathBuf>,
  flavor: SessionDatabaseFlavor,
}

/// Per-session conversation ownership. Older V1/V2 share metadata, making an
/// empty legacy row ambiguous. Current `session_v2` metadata proves V2 ownership.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenCodeHistoryFormat {
  Empty,
  V1,
  V2,
  Mixed,
}

/// Reuses SQLite's page cache while listing and loading sessions. Each loaded
/// session has its own short read transaction, so a large scan does not pin one
/// WAL snapshot for its entire duration.
pub struct OpenCodeScanReader<'a> {
  source: &'a OpenCodeSessionSource,
  database_path: PathBuf,
  connection: Connection,
  capabilities: OpenCodeCapabilities,
}

impl OpenCodeScanReader<'_> {
  pub fn list_sessions(&self) -> Result<Vec<SessionRef>, String> {
    self
      .source
      .list_session_refs_at(&self.connection, self.capabilities, true, &self.database_path)
  }

  pub fn load_session_records_exact(
    &mut self,
    session_id: &str,
    include_native: bool,
  ) -> Result<LoadedSessionRecords, String> {
    let transaction = self
      .connection
      .transaction()
      .map_err(|err| format!("failed to start session snapshot: {err}"))?;
    self.source.load_records_from_connection(
      &transaction,
      self.capabilities,
      self.database_path.clone(),
      session_id,
      include_native,
    )
  }
}

impl OpenCodeSessionSource {
  pub fn new(session_dir: Option<PathBuf>) -> Self {
    Self {
      session_dir,
      flavor: SessionDatabaseFlavor::OpenCode,
    }
  }

  /// Build the compatible SQLite reader for ZCode's extended session store.
  /// Public provider dispatch should use `tokn-session-zcode` instead.
  #[doc(hidden)]
  pub fn for_zcode(session_dir: Option<PathBuf>) -> Self {
    Self {
      session_dir,
      flavor: SessionDatabaseFlavor::ZCode,
    }
  }

  pub fn list_sessions(&self) -> Result<Vec<SessionRef>, String> {
    let (connection, capabilities) = self.connect()?;
    self.list_session_refs(&connection, capabilities, true)
  }

  /// Read one exact metadata row from the configured local database.
  pub fn session_header_exact(&self, session_id: &str) -> Result<SessionHeader, String> {
    let (connection, capabilities) = self.connect()?;
    let row = load_session_row(&connection, capabilities, session_id, self.flavor)?
      .ok_or_else(|| format!("no {} session found for `{session_id}`", self.flavor.name()))?;
    let updated_at_ms = row.time_updated.or(row.time_created);
    Ok(SessionHeader {
      id: row.id,
      parent_session_id: row.parent_id,
      agent_path: None,
      agent_nickname: None,
      agent_role: row.task_type,
      title: native_title(row.title),
      preview: None,
      path: self.database_path()?,
      cwd: row.directory,
      timestamp: timestamp(row.time_created),
      updated_at: timestamp(updated_at_ms),
      updated_at_ms,
    })
  }

  pub fn history_format_exact(&self, session_id: &str) -> Result<OpenCodeHistoryFormat, String> {
    let (connection, capabilities) = self.connect()?;
    load_session_row(&connection, capabilities, session_id, self.flavor)?
      .ok_or_else(|| format!("no {} session found for `{session_id}`", self.flavor.name()))?;
    history_format(&connection, capabilities, session_id)
  }

  /// Reuse one SQLite connection while reconciling a catalog with selected
  /// sessions. Each session load keeps its own consistent read transaction.
  pub fn scan_reader(&self) -> Result<OpenCodeScanReader<'_>, String> {
    let database_path = self.database_path()?;
    let connection = connect_database(&database_path)?;
    let capabilities = OpenCodeCapabilities::detect(&connection)?;
    Ok(OpenCodeScanReader {
      source: self,
      database_path,
      connection,
      capabilities,
    })
  }

  /// Lists catalog metadata without counting or reading messages. Callers can
  /// hydrate selected untitled headers when they need a user-text preview.
  pub fn list_session_relations(&self) -> Result<Vec<SessionRef>, String> {
    let (connection, capabilities) = self.connect()?;
    self.list_session_refs(&connection, capabilities, false)
  }

  pub fn list_session_headers(&self) -> Result<Vec<SessionHeader>, String> {
    let (connection, capabilities) = self.connect()?;
    let database_path = self.database_path()?;
    list_session_catalog(&connection, capabilities, self.flavor)?
      .into_iter()
      .map(|row| Ok(catalog_header(row, &database_path)))
      .collect()
  }

  /// An empty readable database is authoritative. Missing storage and skipped
  /// rows are incomplete; an unusable existing database retains its diagnostic.
  pub fn list_session_header_catalog(&self) -> Result<SessionHeaderCatalog, String> {
    let database_path = self.database_path()?;
    let (connection, capabilities) = match self.connect() {
      Ok(connected) => connected,
      Err(_) if database_path.try_exists().is_ok_and(|exists| !exists) => {
        return Ok(SessionHeaderCatalog::default());
      }
      Err(error) => return Err(error),
    };
    let (rows, complete) = read_session_catalog(&connection, capabilities, self.flavor, true)?;
    Ok(SessionHeaderCatalog {
      headers: rows
        .into_iter()
        .map(|row| catalog_header(row, &database_path))
        .collect(),
      complete,
    })
  }

  /// Populate presentation metadata that is not available from OpenCode's
  /// session catalog alone. The exact session row is refreshed first in case
  /// OpenCode generated its title after the catalog was listed; only a still
  /// untitled session needs to inspect message parts for a preview.
  pub fn hydrate_session_header(&self, mut header: SessionHeader) -> Result<SessionHeader, String> {
    let mut database = connect_database(&header.path)?;
    let connection = database
      .transaction()
      .map_err(|error| format!("failed to start session snapshot: {error}"))?;
    let capabilities = OpenCodeCapabilities::detect(&connection)?;
    let session = load_session_row(&connection, capabilities, &header.id, self.flavor)?
      .ok_or_else(|| format!("no {} session found for `{}`", self.flavor.name(), header.id))?;
    header.agent_role = session.task_type;
    header.title = native_title(session.title);
    header.preview = if header.title.is_none() {
      if self.v2_history(&connection, capabilities, &header.id)? {
        v2_preview(&connection, &header.id)?
      } else {
        first_user_preview(&connection, capabilities, &header.id, self.flavor)?
      }
    } else {
      None
    };
    Ok(header)
  }

  fn list_session_refs(
    &self,
    connection: &Connection,
    capabilities: OpenCodeCapabilities,
    include_message_count: bool,
  ) -> Result<Vec<SessionRef>, String> {
    let database_path = self.database_path()?;
    self.list_session_refs_at(connection, capabilities, include_message_count, &database_path)
  }

  fn list_session_refs_at(
    &self,
    connection: &Connection,
    capabilities: OpenCodeCapabilities,
    include_message_count: bool,
    database_path: &Path,
  ) -> Result<Vec<SessionRef>, String> {
    let branch_snapshot = (include_message_count && ActiveBranch::supported(capabilities, self.flavor))
      .then(|| connection.unchecked_transaction())
      .transpose()
      .map_err(|error| format!("failed to start ZCode catalog snapshot: {error}"))?;
    let connection = branch_snapshot.as_deref().unwrap_or(connection);
    let message_counts = include_message_count
      .then(|| message_counts(connection, capabilities, self.flavor))
      .transpose()?;
    let mut sessions = Vec::new();
    for row in list_session_catalog(connection, capabilities, self.flavor)? {
      let message_count = message_counts
        .as_ref()
        .and_then(|counts| counts.get(&row.id))
        .copied()
        .unwrap_or(0);
      sessions.push(SessionRef {
        model_baseline: None,
        id: row.id,
        parent_session_id: row.parent_id,
        agent_path: None,
        agent_nickname: None,
        agent_role: row.agent_role,
        title: row.title,
        preview: row.preview,
        path: database_path.to_path_buf(),
        cwd: row.directory,
        // Preserve legacy counted-list output. The metadata-only SessionHeader
        // API exposes creation and update time separately.
        timestamp: timestamp(row.time_updated.or(row.time_created)),
        message_count,
      });
    }
    Ok(sessions)
  }

  pub fn load_session(&self, id_or_path: &str) -> Result<LoadedSession, String> {
    let (database_path, session_id) = self.resolve_session(id_or_path)?;
    self.load_session_from_database(database_path, &session_id)
  }

  pub fn load_session_exact(&self, session_id: &str) -> Result<LoadedSession, String> {
    self.load_session_from_database(self.database_path()?, session_id)
  }

  fn load_session_from_database(&self, database_path: PathBuf, session_id: &str) -> Result<LoadedSession, String> {
    self
      .load_records_from_database(database_path, session_id, false)
      .map(Into::into)
  }

  /// Read one consistent session snapshot grouped by session/message/entry ID.
  /// Native messages contain the decoded row plus all of its ordered parts,
  /// not an individual SQLite change or a lossless dump of every SQL column.
  pub fn load_session_records_exact(
    &self,
    session_id: &str,
    include_native: bool,
  ) -> Result<LoadedSessionRecords, String> {
    self.load_records_from_database(self.database_path()?, session_id, include_native)
  }

  /// Reconcile source rows in one read transaction, reusing decoded records
  /// and normalization checkpoints when their inputs have not changed.
  pub fn load_session_records_cached_exact(
    &self,
    session_id: &str,
    include_native: bool,
    cache: &mut OpenCodeSessionCache,
  ) -> Result<CachedSessionRecords, String> {
    cache.load(self, self.database_path()?, session_id, include_native)
  }

  /// Compare raw row fingerprints and normalization checkpoints, returning
  /// previous-image row positions instead of keeping historical bodies in RAM.
  pub fn load_session_records_compact_exact(
    &self,
    session_id: &str,
    include_native: bool,
    cache: &mut OpenCodeCompactCache,
  ) -> Result<CompactSessionRecords, String> {
    cache.load(self, self.database_path()?, session_id, include_native)
  }

  fn load_records_from_database(
    &self,
    database_path: PathBuf,
    session_id: &str,
    include_native: bool,
  ) -> Result<LoadedSessionRecords, String> {
    let mut database = connect_database(&database_path)?;
    let connection = database
      .transaction()
      .map_err(|err| format!("failed to start session snapshot: {err}"))?;
    let capabilities = OpenCodeCapabilities::detect(&connection)?;
    self.load_records_from_connection(&connection, capabilities, database_path, session_id, include_native)
  }

  fn load_records_from_connection(
    &self,
    connection: &Connection,
    capabilities: OpenCodeCapabilities,
    database_path: PathBuf,
    session_id: &str,
    include_native: bool,
  ) -> Result<LoadedSessionRecords, String> {
    let session = load_session_row(&connection, capabilities, session_id, self.flavor)?
      .ok_or_else(|| format!("no {} session found for `{session_id}`", self.flavor.name()))?;
    if self.v2_history(connection, capabilities, session_id)? {
      return load_v2_records(connection, capabilities, session, database_path, include_native);
    }
    let title = native_title(session.title.clone());
    let messages = load_messages(&connection, capabilities, &session.id, self.flavor)?;
    let preview = if title.is_none() {
      first_user_preview_from_messages(&messages, self.flavor.provider())
    } else {
      None
    };
    let reference = SessionRef {
      model_baseline: None,
      id: session.id.clone(),
      parent_session_id: session.parent_id.clone(),
      agent_path: None,
      agent_nickname: None,
      agent_role: session.task_type.clone(),
      title,
      preview,
      path: database_path,
      cwd: session.directory.clone(),
      timestamp: timestamp(session.time_updated.or(session.time_created)),
      message_count: messages.len(),
    };

    let mut normalizer = match self.flavor {
      SessionDatabaseFlavor::OpenCode => OpenCodeNormalizer::new(session.id.clone()),
      SessionDatabaseFlavor::ZCode => OpenCodeNormalizer::with_provider(session.id.clone(), self.flavor.provider()),
    }
    .with_current_zcode_models(self.flavor.current_zcode_models(connection)?);
    let mut records = vec![NormalizedRecord {
      record_id: format!("session:{}", session.id),
      native: include_native
        .then(|| serde_json::to_value(&session))
        .transpose()
        .map_err(|err| err.to_string())?,
      events: normalizer.normalize_session(&session),
    }];
    let mut timeline: Vec<_> = messages.into_iter().map(SessionTimelineRow::Message).collect();
    if matches!(self.flavor, SessionDatabaseFlavor::ZCode) && capabilities.has_session_entry {
      let entries = load_session_entries(&connection, &session.id, self.flavor.name())?
        .into_iter()
        .map(SessionTimelineRow::Entry)
        .collect();
      timeline = merge_zcode_entries(timeline, entries, SessionTimelineRow::time_created);
    }
    if !matches!(self.flavor, SessionDatabaseFlavor::ZCode) {
      timeline.sort_by(|left, right| {
        left
          .time_created()
          .cmp(&right.time_created())
          .then_with(|| left.id().cmp(right.id()))
      });
    }
    for row in timeline {
      match row {
        SessionTimelineRow::Message(message) => records.push(NormalizedRecord {
          record_id: format!("message:{}", message.id),
          native: include_native
            .then(|| serde_json::to_value(&message))
            .transpose()
            .map_err(|err| err.to_string())?,
          events: normalizer.normalize_message(message),
        }),
        SessionTimelineRow::Entry(entry) => records.push(NormalizedRecord {
          record_id: format!("entry:{}", entry.id),
          native: include_native
            .then(|| serde_json::to_value(&entry))
            .transpose()
            .map_err(|err| err.to_string())?,
          events: vec![normalizer.normalize_session_entry(entry)],
        }),
      }
    }

    Ok(LoadedSessionRecords {
      reference,
      records,
      history_status: SessionHistoryStatus::Complete,
    })
  }

  fn resolve_session(&self, id_or_path: &str) -> Result<(PathBuf, String), String> {
    let candidate = PathBuf::from(id_or_path);
    if candidate.exists() {
      return Err(format!(
        "{} sessions are stored in sqlite; pass a session id and use --session-dir for the database",
        self.flavor.name()
      ));
    }

    let sessions = self.list_session_relations()?;
    let exact: Vec<_> = sessions.iter().filter(|session| session.id == id_or_path).collect();
    let matches: Vec<_> = if exact.is_empty() {
      sessions
        .iter()
        .filter(|session| session.id.starts_with(id_or_path))
        .collect()
    } else {
      exact
    };

    match matches.as_slice() {
      [session] => Ok((session.path.clone(), session.id.clone())),
      [] => Err(format!("no {} session found for `{id_or_path}`", self.flavor.name())),
      _ => Err(format!("multiple {} sessions match `{id_or_path}`", self.flavor.name())),
    }
  }

  fn connect(&self) -> Result<(Connection, OpenCodeCapabilities), String> {
    let connection = connect_database(&self.database_path()?)?;
    let capabilities = OpenCodeCapabilities::detect(&connection)?;
    Ok((connection, capabilities))
  }

  fn v2_history(
    &self,
    connection: &Connection,
    capabilities: OpenCodeCapabilities,
    session_id: &str,
  ) -> Result<bool, String> {
    if matches!(self.flavor, SessionDatabaseFlavor::ZCode) {
      return Ok(false);
    }
    match history_format(connection, capabilities, session_id)? {
      OpenCodeHistoryFormat::V2 => Ok(true),
      OpenCodeHistoryFormat::Mixed => Err(
        "OpenCode session has both V1 and V2 conversation history; refusing to merge incompatible native contexts"
          .into(),
      ),
      OpenCodeHistoryFormat::Empty => Ok(!capabilities.has_v1),
      OpenCodeHistoryFormat::V1 => Ok(false),
    }
  }

  pub fn database_path(&self) -> Result<PathBuf, String> {
    match self.flavor {
      SessionDatabaseFlavor::OpenCode => resolve_database_path(
        self.session_dir.clone(),
        std::env::var_os("OPENCODE_DB"),
        std::env::var_os("XDG_DATA_HOME"),
        std::env::var_os("HOME"),
        std::env::var_os("USERPROFILE"),
      ),
      SessionDatabaseFlavor::ZCode => zcode_path::resolve(self.session_dir.clone()),
    }
  }
}

enum SessionTimelineRow {
  Message(OpenCodeMessageRow),
  Entry(OpenCodeSessionEntryRow),
}

impl SessionTimelineRow {
  fn id(&self) -> &str {
    match self {
      Self::Message(row) => &row.id,
      Self::Entry(row) => &row.id,
    }
  }

  fn time_created(&self) -> Option<i64> {
    match self {
      Self::Message(row) => row.time_created,
      Self::Entry(row) => row.time_created,
    }
  }
}

struct SessionCatalogRow {
  id: String,
  parent_id: Option<String>,
  directory: Option<String>,
  title: Option<String>,
  preview: Option<String>,
  time_created: Option<i64>,
  time_updated: Option<i64>,
  agent_role: Option<String>,
}

fn list_session_catalog(
  connection: &Connection,
  capabilities: OpenCodeCapabilities,
  flavor: SessionDatabaseFlavor,
) -> Result<Vec<SessionCatalogRow>, String> {
  read_session_catalog(connection, capabilities, flavor, false).map(|(rows, _)| rows)
}

fn read_session_catalog(
  connection: &Connection,
  capabilities: OpenCodeCapabilities,
  flavor: SessionDatabaseFlavor,
  allow_partial: bool,
) -> Result<(Vec<SessionCatalogRow>, bool), String> {
  let mut result = Vec::new();
  let mut complete = true;
  let mut ids = std::collections::HashSet::new();
  for (table, layout) in capabilities.session_layouts(matches!(flavor, SessionDatabaseFlavor::OpenCode)) {
    let (rows, part_complete) = read_session_catalog_table(table, connection, layout, flavor, allow_partial)?;
    complete &= part_complete;
    for row in rows {
      if !ids.insert(row.id.clone()) {
        if !allow_partial {
          return Err("OpenCode session ID exists in both metadata tables; refusing ambiguous ownership".into());
        }
        complete = false;
        result.retain(|existing: &SessionCatalogRow| existing.id != row.id);
        continue;
      }
      result.push(row);
    }
  }
  result.sort_by(|a, b| b.time_created.cmp(&a.time_created).then_with(|| b.id.cmp(&a.id)));
  Ok((result, complete))
}

fn read_session_catalog_table(
  table: &str,
  connection: &Connection,
  capabilities: OpenCodeCapabilities,
  flavor: SessionDatabaseFlavor,
  allow_partial: bool,
) -> Result<(Vec<SessionCatalogRow>, bool), String> {
  let source_name = flavor.name();
  let condition = if flavor.supports_soft_delete(capabilities) {
    "where time_deleted is null"
  } else {
    ""
  };
  let mut statement = connection
    .prepare(&format!(
      "select {}, {}
       from {table} {condition}
       order by time_created desc, id desc",
      capabilities.session_catalog_projection(),
      flavor.task_type_projection(capabilities)
    ))
    .map_err(|err| format!("failed to prepare {source_name} session query: {err}"))?;
  let rows = statement
    .query_map([], |row| {
      Ok(SessionCatalogRow {
        id: row.get(0)?,
        parent_id: row.get(1)?,
        directory: row.get(2)?,
        title: native_title(row.get(3)?),
        preview: None,
        time_created: row.get(4)?,
        time_updated: row.get(5)?,
        agent_role: row.get(6)?,
      })
    })
    .map_err(|err| format!("failed to query {source_name} sessions: {err}"))?;

  let mut catalog = Vec::new();
  let mut complete = true;
  for row in rows {
    match row {
      Ok(row) => catalog.push(row),
      Err(error @ rusqlite::Error::SqliteFailure(..)) if catalog.is_empty() => {
        return Err(format!("failed to read {source_name} session row: {error}"));
      }
      Err(_) if allow_partial => complete = false,
      Err(error) => return Err(format!("failed to read {source_name} session row: {error}")),
    }
  }
  Ok((catalog, complete))
}

fn catalog_header(row: SessionCatalogRow, path: &Path) -> SessionHeader {
  let updated_at_ms = row.time_updated.or(row.time_created);
  SessionHeader {
    id: row.id,
    parent_session_id: row.parent_id,
    agent_path: None,
    agent_nickname: None,
    agent_role: row.agent_role,
    title: row.title,
    preview: row.preview,
    path: path.to_path_buf(),
    cwd: row.directory,
    timestamp: timestamp(row.time_created),
    updated_at: timestamp(updated_at_ms),
    updated_at_ms,
  }
}

fn resolve_database_path(
  explicit: Option<PathBuf>,
  opencode_db: Option<OsString>,
  xdg_data_home: Option<OsString>,
  home: Option<OsString>,
  user_profile: Option<OsString>,
) -> Result<PathBuf, String> {
  if let Some(path) = explicit {
    return Ok(if path.is_dir() { path.join("opencode.db") } else { path });
  }

  let opencode_db = non_empty(opencode_db);
  if opencode_db.as_deref() == Some(std::ffi::OsStr::new(":memory:")) {
    return Err("OPENCODE_DB=:memory: has no persisted sessions to discover".to_string());
  }
  let opencode_db = opencode_db.map(PathBuf::from);
  if let Some(path) = opencode_db.as_ref().filter(|path| path.is_absolute()) {
    return Ok(path.clone());
  }

  let data_root = non_empty(xdg_data_home)
    .map(PathBuf::from)
    .or_else(|| {
      non_empty(home)
        .or_else(|| non_empty(user_profile))
        .map(|home| PathBuf::from(home).join(".local").join("share"))
    })
    .ok_or_else(|| "set XDG_DATA_HOME, HOME, USERPROFILE, or --session-dir to locate opencode sessions".to_string())?;
  let data_dir = data_root.join("opencode");

  match opencode_db {
    Some(path) => Ok(data_dir.join(path)),
    None => Ok(data_dir.join("opencode.db")),
  }
}

fn non_empty(value: Option<OsString>) -> Option<OsString> {
  value.filter(|value| !value.is_empty())
}

fn connect_database(path: &Path) -> Result<Connection, String> {
  let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI;
  let uri = format!("file:{}?mode=ro", sqlite_uri_path(path));
  match Connection::open_with_flags(&uri, flags) {
    Ok(connection) => Ok(connection),
    Err(read_only_error) => {
      let immutable_uri = format!("file:{}?mode=ro&immutable=1", sqlite_uri_path(path));
      Connection::open_with_flags(&immutable_uri, flags).map_err(|immutable_error| {
        format!(
          "failed to open session database {} read-only ({read_only_error}); immutable fallback also failed ({immutable_error})",
          path.display()
        )
      })
    }
  }
}

fn sqlite_uri_path(path: &Path) -> String {
  path
    .to_string_lossy()
    .chars()
    .flat_map(|value| match value {
      ' ' => "%20".chars().collect::<Vec<_>>(),
      '#' => "%23".chars().collect::<Vec<_>>(),
      '?' => "%3f".chars().collect::<Vec<_>>(),
      '%' => "%25".chars().collect::<Vec<_>>(),
      value => vec![value],
    })
    .collect()
}

fn load_session_row(
  connection: &Connection,
  capabilities: OpenCodeCapabilities,
  session_id: &str,
  flavor: SessionDatabaseFlavor,
) -> Result<Option<OpenCodeSessionRow>, String> {
  let mut result = None;
  for (table, layout) in capabilities.session_layouts(matches!(flavor, SessionDatabaseFlavor::OpenCode)) {
    if let Some(row) = load_session_row_table(table, connection, layout, session_id, flavor)? {
      if result.is_some() {
        return Err("OpenCode session ID exists in both metadata tables; refusing ambiguous ownership".into());
      }
      result = Some(row);
    }
  }
  Ok(result)
}

fn load_session_row_table(
  table: &str,
  connection: &Connection,
  capabilities: OpenCodeCapabilities,
  session_id: &str,
  flavor: SessionDatabaseFlavor,
) -> Result<Option<OpenCodeSessionRow>, String> {
  let source_name = flavor.name();
  let condition = if flavor.supports_soft_delete(capabilities) {
    " and time_deleted is null"
  } else {
    ""
  };
  connection
    .query_row(
      &format!(
        "select {}, {} from {table} where id = ?1{condition}",
        capabilities.session_projection(),
        flavor.task_type_projection(capabilities)
      ),
      params![session_id],
      read_session_row,
    )
    .optional()
    .map_err(|err| format!("failed to load {source_name} session `{session_id}`: {err}"))
}

fn read_session_row(row: &Row<'_>) -> rusqlite::Result<OpenCodeSessionRow> {
  let model: Option<String> = row.get(4)?;
  Ok(OpenCodeSessionRow {
    id: row.get(0)?,
    parent_id: row.get(1)?,
    directory: row.get(2)?,
    title: row.get(3)?,
    model: parse_optional_model(model),
    time_created: row.get(5)?,
    time_updated: row.get(6)?,
    task_type: row.get(7)?,
  })
}

fn first_user_preview(
  connection: &Connection,
  capabilities: OpenCodeCapabilities,
  session_id: &str,
  flavor: SessionDatabaseFlavor,
) -> Result<Option<String>, String> {
  let source_name = flavor.name();
  let branch = ActiveBranch::load(connection, capabilities, flavor, session_id)?;
  // A preview needs only one visible prompt. Ordering a join here would
  // sort every assistant tool result before we read the first user message.
  let mut statement = connection
    .prepare(&format!(
      "select id, data from message where session_id = ?1 order by {}",
      flavor.message_order(capabilities)
    ))
    .map_err(|err| format!("failed to prepare {source_name} preview query for `{session_id}`: {err}"))?;
  let mut parts = connection
    .prepare(&format!(
      "select data from part where session_id = ?1 and message_id = ?2 order by {}",
      flavor.part_order(capabilities)
    ))
    .map_err(|err| format!("failed to prepare {source_name} preview parts: {err}"))?;
  let rows = statement
    .query_map(params![session_id], |row| {
      Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })
    .map_err(|err| format!("failed to query {source_name} preview for `{session_id}`: {err}"))?;

  let mut first: Option<(usize, String)> = None;
  for row in rows {
    let (id, message) =
      row.map_err(|err| format!("failed to read {source_name} preview row for `{session_id}`: {err}"))?;
    let position = if let Some(branch) = &branch {
      let Some(position) = branch.position(&id) else { continue };
      if first.as_ref().is_some_and(|(best, _)| *best <= position) {
        continue;
      }
      position
    } else {
      0
    };
    let Ok(message) = serde_json::from_str::<MessageData>(&message) else {
      continue;
    };
    if !visible_user_message(&message, flavor.provider()) {
      continue;
    }
    let values = parts
      .query_map(params![session_id, id], |row| row.get::<_, String>(0))
      .map_err(|err| format!("failed to query {source_name} preview parts: {err}"))?;
    for value in values {
      let value = value.map_err(|err| format!("failed to read {source_name} preview part: {err}"))?;
      let Ok(part) = serde_json::from_str::<PartData>(&value) else {
        continue;
      };
      if let Some(preview) = part_preview(&part) {
        if position == 0 {
          return Ok(Some(preview.to_string()));
        }
        first = Some((position, preview.to_string()));
        break;
      }
    }
  }

  Ok(first.map(|(_, preview)| preview))
}

fn visible_user_message(message: &MessageData, provider: Provider) -> bool {
  (matches!(message.item(), MessageItem::User(_))
    || (provider == Provider::ZCode && message.native()["role"] == "user"))
    && (provider != Provider::ZCode
      || (message
        .native()
        .pointer("/semantics/uiVisibility")
        .and_then(Value::as_str)
        != Some("hidden")
        && message
          .native()
          .pointer("/semantics/transcriptVisibility")
          .and_then(Value::as_str)
          != Some("hidden")))
}

fn part_preview(part: &PartData) -> Option<&str> {
  let text = match part.item() {
    PartItem::Text(part) if part.synthetic != Some(true) && part.ignored != Some(true) => Some(part.text.as_str()),
    PartItem::Subtask(part) => part.prompt.as_deref(),
    _ => None,
  };
  text.and_then(non_blank)
}

fn first_user_preview_from_messages(messages: &[OpenCodeMessageRow], provider: Provider) -> Option<String> {
  messages.iter().find_map(|message| {
    if !visible_user_message(&message.data, provider) {
      return None;
    }
    message
      .parts
      .iter()
      .find_map(|part| part_preview(&part.data).map(str::to_owned))
  })
}

fn load_messages(
  connection: &Connection,
  capabilities: OpenCodeCapabilities,
  session_id: &str,
  flavor: SessionDatabaseFlavor,
) -> Result<Vec<OpenCodeMessageRow>, String> {
  let source_name = flavor.name();
  let branch = ActiveBranch::load(connection, capabilities, flavor, session_id)?;
  let mut statement = connection
    .prepare(&format!(
      "select id, time_created, data
       from message
       where session_id = ?1
       order by {}",
      flavor.message_order(capabilities)
    ))
    .map_err(|err| format!("failed to prepare {source_name} message query: {err}"))?;
  let rows = statement
    .query_map(params![session_id], |row| {
      let data: String = row.get(2)?;
      Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?, data))
    })
    .map_err(|err| format!("failed to query {source_name} messages: {err}"))?;

  let mut messages = Vec::new();
  for row in rows {
    let (id, time_created, data) = row.map_err(|err| format!("failed to read {source_name} message row: {err}"))?;
    if branch.as_ref().is_some_and(|branch| branch.position(&id).is_none()) {
      continue;
    }
    let data: MessageData =
      serde_json::from_str(&data).map_err(|err| format!("invalid {source_name} message `{id}`: {err}"))?;
    let parts = load_parts(connection, capabilities, session_id, &id, flavor)?;
    messages.push(OpenCodeMessageRow {
      id,
      time_created,
      data,
      parts,
    });
  }
  if let Some(branch) = branch {
    messages.sort_unstable_by_key(|message| branch.position(&message.id));
  }
  Ok(messages)
}

fn load_parts(
  connection: &Connection,
  capabilities: OpenCodeCapabilities,
  session_id: &str,
  message_id: &str,
  flavor: SessionDatabaseFlavor,
) -> Result<Vec<OpenCodePartRow>, String> {
  let source_name = flavor.name();
  let mut statement = connection
    .prepare(&format!(
      "select id, time_created, data
       from part
       where session_id = ?1 and message_id = ?2
       order by {}",
      flavor.part_order(capabilities)
    ))
    .map_err(|err| format!("failed to prepare {source_name} part query: {err}"))?;
  let rows = statement
    .query_map(params![session_id, message_id], |row| {
      let data: String = row.get(2)?;
      Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?, data))
    })
    .map_err(|err| format!("failed to query {source_name} parts: {err}"))?;

  let mut parts = Vec::new();
  for row in rows {
    let (id, time_created, data) = row.map_err(|err| format!("failed to read {source_name} part row: {err}"))?;
    let data: PartData =
      serde_json::from_str(&data).map_err(|err| format!("invalid {source_name} part `{id}`: {err}"))?;
    parts.push(OpenCodePartRow { id, time_created, data });
  }
  Ok(parts)
}

fn load_session_entries(
  connection: &Connection,
  session_id: &str,
  source_name: &str,
) -> Result<Vec<OpenCodeSessionEntryRow>, String> {
  let mut statement = connection
    .prepare(
      "select id, type, time_created, data
       from session_entry
       where session_id = ?1
       order by time_created asc, rowid asc",
    )
    .map_err(|err| format!("failed to prepare {source_name} session-entry query: {err}"))?;
  let rows = statement
    .query_map(params![session_id], |row| {
      Ok((
        row.get::<_, String>(0)?,
        row.get::<_, String>(1)?,
        row.get::<_, Option<i64>>(2)?,
        row.get::<_, String>(3)?,
      ))
    })
    .map_err(|err| format!("failed to query {source_name} session entries: {err}"))?;

  let mut entries = Vec::new();
  for row in rows {
    let (id, native_type, time_created, data) =
      row.map_err(|err| format!("failed to read {source_name} session-entry row: {err}"))?;
    let data = serde_json::from_str(&data).unwrap_or(Value::String(data));
    entries.push(OpenCodeSessionEntryRow {
      id,
      native_type,
      time_created,
      data,
    });
  }
  Ok(entries)
}

fn message_counts(
  connection: &Connection,
  capabilities: OpenCodeCapabilities,
  flavor: SessionDatabaseFlavor,
) -> Result<HashMap<String, usize>, String> {
  let source_name = flavor.name();
  let tables = match (
    capabilities.has_v1,
    capabilities.has_v2 && matches!(flavor, SessionDatabaseFlavor::OpenCode),
  ) {
    (true, true) => "select session_id from message union all select session_id from session_message",
    (false, true) => "select session_id from session_message",
    _ => "select session_id from message",
  };
  let mut statement = connection
    .prepare(&format!(
      "select session_id, count(*) from ({tables}) group by session_id"
    ))
    .map_err(|err| format!("failed to prepare {source_name} message counts: {err}"))?;
  let rows = statement
    .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))
    .map_err(|err| format!("failed to query {source_name} message counts: {err}"))?;
  let mut counts: HashMap<String, usize> = rows
    .map(|row| {
      let (session_id, count) = row.map_err(|err| format!("failed to read {source_name} message count: {err}"))?;
      let count = usize::try_from(count)
        .map_err(|err| format!("invalid {source_name} message count for `{session_id}`: {err}"))?;
      Ok((session_id, count))
    })
    .collect::<Result<_, String>>()?;
  if ActiveBranch::supported(capabilities, flavor) {
    let query = if flavor.supports_soft_delete(capabilities) {
      "select id, revert from session where revert is not null and time_deleted is null"
    } else {
      "select id, revert from session where revert is not null"
    };
    let mut statement = connection
      .prepare(query)
      .map_err(|error| format!("failed to prepare ZCode conversation branch counts: {error}"))?;
    let rows = statement
      .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
      .map_err(|error| format!("failed to query ZCode conversation branch counts: {error}"))?;
    for row in rows {
      let (id, revert) = row.map_err(|error| format!("failed to read ZCode conversation branch count: {error}"))?;
      if let Some(branch) = ActiveBranch::from_revert(connection, capabilities, &id, &revert)? {
        counts.insert(id, branch.len());
      }
    }
  }
  Ok(counts)
}

fn history_format(
  connection: &Connection,
  capabilities: OpenCodeCapabilities,
  session_id: &str,
) -> Result<OpenCodeHistoryFormat, String> {
  let exists = |table: &str| {
    connection
      .query_row(
        &format!("select exists(select 1 from {table} where session_id = ?1)"),
        [session_id],
        |row| row.get::<_, bool>(0),
      )
      .map_err(|error| format!("Could not verify OpenCode history format: {error}"))
  };
  let v1 = capabilities.has_v1 && exists("message")?;
  let current_owner = capabilities.session_v2.is_some()
    && connection
      .query_row(
        "select exists(select 1 from session_v2 where id=?1)",
        [session_id],
        |row| row.get::<_, bool>(0),
      )
      .map_err(|error| error.to_string())?;
  let v2 = current_owner || capabilities.has_v2 && exists("session_message")?;
  Ok(match (v1, v2) {
    (false, false) => OpenCodeHistoryFormat::Empty,
    (true, false) => OpenCodeHistoryFormat::V1,
    (false, true) => OpenCodeHistoryFormat::V2,
    (true, true) => OpenCodeHistoryFormat::Mixed,
  })
}

fn decode_v2_message(id: &str, kind: &str, data: &str, parts: &[cache::RawPart]) -> Result<v2::MessageData, String> {
  let mut data: Value =
    serde_json::from_str(data).map_err(|error| format!("invalid OpenCode V2 message `{id}`: {error}"))?;
  if let Some(object) = data.as_object_mut() {
    if kind == "assistant" && !parts.is_empty() {
      let mut content = Vec::with_capacity(parts.len());
      for part in parts {
        let mut value: Value =
          serde_json::from_str(&part.data).map_err(|error| format!("invalid OpenCode V2 content: {error}"))?;
        if let (Some(object), Some(kind)) = (value.as_object_mut(), part.kind.as_ref()) {
          object.insert("type".into(), Value::String(kind.clone()));
        }
        content.push(value);
      }
      match object.get("content") {
        Some(Value::Array(inline)) => content.extend(inline.iter().cloned()),
        None | Some(Value::Null) => {}
        Some(_) => return Err("OpenCode V2 inline content is malformed".into()),
      }
      object.insert("content".into(), Value::Array(content));
    }
    object.insert("id".into(), Value::String(id.into()));
    object.insert("type".into(), Value::String(kind.into()));
  }
  serde_json::from_value(data).map_err(|error| format!("invalid OpenCode V2 message `{id}`: {error}"))
}

fn v2_preview(connection: &Connection, session_id: &str) -> Result<Option<String>, String> {
  let mut statement = connection
    .prepare("select data from session_message where session_id = ?1 and type = 'user' order by seq")
    .map_err(|error| error.to_string())?;
  for data in statement
    .query_map([session_id], |row| row.get::<_, String>(0))
    .map_err(|error| error.to_string())?
  {
    let data: Value =
      serde_json::from_str(&data.map_err(|error| error.to_string())?).map_err(|error| error.to_string())?;
    if let Some(text) = data["text"].as_str().and_then(non_blank) {
      return Ok(Some(text.into()));
    }
  }
  Ok(None)
}

fn load_v2_records(
  connection: &Connection,
  capabilities: OpenCodeCapabilities,
  session: OpenCodeSessionRow,
  database_path: PathBuf,
  native: bool,
) -> Result<LoadedSessionRecords, String> {
  let mut normalizer = OpenCodeNormalizer::new(session.id.clone());
  let mut records = vec![NormalizedRecord {
    record_id: format!("session:{}", session.id),
    native: native
      .then(|| serde_json::to_value(&session))
      .transpose()
      .map_err(|error| error.to_string())?,
    events: normalizer.normalize_session(&session),
  }];
  let mut budget = cache::SourceBudget { bytes: 0, limit: None };
  for row in cache::read_v2_message_rows(connection, capabilities, &session.id, &mut budget)? {
    let decoded = row.decode(&session)?;
    let cache::DecodedRecord::V2Message(message) = decoded else {
      unreachable!()
    };
    records.push(NormalizedRecord {
      record_id: row.id,
      native: native.then(|| message.native().clone()),
      events: normalizer.normalize_v2_message(&message),
    });
  }
  let title = native_title(session.title);
  let preview = if title.is_none() {
    v2_preview(connection, &session.id)?
  } else {
    None
  };
  Ok(LoadedSessionRecords {
    reference: SessionRef {
      model_baseline: None,
      id: session.id,
      parent_session_id: session.parent_id,
      agent_path: None,
      agent_nickname: None,
      agent_role: None,
      title,
      preview,
      path: database_path,
      cwd: session.directory,
      timestamp: timestamp(session.time_updated.or(session.time_created)),
      message_count: records.len() - 1,
    },
    records,
    history_status: SessionHistoryStatus::Complete,
  })
}

fn parse_optional_model(value: Option<String>) -> Option<SessionModel> {
  value.and_then(|value| serde_json::from_str(&value).ok())
}

fn native_title(title: Option<String>) -> Option<String> {
  title
    .as_deref()
    .and_then(non_blank)
    .filter(|title| !is_default_title(title))
    .map(str::to_string)
}

fn non_blank(value: &str) -> Option<&str> {
  let value = value.trim();
  (!value.is_empty()).then_some(value)
}

fn is_default_title(title: &str) -> bool {
  let Some(timestamp) = title
    .strip_prefix("New session - ")
    .or_else(|| title.strip_prefix("Child session - "))
  else {
    return false;
  };
  let bytes = timestamp.as_bytes();
  bytes.len() == 24
    && bytes.iter().enumerate().all(|(index, byte)| match index {
      4 | 7 => *byte == b'-',
      10 => *byte == b'T',
      13 | 16 => *byte == b':',
      19 => *byte == b'.',
      23 => *byte == b'Z',
      _ => byte.is_ascii_digit(),
    })
}

fn timestamp(value: Option<i64>) -> Option<String> {
  value.map(|value| value.to_string())
}

#[cfg(test)]
mod tests {
  use std::path::PathBuf;

  use rusqlite::{Connection, params};
  use tempfile::tempdir;
  use tokn_opencode_protocol::rollout::v1::{MessageItem, PartItem};
  use tokn_session_core::AgentEvent;

  use crate::schema::OpenCodeCapabilities;

  use super::{
    OpenCodeSessionSource, SessionDatabaseFlavor, load_messages, load_session_row, native_title, resolve_database_path,
  };

  #[test]
  fn resolves_persisted_database_paths_with_opencode_precedence() {
    let directory = tempdir().unwrap();
    let explicit_directory = directory.path().join("explicit");
    std::fs::create_dir(&explicit_directory).unwrap();
    let explicit = resolve_database_path(
      Some(explicit_directory.clone()),
      Some(":memory:".into()),
      None,
      None,
      None,
    )
    .unwrap();
    assert_eq!(explicit, explicit_directory.join("opencode.db"));

    let absolute = directory.path().join("custom.db");
    assert_eq!(
      resolve_database_path(None, Some(absolute.clone().into_os_string()), None, None, None).unwrap(),
      absolute,
    );

    let xdg_root = PathBuf::from("xdg-data");
    assert_eq!(
      resolve_database_path(
        None,
        Some("custom.db".into()),
        Some(xdg_root.clone().into_os_string()),
        Some("ignored-home".into()),
        None,
      )
      .unwrap(),
      xdg_root.join("opencode/custom.db"),
    );
    assert_eq!(
      resolve_database_path(
        None,
        None,
        Some(xdg_root.clone().into_os_string()),
        Some("ignored-home".into()),
        None,
      )
      .unwrap(),
      xdg_root.join("opencode/opencode.db"),
    );

    assert_eq!(
      resolve_database_path(None, None, None, Some("home".into()), Some("profile".into())).unwrap(),
      PathBuf::from("home/.local/share/opencode/opencode.db"),
    );
    assert_eq!(
      resolve_database_path(None, None, None, None, Some("profile".into())).unwrap(),
      PathBuf::from("profile/.local/share/opencode/opencode.db"),
    );
  }

  #[test]
  fn rejects_in_memory_database_for_persisted_discovery() {
    let error = resolve_database_path(None, Some(":memory:".into()), Some("xdg-data".into()), None, None).unwrap_err();

    assert!(error.contains(":memory:"));
    assert!(error.contains("no persisted sessions"));
  }

  #[test]
  fn lists_message_counts_for_multiple_sessions_including_empty_ones() {
    let directory = tempdir().unwrap();
    let database_path = directory.path().join("opencode.db");
    let connection = Connection::open(&database_path).unwrap();
    connection
      .execute_batch(
        r#"create table session (
             id text primary key, parent_id text, directory text not null,
             time_created integer not null, time_updated integer not null
           );
           create table message (
             id text primary key, session_id text not null,
             time_created integer, data text not null
           );
           create table part (
             id text primary key, message_id text not null,
             session_id text not null, time_created integer, data text not null
           );
           insert into session values
             ('empty', null, '/tmp', 1, 1),
             ('one', null, '/tmp', 2, 2),
             ('two', null, '/tmp', 3, 3);
           insert into message values
             ('m1', 'one', 1, '{}'),
             ('m2', 'two', 2, '{}'),
             ('m3', 'two', 3, '{}');"#,
      )
      .unwrap();

    let source = OpenCodeSessionSource::new(Some(database_path));
    let counts: std::collections::HashMap<_, _> = source
      .list_sessions()
      .unwrap()
      .into_iter()
      .map(|session| (session.id, session.message_count))
      .collect();
    assert_eq!(counts.get("empty"), Some(&0));
    assert_eq!(counts.get("one"), Some(&1));
    assert_eq!(counts.get("two"), Some(&2));
    for (id, expected) in [("empty", 0), ("one", 1), ("two", 2)] {
      let loaded = source.load_session_records_exact(id, false).unwrap();
      assert_eq!(loaded.reference.message_count, expected);
    }
  }

  #[test]
  fn scan_reader_reuses_connection_without_pinning_a_wal_revision() {
    let directory = tempdir().unwrap();
    let database_path = directory.path().join("opencode.db");
    let writer = Connection::open(&database_path).unwrap();
    writer
      .execute_batch(
        r#"pragma journal_mode = wal;
           create table session (
             id text primary key, parent_id text, directory text not null,
             time_created integer not null, time_updated integer not null
           );
           create table message (
             id text primary key, session_id text not null,
             time_created integer, data text not null
           );
           create table part (
             id text primary key, message_id text not null,
             session_id text not null, time_created integer, data text not null
           );
           insert into session values ('one', null, '/tmp', 1, 1);
           insert into message values ('message', 'one', 1, '{"role":"user"}');
           insert into part values ('part', 'message', 'one', 1, '{"type":"text","text":"before"}');"#,
      )
      .unwrap();

    let source = OpenCodeSessionSource::new(Some(database_path));
    let mut reader = source.scan_reader().unwrap();
    assert_eq!(reader.list_sessions().unwrap()[0].message_count, 1);
    writer
      .execute(
        "update part set data = '{\"type\":\"text\",\"text\":\"after\"}' where id = 'part'",
        [],
      )
      .unwrap();
    let updated = reader.load_session_records_exact("one", false).unwrap();
    assert_eq!(updated.reference.preview.as_deref(), Some("after"));
    writer
      .execute(
        "update part set data = '{\"type\":\"text\",\"text\":\"later\"}' where id = 'part'",
        [],
      )
      .unwrap();
    let later = reader.load_session_records_exact("one", false).unwrap();
    assert_eq!(later.reference.preview.as_deref(), Some("later"));
  }

  #[test]
  fn lists_and_loads_database_without_model_column() {
    let directory = tempdir().expect("temporary directory should be created");
    let database_path = directory.path().join("opencode.db");
    let connection = Connection::open(&database_path).expect("database should open");
    connection
      .execute_batch(
        r#"pragma journal_mode = wal;
         create table session (
           id text primary key,
           parent_id text,
           directory text not null,
           time_created integer not null,
           time_updated integer not null
         );
         create table message (
           id text primary key,
           session_id text not null,
           time_created integer,
           data text not null
         );
         create table part (
           id text primary key,
           message_id text not null,
           session_id text not null,
           time_created integer,
           data text not null
         );
         insert into session (
           id, parent_id, directory, time_created, time_updated
         ) values (
           'ses_without_model', null, '/tmp/without-model', 1, 2
         );
         insert into message (
           id, session_id, time_created, data
         ) values (
           'msg_user',
           'ses_without_model',
           1,
           '{"role":"user","model":{"providerID":"openai","modelID":"gpt-5"}}'
         );
         insert into part (
           id, message_id, session_id, time_created, data
         ) values (
           'prt_text',
           'msg_user',
           'ses_without_model',
           1,
           '{"type":"text","text":"hello"}'
         );"#,
      )
      .expect("fixture schema without model should be created");

    let source = OpenCodeSessionSource::new(Some(database_path));
    let sessions = source
      .list_sessions()
      .expect("schema without model should remain listable");
    let relations = source
      .list_session_relations()
      .expect("catalog metadata should remain listable without counts");
    let headers = source
      .list_session_headers()
      .expect("catalog headers should keep creation and update time separate");
    let session = source
      .load_session_exact("ses_without_model")
      .expect("schema without model should remain loadable");

    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, "ses_without_model");
    assert_eq!(sessions[0].message_count, 1);
    assert_eq!(relations.len(), 1);
    assert_eq!(relations[0].id, "ses_without_model");
    assert_eq!(relations[0].message_count, 0);
    assert_eq!(relations[0].title, None);
    assert_eq!(relations[0].preview, None);
    assert_eq!(headers[0].timestamp.as_deref(), Some("1"));
    assert_eq!(headers[0].updated_at.as_deref(), Some("2"));
    assert_eq!(headers[0].updated_at_ms, Some(2));
    assert_eq!(headers[0].title, None);
    assert_eq!(headers[0].preview, None);
    let hydrated = source
      .hydrate_session_header(headers[0].clone())
      .expect("legacy header should hydrate its preview");
    assert_eq!(hydrated.preview.as_deref(), Some("hello"));
    assert_eq!(session.reference.id, "ses_without_model");
    assert_eq!(session.reference.cwd.as_deref(), Some("/tmp/without-model"));
    assert_eq!(session.reference.title, None);
    assert_eq!(session.reference.preview.as_deref(), Some("hello"));
    assert!(session.events.iter().any(|event| matches!(
      event,
      AgentEvent::ProviderChanged(event)
        if event.model_provider.as_deref() == Some("openai")
          && event.model_id.as_deref() == Some("gpt-5")
    )));
  }

  #[test]
  fn preserves_session_model_when_column_exists() {
    let connection = Connection::open_in_memory().expect("database should open");
    connection
      .execute_batch(
        r#"create table session (
           id text primary key,
           parent_id text,
           directory text not null,
           model text,
           time_created integer not null,
           time_updated integer not null
         );
         create table message (
           id text primary key,
           session_id text not null,
           time_created integer,
           data text not null
         );
         create table part (
           id text primary key,
           message_id text not null,
           session_id text not null,
           time_created integer,
           data text not null
         );
         insert into session (
           id, parent_id, directory, model, time_created, time_updated
         ) values (
           'ses_with_model',
           null,
           '/tmp/with-model',
           '{"id":"gpt-5","providerID":"openai"}',
           1,
           2
         );"#,
      )
      .expect("fixture schema with model should be created");

    let capabilities = OpenCodeCapabilities::detect(&connection).expect("schema with model should be detected");
    let session = load_session_row(
      &connection,
      capabilities,
      "ses_with_model",
      SessionDatabaseFlavor::OpenCode,
    )
    .expect("schema with model should remain loadable")
    .expect("fixture session should exist");
    let model = session.model.expect("session model should be preserved");

    assert_eq!(model.id.as_deref(), Some("gpt-5"));
    assert_eq!(model.provider_id.as_deref(), Some("openai"));
  }

  #[test]
  fn keeps_native_titles_but_filters_exact_opencode_placeholders() {
    assert_eq!(
      native_title(Some("  Useful session title  ".to_string())).as_deref(),
      Some("Useful session title")
    );
    assert_eq!(native_title(Some("   ".to_string())), None);
    assert_eq!(
      native_title(Some("New session - 2026-06-06T12:34:56.789Z".to_string())),
      None
    );
    assert_eq!(
      native_title(Some("Child session - 2026-06-06T12:34:56.789Z".to_string())),
      None
    );
    assert_eq!(
      native_title(Some("New session - custom".to_string())).as_deref(),
      Some("New session - custom")
    );
  }

  #[test]
  fn uses_first_real_user_text_when_native_title_is_a_placeholder() {
    let directory = tempdir().expect("temporary directory should be created");
    let database_path = directory.path().join("opencode.db");
    let connection = Connection::open(&database_path).expect("database should open");
    connection
      .execute_batch(
        r#"create table session (
           id text primary key,
           parent_id text,
           directory text not null,
           title text not null,
           time_created integer not null,
           time_updated integer not null
         );
         create table message (
           id text primary key,
           session_id text not null,
           time_created integer,
           data text not null
         );
         create table part (
           id text primary key,
           message_id text not null,
           session_id text not null,
           time_created integer,
           data text not null
         );
         insert into session (
           id, parent_id, directory, title, time_created, time_updated
         ) values
           ('ses_placeholder', null, '/tmp/placeholder', 'New session - 2026-06-06T12:34:56.789Z', 1, 3),
           ('ses_named', null, '/tmp/named', 'Generated title', 2, 4);
         insert into message (id, session_id, time_created, data) values
           ('msg_assistant', 'ses_placeholder', 1, '{"role":"assistant"}'),
           ('msg_user', 'ses_placeholder', 2, '{"role":"user"}');
         insert into part (id, message_id, session_id, time_created, data) values
           ('prt_assistant', 'msg_assistant', 'ses_placeholder', 1, '{"type":"text","text":"not the user"}'),
           ('prt_synthetic', 'msg_user', 'ses_placeholder', 2, '{"type":"text","text":"generated context","synthetic":true}'),
           ('prt_ignored', 'msg_user', 'ses_placeholder', 2, '{"type":"text","text":"ignored context","ignored":true}'),
           ('prt_user', 'msg_user', 'ses_placeholder', 3, '{"type":"text","text":"  actual request  "}');"#,
      )
      .expect("fixture schema with title should be created");
    drop(connection);

    let source = OpenCodeSessionSource::new(Some(database_path));
    let headers = source.list_session_headers().expect("title catalog should be listable");
    let named = headers
      .iter()
      .find(|header| header.id == "ses_named")
      .expect("named session should exist");
    let placeholder = headers
      .iter()
      .find(|header| header.id == "ses_placeholder")
      .expect("placeholder session should exist");

    assert_eq!(named.title.as_deref(), Some("Generated title"));
    assert_eq!(named.preview, None);
    assert_eq!(placeholder.title, None);
    assert_eq!(placeholder.preview, None);

    let hydrated = source
      .hydrate_session_header(placeholder.clone())
      .expect("placeholder header should hydrate");
    assert_eq!(hydrated.title, None);
    assert_eq!(hydrated.preview.as_deref(), Some("actual request"));
    let loaded_placeholder = source.load_session_records_exact("ses_placeholder", false).unwrap();
    assert_eq!(loaded_placeholder.reference.message_count, 2);
    assert_eq!(
      loaded_placeholder.reference.preview.as_deref(),
      hydrated.preview.as_deref()
    );
    let loaded_named = source.load_session_records_exact("ses_named", false).unwrap();
    assert_eq!(loaded_named.reference.message_count, 0);
    assert_eq!(loaded_named.reference.title.as_deref(), Some("Generated title"));
    assert_eq!(loaded_named.reference.preview, None);
  }

  #[test]
  fn loads_unknown_payloads_without_aborting_the_session() {
    let connection = Connection::open_in_memory().expect("database should open");
    connection
      .execute_batch(
        "create table session (id text primary key, parent_id text, directory text, time_created integer, time_updated integer);
         create table message (
           id text primary key,
           session_id text not null,
           time_created integer,
           data text not null
         );
         create table part (
           id text primary key,
           message_id text not null,
           session_id text not null,
           time_created integer,
           data text not null
         );",
      )
      .expect("fixture schema should be created");
    connection
      .execute(
        "insert into message (id, session_id, time_created, data)
         values (?1, ?2, ?3, ?4)",
        params![
          "msg_1",
          "ses_1",
          1_i64,
          r#"{"role":"future-role","payload":{"answer":42}}"#
        ],
      )
      .expect("message fixture should insert");
    connection
      .execute(
        "insert into part (id, message_id, session_id, time_created, data)
         values (?1, ?2, ?3, ?4, ?5)",
        params![
          "prt_1",
          "msg_1",
          "ses_1",
          2_i64,
          r#"{"type":"future-part","answer":42}"#
        ],
      )
      .expect("part fixture should insert");

    let capabilities = OpenCodeCapabilities::detect(&connection).unwrap();
    let messages = load_messages(&connection, capabilities, "ses_1", SessionDatabaseFlavor::OpenCode)
      .expect("unknown payloads should remain loadable");
    assert_eq!(messages.len(), 1);
    assert!(matches!(
      messages[0].data.item(),
      MessageItem::Unknown(item) if item.native_type.as_deref() == Some("future-role")
    ));
    assert_eq!(messages[0].parts[0].id, "prt_1");
    assert!(matches!(
      messages[0].parts[0].data.item(),
      PartItem::Unknown(item) if item.native_type.as_deref() == Some("future-part")
    ));
  }
}
