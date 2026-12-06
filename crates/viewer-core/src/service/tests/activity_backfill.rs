use super::*;
use std::sync::atomic::AtomicBool;

struct ColdBodyRepository {
  inner: Arc<IndexingRepository>,
  catalog_only: AtomicBool,
  deferred: AtomicBool,
}

impl ViewerRepository for ColdBodyRepository {
  fn list_session_headers(&self, provider: ViewerProvider) -> Result<Vec<SessionHeader>, String> {
    self.inner.list_session_headers(provider)
  }

  fn session_body_indexing(&self, _locator: &SessionLocator) -> Result<SessionBodyIndexing, String> {
    Ok(if self.deferred.load(Ordering::SeqCst) {
      SessionBodyIndexing::Deferred
    } else if self.catalog_only.load(Ordering::SeqCst) {
      SessionBodyIndexing::CatalogOnly
    } else {
      SessionBodyIndexing::Ready
    })
  }

  fn load_session(&self, locator: &SessionLocator) -> Result<LoadedSession, String> {
    self.inner.load_session(locator)
  }
}

fn cold_repository(
  provider: ViewerProvider,
  header: SessionHeader,
  messages: Vec<IndexedMessageSpec>,
) -> Arc<ColdBodyRepository> {
  Arc::new(ColdBodyRepository {
    inner: indexing_repository_for(provider, vec![IndexedLoadSpec { header, messages }]),
    catalog_only: AtomicBool::new(true),
    deferred: AtomicBool::new(false),
  })
}

fn seed_completed_marker(index: &SessionIndex, provider: ViewerProvider, header: &SessionHeader, marker: &str) {
  let source_key = index_source_key_for_path(provider, &header.path).unwrap();
  let session = session_metadata_from_header(&source_key, header.clone(), Some(marker.into()), false).unwrap();
  index
    .replace_sources(&[SourceReplacement::new(
      SourceState::new(
        source_key,
        completed_body_cursor(&source_cursor(provider, &header.path).unwrap()),
        0,
      ),
      vec![session],
    )])
    .unwrap();
}

fn indexed_row(index: &SessionIndex, provider: ViewerProvider, header: &SessionHeader) -> IndexedSession {
  index
    .session(&index_session_key(&locator_for_header(provider, header)).unwrap())
    .unwrap()
    .unwrap()
}

#[test]
fn empty_rollouts_do_not_fail_background_indexing_and_resume_when_written() {
  struct PendingRolloutRepository {
    inner: Arc<IndexingRepository>,
    native: NativeRepository,
  }
  impl ViewerRepository for PendingRolloutRepository {
    fn list_session_headers(&self, provider: ViewerProvider) -> Result<Vec<SessionHeader>, String> {
      self.inner.list_session_headers(provider)
    }
    fn session_body_indexing(&self, locator: &SessionLocator) -> Result<SessionBodyIndexing, String> {
      self.native.session_body_indexing(locator)
    }
    fn load_session(&self, locator: &SessionLocator) -> Result<LoadedSession, String> {
      self.inner.load_session(locator)
    }
  }
  let directory = tempfile::tempdir().unwrap();
  let path = directory.path().join("unwritten.jsonl");
  std::fs::write(&path, "").unwrap();
  let header = indexed_header(path.clone(), "unwritten", None);
  let inner = indexing_repository(vec![IndexedLoadSpec {
    header: header.clone(),
    messages: vec![],
  }]);
  let locator = locator_for_header(ViewerProvider::Codex, &header);
  inner
    .loads
    .lock()
    .unwrap()
    .insert(locator.clone(), Err("missing Codex history metadata".into()));
  let repository = Arc::new(PendingRolloutRepository {
    inner: inner.clone(),
    native: NativeRepository::default(),
  });
  let index = Arc::new(SessionIndex::open_in_memory().unwrap());
  let service = ViewerService::new_with_index(repository, index.clone());
  service.refresh_session_index().unwrap();
  assert_eq!(inner.load_calls.load(Ordering::SeqCst), 0);
  assert!(
    service
      .list_sessions(ListSessionsRequest::default())
      .unwrap()
      .source_errors
      .is_empty()
  );

  std::fs::write(&path, "initialized rollout\n").unwrap();
  inner.loads.lock().unwrap().insert(
    locator,
    Ok(IndexedLoadSpec {
      header: header.clone(),
      messages: vec![indexed_message(Role::Assistant, MessageDelivery::Final)],
    }),
  );
  service.refresh_session_index().unwrap();
  assert_eq!(inner.load_calls.load(Ordering::SeqCst), 1);
  let row = indexed_row(&index, ViewerProvider::Codex, &header);
  assert_eq!(
    Activity::from_marker(row.attention_marker.as_deref())
      .unwrap()
      .final_count,
    1
  );
}

