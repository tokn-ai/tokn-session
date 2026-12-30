use super::*;
use crate::model::HistorySource;
use crate::runtimes::{RuntimeExecutionKind, RuntimeKind, RuntimeOwnership};
use tokn_session_index::{SessionIndex, SessionKey, SessionMetadata, SourceReplacement, SourceState};

#[tokio::test]
async fn embedded_reader_restart_replaces_its_instance_and_rejects_stale_actions() {
  for include_native in [false, true] {
    let reader = ViewerReader::new();
    let settings = ReaderSettings { include_native };
    reader.configure(settings.clone()).unwrap();
    let previous = reader.runtime_info();
    assert_eq!(previous.kind, RuntimeKind::Reader);
    assert_eq!(previous.execution_kind, RuntimeExecutionKind::Embedded);
    assert_eq!(previous.ownership, RuntimeOwnership::Viewer);
    assert!(previous.pid.is_none());
    assert!(previous.can_restart);
    assert!(previous.restart_disabled_reason.is_none());
    let old_service = {
      let state = reader.state.lock().unwrap();
      state.history.clone().unwrap()
    };

    reader.restart_runtime(&previous.instance_id).await.unwrap();
    let current = reader.runtime_info();
    assert_eq!(current.runtime_id, previous.runtime_id);
    assert_ne!(current.instance_id, previous.instance_id);
    assert_eq!(reader.status().settings, settings);
    assert!(current.pid.is_none());
    assert!(current.can_restart);
    {
      let state = reader.state.lock().unwrap();
      assert!(!Arc::ptr_eq(&old_service, state.history.as_ref().unwrap()));
    }
    assert!(reader.restart_runtime(&previous.instance_id).await.is_err());
    assert_eq!(reader.runtime_info().instance_id, current.instance_id);
    reader.state.lock().unwrap().cancel.cancel();
  }
}

