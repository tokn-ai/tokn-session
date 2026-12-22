//! First-run discovery is additive. Only the subsequent reconciliation may
//! remove a session, conclude a folder is absent, or start unread tracking.
use super::*;
use crate::model::FileDiscoveryProgress;
use std::time::{Duration, Instant};

pub(super) const IN_PROGRESS: &str = "headers.discovering.v3";

/// A first batch proves an individual path is readable. Absence, unread
/// tracking and session control require the normal reconciliation marker.
pub(super) fn reconciled(marker: &SourceState) -> bool {
  marker.cursor != IN_PROGRESS
}

const BATCH_SIZE: usize = 128;
const PUBLISH_INTERVAL: Duration = Duration::from_millis(750);
const MAX_PUBLISH_INTERVAL: Duration = Duration::from_secs(4);
const PREVIEW_FILE_BYTES: u64 = 1024 * 1024;
const PREVIEW_TOTAL_BYTES: u64 = 4 * PREVIEW_FILE_BYTES;

/// A live hint does not grant permission to open a new path. Require an
/// ordinary JSONL file reached directly beneath a configured discovery root.
/// Aliases, moves and incomplete identities stay with full reconciliation.
pub(super) fn new_file_in_roots(path: &Path, roots: &[PathBuf]) -> bool {
  if path.extension() != Some(std::ffi::OsStr::new("jsonl")) || !path.is_absolute() {
    return false;
  }
  roots.iter().any(|root| {
    let Ok(relative) = path.strip_prefix(root) else {
      return false;
    };
    if !relative
      .components()
      .all(|part| matches!(part, std::path::Component::Normal(_)))
    {
      return false;
    }
    let (Ok(root), Ok(file)) = (root.canonicalize(), path.canonicalize()) else {
      return false;
    };
    file == root.join(relative) && file.is_file()
  })
}

impl ViewerService {
  /// Watchers can observe creation before the writer finishes the first
  /// record. Never admit a filename fallback as a verified session.
  pub(super) fn new_file_header(&self, provider: ViewerProvider, path: &Path) -> Option<(SessionHeader, String)> {
    let cursor = source_cursor(provider, path).ok()?;
    let header = self.repository.session_header_at_path(provider, path).ok()?;
    if header.path != path
      || header.id.is_empty()
      || header.timestamp.is_none()
      || header.updated_at_ms.is_none()
      || validate_session_header(provider, &header).is_err()
    {
      return None;
    }
    Some((header, cursor))
  }
}

struct FirstScan<'a> {
  service: &'a ViewerService,
  provider: ViewerProvider,
  committed: HashSet<PathBuf>,
  last_publish: Option<(Instant, usize)>,
}

impl ViewerService {
  /// Only the writer can publish. Recent paths are safe to verify while
  /// native watches start because the directory pass rechecks every revision.
  pub(crate) fn publish_startup_sessions(&self) -> Result<(), String> {
    let provider = ViewerProvider::Codex;
    if self.relay.external_catalog_covers(provider) {
      return Ok(());
    }
    let _gate = self
      .index_refresh_gate
      .lock()
      .map_err(|_| "session index refresh gate is poisoned")?;
    if self
      .session_index
      .has_sources_for_provider(provider.as_str())
      .map_err(|e| e.to_string())?
    {
      return Ok(());
    }
    self.set_catalog_active_provider(provider);
    let _ = self.start_first_scan(provider)?;
    Ok(())
  }

