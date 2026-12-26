use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use tokn_session_codex::CodexSessionSource;
use tokn_session_core::{
  FileSessionCatalog, SessionHeader, SessionHeaderCatalog, SessionRef, SessionRelationCatalog, SessionTree,
};
use tokn_session_dsh::DshSessionSource;
use tokn_session_grok::GrokSessionSource;
use tokn_session_opencode::OpenCodeSessionSource;
use tokn_session_pi::PiSessionSource;
use tokn_session_qoder::QoderSessionSource;
use tokn_session_workbuddy::WorkBuddySessionSource;
use tokn_session_zcode::ZCodeSessionSource;

use crate::Source;

pub(crate) enum SessionSourceClient {
  Dsh(DshSessionSource),
  Codex(CodexSessionSource),
  OpenCode(OpenCodeSessionSource),
  Pi(PiSessionSource),
  Qoder(QoderSessionSource),
  Grok(GrokSessionSource),
  WorkBuddy(WorkBuddySessionSource),
  ZCode(ZCodeSessionSource),
}

impl SessionSourceClient {
  pub(crate) fn list_session_headers(&self) -> Result<Vec<SessionHeader>, String> {
    let mut headers = match self {
      Self::Dsh(source) => dsh_headers(source.list_session_relations()?),
      Self::Codex(source) => file_headers(source.list_session_relations()?),
      Self::OpenCode(source) => source.list_session_headers()?,
      Self::Pi(source) => file_headers(source.list_session_relations()?),
      Self::Qoder(source) => file_headers(source.list_session_relations()?),
      Self::Grok(source) => source.list_session_headers()?,
      Self::WorkBuddy(source) => source.list_session_headers()?,
      Self::ZCode(source) => source.list_session_headers()?,
    };
    sort_headers(&mut headers);
    Ok(headers)
  }

  /// Filename hints narrow default Codex discovery. An incomplete, renamed
  /// or ambiguous set must use the same header resolution as a full listing.
  pub(crate) fn native_match(&self, selector: &str) -> Result<Option<SessionHeader>, String> {
    let Self::Codex(source) = self else { return Ok(None) };
    if selector.is_empty() {
      return Ok(None);
    }
    let Some(owners) = source.unique_native_rollouts()? else {
      return Ok(None);
    };
    let mut matches = owners.iter().filter(|(owner, _)| owner.starts_with(selector));
    let Some((id, path)) = matches.next() else {
      return Ok(None);
    };
    if matches.next().is_some() {
      return Ok(None);
    }
    Ok(
      source
        .session_relation_at_path(path)
        .ok()
        .filter(|reference| &reference.id == id)
        .map(file_header),
    )
  }

  pub(crate) fn recent_session_headers(&self, limit: usize) -> Result<Vec<SessionHeader>, String> {
    if limit == 0 {
      return self.list_session_headers();
    }
    let candidates = match self {
      Self::Codex(source) => source
        .unique_native_rollouts()?
        .map(|owners| owners.into_iter().map(|(id, path)| (path, Some(id))).collect()),
      Self::Pi(_) | Self::Qoder(_) => Some(
        self
          .file_session_paths()?
          .into_iter()
          .map(|path| (path, None))
          .collect(),
      ),
      _ => None,
    };
    if let Some(paths) = candidates
      && let Some(mut headers) = recent_file_headers(paths, limit, |path| self.session_header_at_path(path))
    {
      self.apply_catalog_metadata(&mut headers);
      return Ok(headers);
    }
    let mut headers = self.list_session_headers()?;
    headers.truncate(limit);
    Ok(headers)
  }

  pub(crate) fn list_session_header_catalog(&self) -> Result<SessionHeaderCatalog, String> {
    let mut catalog = match self {
      Self::Dsh(source) => {
        let relations = source.list_session_relation_catalog()?;
        let headers = dsh_headers(relations.references);
        let complete = relations.complete && headers.iter().all(|header| header.updated_at_ms.is_some());
        SessionHeaderCatalog { headers, complete }
      }
      Self::Codex(source) => file_header_catalog(source.list_session_relation_catalog()?),
      Self::OpenCode(source) => source.list_session_header_catalog()?,
      Self::Pi(source) => file_header_catalog(source.list_session_relation_catalog()?),
      Self::Qoder(source) => file_header_catalog(source.list_session_relation_catalog()?),
      Self::Grok(source) => source.list_session_header_catalog()?,
      Self::WorkBuddy(source) => source.list_session_header_catalog()?,
      Self::ZCode(source) => source.list_session_header_catalog()?,
    };
    sort_headers(&mut catalog.headers);
    Ok(catalog)
  }

