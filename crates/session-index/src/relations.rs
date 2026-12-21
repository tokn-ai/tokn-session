//! Read the connected rows needed to project attention for a few changed
//! sessions. The caller resolves duplicate identities, cycles and visibility.
use super::*;

const MAX_SEEDS: usize = 512;

fn related_query(count: usize) -> String {
  let seeds = std::iter::repeat_n("(?)", count).collect::<Vec<_>>().join(",");
  // UNION deduplicates by provider-local identity, bounding even cyclic
  // histories. Traverse both directions because a sibling may still be
  // running when the selected child finishes. Match all copies at the end
  // so a caller can distinguish a removed source from an unrelated update.
  // Keep the work queue on the outside of each indexed lookup.
  format!(
    "WITH RECURSIVE related(id) AS (
       VALUES {seeds}
       UNION
       SELECT child.parent_session_id FROM related
       CROSS JOIN sessions AS child INDEXED BY sessions_by_identity
       CROSS JOIN sources AS parent_source ON parent_source.id = child.source_id
       WHERE child.session_id = related.id AND child.present = 1
         AND child.parent_session_id IS NOT NULL AND parent_source.provider = ?{provider}
       UNION
       SELECT child.session_id FROM related
       CROSS JOIN sessions AS child INDEXED BY sessions_by_parent_identity
       CROSS JOIN sources AS child_source ON child_source.id = child.source_id
       WHERE child.parent_session_id = related.id AND child.present = 1
         AND child_source.provider = ?{provider}
     )
     SELECT {SESSION_COLUMNS} FROM related
     CROSS JOIN sessions AS session INDEXED BY sessions_by_identity
     CROSS JOIN sources AS source ON source.id = session.source_id
     WHERE session.session_id = related.id AND source.provider = ?{provider}
     {SESSION_ORDER}",
    provider = count + 1,
  )
}

fn baseline_query() -> String {
  format!(
    "SELECT {SESSION_COLUMNS}
     FROM sessions AS session INDEXED BY sessions_by_identity
     CROSS JOIN sources AS source ON source.id = session.source_id
     WHERE session.session_id = ?1 AND source.provider = ?2
       AND (source.source_key = ?3 OR (
         session.present = 0 AND NOT EXISTS (
           SELECT 1 FROM sessions AS sibling
           WHERE sibling.source_id = session.source_id AND sibling.present = 1
         )
       ))"
  )
}

impl SessionIndex {
  /// Read the named identities in a single snapshot, without expanding a
  /// child into all of its siblings. Include duplicate and retired sources
  /// so the caller can match the exact provider, path and identity.
  pub fn sessions_for_ids(&self, provider: &str, ids: &[&str]) -> Result<Vec<IndexedSession>> {
    if ids.is_empty() {
      return Ok(Vec::new());
    }
    if ids.len() > MAX_SEEDS {
      let selected = ids.iter().copied().collect::<HashSet<_>>();
      let mut rows = self.list_all_sessions_for_provider(provider)?;
      rows.retain(|row| selected.contains(row.key.session_id.as_str()));
      return Ok(rows);
    }
    let params = std::iter::repeat_n("?", ids.len()).collect::<Vec<_>>().join(",");
    let connection = self.connection()?;
    let mut statement = connection.prepare_cached(&format!(
      "SELECT {SESSION_COLUMNS} FROM sessions AS session INDEXED BY sessions_by_identity
       CROSS JOIN sources AS source ON source.id = session.source_id
       WHERE session.session_id IN ({params}) AND source.provider = ?
       {SESSION_ORDER}"
    ))?;
    let parameters = params_from_iter(ids.iter().copied().chain([provider]));
    collect_rows(statement.query_map(parameters, indexed_session_from_row)?)
  }

  /// The current row plus possible former locations of the same session.
  /// A source that still owns any live sessions cannot be a retired file.
  /// Return every candidate so callers can reject ambiguous moves.
  pub fn baseline_candidates(&self, key: &SessionKey) -> Result<Vec<IndexedSession>> {
    let connection = self.connection()?;
    let mut statement = connection.prepare_cached(&baseline_query())?;
    collect_rows(statement.query_map(
      params![key.session_id, key.provider, key.source_key],
      indexed_session_from_row,
    )?)
  }

