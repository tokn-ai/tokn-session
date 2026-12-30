use std::{fs::OpenOptions, io::Write, path::Path, time::Duration};

use tempfile::TempDir;
use tokio::{io::AsyncWriteExt, net::TcpListener};
use tokn_session_core::{AgentEvent, Provider};
use tokn_session_service::{
  protocol::*,
  server::serve_listener,
  subscription::{SessionSnapshot, SessionSubscription, load_catalog},
};
use tokn_session_source::{FeedConfig, ProviderRoot};

const HEADER: &str = "{\"type\":\"session\",\"id\":\"pi-session\",\"timestamp\":\"2026-01-01\",\"cwd\":\"/tmp\"}\n";
const MESSAGE: &str = "{\"type\":\"message\",\"id\":\"one\",\"message\":{\"role\":\"user\",\"content\":\"hello\"}}\n";

struct Server {
  endpoint: String,
  task: tokio::task::JoinHandle<Result<(), String>>,
}
impl Drop for Server {
  fn drop(&mut self) {
    self.task.abort();
  }
}

async fn server(root: &Path, provider: Provider, native: bool) -> Server {
  let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let endpoint = format!("tcp://{}", listener.local_addr().unwrap());
  let mut config = FeedConfig::new(vec![ProviderRoot::new(provider, root.into())]);
  config.include_native = native;
  config.poll_interval = Duration::from_millis(20);
  Server {
    endpoint,
    task: tokio::spawn(serve_listener(listener, config)),
  }
}

async fn snapshot(subscription: &mut SessionSubscription) -> SessionSnapshot {
  tokio::time::timeout(Duration::from_secs(4), subscription.next_snapshot())
    .await
    .unwrap()
    .unwrap()
}

#[tokio::test]
async fn compaction_appends_and_correlates_with_and_without_native_without_replaying_messages() {
  for native in [false, true] {
    let root = TempDir::new().unwrap();
    let path = root.path().join("rollout-compaction.jsonl");
    std::fs::write(
      &path,
      concat!(
        "{\"type\":\"session_meta\",\"payload\":{\"id\":\"compact-session\"}}\n",
        "{\"type\":\"event_msg\",\"payload\":{\"type\":\"user_message\",\"message\":\"hello\"}}\n"
      ),
    )
    .unwrap();
    let server = server(root.path(), Provider::Codex, native).await;
    let key = load_catalog(&server.endpoint).await.unwrap().entries.remove(0).key;
    let mut client = SessionSubscription::connect(&server.endpoint, &key).await.unwrap();
    let initial = snapshot(&mut client).await;
    append(
      &path,
      concat!(
        "{\"type\":\"compacted\",\"payload\":{\"message\":\"kept decisions\"}}\n",
        "{\"type\":\"event_msg\",\"payload\":{\"type\":\"context_compacted\"}}\n"
      ),
    );
    let updated = tokio::time::timeout(Duration::from_secs(4), async {
      loop {
        let next = snapshot(&mut client).await;
        if next
          .loaded
          .events
          .iter()
          .filter(|e| matches!(e, AgentEvent::Compaction(_)))
          .count()
          == 2
        {
          break next;
        }
      }
    })
    .await
    .unwrap();
    assert_eq!(updated.generation, initial.generation);
    assert_eq!(messages(&updated), ["hello"]);
    let operations: Vec<_> = updated
      .loaded
      .events
      .items()
      .filter_map(|item| updated.loaded.events.compaction(item.anchor))
      .collect();
    assert_eq!(operations.len(), 1);
    assert_eq!(operations[0].event.summary.as_deref(), Some("kept decisions"));
    for index in &operations[0].source_event_indices {
      assert_eq!(updated.loaded.events.native(*index).is_some(), native);
    }
    let mut reconnect = SessionSubscription::connect(&server.endpoint, &key).await.unwrap();
    let replay = snapshot(&mut reconnect).await;
    assert_eq!(replay.loaded.events.len(), updated.loaded.events.len());
    assert_eq!(
      replay
        .loaded
        .events
        .items()
        .filter_map(|item| replay.loaded.events.compaction(item.anchor))
        .count(),
      1
    );
  }
}

