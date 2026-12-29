use super::*;
use tempfile::TempDir;

struct Fixture {
  _directory: TempDir,
  database: Connection,
  source: OpenCodeSessionSource,
}

impl Fixture {
  fn new() -> Self {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("opencode.db");
    let database = Connection::open(&path).unwrap();
    database.execute_batch(r#"
      pragma journal_mode = wal;
      create table session (id text primary key, parent_id text, directory text, time_created integer, time_updated integer);
      create table message (id text primary key, session_id text, time_created integer, data text);
      create table part (id text primary key, message_id text, session_id text, time_created integer, data text);
      create table session_entry (id text primary key, session_id text, type text, time_created integer, data text);
      insert into session values ('one', null, '/tmp', 1, 1), ('other', null, '/tmp', 1, 1);
      insert into message values ('m1', 'one', 1, '{"role":"user","model":{"providerID":"p","modelID":"a"}}');
      insert into message values ('m2', 'one', 2, '{"role":"user","model":{"providerID":"p","modelID":"a"}}');
      insert into message values ('m3', 'one', 3, '{"role":"user","model":{"providerID":"p","modelID":"a"}}');
      insert into part values ('p1', 'm1', 'one', 1, '{"type":"text","text":"hello"}');
      insert into part values ('p2', 'm2', 'one', 2, '{"type":"text","text":"world"}');
    "#).unwrap();
    Self {
      _directory: directory,
      database,
      source: OpenCodeSessionSource::new(Some(path)),
    }
  }

  fn load(
    &self,
    cache: &mut OpenCodeCompactCache,
    previous: &[Arc<NormalizedRecord>],
    native: bool,
  ) -> Vec<Arc<NormalizedRecord>> {
    let compact = self
      .source
      .load_session_records_compact_exact("one", native, cache)
      .unwrap();
    let records: Vec<_> = compact
      .records
      .into_iter()
      .map(|record| match record {
        SnapshotRecord::Reused(position) => previous[position].clone(),
        SnapshotRecord::Changed(record) => record,
      })
      .collect();
    let mut full = self.source.load_session_records_exact("one", native).unwrap();
    full.reference.preview = full.reference.preview.map(bound_preview);
    assert_eq!(
      serde_json::to_value(&compact.reference).unwrap(),
      serde_json::to_value(full.reference).unwrap()
    );
    assert_eq!(
      serde_json::to_value(records.iter().map(AsRef::as_ref).collect::<Vec<_>>()).unwrap(),
      serde_json::to_value(full.records).unwrap()
    );
    records
  }
}

#[test]
fn unchanged_and_tail_updates_reuse_checkpoints_without_decoding_history() {
  let fixture = Fixture::new();
  for native in [false, true] {
    let mut cache = OpenCodeCompactCache::default();
    let first = fixture.load(&mut cache, &[], native);
    assert_eq!((cache.decoded, cache.normalized), (4, 4));
    fixture
      .database
      .execute_batch(
        "update session set time_updated = time_updated + 1 where id = 'other'; pragma wal_checkpoint(truncate);",
      )
      .unwrap();
    let next = fixture.load(&mut cache, &first, native);
    assert_eq!((cache.decoded, cache.normalized), (4, 4));
    assert!(first.iter().zip(&next).all(|(a, b)| Arc::ptr_eq(a, b)));
    fixture
      .database
      .execute_batch("insert into message values ('m4', 'one', 4, '{\"role\":\"user\"}')")
      .unwrap();
    let appended = fixture.load(&mut cache, &next, native);
    assert_eq!((cache.decoded, cache.normalized), (5, 5));
    assert!(next.iter().zip(&appended).all(|(a, b)| Arc::ptr_eq(a, b)));
    fixture
      .database
      .execute_batch("delete from message where id='m4'")
      .unwrap();
  }
}

#[test]
fn edits_state_changes_deletion_and_reordering_match_full_normalization() {
  let fixture = Fixture::new();
  let mut cache = OpenCodeCompactCache::default();
  let mut records = fixture.load(&mut cache, &[], true);
  fixture
    .database
    .execute_batch(
      "update message set data='{\"role\":\"user\",\"model\":{\"providerID\":\"p\",\"modelID\":\"b\"}}' where id='m1'",
    )
    .unwrap();
  let first = records;
  records = fixture.load(&mut cache, &first, true);
  assert!(!Arc::ptr_eq(&first[2], &records[2]));
  assert!(Arc::ptr_eq(&first[3], &records[3]));
  assert_eq!(
    (cache.decoded, cache.normalized),
    (6, 6),
    "changed input and dependent next row until state converges"
  );
  for sql in [
    "update part set data='{\"type\":\"text\",\"text\":\"edits\"}' where id='p1'",
    "delete from message where id='m1'",
    "update message set time_created=0 where id='m3'",
    "delete from part where id='p2'",
  ] {
    fixture.database.execute_batch(sql).unwrap();
    records = fixture.load(&mut cache, &records, true);
  }
  fixture
    .database
    .execute_batch("update message set data='broken' where id='m2'")
    .unwrap();
  assert!(
    fixture
      .source
      .load_session_records_compact_exact("one", true, &mut cache)
      .is_err()
  );
  fixture
    .database
    .execute_batch("update message set data='{\"role\":\"user\"}' where id='m2'")
    .unwrap();
  fixture.load(&mut cache, &records, true);
}

#[test]
fn checkpoints_hold_no_record_bodies_and_share_unchanged_normalizer_state() {
  let fixture = Fixture::new();
  fixture
    .database
    .execute(
      "update part set data=? where id='p2'",
      [serde_json::json!({"type":"text", "text":"x".repeat(1024*1024)}).to_string()],
    )
    .unwrap();
  let mut cache = OpenCodeCompactCache::default();
  let records = fixture.load(&mut cache, &[], true);
  let weak: Vec<_> = records.iter().map(Arc::downgrade).collect();
  drop(records);
  assert!(
    weak.iter().all(|record| record.upgrade().is_none()),
    "cache must not retain normalized payloads"
  );
  assert_eq!(
    cache.preview.as_ref().unwrap().1,
    "hello",
    "only the first catalog preview survives"
  );
  assert!(Arc::ptr_eq(
    &cache.rows["message:m2"].before,
    &cache.rows["message:m2"].after
  ));
  assert!(Arc::ptr_eq(
    &cache.rows["message:m2"].after,
    &cache.rows["message:m3"].after
  ));
  cache.invalidate();
  assert!(cache.rows.is_empty());
  assert!(cache.preview.is_none());
}

#[test]
fn first_prompt_preview_is_bounded_without_truncating_normalized_content() {
  let fixture = Fixture::new();
  let prompt = "🙂".repeat(2000);
  fixture
    .database
    .execute(
      "update part set data=? where id='p1'",
      [serde_json::json!({"type":"text", "text":prompt}).to_string()],
    )
    .unwrap();
  let mut cache = OpenCodeCompactCache::default();
  let records = fixture.load(&mut cache, &[], true);
  assert_eq!(cache.preview.as_ref().unwrap().1.chars().count(), 512);
  assert!(
    records
      .iter()
      .flat_map(|record| &record.events)
      .any(|event| matches!(event,
    tokn_session_core::AgentEvent::Message(message) if message.text == prompt))
  );
  fixture.load(&mut cache, &records, true);
  assert_eq!((cache.decoded, cache.normalized), (4, 4));
}

#[test]
fn per_message_sort_matches_sql_order_and_preview_for_both_flavors() {
  let fixture = Fixture::new();
  let db = &fixture.database;
  db.execute_batch(
    r#"
    alter table part add column sequence integer;
    insert into part values
      ('z', 'm1', 'one', 0, '{"type":"text","text":"later"}', 10),
      ('x', 'm1', 'one', 1, '{"type":"text","text":"after"}', -2),
      ('a', 'm1', 'one', 1, '{"type":"text","text":"first"}', -2),
      ('none', 'm1', 'one', null, '{"type":"text","text":"no sequence"}', null),
      ('skip', 'm1', 'one', null, '{"type":"text","text":"synthetic","synthetic":true}', -2),
      ('earlier', 'm2', 'one', null, '{"type":"text","text":"second message"}', -4);
  "#,
  )
  .unwrap();
  let capabilities = OpenCodeCapabilities::detect(db).unwrap();
  for flavor in [SessionDatabaseFlavor::OpenCode, SessionDatabaseFlavor::ZCode] {
    let direct = load_messages(db, capabilities, "one", flavor).unwrap();
    let mut budget = SourceBudget { bytes: 0, limit: None };
    let cached = read_message_rows(db, capabilities, "one", flavor, &mut budget).unwrap();
    assert_eq!(direct.len(), cached.len());
    for (expected, actual) in direct.iter().zip(cached) {
      assert_eq!(actual.source_id(), expected.id);
      assert!(
        actual
          .parts
          .iter()
          .map(|p| &p.id)
          .eq(expected.parts.iter().map(|p| &p.id))
      );
    }
    let preview = first_user_preview(db, capabilities, "one", flavor).unwrap();
    assert_eq!(preview, first_user_preview_from_messages(&direct, flavor.provider()));
    assert_eq!(
      preview.unwrap(),
      match flavor {
        SessionDatabaseFlavor::ZCode => "first",
        SessionDatabaseFlavor::OpenCode => "no sequence",
      }
    );
  }
}

#[test]
fn v2_parts_use_numeric_ordinal_even_with_unsorted_inserts() {
  let fixture = Fixture::new();
  let db = &fixture.database;
  db.execute_batch("
    create table session_message (session_id text, id text, seq integer, type text, time_created integer, data text);
    create table session_part (session_id text, message_id text, ordinal integer, type text, time_created integer, data text);
    insert into session_message values ('one','a',1,'assistant',1,'{}');
    insert into session_part values
      ('one','a',10,'text',1,'{}'),
      ('one','a',2,'text',2,'{}'),
      ('one','a',0,'text',3,'{}');
  ").unwrap();
  let capabilities = OpenCodeCapabilities::detect(db).unwrap();
  let mut budget = SourceBudget { bytes: 0, limit: None };
  let rows = read_v2_message_rows(db, capabilities, "one", &mut budget).unwrap();
  assert!(rows[0].parts.iter().map(|p| p.id.as_str()).eq(["0", "2", "10"]));
}

#[test]
fn append_and_timestamp_free_edits_only_decode_changed_records() {
  let fixture = Fixture::new();
  let mut cache = OpenCodeCompactCache::default();
  let first = fixture.load(&mut cache, &[], true);
  fixture
    .database
    .execute_batch(
      r#"
    update session set time_updated = 2 where id = 'one';
    insert into message values ('m4', 'one', 4, '{"role":"user"}');
  "#,
    )
    .unwrap();
  let appended = fixture.load(&mut cache, &first, true);
  assert_eq!((cache.decoded, cache.normalized), (6, 6));
  assert!(Arc::ptr_eq(&first[1], &appended[1]));
  fixture
    .database
    .execute_batch(r#"update part set data = '{"type":"text","text":"edits"}' where id = 'p1';"#)
    .unwrap();
  let edited = fixture.load(&mut cache, &appended, true);
  assert_eq!((cache.decoded, cache.normalized), (7, 7));
  assert!(!Arc::ptr_eq(&appended[1], &edited[1]));
  assert!(Arc::ptr_eq(&appended[2], &edited[2]));
}

#[test]
fn deletion_reordering_and_cross_session_parts_match_full_history() {
  let fixture = Fixture::new();
  let mut cache = OpenCodeCompactCache::default();
  let mut records = fixture.load(&mut cache, &[], true);
  for sql in [
    "delete from part where id = 'p1'",
    "update message set time_created = 0 where id = 'm3'",
    "update part set session_id = 'other' where id = 'p2'",
    "delete from message where id = 'm1'",
  ] {
    fixture.database.execute_batch(sql).unwrap();
    records = fixture.load(&mut cache, &records, true);
  }
  assert!(!cache.rows.contains_key("message:m1"));
}

#[test]
fn failures_do_not_install_partial_cache_and_limits_are_enforced() {
  let fixture = Fixture::new();
  let mut cache = OpenCodeCompactCache::default();
  let first = fixture.load(&mut cache, &[], false);
  fixture
    .database
    .execute_batch("update part set data = 'broken' where id = 'p2'")
    .unwrap();
  assert!(
    fixture
      .source
      .load_session_records_compact_exact("one", false, &mut cache)
      .is_err()
  );
  assert_eq!((cache.decoded, cache.normalized), (4, 4));
  assert_eq!(cache.rows["message:m1"].position, 1);
  fixture
    .database
    .execute_batch(r#"update part set data = '{"type":"text","text":"world"}' where id = 'p2'"#)
    .unwrap();
  let repaired = fixture.load(&mut cache, &first, false);
  assert!(first.iter().zip(&repaired).all(|(a, b)| Arc::ptr_eq(a, b)));
  assert_eq!((cache.decoded, cache.normalized), (4, 4));
  cache.max_source_bytes = Some(1);
  assert!(
    fixture
      .source
      .load_session_records_compact_exact("one", false, &mut cache)
      .err()
      .unwrap()
      .contains("size limit")
  );
  assert_eq!((cache.decoded, cache.normalized), (4, 4));
}

#[test]
fn cache_identity_includes_native_session_path_and_provider() {
  let mut fixture = Fixture::new();
  let mut cache = OpenCodeCompactCache::default();
  fixture.load(&mut cache, &[], false);
  let native = fixture.load(&mut cache, &[], true);
  assert!(native.iter().all(|r| r.native.is_some()));
  assert_eq!(cache.decoded, 8);
  fixture
    .source
    .load_session_records_compact_exact("other", true, &mut cache)
    .unwrap();
  fixture.load(&mut cache, &[], true);
  assert_eq!(cache.decoded, 13);
  let other = Fixture::new();
  other.load(&mut cache, &[], true);
  assert_eq!(cache.decoded, 17);
  fixture.source.flavor = SessionDatabaseFlavor::ZCode;
  fixture
    .database
    .execute_batch(r#"insert into session_entry values ('entry', 'one', 'note', 2, '{"text":"note"}')"#)
    .unwrap();
  fixture.load(&mut cache, &[], true);
  assert_eq!(cache.decoded, 22);
  // Same path/session, different provider must also invalidate cached events.
  fixture.source.flavor = SessionDatabaseFlavor::OpenCode;
  fixture.load(&mut cache, &[], true);
  assert_eq!(cache.decoded, 26);
}