  fn start_first_scan(&self, provider: ViewerProvider) -> Result<Option<FirstScan<'_>>, String> {
    let _stage = tokn_session_source::timing::stage("publish_recent");
    let Some(hints) = self.repository.discovery_hints(provider) else {
      return Ok(None);
    };
    let mut scan = FirstScan {
      service: self,
      provider,
      committed: HashSet::new(),
      last_publish: None,
    };
    scan.progress(0, None);
    if !hints.is_empty() {
      scan.batch(hints.into_iter().map(|(id, path)| (Some(id), path)))?;
      scan.progress(0, None);
    }
    Ok(Some(scan))
  }

  pub(super) fn discover_first_sessions(&self, provider: ViewerProvider) -> Result<(), String> {
    if !matches!(provider, ViewerProvider::Codex | ViewerProvider::Pi) {
      return Ok(());
    }
    let marker = self
      .session_index
      .source_state(&index_catalog_source_key(provider))
      .map_err(|e| e.to_string())?;
    let mut scan = if let Some(marker) = marker {
      if reconciled(&marker) {
        return Ok(());
      }
      // Resume both the startup batch and a previous interrupted first scan.
      // The final pass rechecks additions, moved paths and concurrent writes.
      let rows = self
        .session_index
        .list_present_sessions_for_provider(provider.as_str())
        .map_err(|e| e.to_string())?;
      FirstScan {
        service: self,
        provider,
        committed: rows.into_iter().map(|row| PathBuf::from(row.source_path)).collect(),
        last_publish: None,
      }
    } else {
      // Never expose rows left over from a migration or another writer by
      // adding a marker to an already-populated, unmarked provider.
      if self
        .session_index
        .has_sources_for_provider(provider.as_str())
        .map_err(|e| e.to_string())?
      {
        return Ok(());
      }
      let Some(scan) = self.start_first_scan(provider)? else {
        return Ok(());
      };
      scan
    };
    let _stage = tokn_session_source::timing::stage("discover_files");
    scan.progress(0, None);
    // A directory listing remains authoritative even when Desktop is absent,
    // has a stale path, or has not observed the latest files yet.
    let mut files = self.repository.file_session_catalog(provider)?.paths;
    let total = files.len();
    files.retain(|path| !scan.committed.contains(path));
    let mut checked = total - files.len();
    scan.progress(checked, Some(total));
    files.sort_by_cached_key(|path| std::cmp::Reverse(file_modified_at_ms(path)));
    // Keep latency low even for an export with no native recent list.
    let mut pending = files.as_slice();
    while scan.committed.is_empty() && !pending.is_empty() {
      let (chunk, rest) = pending.split_at(16.min(pending.len()));
      scan.batch(chunk.iter().cloned().map(|path| (None, path)))?;
      checked += chunk.len();
      scan.progress(checked, Some(total));
      pending = rest;
    }
    // Keep the writer lease until both lanes finish. The ordinary warm path
    // then rechecks membership and revision, including any live appends.
    std::thread::scope(|scope| {
      if let Some(sender) = &self.discovery_updates
        && !scan.committed.is_empty()
        && pending.len() > BATCH_SIZE
      {
        scope.spawn(move || self.preview_recent_activity(provider, sender));
      }
      for chunk in pending.chunks(BATCH_SIZE) {
        scan.batch(chunk.iter().cloned().map(|path| (None, path)))?;
        checked += chunk.len();
        scan.progress(checked, Some(total));
      }
      Ok(())
    })
  }

  /// Only small plain files compete with first-run discovery. Compressed
  /// files, large transcripts, failed reads and races stay in the normal
  /// durable queue. Opening a conversation never waits on this worker.
  fn preview_recent_activity(&self, provider: ViewerProvider, sender: &mpsc::Sender<IndexRefresh>) {
    let _stage = tokn_session_source::timing::stage("preview_recent_activity");
    let Ok(jobs) = self.pending_body_jobs(&HashSet::new()) else {
      return;
    };
    let mut refresh = IndexRefresh::default();
    let mut remaining = PREVIEW_TOTAL_BYTES;
    for job in jobs {
      if sender.is_closed() || refresh.updated_session_keys.len() == INDEX_BODY_SCAN_BATCH_SIZE {
        break;
      }
      let path = &job.locator.source_path;
      if job.provider != provider || !is_targeted_file_path(path) {
        continue;
      }
      let Ok(metadata) = std::fs::metadata(path) else {
        continue;
      };
      if metadata.len() > PREVIEW_FILE_BYTES || metadata.len() > remaining {
        continue;
      }
      remaining -= metadata.len();
      if let Ok(BodyJobRefresh::Updated { provider_refresh, .. }) = self.refresh_pending_body_job(&job)
        && let Ok(key) = encode_session_key(&job.locator)
      {
        refresh.record_details(key, &provider_refresh);
      }
    }
    if refresh.changed {
      // Completion of the full pass also reconciles all active interests.
      let _ = sender.try_send(refresh);
    }
  }
}