fn append(path: &Path, text: &str) {
  OpenOptions::new()
    .append(true)
    .open(path)
    .unwrap()
    .write_all(text.as_bytes())
    .unwrap();
}

fn messages(snapshot: &SessionSnapshot) -> Vec<&str> {
  snapshot
    .loaded
    .events
    .iter()
    .filter_map(|event| match event {
      AgentEvent::Message(message) => Some(message.text.as_str()),
      _ => None,
    })
    .collect()
}

async fn catalog_with_presentation(endpoint: &str, title: Option<&str>, preview: Option<&str>) -> SourceEntry {
  tokio::time::timeout(Duration::from_secs(6), async {
    loop {
      let catalog = load_catalog(endpoint).await.unwrap();
      assert!(catalog.warnings.is_empty());
      if let Some(entry) = catalog
        .entries
        .into_iter()
        .find(|entry| entry.header.title.as_deref() == title && entry.header.preview.as_deref() == preview)
      {
        return entry;
      }
      tokio::time::sleep(Duration::from_millis(50)).await;
    }
  })
  .await
  .expect("catalog presentation was not backfilled")
}

#[tokio::test]
async fn pi_catalog_backfills_without_follow_and_names_update_without_replaying_history() {
  for native in [false, true] {
    let root = TempDir::new().unwrap();
    let path = root.path().join("session.jsonl");
    std::fs::write(
      &path,
      format!("{HEADER}{MESSAGE}{{\"type\":\"session_info\",\"name\":\"Pi task\"}}\n"),
    )
    .unwrap();
    let server = server(root.path(), Provider::Pi, native).await;
    let entry = catalog_with_presentation(&server.endpoint, Some("Pi task"), Some("hello")).await;
    let mut subscription = SessionSubscription::connect(&server.endpoint, &entry.key)
      .await
      .unwrap();
    let initial = snapshot(&mut subscription).await;
    assert_eq!(initial.loaded.reference.title.as_deref(), Some("Pi task"));
    for (record, title) in [
      (
        "{\"type\":\"session_info\",\"name\":\"Renamed task\"}\n",
        Some("Renamed task"),
      ),
      ("{\"type\":\"session_info\",\"name\":\"\"}\n", None),
    ] {
      append(&path, record);
      // No catalog request triggers this update: the active follow observes it.
      let update = tokio::time::timeout(Duration::from_secs(4), async {
        loop {
          let next = snapshot(&mut subscription).await;
          assert_eq!(next.generation, initial.generation);
          assert_eq!(messages(&next), ["hello"]);
          if next.loaded.reference.title.as_deref() == title {
            break next;
          }
        }
      })
      .await
      .unwrap();
      assert_ne!(update.revision, initial.revision);
      let catalog = catalog_with_presentation(&server.endpoint, title, Some("hello")).await;
      assert_eq!(catalog.key, entry.key);
    }
  }
}

