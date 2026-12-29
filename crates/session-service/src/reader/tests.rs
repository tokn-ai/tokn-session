use super::*;
use crate::journal::WORK_PAGE;
use tempfile::TempDir;
use tokn_session_opencode::OpenCodeSessionSource;

struct CodexHistoryFixture {
  directory: TempDir,
  base_path: PathBuf,
  head_path: PathBuf,
  base: String,
}

impl CodexHistoryFixture {
  fn new() -> Self {
    let directory = TempDir::new().unwrap();
    let base_path = directory.path().join("rollout-base-linked.jsonl");
    let head_path = directory.path().join("rollout-head-linked.jsonl");
    let base = format!(
      "{}\n{}\n",
      serde_json::json!({"ordinal": 0, "type": "session_meta", "payload": {
        "id": "linked", "history_mode": "paginated", "cwd": "/tmp"
      }}),
      Self::message(1, "old hello")
    );
    std::fs::write(&base_path, &base).unwrap();
    let head = format!(
      "{}\n{}\n",
      serde_json::json!({"ordinal": 2, "type": "session_meta", "payload": {
        "id": "linked", "history_mode": "paginated", "cwd": "/tmp",
        "history_base": {"thread_id": "linked", "end_ordinal_exclusive": 2, "end_byte_offset": base.len()}
      }}),
      Self::message(3, "new message")
    );
    std::fs::write(&head_path, head).unwrap();
    Self {
      directory,
      base_path,
      head_path,
      base,
    }
  }

  fn message(ordinal: u64, text: &str) -> String {
    serde_json::json!({"ordinal": ordinal, "type": "event_msg", "payload": {
      "type": "item_completed", "thread_id": "linked", "turn_id": format!("turn-{ordinal}"),
      "item": {"type": "UserMessage", "id": format!("message-{ordinal}"),
        "content": [{"type": "text", "text": text}]}
    }})
    .to_string()
  }

  fn reader(&self, native: bool) -> SessionReader {
    SessionReader::new(
      SourceEntry {
        key: "linked".into(),
        provider: Provider::Codex,
        header: serde_json::from_value(serde_json::json!({"id": "linked", "path": self.head_path})).unwrap(),
      },
      native,
      self.directory.path().into(),
    )
    .unwrap()
  }

  fn messages(reader: &SessionReader) -> Vec<String> {
    reader
      .snapshot
      .records
      .iter()
      .flat_map(|record| record.record.events)
      .filter_map(|event| {
        if let tokn_session_core::AgentEvent::Message(message) = event {
          Some(message.text)
        } else {
          None
        }
      })
      .collect()
  }
}

#[test]
fn compressed_codex_snapshot_uses_history_reader_and_preserves_logical_paths() {
  let fixture = CodexHistoryFixture::new();
  let entry = |path: &PathBuf| SourceEntry {
    key: "linked".into(),
    provider: Provider::Codex,
    header: serde_json::from_value(serde_json::json!({"id": "linked", "path": path})).unwrap(),
  };
  let plain = SessionReader::new(entry(&fixture.base_path), true, fixture.directory.path().into()).unwrap();
  let initial_ids = plain
    .snapshot
    .records
    .iter()
    .map(|record| record.record.record_id)
    .collect::<Vec<_>>();
  let compressed_path = fixture.base_path.with_extension("jsonl.zst");
  std::fs::write(
    &compressed_path,
    zstd::stream::encode_all(fixture.base.as_bytes(), 0).unwrap(),
  )
  .unwrap();
  std::fs::remove_file(&fixture.base_path).unwrap();

  let mut readers = Vec::new();
  for path in [&fixture.base_path, &compressed_path] {
    let mut reader = SessionReader::new(entry(path), true, fixture.directory.path().into()).unwrap();
    assert!(reader.input.rows_parsed().is_some());
    assert_eq!(CodexHistoryFixture::messages(&reader), ["old hello"]);
    assert!(reader.snapshot.records.iter().all(|record| &record.path == path));
    assert!(
      reader
        .snapshot
        .records
        .iter()
        .all(|record| record.record.native.is_some())
    );
    assert_eq!(
      reader
        .snapshot
        .records
        .iter()
        .map(|record| record.record.record_id)
        .collect::<Vec<_>>(),
      initial_ids
    );
    assert!(!reader.poll().unwrap());
    readers.push(reader);
  }
  std::fs::write(&fixture.base_path, fixture.base.replace("old hello", "new hello")).unwrap();
  for reader in &mut readers {
    assert!(reader.poll().unwrap());
    assert_eq!(CodexHistoryFixture::messages(reader), ["new hello"]);
    assert!(
      reader
        .snapshot
        .records
        .iter()
        .all(|record| record.path == reader.snapshot.entry.header.path)
    );
  }
}

#[test]
fn compressed_codex_prefix_is_included_in_viewer_snapshot() {
  let fixture = CodexHistoryFixture::new();
  let compressed_path = fixture.base_path.with_extension("jsonl.zst");
  std::fs::write(
    &compressed_path,
    zstd::stream::encode_all(fixture.base.as_bytes(), 0).unwrap(),
  )
  .unwrap();
  std::fs::remove_file(&fixture.base_path).unwrap();
  let mut reader = fixture.reader(false);
  assert_eq!(CodexHistoryFixture::messages(&reader), ["old hello", "new message"]);
  assert!(!reader.poll().unwrap());
  let previous = reader.snapshot.clone();
  std::fs::write(&compressed_path, b"invalid compressed frame").unwrap();
  assert!(reader.poll().is_err());
  assert_eq!(reader.snapshot.revision, previous.revision);
  assert_eq!(CodexHistoryFixture::messages(&reader), ["old hello", "new message"]);
}

#[test]
fn linked_codex_history_survives_appends_and_buffers_partial_rows() {
  use std::io::Write;
  let fixture = CodexHistoryFixture::new();
  let mut reader = fixture.reader(true);
  assert_eq!(CodexHistoryFixture::messages(&reader), ["old hello", "new message"]);
  assert!(
    reader
      .snapshot
      .records
      .iter()
      .all(|record| record.path == fixture.head_path)
  );
  assert!(
    reader
      .snapshot
      .records
      .iter()
      .all(|record| record.record.native.is_some())
  );
  let initial = reader.snapshot.clone();
  let mut file = std::fs::OpenOptions::new()
    .append(true)
    .open(&fixture.head_path)
    .unwrap();
  writeln!(file, "{}", CodexHistoryFixture::message(4, "next message")).unwrap();
  assert!(reader.poll().unwrap());
  assert_eq!(reader.snapshot.generation, initial.generation);
  assert_eq!(
    CodexHistoryFixture::messages(&reader),
    ["old hello", "new message", "next message"]
  );
  assert!(initial.records.same_journal(&reader.snapshot.records));
  write!(file, "{}", CodexHistoryFixture::message(5, "partial message")).unwrap();
  assert!(!reader.poll().unwrap());
  writeln!(file).unwrap();
  assert!(reader.poll().unwrap());
  assert_eq!(reader.snapshot.generation, initial.generation);
  assert_eq!(
    CodexHistoryFixture::messages(&reader).last(),
    Some(&"partial message".to_owned())
  );
}

