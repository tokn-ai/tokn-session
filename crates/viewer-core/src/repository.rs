use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tokn_session_engine::Activity;
use tokn_session_source::activity::ActivityReaders;

use tokn_session_client::{AgentClient, SessionHeader};
use tokn_session_core::{FileSessionCatalog, SessionHeaderCatalog};

use crate::model::{SessionLocator, ViewerProvider};

const JSONL_BODY_BASE_QUIET_PERIOD: std::time::Duration = std::time::Duration::from_secs(2);
const JSONL_BODY_MAX_QUIET_PERIOD: std::time::Duration = std::time::Duration::from_secs(5 * 60);
const JSONL_BODY_BYTES_PER_QUIET_SECOND: u64 = 32 * 1024;
const JSONL_EAGER_BODY_MAX_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SessionBodyIndexing {
  Ready,
  Deferred,
  CatalogOnly,
}

fn jsonl_body_quiet_period(len: u64) -> std::time::Duration {
  let size_seconds = len.div_ceil(JSONL_BODY_BYTES_PER_QUIET_SECOND);
  JSONL_BODY_BASE_QUIET_PERIOD
    .saturating_add(std::time::Duration::from_secs(size_seconds))
    .min(JSONL_BODY_MAX_QUIET_PERIOD)
}

fn jsonl_body_indexing(len: u64, age: std::time::Duration) -> SessionBodyIndexing {
  if len > JSONL_EAGER_BODY_MAX_BYTES {
    SessionBodyIndexing::CatalogOnly
  } else if age >= jsonl_body_quiet_period(len) {
    SessionBodyIndexing::Ready
  } else {
    SessionBodyIndexing::Deferred
  }
}

pub(crate) trait ViewerRepository: Send + Sync {
  fn list_session_headers(&self, provider: ViewerProvider) -> Result<Vec<SessionHeader>, String>;

  /// Opt in only for sources with independent, one-session-per-file headers.
  /// The hints are optional, including on sources without a native database.
  fn discovery_hints(&self, _provider: ViewerProvider) -> Option<Vec<(String, PathBuf)>> {
    None
  }

  fn retain_current_headers(&self, _provider: ViewerProvider, _headers: &mut Vec<SessionHeader>) {}

  fn apply_discovery_metadata(&self, _provider: ViewerProvider, _headers: &mut [SessionHeader]) {}

  fn list_session_header_catalog(&self, provider: ViewerProvider) -> Result<SessionHeaderCatalog, String> {
    self.list_session_headers(provider).map(|headers| SessionHeaderCatalog {
      headers,
      complete: true,
    })
  }

  fn file_session_catalog(&self, provider: ViewerProvider) -> Result<FileSessionCatalog, String> {
    self
      .file_session_paths(provider)
      .map(|paths| FileSessionCatalog { paths, complete: true })
  }

  /// Native discovery scope, independent of whether it currently has sessions.
  /// Synthetic repositories already supply authoritative inventories.
  fn session_catalog_roots(&self, _provider: ViewerProvider) -> Result<Option<Vec<PathBuf>>, String> {
    Ok(None)
  }

  /// Resolves file roots for providers that can be incrementally cataloged
  /// from individual filesystem changes. The default keeps existing test and
  /// alternate repositories source-compatible until they opt in.
  fn file_session_roots(&self, provider: ViewerProvider) -> Result<Vec<PathBuf>, String> {
    Err(format!(
      "{} does not support path-targeted session cataloging",
      provider.as_str()
    ))
  }

  /// Enumerates file-backed sessions without parsing their headers.
  fn file_session_paths(&self, provider: ViewerProvider) -> Result<Vec<PathBuf>, String> {
    Err(format!(
      "{} does not support path-only session cataloging",
      provider.as_str()
    ))
  }

  /// Applies provider metadata stored outside individual session files.
  fn apply_catalog_metadata(&self, _provider: ViewerProvider, _headers: &mut [SessionHeader]) -> Result<(), String> {
    Ok(())
  }