#[tokio::test]
async fn indexed_automatic_restart_preserves_displayed_history_and_recovers_source_follow() {
  use std::io::Write;

  let root = tempfile::tempdir().unwrap();
  let path = root.path().join("session.jsonl");
  let mut history =
    "{\"type\":\"session\",\"id\":\"reader-restart\",\"timestamp\":\"2026-01-01\",\"cwd\":\"/tmp\"}\n".to_string();
  for turn in 0..7 {
    history.push_str(&format!(
      "{{\"type\":\"message\",\"id\":\"user-{turn}\",\"message\":{{\"role\":\"user\",\"content\":\"before restart {turn}\"}}}}\n"
    ));
    history.push_str(&format!(
      "{{\"type\":\"message\",\"id\":\"assistant-{turn}\",\"message\":{{\"role\":\"assistant\",\"content\":\"reply {turn}\"}}}}\n"
    ));
  }
  std::fs::write(&path, history).unwrap();
  let index = Arc::new(SessionIndex::open_in_memory().unwrap());
  let source = crate::service::index_source_key_for_path(ViewerProvider::Pi, &path).unwrap();
  index
    .replace_sources(&[
      SourceReplacement::new(
        SourceState::new(source.clone(), "fixture", 0),
        vec![SessionMetadata::new(
          SessionKey::new("pi", &source.source_key, "reader-restart"),
          path.to_str().unwrap(),
        )],
      ),
      SourceReplacement::new(
        SourceState::new(
          crate::service::index_catalog_source_key(ViewerProvider::Pi),
          "fixture",
          0,
        ),
        vec![],
      ),
    ])
    .unwrap();
  let reader = ViewerReader::with_index(index);
  reader.configure(ReaderSettings { include_native: true }).unwrap();
  let locator = SessionLocator {
    version: 1,
    provider: ViewerProvider::Pi,
    session_id: "reader-restart".into(),
    source_path: path.clone(),
  };
  let loader = reader.clone();
  let target = locator.clone();
  let initial = tokio::task::spawn_blocking(move || loader.load(&target))
    .await
    .unwrap()
    .unwrap();
  let user_count = |loaded: &SessionWindow| {
    loaded
      .events
      .iter()
      .filter(|event| {
        matches!(event, tokn_session_core::AgentEvent::Message(message) if message.role == tokn_session_core::Role::User)
      })
      .count()
  };
  assert_eq!(user_count(&initial), 3);
  let initial_window = reader.window_info(&locator, &initial).unwrap();
  assert!(initial_window.has_earlier);
  let loader = reader.clone();
  let target = locator.clone();
  let info = initial_window.clone();
  let tail = initial.clone();
  let pinned = tokio::task::spawn_blocking(move || {
    let view = info.viewport(&tail, Seek::Before(info.event_offset))?;
    loader.remember_window(&target, &view.display, info.for_viewport(&view))?;
    Ok::<_, String>(view.display)
  })
  .await
  .unwrap()
  .unwrap();
  assert_eq!(user_count(&pinned), 6);
  assert_eq!(pinned.history_source, HistorySource::Storage);
  let expanded_window = reader.window_info(&locator, &pinned).unwrap();
  assert!(expanded_window.event_offset < initial_window.event_offset);
  let native = reader.native(&locator, 0, &mut pinned.inspect()).unwrap().unwrap();
  let previous = reader.runtime_info();

  reader.restart_runtime(&previous.instance_id).await.unwrap();
  {
    let state = reader.state.lock().unwrap();
    let displayed = state
      .sessions
      .get(&locator)
      .and_then(|session| session.displayed.as_ref());
    assert!(
      displayed.is_some_and(|displayed| Arc::ptr_eq(displayed, &initial)),
      "restarting the same indexed reader must retain the displayed conversation"
    );
  }
  let retained_window = reader.window_info(&locator, &pinned).unwrap();
  assert_eq!(retained_window.event_offset, expanded_window.event_offset);
  assert_eq!(retained_window.has_earlier, expanded_window.has_earlier);
  assert_eq!(retained_window.generation, expanded_window.generation);
  assert_eq!(retained_window.revision, expanded_window.revision);
  assert_eq!(pinned.inspect().native(0).unwrap(), Some(native.clone()));
  // Append before any post-restart load: replacement must restore the source
  // follow without requiring the conversation to be reopened.
  let mut updates = reader.changes.subscribe();
  writeln!(
    std::fs::OpenOptions::new().append(true).open(&path).unwrap(),
    "{{\"type\":\"message\",\"id\":\"two\",\"message\":{{\"role\":\"user\",\"content\":\"after restart\"}}}}"
  )
  .unwrap();
  reader
    .wake_sources(&crate::service::SessionIndexWake::FullCatalog)
    .await;
  tokio::time::timeout(Duration::from_secs(4), async {
    loop {
      let updated = reader
        .state
        .lock()
        .unwrap()
        .sessions
        .get(&locator)
        .and_then(|session| session.loaded.as_ref())
        .is_some_and(|loaded| serde_json::to_string(&loaded.events).unwrap().contains("after restart"));
      if updated {
        break;
      }
      updates.recv().await.unwrap();
    }
  })
  .await
  .expect("the replacement reader must follow source appends");
  assert!(Arc::ptr_eq(&initial, &reader.load(&locator).unwrap()));
  // The old snapshot still owns its journal. The replacement reader must
  // refuse its stale generation even while a caller holds that snapshot.
  assert_eq!(pinned.inspect().native(0).unwrap(), Some(native));
  assert_eq!(reader.native(&locator, 0, &mut pinned.inspect()).unwrap(), None);
  let latest = reader.advance(&locator).unwrap();
  assert_eq!(latest.history_source, HistorySource::Storage);
  assert!((3..=4).contains(&user_count(&latest)));
  assert!(reader.window_info(&locator, &latest).unwrap().event_offset > expanded_window.event_offset);
  let events = serde_json::to_string(&latest.events).unwrap();
  assert!(!events.contains("before restart 1"));
  assert!(events.contains("after restart"));
  assert!(reader.native(&locator, 0, &mut latest.inspect()).unwrap().is_some());
  reader.shutdown().await;
}