  pub(crate) fn session_catalog_roots(&self) -> Result<Vec<PathBuf>, String> {
    match self {
      Self::Codex(source) => source.session_roots(),
      Self::Pi(source) => source.session_roots(),
      Self::Qoder(source) => source.session_roots(),
      Self::Grok(source) => source.session_roots(),
      Self::Dsh(source) => Ok(vec![source.session_root()?]),
      Self::OpenCode(source) => Ok(vec![source.database_path()?]),
      Self::WorkBuddy(source) => Ok(vec![source.config_dir()?]),
      Self::ZCode(source) => Ok(vec![source.database_path()?]),
    }
  }

  pub(crate) fn file_session_roots(&self) -> Result<Vec<PathBuf>, String> {
    match self {
      Self::Codex(source) => source.session_roots(),
      Self::Pi(source) => source.session_roots(),
      Self::Qoder(source) => source.session_roots(),
      Self::Grok(source) => source.session_roots(),
      Self::Dsh(_) => Err(path_targeting_unsupported("dsh")),
      Self::OpenCode(_) => Err(path_targeting_unsupported("opencode")),
      Self::WorkBuddy(_) => Err(path_targeting_unsupported("workbuddy")),
      Self::ZCode(_) => Err(path_targeting_unsupported("zcode")),
    }
  }

  pub(crate) fn file_session_paths(&self) -> Result<Vec<PathBuf>, String> {
    match self {
      Self::Codex(source) => source.session_paths(),
      Self::Pi(source) => source.session_paths(),
      Self::Qoder(source) => source.session_paths(),
      Self::Grok(source) => source.session_paths(),
      Self::Dsh(_) => Err(path_targeting_unsupported("dsh")),
      Self::OpenCode(_) => Err(path_targeting_unsupported("opencode")),
      Self::WorkBuddy(_) => Err(path_targeting_unsupported("workbuddy")),
      Self::ZCode(_) => Err(path_targeting_unsupported("zcode")),
    }
  }

  pub(crate) fn file_session_catalog(&self) -> Result<FileSessionCatalog, String> {
    match self {
      Self::Codex(source) => source.session_path_catalog(),
      Self::Pi(source) => source.session_path_catalog(),
      Self::Qoder(source) => source.session_path_catalog(),
      Self::Grok(source) => source.session_path_catalog(),
      Self::Dsh(_) => Err(path_targeting_unsupported("dsh")),
      Self::OpenCode(_) => Err(path_targeting_unsupported("opencode")),
      Self::WorkBuddy(_) => Err(path_targeting_unsupported("workbuddy")),
      Self::ZCode(_) => Err(path_targeting_unsupported("zcode")),
    }
  }

  pub(crate) fn apply_catalog_metadata(&self, headers: &mut [SessionHeader]) {
    if let Self::Codex(source) = self {
      source.apply_catalog_metadata(headers);
    }
  }

  pub(crate) fn session_header_at_path(&self, path: &Path) -> Result<SessionHeader, String> {
    let reference = match self {
      // A watcher can receive one notification per appended rollout record.
      // Keep its Codex read confined to the JSONL header; the complete catalog
      // pass owns private Desktop state and legacy-index presentation metadata.
      Self::Codex(source) => source.session_relation_at_path_for_incremental_catalog(path),
      Self::Pi(source) => source.session_relation_at_path(path),
      Self::Qoder(source) => source.session_relation_at_path(path),
      Self::Grok(source) => source.session_relation_at_path(path),
      Self::Dsh(_) => Err(path_targeting_unsupported("dsh")),
      Self::OpenCode(_) => Err(path_targeting_unsupported("opencode")),
      Self::WorkBuddy(_) => Err(path_targeting_unsupported("workbuddy")),
      Self::ZCode(_) => Err(path_targeting_unsupported("zcode")),
    }?;
    Ok(file_header(reference))
  }

  pub(crate) fn hydrate_session_header(&self, header: SessionHeader) -> Result<SessionHeader, String> {
    match self {
      Self::Dsh(source) => source.hydrate_session_header(header),
      Self::Codex(source) => source.hydrate_session_header(header),
      Self::OpenCode(source) => source.hydrate_session_header(header),
      Self::Pi(source) => source.hydrate_session_header(header),
      Self::Qoder(source) => source.hydrate_session_header(header),
      Self::Grok(source) => source.hydrate_session_header(header),
      Self::WorkBuddy(source) => source.hydrate_session_header(header),
      Self::ZCode(source) => source.hydrate_session_header(header),
    }
  }