  /// Reads one metadata-only session header from a known changed file. The
  /// default makes unsupported repository implementations fail closed, so a
  /// caller can fall back to a complete provider catalog instead.
  fn session_header_at_path(&self, provider: ViewerProvider, path: &Path) -> Result<SessionHeader, String> {
    Err(format!(
      "{} does not support path-targeted session cataloging for {}",
      provider.as_str(),
      path.display()
    ))
  }

  fn session_header_exact(
    &self,
    provider: ViewerProvider,
    path: &Path,
    session_id: &str,
  ) -> Result<SessionHeader, String> {
    let header = self.session_header_at_path(provider, path)?;
    if header.id != session_id {
      return Err("Session history identity changed".into());
    }
    Ok(header)
  }

  /// Avoids parsing a JSONL file while an agent is actively appending to it.
  /// Alternate repositories are stable by construction unless they opt in.
  fn session_body_indexing(&self, _locator: &SessionLocator) -> Result<SessionBodyIndexing, String> {
    Ok(SessionBodyIndexing::Ready)
  }

  #[cfg(not(test))]
  fn load_activity(&self, locator: &SessionLocator, header: &SessionHeader) -> Result<Activity, String>;

  #[cfg(test)]
  fn load_activity(&self, locator: &SessionLocator, _header: &SessionHeader) -> Result<Activity, String> {
    self.load_fixture(locator)?.activity(&locator.session_id)
  }

  #[cfg(test)]
  fn load_fixture(&self, _locator: &SessionLocator) -> Result<Fixture, String> {
    Err("A native session must be opened through the session service".into())
  }
}

#[derive(Default)]
pub(crate) struct NativeRepository {
  activity: Mutex<ActivityReaders>,
}

impl ViewerRepository for NativeRepository {
  fn apply_discovery_metadata(&self, provider: ViewerProvider, headers: &mut [SessionHeader]) {
    if provider == ViewerProvider::Codex {
      tokn_session_codex::CodexSessionSource::new(None).apply_discovery_metadata(headers);
    }
  }

  fn retain_current_headers(&self, provider: ViewerProvider, headers: &mut Vec<SessionHeader>) {
    if provider == ViewerProvider::Codex {
      tokn_session_codex::CodexSessionSource::new(None).retain_current_headers(headers);
    }
  }

  fn discovery_hints(&self, provider: ViewerProvider) -> Option<Vec<(String, PathBuf)>> {
    match provider {
      ViewerProvider::Codex => Some(tokn_session_codex::CodexSessionSource::new(None).recent_rollout_paths()),
      ViewerProvider::Pi => Some(Vec::new()),
      _ => None,
    }
  }

  fn session_catalog_roots(&self, provider: ViewerProvider) -> Result<Option<Vec<PathBuf>>, String> {
    AgentClient::session_catalog_roots(provider, None).map(Some)
  }

  fn list_session_header_catalog(&self, provider: ViewerProvider) -> Result<SessionHeaderCatalog, String> {
    AgentClient::list_session_header_catalog(provider, None)
  }

  fn file_session_catalog(&self, provider: ViewerProvider) -> Result<FileSessionCatalog, String> {
    AgentClient::file_session_catalog(provider, None)
  }

  fn list_session_headers(&self, provider: ViewerProvider) -> Result<Vec<SessionHeader>, String> {
    AgentClient::list_session_headers(provider, None)
  }

  fn file_session_roots(&self, provider: ViewerProvider) -> Result<Vec<PathBuf>, String> {
    AgentClient::file_session_roots(provider, None)
  }

  fn file_session_paths(&self, provider: ViewerProvider) -> Result<Vec<PathBuf>, String> {
    AgentClient::file_session_paths(provider, None)
  }