#[test]
fn outcome_recovery_cursors_are_scoped_to_the_affected_providers() {
  let directory = tempfile::tempdir().unwrap();
  let path = directory.path().join("source.jsonl");
  std::fs::write(&path, "unchanged source").unwrap();
  for (provider, prefix) in [
    (ViewerProvider::Codex, "source-revision.codex.v2."),
    (ViewerProvider::Pi, "source-revision.pi.v5."),
    (ViewerProvider::OpenCode, "source-revision.opencode.v3."),
    (ViewerProvider::ZCode, "source-revision.zcode.v3."),
    (ViewerProvider::Qoder, "source-revision.qoder.v2."),
    (ViewerProvider::WorkBuddy, "source-revision.workbuddy.v2."),
    (ViewerProvider::Dsh, "source-revision.dsh.v3."),
  ] {
    assert!(
      source_cursor(provider, &path).unwrap().starts_with(prefix),
      "{provider:?}"
    );
  }
}

#[test]
fn grok_revisions_track_summary_before_and_after_transcript_creation() {
  let directory = tempfile::tempdir().unwrap();
  let updates = directory.path().join("updates.jsonl");
  let summary = directory.path().join("summary.json");
  let cursor = || source_cursor(ViewerProvider::Grok, &updates);
  assert!(cursor().is_err());
  std::fs::write(&summary, "{}").unwrap();
  let created = cursor().unwrap();
  assert!(created.starts_with("source-revision.grok.v1."));

  std::fs::write(&updates, "{}\n").unwrap();
  let first_update = cursor().unwrap();
  assert_ne!(first_update, created);
  std::fs::write(summary, r#"{"generated_title":"New title"}"#).unwrap();
  assert_ne!(cursor().unwrap(), first_update);
}

#[test]
fn provider_outcome_upgrade_repairs_unchanged_activity_once_without_unread_replies() {
  struct ProviderHistory {
    provider: ViewerProvider,
    header: SessionHeader,
    loads: std::sync::atomic::AtomicUsize,
  }
  impl ViewerRepository for ProviderHistory {
    fn list_session_headers(&self, provider: ViewerProvider) -> Result<Vec<SessionHeader>, String> {
      Ok(if provider == self.provider {
        vec![self.header.clone()]
      } else {
        vec![]
      })
    }
    fn load_session(&self, locator: &SessionLocator) -> Result<LoadedSession, String> {
      self.loads.fetch_add(1, Ordering::SeqCst);
      match self.provider {
        ViewerProvider::Pi => tokn_session_pi::PiSessionSource::new(None).load_session_path(&locator.source_path),
        ViewerProvider::WorkBuddy => {
          tokn_session_workbuddy::WorkBuddySessionSource::new(None).load_session_path(&locator.source_path)
        }
        ViewerProvider::Dsh => tokn_session_dsh::DshSessionSource::new(None).load_session_path(&locator.source_path),
        _ => unreachable!(),
      }
    }
  }

  let cases = [
    (
      ViewerProvider::Pi,
      "cancelled-pi",
      false,
      vec![
        json!({"type":"session", "version":3, "id":"cancelled-pi", "timestamp":"2026-10-19T00:00:00Z"}),
        json!({"type":"message", "id":"thinking", "message":{"role":"assistant", "content":[{"type":"thinking", "thinking":"Preparing an answer"}], "stopReason":"toolUse"}}),
        json!({"type":"message", "id":"cancelled", "parentId":"thinking", "message":{"role":"assistant", "content":[{"type":"text", "text":""}], "stopReason":"aborted", "errorMessage":"Request aborted"}}),
      ],
    ),
    (
      ViewerProvider::WorkBuddy,
      "active-workbuddy",
      true,
      vec![
        json!({"type":"message", "id":"user", "sessionId":"active-workbuddy", "role":"user", "timestamp":1000, "content":[{"type":"input_text", "text":"Hello"}]}),
        json!({"type":"reasoning", "id":"reasoning", "sessionId":"active-workbuddy", "timestamp":1001, "content":[], "rawContent":[{"type":"reasoning_text", "text":"Preparing an answer"}]}),
        // A false error value used to terminate otherwise active reasoning.
        json!({"type":"message", "id":"pending", "sessionId":"active-workbuddy", "role":"assistant", "status":"incomplete", "timestamp":1002, "content":[], "providerData":{"error":false}}),
      ],
    ),
    (
      ViewerProvider::Dsh,
      "failed-dsh",
      false,
      vec![
        json!({"type":"session", "version":0, "id":"failed-dsh", "createdAt":1000, "delegationDepth":0}),
        json!({"type":"turn/start", "seq":0, "time":1001, "data":{"turn":1}}),
        // The native persistence coordinator accepts this legacy error shape.
        json!({"type":"turn/end", "seq":1, "time":1002, "data":{"turn":1, "reason":{"kind":"error", "step":0, "message":"Connection failed"}}}),
      ],
    ),
  ];
  for (provider, id, expected_running, lines) in cases {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join(format!("{id}.jsonl"));
    std::fs::write(&path, lines.iter().map(|line| format!("{line}\n")).collect::<String>()).unwrap();
    let header = indexed_header(path.clone(), id, None);
    let index = Arc::new(SessionIndex::open_in_memory().unwrap());
    let source = index_source_key_for_path(provider, &path).unwrap();
    let current_raw = source_cursor(provider, &path).unwrap();
    let old_raw = if provider == ViewerProvider::Pi {
      current_raw.replacen("source-revision.pi.v5.", "source-revision.pi.v2.", 1)
    } else {
      // These providers previously used the physical-file v1 cursor.
      format!("source-revision.v1.{}", current_raw.splitn(4, '.').nth(3).unwrap())
    };
    assert_ne!(current_raw, old_raw);
    let metadata = session_metadata_from_header(
      &source,
      header.clone(),
      Some(format!("session-activity.v4.0.{}.0.0", u8::from(!expected_running))),
      true,
    )
    .unwrap();
    index
      .replace_sources(&[SourceReplacement::new(
        SourceState::new(source, completed_body_cursor(&old_raw), 0),
        vec![metadata],
      )])
      .unwrap();
    let key = index_session_key(&locator_for_header(provider, &header)).unwrap();
    let seen_revision = index.session(&key).unwrap().unwrap().attention_revision;
    assert!(index.mark_seen_through(&key, seen_revision, 123).unwrap());
    let repository = Arc::new(ProviderHistory {
      provider,
      header: header.clone(),
      loads: Default::default(),
    });
    let service = ViewerService::new_with_index(repository.clone(), index.clone());
    service.refresh_session_index().unwrap();
    let repaired = indexed_row(&index, provider, &header);
    let activity = Activity::from_marker(repaired.attention_marker.as_deref()).unwrap();
    assert_eq!(activity.running, expected_running, "{provider:?}");
    assert_eq!(activity.final_count, 0);
    assert_eq!(repaired.seen_at_ms, Some(123));
    assert_eq!(repaired.attention_revision, repaired.seen_attention_revision);
    assert_eq!(repository.loads.load(Ordering::SeqCst), 1);
    service.refresh_session_index().unwrap();
    assert_eq!(
      repository.loads.load(Ordering::SeqCst),
      1,
      "{provider:?} upgrades only once"
    );
  }
}

#[test]
fn pi_title_and_outcome_upgrades_restore_unchanged_history_once_without_new_unread_replies() {
  for old_prefix in ["source-revision.v1.", "source-revision.pi.v4."] {
    assert_pi_body_upgrade(old_prefix);
  }
}

fn assert_pi_body_upgrade(old_prefix: &str) {
  struct PiHistory {
    header: SessionHeader,
    loads: std::sync::atomic::AtomicUsize,
  }
  impl ViewerRepository for PiHistory {
    fn list_session_headers(&self, provider: ViewerProvider) -> Result<Vec<SessionHeader>, String> {
      Ok(if provider == ViewerProvider::Pi {
        vec![self.header.clone()]
      } else {
        vec![]
      })
    }
    fn load_session(&self, locator: &SessionLocator) -> Result<LoadedSession, String> {
      self.loads.fetch_add(1, Ordering::SeqCst);
      tokn_session_pi::PiSessionSource::new(None).load_session_path(&locator.source_path)
    }
  }

  let directory = tempfile::tempdir().unwrap();
  let path = directory.path().join("failed-pi.jsonl");
  let lines = [
    json!({"type":"session", "version":3, "id":"failed-pi", "timestamp":"2026-10-19T00:00:00Z", "cwd":"/project"}),
    json!({"type":"session_info","name":"Existing name"}),
    json!({"type":"message", "id":"user", "timestamp":"2026-10-19T00:00:01Z", "message":{"role":"user", "content":[{"type":"text", "text":"Hello"}]}}),
    json!({"type":"message", "id":"failed", "parentId":"user", "timestamp":"2026-10-19T00:00:02Z", "message":{"role":"assistant", "content":[], "stopReason":"error", "errorMessage":"Connection error.", "usage":{"input":0,"output":0}}}),
  ];
  std::fs::write(&path, lines.iter().map(|line| format!("{line}\n")).collect::<String>()).unwrap();
  let mut header = indexed_header(path.clone(), "failed-pi", None);
  header.title = None;
  let index = Arc::new(SessionIndex::open_in_memory().unwrap());
  let source = index_source_key_for_path(ViewerProvider::Pi, &path).unwrap();
  let current_raw = source_cursor(ViewerProvider::Pi, &path).unwrap();
  let old_raw = current_raw.replacen("source-revision.pi.v5.", old_prefix, 1);
  assert!(old_raw.starts_with(old_prefix));
  assert_ne!(current_raw, old_raw);
  let metadata = session_metadata_from_header(
    &source,
    header.clone(),
    Some("session-activity.v4.0.1.0.0".into()),
    true,
  )
  .unwrap();
  index
    .replace_sources(&[SourceReplacement::new(
      SourceState::new(source, completed_body_cursor(&old_raw), 0),
      vec![metadata],
    )])
    .unwrap();
  let key = index_session_key(&locator_for_header(ViewerProvider::Pi, &header)).unwrap();
  let seen_revision = index.session(&key).unwrap().unwrap().attention_revision;
  assert!(index.mark_seen_through(&key, seen_revision, 123).unwrap());
  let repository = Arc::new(PiHistory {
    header: header.clone(),
    loads: Default::default(),
  });
  let service = ViewerService::new_with_index(repository.clone(), index.clone());
  service.refresh_session_index().unwrap();
  let repaired = indexed_row(&index, ViewerProvider::Pi, &header);
  assert_eq!(repaired.body_title.as_deref(), Some("Existing name"));
  let activity = Activity::from_marker(repaired.attention_marker.as_deref()).unwrap();
  assert!(!activity.running);
  assert_eq!(activity.final_count, 0);
  assert_eq!(repaired.seen_at_ms, Some(123));
  assert_eq!(repaired.attention_revision, repaired.seen_attention_revision);
  assert_eq!(repository.loads.load(Ordering::SeqCst), 1);
  service.refresh_session_index().unwrap();
  assert_eq!(
    repository.loads.load(Ordering::SeqCst),
    1,
    "unchanged Pi history is upgraded only once"
  );
}

#[test]
fn cold_large_source_completion_reconciles_activity_after_an_offline_append() {
  for provider in [ViewerProvider::Codex, ViewerProvider::Pi] {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("finished.jsonl");
    std::fs::write(&path, "initial active source").unwrap();
    let header = indexed_header(path.clone(), "finished", None);
    let repository = cold_repository(
      provider,
      header.clone(),
      vec![
        indexed_message(Role::Assistant, MessageDelivery::Final),
        indexed_message(Role::Assistant, MessageDelivery::Commentary),
      ],
    );
    repository.catalog_only.store(false, Ordering::SeqCst);
    let index = Arc::new(SessionIndex::open_in_memory().unwrap());
    let service = ViewerService::new_with_index(repository.clone(), index.clone());
    service.refresh_session_index().unwrap();
    assert_eq!(
      indexed_row(&index, provider, &header).attention_marker.as_deref(),
      Some("session-activity.v4.1.1.0.0")
    );

    // The viewer is offline when the final reply is appended. On reopening,
    // the source is cold and its normal body policy is catalog-only.
    std::fs::write(&path, "initial active source followed by its completed reply").unwrap();
    repository.catalog_only.store(true, Ordering::SeqCst);
    repository.inner.loads.lock().unwrap().insert(
      locator_for_header(provider, &header),
      Ok(IndexedLoadSpec {
        header: header.clone(),
        messages: vec![
          indexed_message(Role::Assistant, MessageDelivery::Final),
          indexed_message(Role::Assistant, MessageDelivery::Commentary),
          indexed_message(Role::Assistant, MessageDelivery::Final),
        ],
      }),
    );
    let reopened = ViewerService::new_with_index(repository.clone(), index.clone());
    let refresh = reopened.refresh_session_index().unwrap();
    let repaired = indexed_row(&index, provider, &header);
    assert_eq!(
      repaired.attention_marker.as_deref(),
      Some("session-activity.v4.2.0.0.0")
    );
    assert_eq!(
      repaired.attention_revision, 1,
      "the actual new final reply remains unread"
    );
    assert_eq!(
      refresh.updated_session_keys,
      vec![encode_session_key(&locator_for_header(provider, &header)).unwrap()]
    );
    assert!(!reopened.list_sessions(ListSessionsRequest::default()).unwrap().sessions[0].is_running);
    let load_calls = repository.inner.load_calls.load(Ordering::SeqCst);
    reopened.refresh_session_index().unwrap();
    assert_eq!(repository.inner.load_calls.load(Ordering::SeqCst), load_calls);
  }
}

#[test]
fn legacy_running_marker_reconciles_even_when_the_completed_source_cursor_matches() {
  let directory = tempfile::tempdir().unwrap();
  let path = directory.path().join("stale.jsonl");
  std::fs::write(&path, "completed source with an already-matching cursor").unwrap();
  let header = indexed_header(path, "stale", None);
  let repository = cold_repository(
    ViewerProvider::Codex,
    header.clone(),
    vec![indexed_message(Role::Assistant, MessageDelivery::Final)],
  );
  let index = Arc::new(SessionIndex::open_in_memory().unwrap());
  seed_completed_marker(&index, ViewerProvider::Codex, &header, "session-activity.v3.1.1.0.0");
  let service = ViewerService::new_with_index(repository.clone(), index.clone());
  let refresh = service.refresh_session_index().unwrap();
  let repaired = indexed_row(&index, ViewerProvider::Codex, &header);
  assert_eq!(
    repaired.attention_marker.as_deref(),
    Some("session-activity.v4.1.0.0.0")
  );
  assert_eq!(
    repaired.attention_revision, 0,
    "repairing running state does not invent an unread reply"
  );
  assert_eq!(refresh.updated_session_keys.len(), 1);
  assert_eq!(repository.inner.load_calls.load(Ordering::SeqCst), 1);
  service.refresh_session_index().unwrap();
  assert_eq!(
    repository.inner.load_calls.load(Ordering::SeqCst),
    1,
    "the legacy repair runs once"
  );
}

#[test]
fn legacy_running_marker_keeps_confirmed_active_work_running() {
  let directory = tempfile::tempdir().unwrap();
  let path = directory.path().join("active.jsonl");
  std::fs::write(&path, "active source").unwrap();
  let header = indexed_header(path, "active", None);
  let repository = cold_repository(
    ViewerProvider::Codex,
    header.clone(),
    vec![indexed_message(Role::Assistant, MessageDelivery::Commentary)],
  );
  let index = Arc::new(SessionIndex::open_in_memory().unwrap());
  seed_completed_marker(&index, ViewerProvider::Codex, &header, "session-activity.v3.0.1.0.0");
  let service = ViewerService::new_with_index(repository.clone(), index.clone());
  service.refresh_session_index().unwrap();
  let repaired = indexed_row(&index, ViewerProvider::Codex, &header);
  assert_eq!(
    repaired.attention_marker.as_deref(),
    Some("session-activity.v4.0.1.0.0")
  );
  assert!(service.list_sessions(ListSessionsRequest::default()).unwrap().sessions[0].is_running);
  assert_eq!(repaired.attention_revision, 0);
  service.refresh_session_index().unwrap();
  assert_eq!(repository.inner.load_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn cold_idle_and_unbaselined_histories_do_not_require_body_reads() {
  for marker in [Some("session-activity.v3.2.0.0.0"), None] {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("historical.jsonl");
    std::fs::write(&path, "unrelated historical source").unwrap();
    let header = indexed_header(path, "historical", None);
    let repository = cold_repository(ViewerProvider::Codex, header.clone(), vec![]);
    let index = Arc::new(SessionIndex::open_in_memory().unwrap());
    if let Some(marker) = marker {
      seed_completed_marker(&index, ViewerProvider::Codex, &header, marker);
      std::fs::write(&header.path, "unrelated historical source with a changed cursor").unwrap();
    }
    let service = ViewerService::new_with_index(repository.clone(), index.clone());
    service.refresh_session_index().unwrap();
    let stored = indexed_row(&index, ViewerProvider::Codex, &header);
    assert_eq!(repository.inner.load_calls.load(Ordering::SeqCst), 0);
    assert!(stored.attention_baselined);
    assert_eq!(stored.attention_revision, 0);
    assert_eq!(
      stored.attention_marker.as_deref(),
      marker.map(|_| "session-activity.v4.2.0.0.0")
    );
  }
}

#[test]
fn deferred_known_running_sources_reconcile_promptly_without_loading_idle_bodies() {
  for running in [false, true] {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("deferred.jsonl");
    std::fs::write(&path, "deferred source").unwrap();
    let header = indexed_header(path, "deferred", None);
    let repository = cold_repository(
      ViewerProvider::Codex,
      header.clone(),
      vec![indexed_message(Role::Assistant, MessageDelivery::Final)],
    );
    repository.deferred.store(true, Ordering::SeqCst);
    let index = Arc::new(SessionIndex::open_in_memory().unwrap());
    seed_completed_marker(
      &index,
      ViewerProvider::Codex,
      &header,
      &format!("session-activity.v4.1.{}.0.0", u8::from(running)),
    );
    std::fs::write(&header.path, "deferred source with appended final reply").unwrap();
    let service = ViewerService::new_with_index(repository.clone(), index.clone());
    let refresh = service.refresh_session_index().unwrap();
    let stored = indexed_row(&index, ViewerProvider::Codex, &header);
    assert_eq!(repository.inner.load_calls.load(Ordering::SeqCst), usize::from(running));
    assert_eq!(stored.attention_baselined, running);
    assert_eq!(refresh.has_pending_body_jobs, !running);
    assert_eq!(stored.attention_revision, 0);
    assert_eq!(stored.attention_marker.as_deref(), Some("session-activity.v4.1.0.0.0"));
  }
}