#[test]
fn linked_codex_prefix_edits_reset_and_missing_history_preserves_last_good_snapshot() {
  let fixture = CodexHistoryFixture::new();
  let mut reader = fixture.reader(false);
  let initial = reader.snapshot.clone();
  std::fs::write(&fixture.base_path, fixture.base.replace("old hello", "new hello")).unwrap();
  // File timestamps can otherwise coalesce writes on some test filesystems.
  std::fs::File::open(&fixture.base_path)
    .unwrap()
    .set_modified(SystemTime::now() + std::time::Duration::from_secs(1))
    .unwrap();
  assert!(reader.poll().unwrap());
  assert_ne!(reader.snapshot.generation, initial.generation);
  assert_eq!(CodexHistoryFixture::messages(&reader), ["new hello", "new message"]);
  let last_good = reader.snapshot.clone();
  std::fs::remove_file(&fixture.base_path).unwrap();
  assert!(reader.poll().is_err());
  assert_eq!(reader.snapshot.generation, last_good.generation);
  assert_eq!(reader.snapshot.revision, last_good.revision);
  assert_eq!(CodexHistoryFixture::messages(&reader), ["new hello", "new message"]);
}

#[test]
fn linked_codex_failed_batch_does_not_advance_the_published_snapshot() {
  use std::io::Write;
  let fixture = CodexHistoryFixture::new();
  let mut reader = fixture.reader(false);
  let initial = reader.snapshot.clone();
  let head = std::fs::read_to_string(&fixture.head_path).unwrap();
  let good_row = CodexHistoryFixture::message(4, "survives retry");
  let mut file = std::fs::OpenOptions::new()
    .append(true)
    .open(&fixture.head_path)
    .unwrap();
  writeln!(file, "{good_row}\nnot json").unwrap();
  assert!(reader.poll().is_err());
  assert!(reader.poll().is_err());
  assert_eq!(reader.snapshot.revision, initial.revision);
  assert_eq!(CodexHistoryFixture::messages(&reader), ["old hello", "new message"]);
  std::fs::write(&fixture.head_path, format!("{head}{good_row}\n")).unwrap();
  assert!(reader.poll().unwrap());
  assert_ne!(reader.snapshot.generation, initial.generation);
  assert_eq!(
    CodexHistoryFixture::messages(&reader),
    ["old hello", "new message", "survives retry"]
  );
}

#[test]
fn linked_codex_parent_growth_does_not_refresh_or_replace_the_child_snapshot() {
  use std::io::Write;
  let fixture = CodexHistoryFixture::new();
  let mut reader = fixture.reader(false);
  let initial = reader.snapshot.clone();
  let mut parent = std::fs::OpenOptions::new()
    .append(true)
    .open(&fixture.base_path)
    .unwrap();
  writeln!(parent, "{}", CodexHistoryFixture::message(2, "later parent work")).unwrap();
  assert!(!reader.poll().unwrap());
  assert_eq!(reader.snapshot.generation, initial.generation);
  assert_eq!(reader.snapshot.revision, initial.revision);
  assert!(initial.records.same_journal(&reader.snapshot.records));
  assert_eq!(CodexHistoryFixture::messages(&reader), ["old hello", "new message"]);
}

struct Fixture {
  directory: TempDir,
  path: PathBuf,
  database: rusqlite::Connection,
}

#[test]
fn plain_codex_rejected_batch_retries_without_losing_or_duplicating_messages() {
  use std::io::Write;
  let directory = TempDir::new().unwrap();
  let path = directory.path().join("rollout-plain.jsonl");
  let message =
    |text: &str| serde_json::json!({"type":"event_msg", "payload":{"type":"user_message", "message":text}}).to_string();
  let initial = format!(
    "{}\n{}\n",
    serde_json::json!({"type":"session_meta", "payload":{"id":"linked", "cwd":"/tmp"}}),
    message("initial message")
  );
  std::fs::write(&path, &initial).unwrap();
  let entry = SourceEntry {
    key: "plain".into(),
    provider: Provider::Codex,
    header: serde_json::from_value(serde_json::json!({"id":"linked", "path":path})).unwrap(),
  };
  let mut reader = SessionReader::new(entry, false, directory.path().into()).unwrap();
  let before = reader.snapshot.clone();
  let good = message("recovered message");
  writeln!(
    std::fs::OpenOptions::new().append(true).open(&path).unwrap(),
    "{good}\ninvalid"
  )
  .unwrap();
  assert!(reader.poll().is_err());
  assert!(reader.poll().is_err(), "retry must inspect the rejected batch again");
  assert_eq!(reader.snapshot.revision, before.revision);
  assert_eq!(CodexHistoryFixture::messages(&reader), ["initial message"]);
  std::fs::write(&path, format!("{initial}{good}\n")).unwrap();
  assert!(reader.poll().unwrap());
  assert_eq!(
    CodexHistoryFixture::messages(&reader),
    ["initial message", "recovered message"]
  );
  assert!(!reader.poll().unwrap());
}

#[test]
fn cancelled_reader_skips_initial_source_access_and_later_polls() {
  let fixture = Fixture::new();
  let entry = fixture.reader(false).snapshot.entry;
  let cancelled = CancellationToken::new();
  cancelled.cancel();
  let mut missing = entry.clone();
  missing.header.path = fixture.directory.path().join("missing.db");
  let error = SessionReader::open(
    missing,
    NativePayloads::Disabled,
    fixture.directory.path().into(),
    Some(cancelled),
    ReadMode::Report,
    PresentationSource::Provider,
  )
  .err()
  .unwrap();
  assert!(
    error.contains("cancelled"),
    "cancellation wins over missing source: {error}"
  );
  let cancel = CancellationToken::new();
  let mut reader = SessionReader::open(
    entry,
    NativePayloads::Disabled,
    fixture.directory.path().into(),
    Some(cancel.clone()),
    ReadMode::Report,
    PresentationSource::Provider,
  )
  .unwrap();
  let before = reader.snapshot.clone();
  cancel.cancel();
  assert!(reader.poll().unwrap_err().contains("cancelled"));
  assert_eq!(reader.snapshot.revision, before.revision);
  assert_eq!(reader.database_reads, 1);
}

