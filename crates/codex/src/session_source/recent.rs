use super::*;

/// The native update-time index can provide a useful first screen before we
/// even enumerate the rollout directories. Take the limit before filtering
/// archives: filtering first can cause a full scan and a temporary sort.
pub(super) fn paths(home: &Path) -> rusqlite::Result<Vec<(String, PathBuf)>> {
  let db = Connection::open_with_flags(
    resolve_sqlite_home(home).join(STATE_DB_FILENAME),
    OpenFlags::SQLITE_OPEN_READ_ONLY,
  )?;
  db.busy_timeout(std::time::Duration::ZERO)?;
  let columns = sqlite_columns(&db, "threads")?;
  let order = if columns.contains("updated_at_ms") {
    "updated_at_ms"
  } else {
    "updated_at"
  };
  let mut query = db.prepare(&format!(
    "SELECT id, rollout_path FROM threads ORDER BY {order} DESC LIMIT 64"
  ))?;
  let rows = query.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?;
  let root = home.join("sessions");
  let Ok(canonical_root) = root.canonicalize() else {
    return Ok(Vec::new());
  };
  let mut seen = HashSet::new();
  Ok(
    rows
      .flatten()
      .filter_map(|(id, raw)| {
        let path = PathBuf::from(raw);
        let relative = path.strip_prefix(&root).ok()?;
        // The DB is optional input, never authority to open an arbitrary path.
        if id.is_empty()
          || !crate::storage::is_rollout(&path)
          || !relative
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
        {
          return None;
        }
        let path = crate::storage::resolve_path(&path);
        if !path.is_file() || !path.canonicalize().ok()?.starts_with(&canonical_root) || !seen.insert(path.clone()) {
          return None;
        }
        Some((id, path))
      })
      .take(32)
      .collect(),
  )
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn recent_paths_are_ordered_bounded_and_confined_to_live_rollouts() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let root = home.join("sessions");
    std::fs::create_dir(&root).unwrap();
    let db = Connection::open(home.join(STATE_DB_FILENAME)).unwrap();
    db.execute_batch("CREATE TABLE threads(id TEXT, rollout_path TEXT, updated_at INTEGER)")
      .unwrap();
    let add = |i: i64, path: PathBuf| {
      db.execute(
        "INSERT INTO threads VALUES(?1, ?2, ?3)",
        rusqlite::params![i.to_string(), path.to_str(), i],
      )
      .unwrap();
    };
    for i in 0..40 {
      let path = root.join(format!("{i}.jsonl"));
      std::fs::write(&path, "").unwrap();
      add(i, path);
    }
    std::fs::write(home.join("outside.jsonl"), "").unwrap();
    add(40, root.join("../outside.jsonl"));
    add(41, home.join("outside.jsonl"));
    add(42, root.join("missing.jsonl"));
    #[cfg(unix)]
    {
      std::os::unix::fs::symlink(home.join("outside.jsonl"), root.join("escape.jsonl")).unwrap();
      add(43, root.join("escape.jsonl"));
    }
    let result = paths(home).unwrap();
    assert_eq!(result.len(), 32);
    assert_eq!(result[0].0, "39");
    assert_eq!(result[31].0, "8");
  }
}