  pub(crate) fn selected_path(&self, path: &Path) -> Result<SessionHeader, String> {
    match self {
      Self::Dsh(source) => source.session_relation_at_path(path).map(file_header),
      Self::Codex(source) => source.session_relation_at_path(path).map(file_header),
      Self::WorkBuddy(source) => source.session_header_at_path(path),
      Self::OpenCode(_) | Self::ZCode(_) => {
        Err("SQLite sessions require an id and --session-dir for the database".into())
      }
      _ => self.session_header_at_path(path),
    }
  }
}

/// Prefer an exact identifier even when it is also a prefix. Duplicate
/// source paths must be disambiguated by the user, never chosen at random.
pub(crate) fn select_header(
  source: Source,
  headers: &[SessionHeader],
  selector: &str,
) -> Result<SessionHeader, String> {
  tokn_session_core::select_session(source, headers, selector, |h| &h.id).cloned()
}

pub(crate) fn session_tree(root: SessionHeader, mut headers: Vec<SessionHeader>) -> SessionTree {
  headers.sort_by(|a, b| b.timestamp.cmp(&a.timestamp).then_with(|| b.path.cmp(&a.path)));
  let mut canonical_ids = HashSet::new();
  headers.retain(|header| canonical_ids.insert(header.id.clone()));
  headers.reverse();
  let mut children_by_parent = HashMap::<String, Vec<SessionHeader>>::new();
  for header in headers {
    if let Some(parent) = header.parent_session_id.clone() {
      children_by_parent.entry(parent).or_default().push(header);
    }
  }
  fn descendants(
    header: SessionHeader,
    by_parent: &mut HashMap<String, Vec<SessionHeader>>,
    visited: &mut HashSet<String>,
  ) -> SessionTree {
    let mut children = Vec::new();
    for child in by_parent.remove(&header.id).unwrap_or_default() {
      if visited.insert(child.id.clone()) {
        children.push(descendants(child, by_parent, visited));
      }
    }
    SessionTree { header, children }
  }
  let mut visited = HashSet::from([root.id.clone()]);
  descendants(root, &mut children_by_parent, &mut visited)
}

fn file_headers(references: Vec<SessionRef>) -> Vec<SessionHeader> {
  references.into_iter().map(file_header).collect()
}

fn dsh_headers(references: Vec<SessionRef>) -> Vec<SessionHeader> {
  let mut modified = HashMap::<PathBuf, (bool, Option<i64>)>::new();
  references
    .into_iter()
    .map(|reference| {
      let (shared_database, modified_at) = *modified.entry(reference.path.clone()).or_insert_with(|| {
        let paths = tokn_session_dsh::storage_dependency_paths(&reference.path).unwrap_or_default();
        let modified = paths
          .iter()
          .filter_map(|path| std::fs::metadata(path).ok()?.modified().ok().and_then(system_time_ms))
          .max();
        (paths.len() > 1, modified)
      });
      // Shared storage activity is an invalidation signal, not evidence that
      // every trace changed. Header-only SQLite reads know creation time only.
      let updated = if shared_database {
        reference
          .timestamp
          .as_deref()
          .and_then(|timestamp| timestamp.parse::<i64>().ok())
      } else {
        modified_at
      };
      let mut header = file_header(reference);
      header.updated_at_ms = updated;
      header.updated_at = updated.map(|value| value.to_string());
      header
    })
    .collect()
}

fn file_header_catalog(relations: SessionRelationCatalog) -> SessionHeaderCatalog {
  let headers = file_headers(relations.references);
  let complete = relations.complete && headers.iter().all(|header| header.updated_at_ms.is_some());
  SessionHeaderCatalog { headers, complete }
}

fn sort_headers(headers: &mut [SessionHeader]) {
  headers.sort_by(|left, right| {
    right
      .updated_at_ms
      .cmp(&left.updated_at_ms)
      .then_with(|| right.updated_at.cmp(&left.updated_at))
      .then_with(|| right.timestamp.cmp(&left.timestamp))
      .then_with(|| right.path.cmp(&left.path))
  });
}

fn path_targeting_unsupported(source: &str) -> String {
  format!("{source} does not support path-targeted session cataloging")
}