#[tokio::test]
async fn indexed_windows_follow_metadata_edits_and_enforce_native_opt_in() {
  use crate::model::SessionLocator;
  use tokn_session_index::{SessionIndex, SessionKey, SessionMetadata, SourceReplacement, SourceState};
  let root = tempfile::tempdir().unwrap();
  let path = root.path().join("session.jsonl");
  std::fs::write(
    &path,
    concat!(
      "{\"type\":\"session\",\"id\":\"saved\",\"timestamp\":\"2026-01-01\",\"cwd\":\"/tmp\"}\n",
      "{\"type\":\"message\",\"id\":\"one\",\"message\":{\"role\":\"user\",\"content\":\"hello\"}}\n"
    ),
  )
  .unwrap();
  let index = Arc::new(SessionIndex::open_in_memory().unwrap());
  let source = crate::service::index_source_key_for_path(ViewerProvider::Pi, &path).unwrap();
  index
    .replace_sources(&[
      SourceReplacement::new(
        SourceState::new(source.clone(), "fixture", 0),
        vec![SessionMetadata::new(
          SessionKey::new("pi", &source.source_key, "saved"),
          path.to_str().unwrap(),
        )],
      ),
      SourceReplacement::new(
        SourceState::new(
          crate::service::index_catalog_source_key(ViewerProvider::Pi),
          "fixture",
          0,
        ),
        vec![],
      ),
    ])
    .unwrap();
  // Exercise public configuration while the supervisor cannot run. Snapshot
  // startup and a Local -> Automatic reconfiguration must both work already.
  let configured = ViewerReader::with_index(index.clone());
  for native in [true, false] {
    configured.configure(ReaderSettings { include_native: native }).unwrap();
    let loader = configured.clone();
    let target = SessionLocator {
      version: 1,
      provider: ViewerProvider::Pi,
      session_id: "saved".into(),
      source_path: path.clone(),
    };
    let locator = target.clone();
    let loaded = tokio::time::timeout(
      Duration::from_secs(2),
      tokio::task::spawn_blocking(move || loader.load(&target)),
    )
    .await
    .expect("initial window should not require a background process")
    .unwrap()
    .unwrap();
    assert!(!loaded.events.is_empty());
    assert_eq!(
      configured.native(&locator, 0, &mut loaded.inspect()).unwrap().is_some(),
      native
    );
  }
  configured.shutdown().await;
  let manager = ViewerReader::with_index(index.clone());
  manager.configure(ReaderSettings { include_native: true }).unwrap();
  let locator = SessionLocator {
    version: 1,
    provider: ViewerProvider::Pi,
    session_id: "saved".into(),
    source_path: path,
  };
  let loader = manager.clone();
  let target = locator.clone();
  let loaded = tokio::task::spawn_blocking(move || loader.load(&target))
    .await
    .unwrap()
    .unwrap();
  assert!(!loaded.events.is_empty());
  assert!(manager.native(&locator, 0, &mut loaded.inspect()).unwrap().is_some());
  // Metadata backfill reaches an already followed snapshot without reopening
  // or replaying its event history, even with no Reader records arriving.
  let mut updates = manager.changes.subscribe();
  let mut renamed = SessionMetadata::new(
    SessionKey::new("pi", &source.source_key, "saved"),
    locator.source_path.to_str().unwrap(),
  );
  renamed.title = Some("Renamed in the index".into());
  index
    .replace_sources(&[SourceReplacement::new(
      SourceState::new(source, "updated", 1),
      vec![renamed],
    )])
    .unwrap();
  tokio::time::timeout(Duration::from_secs(4), async {
    loop {
      updates.recv().await.unwrap();
      if manager.state.lock().unwrap().sessions[&locator]
        .loaded
        .as_ref()
        .unwrap()
        .reference
        .title
        .as_deref()
        == Some("Renamed in the index")
      {
        break;
      }
    }
  })
  .await
  .unwrap();
  let refreshed = manager.advance(&locator).unwrap();
  assert_eq!(refreshed.events.len(), loaded.events.len());
  let mut unknown = locator;
  unknown.session_id = "not-indexed".into();
  assert!(manager.load(&unknown).is_err());
  manager.shutdown().await;
}