impl FirstScan<'_> {
  fn progress(&self, checked_files: usize, total_files: Option<usize>) {
    let count = self
      .service
      .staged_body_progress_counts()
      .ok()
      .and_then(|counts| counts.into_iter().find(|row| row.provider == self.provider.as_str()));
    self.service.index_progress.update(|progress| {
      if !self.committed.is_empty() {
        progress.catalog.pending_providers.retain(|&p| p != self.provider);
      }
      if let Some(count) = count {
        let body = provider_body_mut(&mut progress.body.providers, self.provider);
        body.total_jobs = count.present_sessions;
        body.pending_jobs = count.pending_sessions;
        body.completed_jobs = body.total_jobs.saturating_sub(body.pending_jobs);
        update_body_progress_totals(&mut progress.body);
      }
      progress.catalog.discovery = Some(FileDiscoveryProgress {
        checked_files,
        total_files,
        available_sessions: self.committed.len(),
      });
    });
  }

  fn batch(&mut self, paths: impl Iterator<Item = (Option<String>, PathBuf)>) -> Result<(), String> {
    let mut revisions = HashMap::new();
    let mut headers = Vec::new();
    for (expected, path) in paths {
      let Ok(cursor) = source_cursor(self.provider, &path) else {
        continue;
      };
      let Ok(header) = self.service.repository.session_header_at_path(self.provider, &path) else {
        continue;
      };
      if expected.is_some_and(|id| header.id != id)
        || header.path != path
        || header.updated_at_ms.is_none()
        || validate_session_header(self.provider, &header).is_err()
        || revisions.insert(path, cursor).is_some()
      {
        continue;
      }
      headers.push(header);
    }
    if headers.is_empty() {
      return Ok(());
    }
    self
      .service
      .repository
      .apply_discovery_metadata(self.provider, &mut headers);
    let now = current_time_ms();
    let mut replacements = Vec::with_capacity(headers.len() + 1);
    let mut additions = Vec::new();
    for header in headers {
      let Some(cursor) = revisions.remove(&header.path) else {
        continue;
      };
      if source_cursor(self.provider, &header.path).ok().as_ref() != Some(&cursor) {
        continue;
      }
      let key = index_source_key_for_path(self.provider, &header.path)?;
      additions.push(header.path.clone());
      let metadata = catalog_session_metadata(&key, header, None, false, true)?;
      replacements.push(
        SourceReplacement::new(SourceState::new(key, cursor, now), vec![metadata])
          .with_source_cursor_precondition(SourceCursorPrecondition::missing()),
      );
    }
    if additions.is_empty() {
      return Ok(());
    }
    if self.committed.is_empty() {
      replacements.push(
        SourceReplacement::new(
          SourceState::new(index_catalog_source_key(self.provider), IN_PROGRESS, now),
          Vec::new(),
        )
        .with_source_cursor_precondition(SourceCursorPrecondition::missing()),
      );
    }
    match self.service.session_index.replace_sources(&replacements) {
      Ok(_) => {}
      // A concurrently admitted source wins. The full pass will reconcile
      // the rest of this batch using its actual persisted generations.
      Err(SessionIndexError::SourceCursorConflict { .. }) => return Ok(()),
      Err(error) => return Err(format!("Failed to publish session headers: {error}")),
    }
    self.committed.extend(additions);
    // Show the first rows immediately. Then refresh when the known set has
    // doubled or the user has waited four seconds. The separate file counters
    // still advance after every batch without rebuilding a growing list.
    if self.last_publish.is_none_or(|(last, count)| {
      last.elapsed() >= MAX_PUBLISH_INTERVAL
        || (last.elapsed() >= PUBLISH_INTERVAL && self.committed.len() >= count.saturating_mul(2))
    }) {
      self.service.session_lists.invalidate(None);
      self.last_publish = Some((Instant::now(), self.committed.len()));
    }
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::model::SessionQuery;
  use crate::repository::Fixture;
  use std::sync::mpsc;

  struct Files {
    paths: Vec<PathBuf>,
    pause: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
  }

  impl ViewerRepository for Files {
    fn discovery_hints(&self, provider: ViewerProvider) -> Option<Vec<(String, PathBuf)>> {
      (provider == ViewerProvider::Codex).then(|| {
        vec![
          ("first".into(), self.paths[0].clone()),
          ("stale".into(), self.paths[1].clone()),
        ]
      })
    }
    fn file_session_paths(&self, _: ViewerProvider) -> Result<Vec<PathBuf>, String> {
      if let Some((ready, proceed)) = self.pause.lock().unwrap().take() {
        ready.send(()).unwrap();
        proceed.recv_timeout(Duration::from_secs(10)).unwrap();
      }
      Ok(self.paths.clone())
    }
    fn session_header_at_path(&self, provider: ViewerProvider, path: &Path) -> Result<SessionHeader, String> {
      NativeRepository::default().session_header_at_path(provider, path)
    }
    fn list_session_headers(&self, _: ViewerProvider) -> Result<Vec<SessionHeader>, String> {
      Ok(Vec::new())
    }
    fn load_fixture(&self, _: &SessionLocator) -> Result<Fixture, String> {
      panic!("Opening the list must not replay a conversation")
    }
  }

  fn paths(directory: &Path) -> Vec<PathBuf> {
    ["first", "second"]
      .into_iter()
      .map(|id| {
        let path = directory.join(format!("{id}.jsonl"));
        let row = serde_json::json!({"type":"session_meta","payload":{"id":id,"cwd":"/project"}});
        std::fs::write(&path, format!("{row}\n")).unwrap();
        path
      })
      .collect()
  }

  fn list(service: &ViewerService) -> Vec<SessionSummary> {
    service
      .list_session_window(
        &SessionQuery {
          providers: vec![ViewerProvider::Codex],
          ..Default::default()
        },
        0,
        10,
      )
      .unwrap()
      .sessions
  }

  #[test]
  fn first_rows_can_open_while_directory_discovery_is_blocked() {
    let dir = tempfile::tempdir().unwrap();
    let (ready, first_batch) = mpsc::channel();
    let (proceed, resume) = mpsc::channel();
    let service = ViewerService::new(Arc::new(Files {
      paths: paths(dir.path()),
      pause: Mutex::new(Some((ready, resume))),
    }));
    std::thread::scope(|scope| {
      let worker = scope.spawn(|| service.refresh_session_catalog_providers(&[ViewerProvider::Codex]));
      first_batch.recv_timeout(Duration::from_secs(10)).unwrap();
      let rows = list(&service);
      assert_eq!(rows.len(), 1);
      assert_eq!(rows[0].session_id, "first");
      assert!(rows[0].discovery_pending);
      service.validate_session_key(&rows[0].session_key).unwrap();
      let scan = service.session_index_progress().catalog.discovery.unwrap();
      assert_eq!(scan.available_sessions, 1);
      assert_eq!(scan.total_files, None);
      assert!(
        !service
          .session_index_progress()
          .catalog
          .pending_providers
          .contains(&ViewerProvider::Codex)
      );
      proceed.send(()).unwrap();
      assert!(worker.join().unwrap().unwrap().changed);
    });
    assert_eq!(list(&service).len(), 2);
    assert!(list(&service).iter().all(|row| !row.discovery_pending));
    assert!(service.session_index_progress().catalog.discovery.is_none());
    assert!(
      service
        .session_index
        .list_present_sessions()
        .unwrap()
        .iter()
        .all(|row| !row.notify_on_baseline)
    );
  }

  #[test]
  fn early_previews_publish_only_recent_small_files_and_leave_the_rest_queued() {
    let dir = tempfile::tempdir().unwrap();
    let files = paths(dir.path());
    let mut first = std::fs::OpenOptions::new().append(true).open(&files[0]).unwrap();
    let message = serde_json::json!({"timestamp":"2026-01-01T00:00:00Z","type":"response_item","payload":{
      "type":"message","role":"assistant","phase":"final_answer",
      "content":[{"type":"output_text","text":"Recent response"}]
    }});
    use std::io::Write;
    writeln!(first, "{message}").unwrap();
    std::fs::OpenOptions::new()
      .write(true)
      .open(&files[1])
      .unwrap()
      .set_len(PREVIEW_FILE_BYTES + 1)
      .unwrap();
    let service = ViewerService::new(Arc::new(NativeRepository::default()));
    let mut scan = FirstScan {
      service: &service,
      provider: ViewerProvider::Codex,
      committed: HashSet::new(),
      last_publish: None,
    };
    scan.batch(files.into_iter().map(|file| (None, file))).unwrap();
    let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
    service.preview_recent_activity(scan.provider, &sender);
    let published = receiver.try_recv().unwrap();
    assert_eq!(published.updated_session_keys.len(), 1);
    let rows = list(&service);
    let recent = rows.iter().find(|row| row.session_id == "first").unwrap();
    assert_eq!(published.updated_session_keys[0], recent.session_key);
    let notifications = service.session_notifications(&published.updated_session_keys);
    assert_eq!(
      notifications[0]["latest_assistant_message"]["preview"],
      "Recent response"
    );
    let jobs = service.pending_body_jobs(&HashSet::new()).unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].locator.session_id, "second");
  }

  #[test]
  fn restart_after_partial_publication_finishes_without_false_unread_rows() {
    let dir = tempfile::tempdir().unwrap();
    let files = Arc::new(Files {
      paths: paths(dir.path()),
      pause: Mutex::new(None),
    });
    let index = Arc::new(SessionIndex::open_in_memory().unwrap());
    let service = ViewerService::new_with_index(files.clone(), index.clone());
    service.publish_startup_sessions().unwrap();
    assert_eq!(list(&service).len(), 1);
    assert_eq!(
      service
        .session_index_progress()
        .catalog
        .discovery
        .unwrap()
        .available_sessions,
      1
    );
    let restarted = ViewerService::new_with_index(files, index.clone());
    assert_eq!(list(&restarted).len(), 1);
    let unseen = encode_session_key(&SessionLocator {
      version: 1,
      provider: ViewerProvider::Codex,
      session_id: "second".into(),
      source_path: dir.path().join("second.jsonl"),
    })
    .unwrap();
    assert!(
      restarted
        .session_notifications(std::slice::from_ref(&unseen))
        .is_empty()
    );
    restarted
      .refresh_session_catalog_providers(&[ViewerProvider::Codex])
      .unwrap();
    assert_eq!(list(&restarted).len(), 2);
    assert_eq!(restarted.session_notifications(&[unseen]).len(), 1);
    assert_eq!(
      index
        .source_state(&index_catalog_source_key(ViewerProvider::Codex))
        .unwrap()
        .unwrap()
        .cursor,
      "headers.v3"
    );
    assert!(
      index
        .list_present_sessions()
        .unwrap()
        .iter()
        .all(|row| !row.notify_on_baseline)
    );
  }
}