// File providers sort by modification time first, then the timestamp
// inside the header and the path. Read the entire boundary millisecond
// before applying the limit. Failed reads do not consume a result slot.
fn recent_file_headers(
  paths: Vec<(PathBuf, Option<String>)>,
  limit: usize,
  read: impl Fn(&Path) -> Result<SessionHeader, String>,
) -> Option<Vec<SessionHeader>> {
  let mut candidates: Vec<_> = paths
    .into_iter()
    .map(|(path, owner)| (modified_ms(&path), path, owner))
    .collect();
  candidates.sort_unstable_by_key(|(time, ..)| std::cmp::Reverse(*time));
  let mut headers = Vec::new();
  for group in candidates.chunk_by(|a, b| a.0 == b.0) {
    for (time, path, owner) in group {
      let Ok(header) = read(path) else { continue };
      if owner.as_ref().is_some_and(|id| id != &header.id) || header.updated_at_ms != *time {
        return None;
      }
      headers.push(header);
    }
    if headers.len() >= limit {
      break;
    }
  }
  sort_headers(&mut headers);
  headers.truncate(limit);
  Some(headers)
}

fn modified_ms(path: &Path) -> Option<i64> {
  std::fs::metadata(path)
    .ok()
    .and_then(|metadata| metadata.modified().ok())
    .and_then(system_time_ms)
}

fn file_header(reference: SessionRef) -> SessionHeader {
  let updated_at_ms = modified_ms(&reference.path);
  SessionHeader {
    updated_at_ms,
    updated_at: updated_at_ms.map(|value| value.to_string()),
    ..reference.into()
  }
}

fn system_time_ms(value: SystemTime) -> Option<i64> {
  match value.duration_since(UNIX_EPOCH) {
    Ok(duration) => i64::try_from(duration.as_millis()).ok(),
    Err(error) => i64::try_from(error.duration().as_millis()).ok().map(|value| -value),
  }
}

pub(crate) fn session_source(source: Source, session_dir: Option<PathBuf>) -> Result<SessionSourceClient, String> {
  match source {
    Source::Dsh => Ok(SessionSourceClient::Dsh(DshSessionSource::new(session_dir))),
    Source::Pi => Ok(SessionSourceClient::Pi(PiSessionSource::new(session_dir))),
    Source::Qoder => Ok(SessionSourceClient::Qoder(QoderSessionSource::new(session_dir))),
    Source::Grok => Ok(SessionSourceClient::Grok(GrokSessionSource::new(session_dir))),
    Source::Codex => Ok(SessionSourceClient::Codex(CodexSessionSource::new(session_dir))),
    Source::OpenCode => Ok(SessionSourceClient::OpenCode(OpenCodeSessionSource::new(session_dir))),
    Source::WorkBuddy => Ok(SessionSourceClient::WorkBuddy(WorkBuddySessionSource::new(session_dir))),
    Source::ZCode => Ok(SessionSourceClient::ZCode(ZCodeSessionSource::new(session_dir))),
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::fs::File;
  use std::time::Duration;

  #[test]
  fn limited_listing_reads_the_boundary_group_and_skips_older_headers() {
    let root = tempfile::tempdir().unwrap();
    let paths = [("old", 1), ("recent", 2), ("tie", 2), ("bad", 3)].map(|(id, second)| {
      let path = root.path().join(format!("{id}.jsonl"));
      let timestamp = if id == "recent" { "2026-02-01" } else { "2026-01-01" };
      let header = serde_json::json!({"type":"session_meta","payload":{"id":id,"timestamp":timestamp}});
      std::fs::write(
        &path,
        if id == "bad" {
          "invalid".into()
        } else {
          header.to_string()
        },
      )
      .unwrap();
      File::open(&path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(second))
        .unwrap();
      (path, Some(id.to_owned()))
    });
    let client = session_source(Source::Codex, Some(root.path().into())).unwrap();
    let full = client.list_session_headers().unwrap();
    assert_eq!(full.len(), 3);
    let calls = std::cell::Cell::new(0);
    let result = recent_file_headers(paths.to_vec(), 1, |path| {
      assert_ne!(path, paths[0].0);
      calls.set(calls.get() + 1);
      client.session_header_at_path(path)
    })
    .unwrap();
    assert_eq!(calls.get(), 3);
    assert_eq!(result, full[..1]);
    assert_eq!(result[0].id, "recent");
    let wrong_owner = vec![(paths[0].0.clone(), Some("renamed".to_string()))];
    assert_eq!(
      recent_file_headers(wrong_owner, 1, |path| client.session_header_at_path(path)),
      None
    );
    assert_eq!(client.recent_session_headers(0).unwrap(), full);
    assert_eq!(client.recent_session_headers(2).unwrap(), full[..2]);
  }
}