  fn apply_catalog_metadata(&self, provider: ViewerProvider, headers: &mut [SessionHeader]) -> Result<(), String> {
    AgentClient::apply_catalog_metadata(provider, None, headers)
  }

  fn session_header_at_path(&self, provider: ViewerProvider, path: &Path) -> Result<SessionHeader, String> {
    AgentClient::session_header_at_path(provider, None, path)
  }

  fn session_header_exact(
    &self,
    provider: ViewerProvider,
    path: &Path,
    session_id: &str,
  ) -> Result<SessionHeader, String> {
    if provider == ViewerProvider::Dsh {
      return tokn_session_dsh::read_session_header_exact(path, session_id);
    }
    if provider == ViewerProvider::Qoder {
      return tokn_session_qoder::read_session_header_exact(path, session_id);
    }
    if provider == ViewerProvider::Grok {
      return tokn_session_grok::read_session_header_exact(path, session_id);
    }
    if provider == ViewerProvider::OpenCode {
      return tokn_session_opencode::OpenCodeSessionSource::new(Some(path.to_owned())).session_header_exact(session_id);
    }
    if provider == ViewerProvider::ZCode {
      return tokn_session_zcode::ZCodeSessionSource::new(Some(path.to_owned())).session_header_exact(session_id);
    }
    let header = self.session_header_at_path(provider, path)?;
    if header.id != session_id {
      return Err("Session history identity changed".into());
    }
    Ok(header)
  }

  fn session_body_indexing(&self, locator: &SessionLocator) -> Result<SessionBodyIndexing, String> {
    if !matches!(locator.provider, ViewerProvider::Codex | ViewerProvider::Pi) {
      return Ok(SessionBodyIndexing::Ready);
    }
    let source_path = if locator.provider == ViewerProvider::Codex {
      tokn_session_codex::resolve_rollout_path(&locator.source_path)
    } else {
      locator.source_path.clone()
    };
    let metadata = std::fs::metadata(&source_path)
      .map_err(|error| format!("failed to inspect {}: {error}", locator.source_path.display()))?;
    // Agents can create a rollout before writing its first metadata record.
    // A later file revision will stage body indexing once data is available.
    if metadata.len() == 0 {
      return Ok(SessionBodyIndexing::CatalogOnly);
    }
    let modified = metadata
      .modified()
      .map_err(|error| format!("failed to inspect {}: {error}", locator.source_path.display()))?;
    let age = modified.elapsed().unwrap_or_default();
    if age <= std::time::Duration::from_secs(30) || self.activity.lock().map_err(|e| e.to_string())?.contains(locator) {
      return Ok(SessionBodyIndexing::Ready);
    }
    Ok(jsonl_body_indexing(metadata.len(), age))
  }

  fn load_activity(&self, locator: &SessionLocator, header: &SessionHeader) -> Result<Activity, String> {
    self
      .activity
      .lock()
      .map_err(|e| e.to_string())?
      .read_header(locator, header)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn native_repository_reads_active_jsonl_activity_without_the_cold_body_delay() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("active.jsonl");
    std::fs::write(&path, "active").unwrap();
    let locator = SessionLocator {
      version: 1,
      provider: ViewerProvider::Codex,
      session_id: "active".into(),
      source_path: path,
    };
    assert_eq!(
      NativeRepository::default().session_body_indexing(&locator).unwrap(),
      SessionBodyIndexing::Ready
    );
  }