impl Fixture {
  fn new() -> Self {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("opencode.db");
    let database = rusqlite::Connection::open(&path).unwrap();
    database.execute_batch(r#"
      pragma journal_mode = wal;
      create table session (id text primary key, parent_id text, directory text, title text, time_created integer, time_updated integer);
      create table message (id text primary key, session_id text, time_created integer, data text);
      create table part (id text primary key, message_id text, session_id text, time_created integer, data text);
      insert into session values ('one', null, '/tmp', null, 1, 1), ('other', null, '/tmp', null, 1, 1);
      insert into message values ('m1', 'one', 1, '{"role":"user"}');
      insert into part values ('p1', 'm1', 'one', 1, '{"type":"text","text":"hello"}');
    "#).unwrap();
    Self {
      directory,
      path,
      database,
    }
  }

  fn reader(&self, native: bool) -> SessionReader {
    let source = OpenCodeSessionSource::new(Some(self.path.clone()));
    let header = source
      .list_session_headers()
      .unwrap()
      .into_iter()
      .find(|h| h.id == "one")
      .unwrap();
    SessionReader::new(
      SourceEntry {
        key: "one".into(),
        provider: Provider::OpenCode,
        header,
      },
      native,
      self.directory.path().into(),
    )
    .unwrap()
  }

  fn poll(&self, reader: &mut SessionReader) -> Result<bool, String> {
    // Force reconciliation, including the case where a platform's mtime
    // granularity coalesces test writes. No timing-dependent sleeps needed.
    reader.advance(true, ())
  }
}

#[test]
fn unrelated_writes_and_wal_checkpoint_do_not_publish_or_reset() {
  let fixture = Fixture::new();
  for native in [false, true] {
    let mut reader = fixture.reader(native);
    let initial = reader.snapshot.clone();
    assert_eq!(reader.database_reads, 1);
    assert!(!reader.poll().unwrap());
    assert_eq!(reader.database_reads, 1, "unchanged versions must not read SQLite rows");
    fixture
      .database
      .execute_batch("update session set time_updated = time_updated + 1 where id = 'other'")
      .unwrap();
    assert!(!fixture.poll(&mut reader).unwrap());
    fixture
      .database
      .execute_batch("pragma wal_checkpoint(truncate)")
      .unwrap();
    assert!(!fixture.poll(&mut reader).unwrap());
    assert_eq!(reader.snapshot.generation, initial.generation);
    assert_eq!(reader.snapshot.revision, initial.revision);
    assert!(initial.records.same_journal(&reader.snapshot.records));
  }
}

#[test]
fn append_keeps_generation_and_reuses_history_despite_session_timestamp_change() {
  let fixture = Fixture::new();
  let mut reader = fixture.reader(false);
  let initial = reader.snapshot.clone();
  fixture
    .database
    .execute_batch(
      r#"
    insert into message values ('m2', 'one', 2, '{"role":"user"}');
    insert into part values ('p2', 'm2', 'one', 2, '{"type":"text","text":"world"}');
    update session set time_updated = 2 where id = 'one';
  "#,
    )
    .unwrap();
  assert!(fixture.poll(&mut reader).unwrap());
  assert_eq!(reader.snapshot.generation, initial.generation);
  assert_eq!(reader.snapshot.records.len(), 3);
  assert!(initial.records.same_journal(&reader.snapshot.records));
  assert_eq!(reader.snapshot.entry.header.timestamp.as_deref(), Some("1"));
  assert_eq!(reader.snapshot.entry.header.updated_at.as_deref(), Some("2"));
  assert!(!fixture.poll(&mut reader).unwrap());
}

#[test]
fn native_only_changes_are_visible_only_when_requested() {
  let fixture = Fixture::new();
  let mut plain = fixture.reader(false);
  let mut native = fixture.reader(true);
  let initial = native.snapshot.clone();
  fixture
    .database
    .execute_batch(r#"update message set data = '{"role":"user","future_field":42}' where id = 'm1'"#)
    .unwrap();
  assert!(!fixture.poll(&mut plain).unwrap());
  assert!(fixture.poll(&mut native).unwrap());
  assert_eq!(native.snapshot.generation, initial.generation);
  assert!(native.snapshot.records.same_journal(&initial.records));
  assert!(native.snapshot.revision > initial.revision);
  assert!(
    native
      .snapshot
      .records
      .replacements_after(initial.revision)
      .next()
      .is_some()
  );
  assert!(initial.records.replacements_after(0).next().is_none());
  fixture
    .database
    .execute_batch("update session set time_updated = 2 where id = 'one'")
    .unwrap();
  let plain_generation = plain.snapshot.generation.clone();
  assert!(fixture.poll(&mut plain).unwrap(), "metadata-only commit");
  assert_eq!(plain.snapshot.generation, plain_generation);
  assert!(fixture.poll(&mut native).unwrap());
  assert_eq!(native.snapshot.generation, initial.generation);
}

#[test]
fn edits_deletions_and_reordering_reset_even_without_timestamp_changes() {
  let fixture = Fixture::new();
  let mut reader = fixture.reader(false);
  for sql in [
    // Same-length edit in this session plus a timestamp change elsewhere.
    r#"update part set data = '{"type":"text","text":"edits"}' where id = 'p1'; update session set time_updated = 2 where id = 'other';"#,
    r#"insert into message values ('m0', 'one', 0, '{"role":"user"}')"#,
    "delete from message where id = 'm1'",
  ] {
    let generation = reader.snapshot.generation.clone();
    fixture.database.execute_batch(sql).unwrap();
    assert!(fixture.poll(&mut reader).unwrap());
    assert_ne!(reader.snapshot.generation, generation);
    let fresh = fixture.reader(false);
    assert_eq!(
      serde_json::to_value(reader.snapshot.records.iter().map(|r| r.record).collect::<Vec<_>>()).unwrap(),
      serde_json::to_value(fresh.snapshot.records.iter().map(|r| r.record).collect::<Vec<_>>()).unwrap()
    );
  }
}

#[test]
fn malformed_update_preserves_last_good_snapshot_and_recovers() {
  let fixture = Fixture::new();
  let mut reader = fixture.reader(false);
  let initial = reader.snapshot.clone();
  fixture
    .database
    .execute_batch("update part set data = 'invalid'")
    .unwrap();
  assert!(fixture.poll(&mut reader).is_err());
  assert_eq!(reader.snapshot.generation, initial.generation);
  assert_eq!(reader.snapshot.revision, initial.revision);
  fixture
    .database
    .execute_batch(r#"update part set data = '{"type":"text","text":"hello"}'"#)
    .unwrap();
  assert!(!fixture.poll(&mut reader).unwrap());
}

#[cfg(unix)]
#[test]
fn replaced_database_resets_even_when_contents_match() {
  let fixture = Fixture::new();
  let mut reader = fixture.reader(false);
  let initial = reader.snapshot.generation.clone();
  fixture
    .database
    .execute_batch("pragma wal_checkpoint(truncate)")
    .unwrap();
  let replacement = fixture.directory.path().join("replacement.db");
  std::fs::copy(&fixture.path, &replacement).unwrap();
  drop(fixture.database);
  std::fs::rename(replacement, &fixture.path).unwrap();
  assert!(reader.poll().unwrap());
  assert_ne!(reader.snapshot.generation, initial);
}

#[test]
fn zcode_uses_its_identity_and_cached_sqlite_reconciliation() {
  let fixture = Fixture::new();
  let mut entry = fixture.reader(false).snapshot.entry;
  entry.provider = Provider::ZCode;
  let mut reader = SessionReader::new(entry, true, fixture.path.clone()).unwrap();
  assert!(
    reader
      .snapshot
      .records
      .iter()
      .all(|record| record.topic == "zcode.one" && record.session.provider == Provider::ZCode)
  );
  assert!(
    reader
      .snapshot
      .records
      .iter()
      .flat_map(|record| record.record.events)
      .all(|event| serde_json::to_value(event).unwrap()["provider"] == "zcode")
  );
  let initial = reader.snapshot.generation.clone();
  fixture
    .database
    .execute_batch(r#"update part set data = '{"type":"text","text":"changed"}' where id = 'p1'"#)
    .unwrap();
  assert!(fixture.poll(&mut reader).unwrap());
  assert_ne!(reader.snapshot.generation, initial);
  assert!(!fixture.poll(&mut reader).unwrap());
}

#[test]
fn grouped_files_buffer_partial_rows_reset_edits_and_preserve_native() {
  use std::io::Write;
  use tokn_session_source::catalog::SessionCatalog;
  for provider in [Provider::WorkBuddy, Provider::Dsh] {
    let root = TempDir::new().unwrap();
    let (relative, contents, append) = match provider {
      Provider::WorkBuddy => (
        "projects/work/session.jsonl",
        "{\"type\":\"message\",\"id\":\"one\",\"sessionId\":\"session\",\"role\":\"user\",\"content\":\"hello\",\"timestamp\":1}\n",
        "{\"type\":\"future\",\"id\":\"one\",\"value\":42}",
      ),
      _ => (
        "session/session.jsonl",
        "{\"type\":\"session\",\"version\":0,\"id\":\"session\",\"createdAt\":1,\"delegationDepth\":0}\n{\"type\":\"future\",\"seq\":0,\"value\":\"hello\"}\n",
        "{\"type\":\"future\",\"seq\":1,\"value\":42}",
      ),
    };
    let path = root.path().join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, contents).unwrap();
    let header = SessionCatalog::list_session_headers(provider, Some(root.path().into()))
      .unwrap()
      .remove(0);
    let entry = SourceEntry {
      key: "session".into(),
      provider,
      header,
    };
    let mut reader = SessionReader::new(entry, true, root.path().into()).unwrap();
    let initial = reader.snapshot.clone();
    assert!(initial.records.iter().any(|r| r.record.native.is_some()));
    let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
    file.write_all(append.as_bytes()).unwrap();
    assert!(!reader.advance(true, ()).unwrap(), "no complete new row");
    file.write_all(b"\n").unwrap();
    assert!(reader.advance(true, ()).unwrap());
    assert_eq!(initial.generation, reader.snapshot.generation);
    assert_eq!(initial.records.len() + 1, reader.snapshot.records.len());
    let ids: std::collections::HashSet<_> = reader.snapshot.records.iter().map(|r| r.record.record_id).collect();
    assert_eq!(
      ids.len(),
      reader.snapshot.records.len(),
      "duplicate native IDs must not collapse"
    );
    std::fs::write(&path, format!("{}{append}\n", contents.replace("hello", "edits"))).unwrap();
    assert!(reader.advance(true, ()).unwrap());
    assert_ne!(initial.generation, reader.snapshot.generation);
    let last_good = reader.snapshot.revision;
    std::fs::write(&path, "invalid\n").unwrap();
    assert!(reader.advance(true, ()).is_err());
    assert_eq!(reader.snapshot.revision, last_good);
  }
}

#[test]
fn assembled_dsh_output_resets_prior_stream_batches() {
  use tokn_session_core::Provider as Source;
  use tokn_session_source::catalog::SessionCatalog;
  let root = TempDir::new().unwrap();
  let path = root.path().join("session.jsonl");
  let fixture = include_str!("../../tests/fixtures/dsh/basic/session.jsonl");
  let split = fixture.find("{\"type\":\"assistant/message\"").unwrap();
  std::fs::write(&path, &fixture[..split]).unwrap();
  let header = SessionCatalog::list_session_headers(Source::Dsh, Some(root.path().into()))
    .unwrap()
    .remove(0);
  let entry = SourceEntry {
    key: "dsh".into(),
    provider: Provider::Dsh,
    header,
  };
  let mut reader = SessionReader::new(entry, false, root.path().into()).unwrap();
  let initial = reader.snapshot.generation.clone();
  std::fs::write(&path, fixture).unwrap();
  assert!(reader.advance(true, ()).unwrap());
  assert_ne!(reader.snapshot.generation, initial);
  let expected = tokn_session_dsh::DshSessionSource::new(Some(root.path().into()))
    .load_session_records_path_with_id(
      &path,
      "dsh-fixture",
      false,
      tokn_session_source::MAX_MATERIALIZED_SOURCE_BYTES,
    )
    .unwrap();
  let expected = expected
    .records
    .into_iter()
    .flat_map(|row| row.events)
    .collect::<Vec<_>>();
  let events: Vec<_> = reader
    .snapshot
    .records
    .iter()
    .flat_map(|record| record.record.events)
    .collect();
  assert_eq!(
    serde_json::to_value(events).unwrap(),
    serde_json::to_value(expected).unwrap()
  );
}

#[test]
fn dsh_shared_sqlite_catalog_and_wal_only_appends_keep_exact_trace_identity() {
  use serde_json::json;
  use tokn_session_core::Provider as Source;
  use tokn_session_source::catalog::SessionCatalog;
  let root = TempDir::new().unwrap();
  let directory = root.path().join(".segments");
  std::fs::create_dir(&directory).unwrap();
  let path = directory.join("sessions.sqlite");
  let database = rusqlite::Connection::open(&path).unwrap();
  database.execute_batch("PRAGMA journal_mode=wal; PRAGMA wal_autocheckpoint=0;
    PRAGMA application_id=1146310723; PRAGMA user_version=1;
    CREATE TABLE traces(trace_uuid TEXT PRIMARY KEY,header TEXT,tail_segment_uuid TEXT,inherited_count INTEGER);
    CREATE TABLE segments(segment_uuid TEXT PRIMARY KEY,parent_segment_uuid TEXT,parent_end_seq INTEGER,base_seq INTEGER);
    CREATE TABLE frames(segment_uuid TEXT,start_seq INTEGER,end_seq INTEGER,codec INTEGER,payload BLOB,PRIMARY KEY(segment_uuid,start_seq));").unwrap();
  let message = |id: &str, seq: u64, text: &str| {
    json!({"type":"user/message","seq":seq,"time":seq,"surfaceOp":"append","data":{"id":format!("{id}-{seq}"),"role":"user","source":{"kind":"user"},"content":[{"type":"text","text":text}]}}).to_string().into_bytes()
  };
  for id in ["one", "two"] {
    let header = json!({"version":4,"id":id,"createdAt":1,"isSeeded":false,"delegationDepth":0});
    database
      .execute(
        "INSERT INTO traces VALUES(?1,?2,?1,0)",
        rusqlite::params![id, header.to_string()],
      )
      .unwrap();
    database
      .execute("INSERT INTO segments VALUES(?1,NULL,NULL,0)", [id])
      .unwrap();
    database
      .execute(
        "INSERT INTO frames VALUES(?1,0,1,0,?2)",
        rusqlite::params![id, message(id, 0, id)],
      )
      .unwrap();
  }
  database.execute_batch("PRAGMA wal_checkpoint(truncate)").unwrap();
  let catalog = SessionCatalog::list_session_header_catalog(Source::Dsh, Some(root.path().into())).unwrap();
  assert!(catalog.complete);
  assert_eq!(catalog.headers.len(), 2);
  assert!(catalog.headers.iter().all(|header| header.path == path));
  assert_eq!(
    tokn_session_dsh::read_session_header_exact(&path, "two").unwrap().id,
    "two"
  );
  let reader = |id: &str| {
    SessionReader::new(
      SourceEntry {
        key: format!("dsh-{id}"),
        provider: Provider::Dsh,
        header: catalog.headers.iter().find(|header| header.id == id).unwrap().clone(),
      },
      true,
      root.path().into(),
    )
    .unwrap()
  };
  let mut one = reader("one");
  let mut two = reader("two");
  assert_eq!(CodexHistoryFixture::messages(&one), ["one"]);
  assert_eq!(CodexHistoryFixture::messages(&two), ["two"]);
  let metadata = tokn_session_source::metadata::PresentationCache::default();
  let entries = [one.snapshot.entry.clone(), two.snapshot.entry.clone()];
  metadata.reconcile(&entries);
  metadata.step();
  let before = metadata.decorate(&entries);
  assert_eq!(before[0].header.preview.as_deref(), Some("one"));
  assert_eq!(before[1].header.preview.as_deref(), Some("two"));
  assert!(before.iter().all(|entry| entry.header.title.is_none()));
  let database_before = std::fs::read(&path).unwrap();
  let mut appended = message("one", 1, "WAL append");
  appended.push(b'\n');
  appended.extend_from_slice(json!({"type":"session/title","seq":2,"time":2,"data":{"title":"WAL title","messageSeqs":[0,1],"source":{"kind":"user"}}}).to_string().as_bytes());
  database
    .execute("INSERT INTO frames VALUES('one',1,3,0,?1)", [appended])
    .unwrap();
  assert_eq!(
    std::fs::read(&path).unwrap(),
    database_before,
    "the commit must remain only in WAL"
  );
  assert!(one.poll().unwrap());
  assert_eq!(CodexHistoryFixture::messages(&one), ["one", "WAL append"]);
  assert!(
    one
      .snapshot
      .records
      .iter()
      .all(|record| record.session.session_id == "one")
  );
  assert!(
    !two.poll().unwrap(),
    "another trace's WAL commit must not replace this trace's snapshot"
  );
  assert_eq!(CodexHistoryFixture::messages(&two), ["two"]);
  assert!(!one.poll().unwrap(), "the committed frame must not replay");
  for entry in &entries {
    metadata.refresh_followed(entry);
  }
  metadata.step();
  let after = metadata.decorate(&entries);
  assert_eq!(after[0].header.title.as_deref(), Some("WAL title"));
  assert_eq!(after[0].header.preview.as_deref(), Some("one"));
  assert_eq!(after[1].header.title, None);
  assert_eq!(after[1].header.preview.as_deref(), Some("two"));
}

#[test]
fn workbuddy_catalog_wal_updates_followed_presentation() {
  use tokn_session_core::Provider as Source;
  use tokn_session_source::catalog::SessionCatalog;
  let root = TempDir::new().unwrap();
  let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/workbuddy");
  let path = root.path().join("projects/fixture-workspace/wb-shell-command.jsonl");
  std::fs::create_dir_all(path.parent().unwrap()).unwrap();
  std::fs::copy(
    fixtures.join("projects/fixture-workspace/wb-shell-command.jsonl"),
    &path,
  )
  .unwrap();
  std::fs::copy(fixtures.join("workbuddy.db"), root.path().join("workbuddy.db")).unwrap();
  let header = SessionCatalog::list_session_headers(Source::WorkBuddy, Some(root.path().into()))
    .unwrap()
    .into_iter()
    .find(|h| h.id == "wb-shell-command")
    .unwrap();
  let entry = SourceEntry {
    key: "wb".into(),
    provider: Provider::WorkBuddy,
    header,
  };
  let mut reader = SessionReader::new(entry, false, root.path().into()).unwrap();
  let initial = reader.snapshot.generation.clone();
  let database = rusqlite::Connection::open(root.path().join("workbuddy.db")).unwrap();
  database.execute_batch("pragma journal_mode=wal; update sessions set title = 'Changed catalog title', custom_title = 'Changed catalog title' where id = 'wb-shell-command';").unwrap();
  assert!(reader.poll().unwrap());
  assert_eq!(
    reader.snapshot.entry.header.title.as_deref(),
    Some("Changed catalog title")
  );
  assert_eq!(reader.snapshot.generation, initial);
}

#[test]
fn lazy_codex_seeks_preserve_positions_without_expanding_the_tail() {
  use std::collections::BTreeMap;
  use std::io::Write;
  let directory = TempDir::new().unwrap();
  let path = directory.path().join("rollout-lazy.jsonl");
  let turn = |index| {
    format!(
      "{}\n{}\n",
      serde_json::json!({"type":"event_msg","payload":{"type":"task_started","turn_id":format!("turn-{index}")}}),
      serde_json::json!({"type":"event_msg","payload":{"type":"user_message","message":format!("prompt-{index}")}})
    )
  };
  let mut body = format!(
    "{}\n",
    serde_json::json!({"type":"session_meta","payload":{"id":"lazy","cwd":"/tmp"}})
  );
  for index in 0..8 {
    body.push_str(&turn(index));
  }
  std::fs::write(&path, body).unwrap();
  let mut reader = SessionReader::open(
    SourceEntry {
      key: "lazy".into(),
      provider: Provider::Codex,
      header: serde_json::from_value(serde_json::json!({"id":"lazy","path":path})).unwrap(),
    },
    NativePayloads::Disabled,
    directory.path().into(),
    None,
    ReadMode::Window,
    PresentationSource::Provider,
  )
  .unwrap();
  let positions = |reader: &SessionReader| {
    let mut result = BTreeMap::new();
    for index in 0..reader.snapshot.records.len() {
      let (record, start) = reader.snapshot.records.read(index).unwrap();
      for (offset, event) in record.record.events.into_iter().enumerate() {
        if let tokn_session_core::AgentEvent::Message(message) = event {
          result.insert(message.text, reader.snapshot.event_base + start + offset);
        }
      }
    }
    result
  };
  let generation = reader.snapshot.generation.clone();
  assert_eq!(positions(&reader).len(), 3);
  let base = reader.snapshot.event_base;
  let history = reader.snapshot.records.clone();
  let mut edge = base;
  let mut seen = positions(&reader);
  for expected in [6, 8] {
    let page = reader
      .select_pages(&history, None, crate::protocol::WindowSeek::Before(edge))
      .unwrap();
    assert!(page.anchor < edge);
    edge = page.anchor;
    for (message, position) in page_prompts(&page) {
      if let Some(old) = seen.insert(message, position) {
        assert_eq!(old, position);
      }
    }
    assert_eq!(page.has_earlier, expected != 8);
    assert_eq!(seen.len(), expected);
    assert_eq!(reader.snapshot.generation, generation);
    assert_eq!(reader.snapshot.event_base, base);
    assert_eq!(positions(&reader).len(), 3);
  }
  assert!(reader.snapshot.has_earlier);
  std::fs::OpenOptions::new()
    .append(true)
    .open(path)
    .unwrap()
    .write_all(turn(8).as_bytes())
    .unwrap();
  let before = positions(&reader);
  assert!(reader.poll().unwrap());
  let after = positions(&reader);
  assert_eq!(after.len(), 4);
  for (message, position) in before {
    assert_eq!(after[&message], position);
  }
}

fn lazy_codex_turn_fixture(continuations: usize) -> (TempDir, PathBuf, SessionReader) {
  lazy_codex_turns(8, continuations)
}

fn lazy_codex_turns(turns: usize, continuations: usize) -> (TempDir, PathBuf, SessionReader) {
  let directory = TempDir::new().unwrap();
  let path = directory.path().join("rollout-lazy-turns.jsonl");
  let mut rows = vec![serde_json::json!({"type":"session_meta","payload":{"id":"lazy","cwd":"/tmp"}})];
  for index in 0..turns {
    rows.push(
      serde_json::json!({"type":"event_msg","payload":{"type":"task_started","turn_id":format!("turn-{index}")}}),
    );
    rows.push(
      serde_json::json!({"type":"event_msg","payload":{"type":"user_message","message":format!("prompt-{index}")}}),
    );
    for continuation in 0..continuations {
      rows.push(serde_json::json!({"type":"event_msg","payload":{"type":"task_started","turn_id":format!("continued-{index}-{continuation}")}}));
      rows.push(serde_json::json!({"type":"response_item","payload":{"type":"message","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"Still working"}]}}));
    }
  }
  std::fs::write(
    &path,
    rows.into_iter().map(|row| format!("{row}\n")).collect::<String>(),
  )
  .unwrap();
  let reader = SessionReader::open(
    SourceEntry {
      key: "lazy".into(),
      provider: Provider::Codex,
      header: serde_json::from_value(serde_json::json!({"id":"lazy","path":path})).unwrap(),
    },
    NativePayloads::Disabled,
    directory.path().into(),
    None,
    ReadMode::Window,
    PresentationSource::Provider,
  )
  .unwrap();
  (directory, path, reader)
}

#[test]
fn long_codex_continuations_stay_paged_on_open_and_in_both_directions() {
  use viewport::Seek;
  let (_directory, _path, mut reader) = lazy_codex_turns(3, 1100);
  let revision = reader.snapshot.revision;
  assert_eq!(reader.snapshot.records.len(), WORK_PAGE.records as usize);
  assert_eq!(reader.snapshot.records.retained_turns(0), 0);
  assert!(!reader.take_opening_rows().is_empty());
  assert_eq!(reader.snapshot.revision, revision);
  let history = reader.snapshot.records.clone();
  let base = reader.snapshot.event_base;
  let mut seek = Seek::Before(base);
  let mut seen = Vec::new();
  loop {
    let page = reader.select_pages(&history, None, seek).unwrap();
    assert!(page.start < base);
    assert!(page.pages[0].history.len() <= WORK_PAGE.records as usize + 1);
    seen.push(page.anchor);
    if !page.has_earlier {
      break;
    }
    seek = Seek::Before(page.anchor);
  }
  assert_eq!(seen.len(), 3);
  let mut position = seen.pop().unwrap();
  loop {
    let page = reader.select_pages(&history, None, Seek::At(position)).unwrap();
    if let Some(expected) = seen.pop() {
      assert_eq!(page.next, Some(expected));
      position = expected;
    } else {
      assert_eq!(page.next, Some(base));
      break;
    }
  }
  assert_eq!(reader.snapshot.event_base, base);
}

#[test]
fn detached_codex_windows_drop_evicted_records_and_reread_only_the_missing_page() {
  use crate::window::{SessionWindow, WindowSource};
  use tokn_session_engine::{Events, RecordEdit, SessionState};
  use viewport::Seek;
  let (_directory, _path, mut reader) = lazy_codex_turns(37, 0);
  let snapshot = reader.snapshot.clone();
  let mut pending = Events::default().transaction();
  for row in snapshot.records.iter() {
    pending = pending.apply(RecordEdit::Append, row.record, 1).unwrap();
  }
  let reference = tokn_session_codex::CodexSessionSource::new(Some(reader.root.clone()))
    .session_relation_at_path(&snapshot.entry.header.path)
    .unwrap();
  let tail = SessionWindow::new(
    SessionState {
      reference,
      history_status: tokn_session_core::SessionHistoryStatus::Complete,
      events: pending.commit(),
    },
    Some(Box::new(WindowSource {
      history_source: crate::model::HistorySource::Storage,
      history: snapshot.records.clone(),
      offset: 0,
      include_native: false,
      reader: Default::default(),
      compact_codex: true,
    })),
  );
  let prompts = |display: &SessionWindow, start: usize| {
    display
      .events
      .prompt_positions()
      .map(|index| (start + index, display.events[index].clone()))
      .collect::<Vec<_>>()
  };
  let load = |reader: &mut SessionReader, seek| {
    reader
      .viewport(&tail, &snapshot.generation, snapshot.event_base, seek)
      .unwrap()
  };
  let mut view = load(&mut reader, Seek::Before(snapshot.event_base));
  let mut windows = Vec::new();
  let mut pages = Vec::new();
  loop {
    let prompt_rows = prompts(&view.display, view.start);
    assert!(prompt_rows.len() <= 6);
    windows.push(prompt_rows);
    let journals = view.display.source.as_ref().unwrap();
    assert_eq!(journals.pages.len(), 2);
    pages.push(Arc::downgrade(&journals.pages[0]));
    assert!(pages.iter().rev().skip(2).all(|page| page.upgrade().is_none()));
    if !view.has_earlier {
      break;
    }
    let next = load(&mut reader, Seek::Before(view.start));
    assert!(next.start < view.start);
    assert!(Arc::ptr_eq(
      &journals.pages[0],
      &next.display.source.as_ref().unwrap().pages[1]
    ));
    view = next;
  }
  assert_eq!(windows.len(), 12);
  assert_eq!(windows.iter().map(|rows| rows.len() - 3).sum::<usize>() + 3, 37);
  let stats = |r: &SessionReader| r.input.rows_parsed().unwrap();
  assert_eq!(stats(&reader), 1 + 2 * 37);
  let mut remaining = windows.into_iter().rev();
  while let Some(expected) = remaining.next() {
    assert_eq!(prompts(&view.display, view.start), expected);
    if remaining.len() == 0 {
      break;
    }
    let next = view.next.expect("forward traversal reaches every page");
    let before = stats(&reader);
    view = load(&mut reader, Seek::At(next));
    assert!(stats(&reader) - before <= 6);
  }
  assert!(view.next.is_none());
  assert_eq!(reader.snapshot.event_base, snapshot.event_base);
  assert_eq!(reader.snapshot.revision, snapshot.revision);
  assert!(reader.snapshot.records.same_journal(&snapshot.records));
  drop(view);
  assert!(pages.iter().all(|page| page.upgrade().is_none()));
}

#[test]
fn malformed_earlier_row_after_a_complete_batch_does_not_break_live_appends() {
  use std::io::Write;
  let (directory, path, initial) = lazy_codex_turn_fixture(0);
  let entry = initial.snapshot.entry.clone();
  drop(initial);
  let mut body = std::fs::read_to_string(&path).unwrap();
  let at = body.find("prompt-3").unwrap();
  let at = at + body[at..].find('\n').unwrap() + 1;
  let row = serde_json::json!({"type":"event_msg","payload":{"type":"token_count","info":null}});
  body.insert_str(at, &(format!("{row}\n").repeat(80) + "{invalid}\n"));
  std::fs::write(&path, body).unwrap();
  let mut reader = SessionReader::open(
    entry,
    NativePayloads::Disabled,
    directory.path().into(),
    None,
    ReadMode::Window,
    PresentationSource::Provider,
  )
  .unwrap();
  let before = reader.snapshot.clone();
  assert!(
    reader
      .select_pages(
        &before.records,
        None,
        crate::protocol::WindowSeek::Before(before.event_base)
      )
      .is_err()
  );
  assert!(before.records.same_journal(&reader.snapshot.records));
  assert_eq!(reader.snapshot.revision, before.revision);
  let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
  let later = serde_json::json!({"type":"event_msg","payload":{"type":"user_message","message":"later"}});
  writeln!(file, "{later}").unwrap();
  assert!(reader.poll().unwrap());
  assert_eq!(reader.snapshot.generation, before.generation);
  assert!(lazy_codex_prompt_positions(&reader).contains_key("later"));
}

#[test]
fn first_window_moves_committed_rows_once_and_discards_them_after_a_poll() {
  use std::io::Write;

  let take = SessionReader::take_opening_rows;
  let (_root, _, mut reader) = lazy_codex_turn_fixture(0);
  let rows = take(&mut reader);
  assert_eq!(rows.len(), reader.snapshot.records.len());
  assert!(!rows.is_empty());
  for (i, (row, start)) in rows.into_iter().enumerate() {
    let (mut committed, offset, _) = reader.snapshot.records.read_sized(i).unwrap();
    crate::window::WindowSource::trim_record(&mut committed.record);
    assert_eq!(start, offset);
    assert_eq!(
      serde_json::to_value(row).unwrap(),
      serde_json::to_value(committed.record).unwrap()
    );
  }
  assert!(take(&mut reader).is_empty());

  let (_root, path, mut raced) = lazy_codex_turn_fixture(0);
  let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
  writeln!(
    file,
    "{}",
    serde_json::json!({"type":"event_msg","payload":{"type":"user_message","message":"later"}})
  )
  .unwrap();
  assert!(raced.poll().unwrap());
  assert!(take(&mut raced).is_empty());
}

fn page_prompts(page: &viewport::PageSelection) -> std::collections::BTreeMap<String, usize> {
  let mut tx = tokn_session_engine::Events::default().transaction();
  for source in &page.pages {
    tx = tx.append_batch(&source.records).unwrap();
  }
  tx.commit()
    .iter()
    .enumerate()
    .filter_map(|(offset, event)| match event {
      tokn_session_core::AgentEvent::Message(message) if message.role == tokn_session_core::Role::User => {
        Some((message.text.clone(), page.start + offset))
      }
      _ => None,
    })
    .collect()
}

fn lazy_codex_prompt_positions(reader: &SessionReader) -> std::collections::BTreeMap<String, usize> {
  let mut positions = std::collections::BTreeMap::new();
  for index in 0..reader.snapshot.records.len() {
    let (record, start) = reader.snapshot.records.read(index).unwrap();
    for (offset, event) in record.record.events.into_iter().enumerate() {
      if let tokn_session_core::AgentEvent::Message(message) = event
        && message.role == tokn_session_core::Role::User
      {
        positions.insert(message.text, reader.snapshot.event_base + start + offset);
      }
    }
  }
  positions
}

#[test]
fn lazy_codex_seeks_preserve_positions_when_live_output_arrives_before_backfill() {
  use std::io::Write;
  let updates = [
    vec![
      serde_json::json!({"type":"response_item","payload":{"type":"message","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"New live output"}]}}),
    ],
    vec![
      serde_json::json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"turn-8"}}),
      serde_json::json!({"type":"event_msg","payload":{"type":"user_message","message":"prompt-8"}}),
    ],
  ];
  for (new_turns, update) in updates.into_iter().enumerate() {
    let (_directory, path, mut reader) = lazy_codex_turn_fixture(0);
    let before = lazy_codex_prompt_positions(&reader);
    let generation = reader.snapshot.generation.clone();
    let cursor = reader.snapshot.event_base;
    let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    for row in update {
      writeln!(file, "{row}").unwrap();
    }
    assert!(reader.poll().unwrap());
    let page = reader
      .select_pages(
        &reader.snapshot.records.clone(),
        None,
        crate::protocol::WindowSeek::Before(cursor),
      )
      .unwrap();
    assert_eq!(reader.snapshot.generation, generation);
    let after = page_prompts(&page);
    assert_eq!(after.len(), 6);
    assert_eq!(reader.snapshot.records.retained_turns(0), 3 + new_turns);
    for (message, position) in before {
      assert_eq!(after[&message], position);
    }
  }
}

#[test]
fn lazy_codex_pages_count_user_prompts_instead_of_promptless_execution_starts() {
  let (_directory, _path, mut reader) = lazy_codex_turn_fixture(4);
  let initial_revision = reader.snapshot.revision;
  let initial_start = reader.snapshot.records.tail_start();
  assert_eq!(reader.snapshot.records.retained_turns(initial_start), 3);
  let before = reader.snapshot.event_base + initial_start;
  let page = reader
    .select_pages(
      &reader.snapshot.records.clone(),
      None,
      crate::protocol::WindowSeek::Before(before),
    )
    .unwrap();
  assert_eq!(reader.snapshot.revision, initial_revision);
  assert_eq!(page_prompts(&page).len(), 6);
  assert_eq!(reader.snapshot.records.retained_turns(initial_start), 3);
}

#[test]
fn lazy_codex_sparse_checkpoints_keep_positions_only_for_the_same_source() {
  let directory = TempDir::new().unwrap();
  let path = directory.path().join("sparse.jsonl");
  let mut rows = vec![serde_json::json!({"type":"session_meta","payload":{"id":"sparse"}})];
  for index in 0..8 {
    rows.push(serde_json::json!({"type":"event_msg","payload":{"type":"task_started","turn_id":format!("t{index}")}}));
    rows.push(serde_json::json!({"type":"turn_context","payload":{"turn_id":format!("t{index}"),"model":"repeated"}}));
    rows.push(
      serde_json::json!({"type":"event_msg","payload":{"type":"user_message","message":format!("prompt-{index}")}}),
    );
    if index == 4 {
      // Model deduplication changes once an earlier context beyond the
      // bounded opening probe becomes visible.
      rows.push(serde_json::json!({"type":"unknown","payload":{"data":"x".repeat(1100 * 1024)}}));
    }
  }
  let contents = rows.iter().map(|row| format!("{row}\n")).collect::<String>();
  for replace in [false, true] {
    std::fs::write(&path, &contents).unwrap();
    let mut reader = SessionReader::open(
      SourceEntry {
        key: "sparse".into(),
        provider: Provider::Codex,
        header: serde_json::from_value(serde_json::json!({"id":"sparse","path":path})).unwrap(),
      },
      NativePayloads::Disabled,
      directory.path().into(),
      None,
      ReadMode::Window,
      PresentationSource::Provider,
    )
    .unwrap();
    let generation = reader.snapshot.generation.clone();
    let before = lazy_codex_prompt_positions(&reader);
    assert_eq!(before.len(), 3);
    if replace {
      let replacement = directory.path().join("replacement");
      std::fs::write(&replacement, contents.replace("prompt-6", "edited-6")).unwrap();
      std::fs::rename(replacement, &path).unwrap();
    }
    let snapshot = reader.snapshot.clone();
    let page = reader.select_pages(
      &snapshot.records,
      None,
      crate::protocol::WindowSeek::Before(snapshot.event_base),
    );
    if replace {
      assert!(page.is_err());
      reader.poll().unwrap();
    }
    let after = if replace {
      lazy_codex_prompt_positions(&reader)
    } else {
      page_prompts(&page.unwrap())
    };
    if replace {
      assert_ne!(reader.snapshot.generation, generation);
      assert!(after.contains_key("edited-6"));
    } else {
      assert_eq!(reader.snapshot.generation, generation);
      for (message, position) in before {
        assert_eq!(after[&message], position);
      }
    }
  }
}

#[test]
fn pi_errors_in_the_journal_match_incremental_normalization_after_appends() {
  use std::io::Write;
  use tokn_session_pi::normalize::PiNormalizer;
  let dir = TempDir::new().unwrap();
  let path = dir.path().join("errors.jsonl");
  let mut file = std::fs::File::create(&path).unwrap();
  let mut normalizer = PiNormalizer::new();
  let mut expected = Vec::new();
  let mut reader: Option<SessionReader> = None;
  let input=std::iter::once(serde_json::json!({"type":"session","version":3,"id":"errors","timestamp":"2026-10-19T00:00:00Z"}))
    .chain((1..=4).map(|n|serde_json::json!({
      "type":"message","id":format!("retry-{n}"),"timestamp":"2026-10-19T00:00:01Z",
      "message":{"role":"assistant","provider":"test","model":"model","content":[],"stopReason":"error","errorMessage":"Connection error."}
    })));
  for line in input {
    writeln!(file, "{line}").unwrap();
    expected.extend(normalizer.normalize(serde_json::from_value(line).unwrap()));
    if let Some(reader) = reader.as_mut() {
      assert!(reader.poll().unwrap());
    } else {
      let header = serde_json::from_value(serde_json::json!({"id":"errors","path":path})).unwrap();
      reader = Some(
        SessionReader::open(
          SourceEntry::new(Provider::Pi, header).unwrap(),
          NativePayloads::Disabled,
          dir.path().into(),
          None,
          ReadMode::Window,
          PresentationSource::Provider,
        )
        .unwrap(),
      );
    }
    let journal = &reader.as_ref().unwrap().snapshot.records;
    let actual: Vec<_> = (0..journal.len())
      .flat_map(|i| journal.read(i).unwrap().0.record.events)
      .collect();
    assert_eq!(
      serde_json::to_value(&actual).unwrap(),
      serde_json::to_value(&expected).unwrap()
    );
  }
  assert_eq!(
    expected
      .iter()
      .filter(|e| matches!(e, tokn_session_core::AgentEvent::Error(_)))
      .count(),
    4
  );
}