  /// All present relatives of the selected IDs plus their source tombstones.
  /// Large membership reconciliations use the existing ordered provider scan.
  pub fn related_sessions(&self, provider: &str, ids: &[&str]) -> Result<Vec<IndexedSession>> {
    if ids.is_empty() {
      return Ok(Vec::new());
    }
    if ids.len() > MAX_SEEDS {
      return self.list_all_sessions_for_provider(provider);
    }
    let connection = self.connection()?;
    let mut statement = connection.prepare_cached(&related_query(ids.len()))?;
    let parameters = params_from_iter(ids.iter().copied().chain([provider]));
    collect_rows(statement.query_map(parameters, indexed_session_from_row)?)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn replace(index: &SessionIndex, provider: &str, source: &str, version: i64, pairs: &[(&str, Option<&str>)]) {
    let rows = pairs
      .iter()
      .map(|(id, parent)| {
        let mut row = SessionMetadata::new(SessionKey::new(provider, source, *id), format!("{source}/{id}"));
        row.parent_session_id = parent.map(str::to_owned);
        row
      })
      .collect();
    index
      .replace_source(SourceReplacement::new(
        SourceState::new(SourceKey::new(provider, source), version.to_string(), version),
        rows,
      ))
      .unwrap();
  }

  #[test]
  fn sibling_activity_duplicate_sources_cycles_and_tombstones_remain_visible() {
    let index = SessionIndex::open_in_memory().unwrap();
    replace(
      &index,
      "pi",
      "first",
      1,
      &[
        ("root", Some("child")),
        ("child", Some("root")),
        ("sibling", Some("root")),
        ("ignored", None),
        ("removed", Some("ignored")),
      ],
    );
    replace(
      &index,
      "pi",
      "first",
      2,
      &[
        ("root", Some("child")),
        ("child", Some("root")),
        ("sibling", Some("root")),
        ("ignored", None),
      ],
    );
    replace(&index, "pi", "second", 1, &[("child", Some("other")), ("other", None)]);
    replace(
      &index,
      "codex",
      "third",
      1,
      &[("child", Some("ignored")), ("foreign", Some("root"))],
    );
    let selected = index
      .related_sessions("pi", &["child", "child", "missing", "removed"])
      .unwrap();
    let expected: Vec<_> = index
      .list_all_sessions_for_provider("pi")
      .unwrap()
      .into_iter()
      .filter(|r| r.key.session_id != "ignored")
      .collect();
    assert_eq!(selected, expected);
    assert_eq!(selected.len(), 6);
    assert!(selected.iter().any(|s| s.key.session_id == "removed" && !s.present));
    assert!(index.related_sessions("pi", &["unknown"]).unwrap().is_empty());
    let direct = index
      .sessions_for_ids("pi", &["child", "child", "missing", "removed"])
      .unwrap();
    assert_eq!(direct.len(), 3);
    assert_eq!(
      direct,
      selected
        .into_iter()
        .filter(|s| matches!(s.key.session_id.as_str(), "child" | "removed"))
        .collect::<Vec<_>>()
    );
    assert!(index.sessions_for_ids("pi", &[]).unwrap().is_empty());
  }

  #[test]
  fn baseline_identity_excludes_live_sources_and_keeps_ambiguous_moves() {
    let index = SessionIndex::open_in_memory().unwrap();
    for source in ["here", "old-a", "old-b", "also-live", "shared"] {
      replace(&index, "pi", source, 1, &[("same", None)]);
    }
    for source in ["old-a", "old-b"] {
      replace(&index, "pi", source, 2, &[]);
    }
    replace(&index, "pi", "shared", 2, &[("other", None)]);
    replace(&index, "codex", "another", 1, &[("same", None)]);
    replace(&index, "codex", "another", 2, &[]);
    let mut candidates = index
      .baseline_candidates(&SessionKey::new("pi", "here", "same"))
      .unwrap();
    candidates.sort_by(|a, b| a.key.source_key.cmp(&b.key.source_key));
    let rows: Vec<_> = candidates
      .iter()
      .map(|row| (row.key.source_key.as_str(), row.present))
      .collect();
    assert_eq!(rows, [("here", true), ("old-a", false), ("old-b", false)]);
  }

  #[test]
  fn pending_and_identity_lookups_skip_unrelated_sessions() {
    let index = SessionIndex::open_in_memory().unwrap();
    let connection = index.connection().unwrap();
    for (query, params, index_name) in [
      (baseline_query(), vec!["same", "pi", "here"], "sessions_by_identity"),
      (pending_sessions_query(), vec![], "sessions_pending_body"),
      (pending_batch_query(), vec!["8", "0"], "sessions_pending_body"),
    ] {
      let mut statement = connection.prepare(&format!("EXPLAIN QUERY PLAN {query}")).unwrap();
      let plan: Vec<String> = statement
        .query_map(params_from_iter(params), |r| r.get(3))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
      assert!(plan.iter().any(|step| step.contains(index_name)), "{plan:?}");
      if query == pending_batch_query() {
        assert!(!plan.iter().any(|step| step.contains("TEMP B-TREE")), "{plan:?}");
      }
      assert!(
        !plan
          .iter()
          .any(|step| step.starts_with("SCAN ") && !step.contains("sessions_pending_body")),
        "{plan:?}"
      );
    }
  }

  #[test]
  fn small_updates_only_scan_the_recursive_work_queue() {
    let index = SessionIndex::open_in_memory().unwrap();
    let connection = index.connection().unwrap();
    let mut statement = connection
      .prepare(&format!("EXPLAIN QUERY PLAN {}", related_query(1)))
      .unwrap();
    let plan: Vec<String> = statement
      .query_map(["child", "pi"], |r| r.get(3))
      .unwrap()
      .collect::<rusqlite::Result<_>>()
      .unwrap();
    for table in ["session", "child", "source", "child_source", "parent_source"] {
      assert!(
        !plan.iter().any(|step| step.starts_with(&format!("SCAN {table}"))),
        "{plan:?}"
      );
    }
    assert!(plan.iter().any(|step| step.contains("sessions_by_parent_identity")));
    assert!(plan.iter().any(|step| step.contains("sessions_by_identity")));
  }
}