#[tokio::test]
async fn opencode_catalog_backfills_eligible_prompt_and_tracks_wal_edits_and_native_titles() {
  let root = TempDir::new().unwrap();
  let path = root.path().join("opencode.db");
  let db = rusqlite::Connection::open(&path).unwrap();
  db.execute_batch(r#"
    pragma journal_mode = wal;
    create table session (id text primary key, parent_id text, directory text, title text, time_created integer, time_updated integer);
    create table message (id text primary key, session_id text, time_created integer, data text);
    create table part (id text primary key, message_id text, session_id text, time_created integer, data text);
    insert into session values ('ses_1', null, '/tmp', 'New session - 2026-01-01T00:00:00.000Z', 1, 1);
    insert into message values ('msg_assistant', 'ses_1', 0, '{"role":"assistant"}');
    insert into message values ('msg_user', 'ses_1', 1, '{"role":"user"}');
    insert into part values ('p0', 'msg_assistant', 'ses_1', 0, '{"type":"text","text":"not a prompt"}');
    insert into part values ('p1', 'msg_user', 'ses_1', 1, '{"type":"text","text":"synthetic","synthetic":true}');
    insert into part values ('p2', 'msg_user', 'ses_1', 2, '{"type":"text","text":"ignored","ignored":true}');
    insert into part values ('p3', 'msg_user', 'ses_1', 3, '{"type":"text","text":"Build an app"}');
  "#).unwrap();
  let server = server(&path, Provider::OpenCode, false).await;
  let entry = catalog_with_presentation(&server.endpoint, None, Some("Build an app")).await;
  db.execute(
    "update part set data = ?1 where id = 'p3'",
    [r#"{"type":"text","text":"Fix an app"}"#],
  )
  .unwrap();
  catalog_with_presentation(&server.endpoint, None, Some("Fix an app")).await;
  db.execute_batch("update session set title = 'Native task name';")
    .unwrap();
  let titled = catalog_with_presentation(&server.endpoint, Some("Native task name"), None).await;
  assert_eq!(titled.key, entry.key);
  // Clearing a native title must not resurrect an older cached title.
  db.execute_batch("update session set title = null;").unwrap();
  catalog_with_presentation(&server.endpoint, None, Some("Fix an app")).await;
}

#[tokio::test]
async fn subscribers_share_snapshot_generation_and_follow_without_duplicate_history() {
  let root = TempDir::new().unwrap();
  let path = root.path().join("session.jsonl");
  std::fs::write(&path, format!("{HEADER}{MESSAGE}")).unwrap();
  let server = server(root.path(), Provider::Pi, true).await;
  let catalog = load_catalog(&server.endpoint).await.unwrap();
  assert_eq!(catalog.entries.len(), 1);
  assert!(catalog.native);
  let key = &catalog.entries[0].key;
  let mut first = SessionSubscription::connect(&server.endpoint, key).await.unwrap();
  let initial = snapshot(&mut first).await;
  assert_eq!(messages(&initial), ["hello"]);
  assert!(initial.loaded.events.records().any(|r| r.native.is_some()));
  let mut second = SessionSubscription::connect(&server.endpoint, key).await.unwrap();
  let other = snapshot(&mut second).await;
  assert_eq!(
    initial.generation, other.generation,
    "one reader serves both subscribers"
  );
  append(&path, &MESSAGE.replace("one", "two").replace("hello", "world"));
  let update = snapshot(&mut first).await;
  assert_eq!(messages(&update), ["hello", "world"]);
  assert_eq!(update.generation, initial.generation);
  assert_ne!(update.revision, initial.revision);
  assert_eq!(messages(&snapshot(&mut second).await), ["hello", "world"]);
  // A reconnect receives a complete image, not only publications since connect.
  let mut reconnect = SessionSubscription::connect(&server.endpoint, key).await.unwrap();
  assert_eq!(messages(&snapshot(&mut reconnect).await), ["hello", "world"]);
  server.task.abort();
  assert!(
    tokio::time::timeout(Duration::from_secs(2), reconnect.next_snapshot())
      .await
      .unwrap()
      .is_err()
  );
}

#[tokio::test]
async fn partial_records_wait_for_newline_and_replacement_starts_a_generation() {
  let root = TempDir::new().unwrap();
  let path = root.path().join("session.jsonl");
  std::fs::write(&path, HEADER).unwrap();
  let server = server(root.path(), Provider::Pi, false).await;
  let key = load_catalog(&server.endpoint).await.unwrap().entries.remove(0).key;
  let mut subscription = SessionSubscription::connect(&server.endpoint, &key).await.unwrap();
  let initial = snapshot(&mut subscription).await;
  append(&path, MESSAGE.trim_end());
  tokio::time::sleep(Duration::from_millis(70)).await;
  append(&path, "\n");
  let next = snapshot(&mut subscription).await;
  assert_eq!(messages(&next), ["hello"]);
  assert_eq!(next.generation, initial.generation);
  assert!(next.loaded.events.records().all(|r| r.native.is_none()));
  let replacement = root.path().join("replacement");
  std::fs::write(&replacement, format!("{HEADER}{}", MESSAGE.replace("hello", "reset"))).unwrap();
  std::fs::rename(replacement, &path).unwrap();
  let reset = snapshot(&mut subscription).await;
  assert_ne!(next.generation, reset.generation);
  assert_eq!(messages(&reset), ["reset"]);
  std::fs::write(&path, HEADER).unwrap();
  let truncated = snapshot(&mut subscription).await;
  assert_ne!(reset.generation, truncated.generation);
  assert!(messages(&truncated).is_empty());
}

#[tokio::test]
async fn catalog_discovery_survives_invalid_bodies_and_follow_rejects_them() {
  let root = TempDir::new().unwrap();
  std::fs::write(root.path().join("session.jsonl"), format!("{HEADER}invalid-json\n")).unwrap();
  let server = server(root.path(), Provider::Pi, false).await;
  let catalog = load_catalog(&server.endpoint).await.unwrap();
  assert_eq!(catalog.entries.len(), 1);
  let mut subscription = SessionSubscription::connect(&server.endpoint, &catalog.entries[0].key)
    .await
    .unwrap();
  assert!(subscription.next_snapshot().await.is_err());
  let mut unknown = SessionSubscription::connect(&server.endpoint, "/tmp/arbitrary-file")
    .await
    .unwrap();
  assert!(
    unknown
      .next_snapshot()
      .await
      .unwrap_err()
      .contains("Unknown Relay session")
  );
}

#[tokio::test]
async fn codex_root_prompt_backfill_reaches_an_already_followed_session() {
  let root = TempDir::new().unwrap();
  let path = root.path().join("session.jsonl");
  let header = "{\"type\":\"session_meta\",\"payload\":{\"id\":\"codex-preview\"}}\n";
  let message = "{\"type\":\"event_msg\",\"payload\":{\"type\":\"user_message\",\"message\":\"Build a viewer\"}}\n";
  std::fs::write(&path, header).unwrap();
  let server = server(root.path(), Provider::Codex, false).await;
  let key = load_catalog(&server.endpoint).await.unwrap().entries.remove(0).key;
  let mut subscription = SessionSubscription::connect(&server.endpoint, &key).await.unwrap();
  let initial = snapshot(&mut subscription).await;
  append(&path, message);
  tokio::time::timeout(Duration::from_secs(4), async {
    loop {
      let next = snapshot(&mut subscription).await;
      assert_eq!(next.generation, initial.generation);
      assert_eq!(messages(&next), ["Build a viewer"]);
      if next.loaded.reference.preview.as_deref() == Some("Build a viewer") {
        break;
      }
    }
  })
  .await
  .unwrap();
  catalog_with_presentation(&server.endpoint, None, Some("Build a viewer")).await;
}

#[tokio::test]
async fn opencode_changes_and_deletions_replace_the_snapshot() {
  for provider in [Provider::OpenCode, Provider::ZCode] {
    let root = TempDir::new().unwrap();
    let path = root.path().join("opencode.db");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(r#"
    pragma journal_mode = wal;
    create table session (id text primary key, parent_id text, directory text, time_created integer, time_updated integer);
    create table message (id text primary key, session_id text, time_created integer, data text);
    create table part (id text primary key, message_id text, session_id text, time_created integer, data text);
    insert into session values ('ses_1', null, '/tmp', 1, 1);
    insert into message values ('msg_1', 'ses_1', 1, '{"role":"user"}');
    insert into part values ('part_1', 'msg_1', 'ses_1', 1, '{"type":"text","text":"hello"}');
  "#).unwrap();
    let server = server(&path, provider, true).await;
    let key = load_catalog(&server.endpoint).await.unwrap().entries.remove(0).key;
    let mut subscription = SessionSubscription::connect(&server.endpoint, &key).await.unwrap();
    let initial = snapshot(&mut subscription).await;
    assert_eq!(messages(&initial), ["hello"]);
    db.execute("update part set data = ?1", [r#"{"type":"text","text":"edited"}"#])
      .unwrap();
    let edited = snapshot(&mut subscription).await;
    assert_eq!(messages(&edited), ["edited"]);
    assert_ne!(initial.generation, edited.generation);
    db.execute_batch("delete from part; delete from message;").unwrap();
    assert!(messages(&snapshot(&mut subscription).await).is_empty());
  }
}

#[tokio::test]
async fn opencode_subscribers_append_and_receive_metadata_without_replacing_history() {
  for provider in [Provider::OpenCode, Provider::ZCode] {
    for native in [false, true] {
      let root = TempDir::new().unwrap();
      let path = root.path().join("opencode.db");
      let db = rusqlite::Connection::open(&path).unwrap();
      db.execute_batch(r#"
      pragma journal_mode = wal;
      create table session (id text primary key, parent_id text, directory text, title text, time_created integer, time_updated integer);
      create table message (id text primary key, session_id text, time_created integer, data text);
      create table part (id text primary key, message_id text, session_id text, time_created integer, data text);
      insert into session values ('ses_1', null, '/tmp', null, 1, 1);
      insert into message values ('msg_1', 'ses_1', 1, '{"role":"user"}');
      insert into part values ('part_1', 'msg_1', 'ses_1', 1, '{"type":"text","text":"hello"}');
    "#).unwrap();
      let server = server(&path, provider, native).await;
      let key = load_catalog(&server.endpoint).await.unwrap().entries.remove(0).key;
      let mut first = SessionSubscription::connect(&server.endpoint, &key).await.unwrap();
      let initial = snapshot(&mut first).await;
      let mut second = SessionSubscription::connect(&server.endpoint, &key).await.unwrap();
      assert_eq!(snapshot(&mut second).await.generation, initial.generation);
      db.execute_batch(
        r#"
      begin;
      insert into message values ('msg_2', 'ses_1', 2, '{"role":"user"}');
      insert into part values ('part_2', 'msg_2', 'ses_1', 2, '{"type":"text","text":"world"}');
    "#,
      )
      .unwrap();
      if !native {
        db.execute_batch("update session set time_updated = 2;").unwrap();
      }
      db.execute_batch("commit;").unwrap();
      let update = snapshot(&mut first).await;
      assert_eq!(update.generation, initial.generation);
      assert_eq!(messages(&update), ["hello", "world"]);
      assert_eq!(messages(&snapshot(&mut second).await), ["hello", "world"]);
      if !native {
        db.execute_batch("update session set title = 'New title';").unwrap();
        let metadata = snapshot(&mut first).await;
        assert_eq!(metadata.generation, initial.generation);
        assert_eq!(metadata.loaded.reference.title.as_deref(), Some("New title"));
        assert_eq!(messages(&metadata), ["hello", "world"]);
      }
      let mut reconnect = SessionSubscription::connect(&server.endpoint, &key).await.unwrap();
      let current = snapshot(&mut reconnect).await;
      assert_eq!(current.generation, initial.generation);
      assert_eq!(messages(&current), ["hello", "world"]);
    }
  }
}

#[tokio::test]
async fn codex_turn_boundaries_reach_follow_clients_without_a_final_message() {
  let root = TempDir::new().unwrap();
  let path = root.path().join("rollout-turn.jsonl");
  std::fs::write(&path, concat!(
    "{\"type\":\"session_meta\",\"payload\":{\"id\":\"turn-session\"}}\n",
    "{\"type\":\"event_msg\",\"timestamp\":\"2026-09-03T00:00:00Z\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"t1\"}}\n"
  )).unwrap();
  let server = server(root.path(), Provider::Codex, true).await;
  let key = load_catalog(&server.endpoint).await.unwrap().entries.remove(0).key;
  let mut client = SessionSubscription::connect(&server.endpoint, &key).await.unwrap();
  let initial = snapshot(&mut client).await;
  assert!(initial.loaded.events.iter().any(
    |e| matches!(e, AgentEvent::Lifecycle(l) if l.turn_id == "t1" && l.phase == tokn_session_core::Phase::Started)
  ));
  append(
    &path,
    "{\"type\":\"event_msg\",\"timestamp\":\"2026-09-03T00:00:03Z\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"t1\"}}\n",
  );
  let finished = snapshot(&mut client).await;
  assert_eq!(initial.generation, finished.generation);
  assert!(
    matches!(finished.loaded.events.last(), Some(AgentEvent::Lifecycle(l)) if l.phase == tokn_session_core::Phase::Finished)
  );
}

#[tokio::test]
async fn framing_rejects_oversized_lengths_before_allocating_payloads() {
  let (mut writer, mut reader) = tokio::io::duplex(8);
  writer.write_u32(MAX_FRAME_BYTES as u32 + 1).await.unwrap();
  assert!(
    read_frame::<Frame>(&mut reader)
      .await
      .unwrap_err()
      .contains("size limit")
  );
  writer.write_u32(0).await.unwrap();
  assert!(read_frame::<Frame>(&mut reader).await.is_err());
}

#[tokio::test]
async fn codex_follow_retains_normalizer_state_across_native_only_updates() {
  let root = TempDir::new().unwrap();
  let path = root.path().join("rollout-accounting.jsonl");
  let counters = serde_json::json!({ "input_tokens": 100, "cached_input_tokens": 20, "output_tokens": 5, "reasoning_output_tokens": 2, "total_tokens": 105 });
  let record = serde_json::json!({ "type": "event_msg", "payload": { "type": "token_count", "info": { "total_token_usage": counters, "last_token_usage": counters }, "rate_limits": null } });
  let line = format!("{record}\n");
  std::fs::write(
    &path,
    format!("{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"accounting\"}}}}\n{line}"),
  )
  .unwrap();
  let server = server(root.path(), Provider::Codex, true).await;
  let key = load_catalog(&server.endpoint).await.unwrap().entries.remove(0).key;
  let mut subscription = SessionSubscription::connect(&server.endpoint, &key).await.unwrap();
  let initial = snapshot(&mut subscription).await;
  assert_eq!(
    initial
      .loaded
      .events
      .iter()
      .filter(|e| matches!(e, AgentEvent::Usage(_)))
      .count(),
    1
  );
  append(&path, &line);
  let next = snapshot(&mut subscription).await;
  assert_eq!(next.generation, initial.generation);
  assert_ne!(next.revision, initial.revision);
  assert_eq!(
    next.loaded.events.len(),
    initial.loaded.events.len(),
    "unchanged accounting remains a native-only source record"
  );
}

#[test]
fn endpoint_requires_numeric_loopback_tcp() {
  for value in [
    "tcp://0.0.0.0:5557",
    "tcp://192.168.1.2:5557",
    "https://localhost:5557",
    "tcp://localhost:5557",
  ] {
    assert!(local_endpoint(value).is_err());
  }
  assert!(local_endpoint("tcp://127.0.0.1:5557").is_ok());
  assert!(local_endpoint("tcp://[::1]:5557").is_ok());
}

#[tokio::test]
async fn workbuddy_and_dsh_catalog_follow_and_live_feed_preserve_history() {
  use tokn_session_core::Provider as Source;
  use tokn_session_source::catalog::SessionCatalog;
  use tokn_session_source::{NewFileReplay, SessionTailer};
  for (provider, source, fixture, id) in [
    (
      Provider::WorkBuddy,
      Source::WorkBuddy,
      "tests/fixtures/workbuddy",
      "wb-shell-command",
    ),
    (Provider::Dsh, Source::Dsh, "tests/fixtures/dsh", "dsh-fixture"),
  ] {
    let fixtures = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(fixture);
    let header = SessionCatalog::list_session_headers(source, Some(fixtures.clone()))
      .unwrap()
      .into_iter()
      .find(|h| h.id == id)
      .unwrap();
    let root = TempDir::new().unwrap();
    let relative = header.path.strip_prefix(&fixtures).unwrap();
    let path = root.path().join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::copy(&header.path, &path).unwrap();
    if provider == Provider::WorkBuddy {
      std::fs::copy(fixtures.join("workbuddy.db"), root.path().join("workbuddy.db")).unwrap();
    }
    let roots = vec![ProviderRoot::new(provider, root.path().into())];
    let (mut tailer, seeded) = SessionTailer::initialize_with_native(roots, NewFileReplay::All, true).unwrap();
    assert!(seeded.records.is_empty());
    assert!(seeded.warnings.is_empty());
    for native in [false, true] {
      let service = server(root.path(), provider, native).await;
      let catalog = load_catalog(&service.endpoint).await.unwrap();
      assert_eq!(catalog.providers, vec![provider]);
      assert!(catalog.warnings.is_empty());
      let entry = catalog.entries.iter().find(|e| e.header.id == id).unwrap();
      let mut client = SessionSubscription::connect(&service.endpoint, &entry.key)
        .await
        .unwrap();
      let initial = snapshot(&mut client).await;
      let history =
        tokn_session_service::local::LocalSession::resolve(source, Some(root.path().into()), path.to_str().unwrap())
          .unwrap()
          .report()
          .unwrap();
      let mut events = Vec::new();
      history
        .observations(|event| {
          events.push(event.clone());
          Ok(())
        })
        .unwrap();
      assert_eq!(
        serde_json::to_value(&initial.loaded.events).unwrap(),
        serde_json::to_value(&events).unwrap()
      );
      append(&path, "{\"type\":\"future-relay-event\",\"value\":123}\n");
      let changed = snapshot(&mut client).await;
      assert_eq!(initial.generation, changed.generation);
      assert_eq!(initial.loaded.events.len() + 1, changed.loaded.events.len());
      assert_eq!(changed.loaded.events.records().last().unwrap().native.is_some(), native);
      let update = tailer.scan_paths([path.clone()].into()).unwrap();
      assert!(update.warnings.is_empty());
      assert_eq!(update.records.len(), 1);
      assert_eq!(update.records[0].session.provider, provider);
      assert!(update.records[0].record.native.is_some());
      assert!(tailer.scan().unwrap().records.is_empty());
    }
  }
}

#[tokio::test]
async fn embedded_snapshots_recover_history_and_wake_on_live_feed_hints() {
  use tokn_session_service::subscription::{Connection, load_catalog_from};
  let root = TempDir::new().unwrap();
  let path = root.path().join("session.jsonl");
  std::fs::write(&path, format!("{HEADER}{MESSAGE}")).unwrap();
  let mut config = FeedConfig::new(vec![
    ProviderRoot::new(Provider::Pi, root.path().into()),
    ProviderRoot::new(Provider::OpenCode, root.path().join("not-installed.db")),
    ProviderRoot::new(Provider::ZCode, root.path().join("not-installed-zcode.db")),
  ]);
  config.include_native = true;
  // A hint, not the polling fallback, must deliver this update.
  config.poll_interval = Duration::from_secs(60);
  let service = tokn_session_service::server::HistoryServer::new(config).unwrap();
  let connection = Connection::Embedded(service.clone());
  let catalog = load_catalog_from(&connection).await.unwrap();
  assert!(catalog.warnings.is_empty());
  let key = &catalog.entries[0].key;
  let mut client = SessionSubscription::connect_from(&connection, key).await.unwrap();
  let initial = snapshot(&mut client).await;
  assert_eq!(messages(&initial), ["hello"]);
  assert!(initial.loaded.events.records().any(|r| r.native.is_some()));
  append(
    &path,
    "{\"type\":\"message\",\"id\":\"two\",\"message\":{\"role\":\"user\",\"content\":\"again\"}}\n",
  );
  service.invalidate().await;
  let updated = snapshot(&mut client).await;
  assert_eq!(messages(&updated), ["hello", "again"]);
  assert_eq!(initial.generation, updated.generation);
  drop(client);
  let mut recovered = SessionSubscription::connect_from(&connection, key).await.unwrap();
  assert_eq!(messages(&snapshot(&mut recovered).await), ["hello", "again"]);
}

#[tokio::test]
async fn embedded_catalog_discovers_codex_active_and_archive_roots_without_body_reads() {
  use tokn_session_service::subscription::{Connection, load_catalog_from};
  let root = TempDir::new().unwrap();
  let mut roots = Vec::new();
  for (directory, id) in [("sessions", "active-title"), ("archived_sessions", "archived-title")] {
    let path = root.path().join(directory);
    std::fs::create_dir_all(&path).unwrap();
    let header = serde_json::json!({"type":"session_meta", "payload":{"id":id,"cwd":"/tmp"}});
    std::fs::write(
      path.join("session.jsonl"),
      format!("{header}\nnot a transcript record\n"),
    )
    .unwrap();
    roots.push(ProviderRoot::new(Provider::Codex, path));
  }
  // Explicit unrelated roots deliberately do not borrow the current home's titles.
  let service = tokn_session_service::server::HistoryServer::new(FeedConfig::new(roots)).unwrap();
  let catalog = load_catalog_from(&Connection::Embedded(service)).await.unwrap();
  assert_eq!(catalog.entries.len(), 2);
  assert!(catalog.entries.iter().any(|entry| entry.header.id == "active-title"));
  assert!(catalog.entries.iter().any(|entry| entry.header.id == "archived-title"));
}

#[tokio::test]
async fn sqlite_assistant_edits_keep_identity_for_local_and_socket_readers() {
  use tokn_session_service::{
    server::HistoryServer,
    subscription::{Connection, load_catalog_from},
  };
  for provider in [Provider::OpenCode, Provider::ZCode] {
    for native in [false, true] {
      let root = TempDir::new().unwrap();
      let path = root.path().join("mutable.db");
      let db = rusqlite::Connection::open(&path).unwrap();
      db.execute_batch(r#"
        pragma journal_mode = wal;
        create table session (id text primary key, parent_id text, directory text, title text, time_created integer, time_updated integer);
        create table message (id text primary key, session_id text, time_created integer, data text);
        create table part (id text primary key, message_id text, session_id text, time_created integer, data text);
        insert into session values ('ses_1',null,'.',null,1,1);
        insert into message values ('msg_1','ses_1',1,'{"role":"user"}');
        insert into part values ('part_1','msg_1','ses_1',1,'{"type":"text","text":"hello"}');
        insert into message values ('msg_2','ses_1',2,'{"role":"assistant","parentID":"msg_1","time":{"created":2}}');
        insert into part values ('part_2','msg_2','ses_1',2,'{"type":"text","text":"first"}');
      "#).unwrap();
      let network = server(&path, provider, native).await;
      let mut config = FeedConfig::new(vec![ProviderRoot::new(provider, path)]);
      config.include_native = native;
      config.poll_interval = Duration::from_millis(20);
      let local = HistoryServer::new(config).unwrap();
      let mut readers = Vec::new();
      for connection in [
        Connection::Tcp(network.endpoint.clone()),
        Connection::Embedded(local.clone()),
      ] {
        let key = load_catalog_from(&connection).await.unwrap().entries.remove(0).key;
        let mut reader = SessionSubscription::connect_from(&connection, &key).await.unwrap();
        let before = snapshot(&mut reader).await;
        assert_eq!(messages(&before), ["hello", "first"]);
        assert!(before.loaded.events.activity().running);
        assert_eq!(before.loaded.events.activity().final_count, 0);
        readers.push((reader, before, connection, key));
      }
      db.execute_batch(
        r#"
        begin;
        update message set data='{"role":"assistant","parentID":"msg_1","time":{"created":2,"completed":3}}' where id='msg_2';
        update part set data='{"type":"text","text":"updated"}' where id='part_2';
        insert into message values ('msg_3','ses_1',3,'{"role":"user"}');
        insert into part values ('part_3','msg_3','ses_1',3,'{"type":"text","text":"follow up"}');
        commit;
      "#,
      )
      .unwrap();
      local.invalidate().await;
      for (mut reader, before, connection, key) in readers {
        let after = snapshot(&mut reader).await;
        assert_eq!(before.generation, after.generation);
        assert_eq!(after.loaded.events.activity().final_count, 1);
        assert!(!after.loaded.events.activity().running);
        assert_eq!(messages(&before), ["hello", "first"]);
        assert_eq!(messages(&after), ["hello", "updated", "follow up"]);
        assert!(
          !after
            .loaded
            .events
            .changes_since(&before.loaded.events)
            .unwrap()
            .replaced
            .is_empty()
        );
        assert!(std::ptr::eq(&before.loaded.events[0], &after.loaded.events[0]));
        let mut fresh = SessionSubscription::connect_from(&connection, &key).await.unwrap();
        let fresh = snapshot(&mut fresh).await;
        assert!(fresh.loaded.events.iter().eq(after.loaded.events.iter()));
        for i in 0..after.loaded.events.len() {
          assert_eq!(fresh.loaded.events.native(i), after.loaded.events.native(i));
        }
      }
    }
  }
}
