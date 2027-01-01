use super::*;
use std::time::Duration;

#[tokio::test]
async fn observer_context_only_resolves_a_catalogued_session_and_its_admitted_path() {
  let directory = tempfile::tempdir().unwrap();
  let path = directory.path().join("rollout-context.jsonl");
  let record =
    json!({"type":"session_meta","payload":{"id":"context","git":{"repository_url":"git@example.test:org/work.git"}}});
  std::fs::write(&path, format!("{record}\n")).unwrap();
  let locator = SessionLocator {
    version: 1,
    provider: ViewerProvider::Codex,
    source_path: path,
    session_id: "context".into(),
  };
  let service = indexed_reader(&locator);
  let context = service
    .session_context(encode_session_key(&locator).unwrap())
    .await
    .unwrap();
  assert_eq!(context.session_id, "context");
  let project = context.project.unwrap();
  assert_eq!(project.repository_name.as_deref(), Some("work"));
  assert!(project.repository_url.is_none());
  let other_path = directory.path().join("rollout-other.jsonl");
  std::fs::write(&other_path, format!("{record}\n")).unwrap();
  for other in [
    SessionLocator {
      source_path: other_path,
      ..locator.clone()
    },
    SessionLocator {
      session_id: "different".into(),
      ..locator
    },
  ] {
    assert!(
      service
        .session_context(encode_session_key(&other).unwrap())
        .await
        .is_err()
    );
  }
  service.reader.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_codex_reader_tracks_compressed_fallback_and_plain_reappearance() {
  let directory = tempfile::tempdir().unwrap();
  let path = directory.path().join("rollout-compressed.jsonl");
  let compressed_path = path.with_extension("jsonl.zst");
  let contents = format!(
    "{}\n{}\n",
    json!({"type": "session_meta", "payload": {"id": "compressed"}}),
    json!({"type": "event_msg", "payload": {"type": "user_message", "message": "compressed hello"}})
  );
  std::fs::write(
    &compressed_path,
    zstd::stream::encode_all(contents.as_bytes(), 0).unwrap(),
  )
  .unwrap();
  for source_path in [&path, &compressed_path] {
    let locator = SessionLocator {
      version: 1,
      provider: ViewerProvider::Codex,
      source_path: source_path.clone(),
      session_id: "compressed".into(),
    };
    let service = indexed_reader(&locator);
    let initial = service.load_verified(&locator).unwrap();
    assert!(initial.events.iter().any(|event| matches!(event,
      AgentEvent::Message(message) if message.text == "compressed hello"
    )));
    assert!(Arc::ptr_eq(&initial, &service.load_verified(&locator).unwrap()));
    assert!(source_cursor(ViewerProvider::Codex, source_path).is_ok());
    assert_eq!(
      NativeRepository::default().session_body_indexing(&locator).unwrap(),
      SessionBodyIndexing::Ready
    );

    std::fs::write(&path, contents.replace("compressed hello", "plain replacement")).unwrap();
    let updated = next_revision(&service, &locator, &initial).await;
    assert!(!Arc::ptr_eq(&initial, &updated));
    assert!(updated.events.iter().any(|event| matches!(event,
      AgentEvent::Message(message) if message.text == "plain replacement"
    )));
    service.reader.shutdown().await;
    std::fs::remove_file(&path).unwrap();
  }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_codex_reader_tracks_inherited_history_and_rejects_missing_prefixes() {
  let directory = tempfile::tempdir().unwrap();
  let base_path = directory.path().join("rollout-base-linked.jsonl");
  let head_path = directory.path().join("rollout-head-linked.jsonl");
  let base = format!(
    "{}\n{}\n",
    json!({"ordinal": 0, "type": "session_meta", "payload": {
      "id": "linked", "history_mode": "paginated"
    }}),
    json!({"ordinal": 1, "type": "event_msg", "payload": {
      "type": "item_completed", "thread_id": "linked", "turn_id": "turn-1",
      "item": {"type": "UserMessage", "id": "message-1", "content": [{"type": "text", "text": "old hello"}]}
    }})
  );
  std::fs::write(&base_path, &base).unwrap();
  std::fs::write(
    &head_path,
    format!(
      "{}\n",
      json!({"ordinal": 2, "type": "session_meta", "payload": {
        "id": "linked", "history_mode": "paginated",
        "history_base": {"thread_id": "linked", "end_ordinal_exclusive": 2, "end_byte_offset": base.len()}
      }})
    ),
  )
  .unwrap();
  let locator = SessionLocator {
    version: 1,
    provider: ViewerProvider::Codex,
    source_path: head_path,
    session_id: "linked".into(),
  };
  let service = indexed_reader(&locator);
  let initial = service.load_verified(&locator).unwrap();
  let discoveries = HISTORY_DEPENDENCY_DISCOVERIES.with(|count| count.get());
  for _ in 0..100 {
    assert!(Arc::ptr_eq(&initial, &service.load_verified(&locator).unwrap()));
  }
  assert_eq!(HISTORY_DEPENDENCY_DISCOVERIES.with(|count| count.get()), discoveries);
  assert!(initial.events.iter().any(|event| matches!(event,
    AgentEvent::Message(message) if message.text == "old hello"
  )));

  std::fs::write(&base_path, base.replace("old hello", "new hello")).unwrap();
  std::fs::File::open(&base_path)
    .unwrap()
    .set_modified(SystemTime::now() + std::time::Duration::from_secs(1))
    .unwrap();
  let updated = next_revision(&service, &locator, &initial).await;

  assert!(!Arc::ptr_eq(&initial, &updated));
  assert!(updated.events.iter().any(|event| matches!(event,
    AgentEvent::Message(message) if message.text == "new hello"
  )));
  std::fs::remove_file(&base_path).unwrap();
  service.reader.wake_sources(&SessionIndexWake::FullCatalog).await;
  tokio::time::timeout(Duration::from_secs(5), async {
    while service.reader.follow_error(&locator).is_none() {
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
  })
  .await
  .expect("missing lineage must be reported");
  assert!(
    Arc::ptr_eq(&updated, &service.load_verified(&locator).unwrap()),
    "a failed poll preserves the last commit"
  );
  service.reader.shutdown().await;
}

async fn next_revision(
  service: &ViewerService,
  locator: &SessionLocator,
  initial: &Arc<SessionWindow>,
) -> Arc<SessionWindow> {
  service.reader.wake_sources(&SessionIndexWake::FullCatalog).await;
  tokio::time::timeout(Duration::from_secs(5), async {
    loop {
      let current = service.reader.advance(locator).unwrap();
      if !Arc::ptr_eq(&current, initial) {
        return current;
      }
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
  })
  .await
  .expect("replacement should advance the live window")
}