  #[test]
  fn empty_jsonl_bodies_wait_for_initial_data_before_indexing() {
    for provider in [ViewerProvider::Codex, ViewerProvider::Pi] {
      let directory = tempfile::tempdir().unwrap();
      let path = directory.path().join("unwritten.jsonl");
      std::fs::write(&path, "").unwrap();
      let locator = SessionLocator {
        version: 1,
        provider,
        session_id: "unwritten".into(),
        source_path: path.clone(),
      };
      let repository = NativeRepository::default();
      assert_eq!(
        repository.session_body_indexing(&locator).unwrap(),
        SessionBodyIndexing::CatalogOnly
      );
      let header = match provider {
        ViewerProvider::Codex => serde_json::json!({"type":"session_meta","payload":{"id":"unwritten"}}),
        ViewerProvider::Pi => serde_json::json!({"type":"session","id":"unwritten"}),
        _ => unreachable!(),
      };
      std::fs::write(&path, format!("{header}\n")).unwrap();
      assert_eq!(
        repository.session_body_indexing(&locator).unwrap(),
        SessionBodyIndexing::Ready
      );
      let header = tokn_session_client::AgentClient::resolve_session(
        provider,
        Some(directory.path().into()),
        path.to_str().unwrap(),
      )
      .unwrap();
      let entry = tokn_session_source::SourceEntry::new(provider, header).unwrap();
      let loaded = tokn_session_source::reader::SessionReader::open(
        entry,
        tokn_session_source::reader::NativePayloads::Disabled,
        directory.path().into(),
        None,
        tokn_session_source::reader::ReadMode::Window,
        tokn_session_source::reader::PresentationSource::Provider,
      )
      .unwrap();
      assert_eq!(loaded.snapshot.entry.header.id, "unwritten");
    }
  }

  #[test]
  fn jsonl_body_quiet_period_scales_with_parse_cost() {
    assert_eq!(jsonl_body_quiet_period(0), std::time::Duration::from_secs(2));
    assert_eq!(jsonl_body_quiet_period(32 * 1024), std::time::Duration::from_secs(3));
    assert_eq!(
      jsonl_body_quiet_period(10 * 1024 * 1024),
      std::time::Duration::from_secs(5 * 60)
    );
  }

  #[test]
  fn oversized_jsonl_bodies_stay_on_demand() {
    assert_eq!(
      jsonl_body_indexing(JSONL_EAGER_BODY_MAX_BYTES, std::time::Duration::from_secs(5 * 60)),
      SessionBodyIndexing::Ready
    );
    assert_eq!(
      jsonl_body_indexing(JSONL_EAGER_BODY_MAX_BYTES + 1, std::time::Duration::from_secs(5 * 60)),
      SessionBodyIndexing::CatalogOnly
    );
  }
}

#[cfg(test)]
#[derive(Clone, Debug)]
pub(crate) struct Fixture {
  pub reference: tokn_session_core::SessionRef,
  pub events: Vec<tokn_session_core::AgentEvent>,
  pub history_status: tokn_session_core::SessionHistoryStatus,
}

#[cfg(test)]
impl Fixture {
  pub fn read(provider: ViewerProvider, root: Option<PathBuf>, selector: &str) -> Result<Self, String> {
    let report = tokn_session_service::local::LocalSession::resolve(provider, root, selector)?.report()?;
    let mut events = Vec::new();
    report.observations(|event| {
      events.push(event.clone());
      Ok(())
    })?;
    let message_count = events
      .iter()
      .filter(|e| matches!(e, tokn_session_core::AgentEvent::Message(_)))
      .count();
    Ok(Self {
      reference: report.header.into_reference(None, message_count),
      events,
      history_status: report.history_status,
    })
  }

  pub fn activity(self, id: &str) -> Result<Activity, String> {
    if self.reference.id != id {
      return Err("Session activity owner changed".into());
    }
    let mut activity = Activity::default();
    activity.presentation.title = self.reference.title.map(|v| v.chars().take(160).collect());
    activity.presentation.preview = self.reference.preview.map(|v| v.chars().take(240).collect());
    for event in &self.events {
      activity.observe(event);
    }
    Ok(activity)
  }
}

#[cfg(test)]
impl From<Fixture> for tokn_session_engine::SessionState {
  fn from(value: Fixture) -> Self {
    Self {
      reference: value.reference,
      events: value.events.into(),
      history_status: value.history_status,
    }
  }
}
