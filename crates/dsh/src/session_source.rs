use std::path::{Path, PathBuf};

use tokn_dsh_protocol::rollout::{
  ContentBlock, DshSessionItem, DshSessionLine, SessionEvent, SessionHeader as DshSessionHeader,
};
use tokn_session_core::{
  FileSessionCatalog, NormalizedRecord, SessionHeader, SessionHistoryStatus, SessionRecords, SessionRef,
  SessionRelationCatalog, TranscriptCheckpoint, TranscriptDecoder,
};

use crate::{normalize, storage};

pub struct DshSessionSource {
  session_dir: Option<PathBuf>,
}

impl DshSessionSource {
  pub fn new(session_dir: Option<PathBuf>) -> Self {
    Self { session_dir }
  }

  /// Verify one exact native file without discovery or conversation-body reads.
  pub fn session_header_exact(&self, path: &Path, session_id: &str) -> Result<SessionHeader, String> {
    crate::read_session_header_exact(path, session_id)
  }

  pub fn session_relation_at_path(&self, path: &Path) -> Result<SessionRef, String> {
    read_relation(path)
  }

  pub fn list_sessions(&self) -> Result<Vec<SessionRef>, String> {
    let mut references = Vec::new();
    for relation in self.list_session_relations()? {
      let path = relation.path;
      // Unlike silently dropping unreadable sessions, an actionable path error
      // makes unsupported versions and damaged compressed files discoverable.
      let mut count = 0;
      let mut summary = DshSessionSummary::default();
      let header = visit_session_records(&path, Some(&relation.id), |line, is_direct| {
        summary.observe(&line, is_direct);
        if is_direct && is_message(&line) {
          count += 1;
        }
      })?;
      let mut reference = reference(&path, &header);
      reference.message_count = count;
      reference.title = summary.title;
      reference.preview = summary.preview;
      references.push(reference);
    }
    sort_refs(&mut references);
    Ok(references)
  }

  pub fn list_session_relations(&self) -> Result<Vec<SessionRef>, String> {
    let mut references = Vec::new();
    for path in self.paths()? {
      references.extend(read_relations(&path)?);
    }
    deduplicate(&mut references);
    sort_refs(&mut references);
    Ok(references)
  }

  pub fn list_session_relation_catalog(&self) -> Result<SessionRelationCatalog, String> {
    let mut paths = FileSessionCatalog {
      paths: Vec::new(),
      complete: true,
    };
    collect_catalog(&self.session_root()?, &mut paths);
    match select_generations(std::mem::take(&mut paths.paths)) {
      Ok(selected) => paths.paths = selected,
      Err(_) => paths.complete = false,
    }
    let mut catalog = SessionRelationCatalog {
      references: Vec::new(),
      complete: paths.complete,
    };
    for path in paths.paths {
      match read_relations(&path) {
        Ok(references) => catalog.references.extend(references),
        Err(_) => catalog.complete = false,
      }
    }
    deduplicate(&mut catalog.references);
    sort_refs(&mut catalog.references);
    Ok(catalog)
  }

  /// Populate presentation metadata stored after DSH's first session row.
  ///
  /// Relation discovery deliberately remains a header-only operation. Callers
  /// can hydrate only the rows they intend to display, and this streaming scan
  /// works for both JSONL and concatenated Zstandard logs.
  pub fn hydrate_session_header(&self, mut header: SessionHeader) -> Result<SessionHeader, String> {
    let mut summary = DshSessionSummary::default();
    visit_session_records(&header.path, Some(&header.id), |line, is_direct| {
      summary.observe(&line, is_direct)
    })?;
    header.title = summary.title;
    header.preview = summary.preview;
    Ok(header)
  }

  /// Bounded complete-line snapshot, including concatenated Zstandard frames.
  /// Native batches retain physical packed rows, while normalization operates
  /// on their logical members and can revise earlier unfinished stream output.
  pub fn load_session_records_path(
    &self,
    path: &Path,
    include_native: bool,
    max_bytes: usize,
  ) -> Result<SessionRecords, String> {
    self.records(path, None, include_native, max_bytes)
  }

  pub fn load_session_records_path_with_id(
    &self,
    path: &Path,
    session_id: &str,
    include_native: bool,
    max_bytes: usize,
  ) -> Result<SessionRecords, String> {
    self.records(path, Some(session_id), include_native, max_bytes)
  }

  fn records(
    &self,
    path: &Path,
    session_id: Option<&str>,
    include_native: bool,
    max_bytes: usize,
  ) -> Result<SessionRecords, String> {
    let snapshot = storage::snapshot(path, session_id, max_bytes)?;
    DshDecoder::new(path, include_native).normalize(snapshot, 0, 0)
  }

  pub fn session_root(&self) -> Result<PathBuf, String> {
    session_root(
      self.session_dir.clone(),
      std::env::var_os("DSH_HOME"),
      std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")),
    )
  }

  fn paths(&self) -> Result<Vec<PathBuf>, String> {
    let mut paths = Vec::new();
    collect(&self.session_root()?, &mut paths)?;
    let mut selected = select_generations(paths)?;
    selected.sort();
    Ok(selected)
  }
}

fn session_root(
  explicit: Option<PathBuf>,
  dsh_home: Option<std::ffi::OsString>,
  home: Option<std::ffi::OsString>,
) -> Result<PathBuf, String> {
  if let Some(root) = explicit {
    return Ok(root);
  }
  if let Some(home) = dsh_home.filter(|value| !value.is_empty()) {
    return Ok(PathBuf::from(home).join("sessions"));
  }
  home
    .map(|home| PathBuf::from(home).join(".dsh/sessions"))
    .ok_or_else(|| "set DSH_HOME, HOME, USERPROFILE, or --session-dir to locate dsh sessions".into())
}

fn collect(root: &Path, paths: &mut Vec<PathBuf>) -> Result<(), String> {
  if root.is_file() {
    paths.push(root.to_owned());
    return Ok(());
  }
  let entries = match std::fs::read_dir(root) {
    Ok(entries) => entries,
    Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
    Err(err) => return Err(format!("failed to scan {}: {err}", root.display())),
  };
  for entry in entries {
    let entry = entry.map_err(|err| format!("failed to scan {}: {err}", root.display()))?;
    let kind = entry.file_type().map_err(|err| err.to_string())?;
    if kind.is_dir() {
      collect(&entry.path(), paths)?;
    } else if kind.is_file() && is_source(&entry.path()) {
      paths.push(entry.path());
    }
  }
  Ok(())
}

fn collect_catalog(root: &Path, catalog: &mut FileSessionCatalog) {
  if root.is_file() {
    catalog.paths.push(root.to_owned());
    return;
  }
  let Ok(entries) = std::fs::read_dir(root) else {
    catalog.complete = false;
    return;
  };
  for entry in entries {
    let Ok(entry) = entry else {
      catalog.complete = false;
      continue;
    };
    let Ok(kind) = entry.file_type() else {
      catalog.complete = false;
      continue;
    };
    if kind.is_dir() {
      collect_catalog(&entry.path(), catalog);
    } else if kind.is_file() && is_source(&entry.path()) {
      catalog.paths.push(entry.path());
    }
  }
}

fn read_relation(path: &Path) -> Result<SessionRef, String> {
  if crate::sqlite::is_marker(path) {
    let value = crate::sqlite::header(path, None)?;
    return Ok(reference(
      path,
      &header(serde_json::from_value(value).map_err(|error| error.to_string())?, path)?,
    ));
  }
  Ok(reference(path, &crate::identity::read_file_header(path)?))
}

pub(crate) fn header(line: DshSessionLine, path: &Path) -> Result<DshSessionHeader, String> {
  let DshSessionItem::Session(header) = line.into_item() else {
    return Err(format!("invalid dsh session header in {}", path.display()));
  };
  if header.version > 4 {
    return Err(format!(
      "unsupported dsh session version {} in {} (supported 0 through 4)",
      header.version,
      path.display()
    ));
  }
  if header.version >= 2 && header.is_seeded.is_none() {
    return Err("DSH version 2 through 4 header requires isSeeded".into());
  }
  if jsonl_generation(path).is_some_and(|(version, _)| version != header.version) {
    return Err("DSH session filename generation does not match its header".into());
  }
  if header.id.is_empty()
    || header.id.len() > 512
    || header.id.trim() != header.id
    || header.id.chars().any(char::is_control)
    || header.created_at > 9_007_199_254_740_991
    || header.delegation_depth > 9_007_199_254_740_991
    || header.cwd.as_deref().is_some_and(|cwd| !native_absolute_path(cwd))
  {
    return Err("Invalid DSH session identity or metadata".into());
  }
  Ok(header)
}

fn visit_session_records(
  path: &Path,
  session_id: Option<&str>,
  mut visit: impl FnMut(DshSessionLine, bool),
) -> Result<DshSessionHeader, String> {
  let snapshot = storage::snapshot(path, session_id, 128 * 1024 * 1024)?;
  let header = snapshot.header;
  let seed_length = if header.origin.as_deref() == Some("subagent") {
    header.seed_length.unwrap_or(0)
  } else {
    0
  };
  for row in snapshot.rows {
    // Session summaries use titles and complete messages only.
    if normalize::packed_step(&row).is_some() {
      continue;
    }
    for line in storage::expand(row)? {
      // seedLength is immutable fork ancestry, unlike end-seed, which also
      // appears on every resume and must not hide the session's own past turns.
      let is_direct = !line
        .native()
        .get("seq")
        .and_then(serde_json::Value::as_u64)
        .is_some_and(|seq| seq < seed_length);
      visit(line, is_direct);
    }
  }
  Ok(header)
}

fn is_source(path: &Path) -> bool {
  jsonl_generation(path).is_some()
    || path.file_name().is_some_and(|name| name == "sessions.sqlite")
      && path
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == ".segments")
}

fn jsonl_generation(path: &Path) -> Option<(u64, bool)> {
  let name = path.file_name()?.to_str()?;
  let (raw, compressed) = name
    .strip_suffix(".zstd")
    .or_else(|| name.strip_suffix(".zst"))
    .map_or((name, false), |raw| (raw, true));
  if raw == "session.jsonl" {
    return Some((0, compressed));
  }
  let digits = raw.strip_prefix("session.v")?.strip_suffix(".jsonl")?;
  if digits.starts_with('0') || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
    return None;
  }
  let version = digits.parse::<u64>().ok()?;
  (version > 0 && version <= 9_007_199_254_740_991).then_some((version, compressed))
}

fn select_generations(paths: Vec<PathBuf>) -> Result<Vec<PathBuf>, String> {
  let mut directories: std::collections::BTreeMap<PathBuf, Vec<(u64, bool, PathBuf)>> =
    std::collections::BTreeMap::new();
  let mut selected = Vec::new();
  for path in paths {
    if let Some((version, compressed)) = jsonl_generation(&path) {
      directories
        .entry(path.parent().unwrap_or(Path::new("")).to_owned())
        .or_default()
        .push((version, compressed, path));
    } else {
      selected.push(path);
    }
  }
  for (_, mut generations) in directories {
    let compressed = generations[0].1;
    if generations.iter().any(|(_, encoding, _)| *encoding != compressed) {
      return Err("DSH session directory contains conflicting JSONL encodings".into());
    }
    generations.sort_by_key(|(version, _, _)| std::cmp::Reverse(*version));
    if generations.len() > 1 && generations[0].0 == generations[1].0 {
      return Err("DSH session directory contains ambiguous duplicate generations".into());
    }
    selected.push(generations.remove(0).2);
  }
  Ok(selected)
}

fn read_relations(path: &Path) -> Result<Vec<SessionRef>, String> {
  if crate::sqlite::is_database(path) {
    crate::sqlite::headers(path)?
      .into_iter()
      .map(|native| {
        let header = header(serde_json::from_value(native).map_err(|error| error.to_string())?, path)?;
        Ok(reference(path, &header))
      })
      .collect()
  } else {
    Ok(vec![read_relation(path)?])
  }
}

fn deduplicate(references: &mut Vec<SessionRef>) {
  let routed: std::collections::HashSet<_> = references
    .iter()
    .filter(|reference| crate::sqlite::is_database(&reference.path))
    .map(|reference| reference.id.clone())
    .collect();
  references.retain(|reference| crate::sqlite::is_database(&reference.path) || !routed.contains(&reference.id));
}

pub(crate) fn reference(path: &Path, header: &DshSessionHeader) -> SessionRef {
  SessionRef {
    model_baseline: None,
    id: header.id.clone(),
    parent_session_id: if header.origin.as_deref() == Some("subagent") {
      header.parent_session.clone()
    } else {
      None
    },
    agent_path: None,
    agent_nickname: None,
    agent_role: (header.origin.as_deref() == Some("subagent")).then(|| "subagent".into()),
    title: None,
    preview: None,
    path: path.to_path_buf(),
    cwd: header.cwd.clone(),
    timestamp: Some(header.created_at.to_string()),
    message_count: 0,
  }
}

pub struct DshDecoder {
  path: PathBuf,
  include_native: bool,
  checkpoint: TranscriptCheckpoint,
  sequence: storage::Sequence,
  header: Option<DshSessionHeader>,
  turn: Option<u64>,
  prefix: DshSessionSummary,
}

impl DshDecoder {
  pub fn new(path: &Path, include_native: bool) -> Self {
    Self {
      path: path.to_owned(),
      include_native,
      checkpoint: TranscriptCheckpoint::default(),
      sequence: storage::Sequence::default(),
      header: None,
      turn: None,
      prefix: DshSessionSummary::default(),
    }
  }

  /// Packed streams and assembled messages are correlated by (turn, step).
  /// Keep the entire unfinished turn eligible for replacement.
  fn normalize(&mut self, snapshot: storage::Snapshot, first: usize, seal: usize) -> Result<SessionRecords, String> {
    let header = snapshot.header;
    let native_header = self.include_native.then_some(snapshot.native_header);
    let seed_length = if header.origin.as_deref() == Some("subagent") {
      header.seed_length.unwrap_or(0)
    } else {
      0
    };
    let assembled = normalize::assembled_steps(&snapshot.rows, seed_length);
    let mut lines = Vec::new();
    let mut physical = Vec::new();
    let mut summary = self.prefix.clone();
    for (index, line) in snapshot.rows.into_iter().enumerate() {
      if index == seal {
        self.prefix = summary.clone();
      }
      let index = index + first.saturating_sub(1);
      let native = self.include_native.then(|| line.native().clone());
      if normalize::packed_step(&line).is_some_and(|step| assembled.contains(&step)) {
        // Keep the original record coordinate and optional native payload.
        physical.push((index, native, 0));
        continue;
      }
      let start = lines.len();
      for line in storage::expand(line)? {
        let direct = !line
          .native()
          .get("seq")
          .and_then(serde_json::Value::as_u64)
          .is_some_and(|seq| seq < seed_length);
        summary.observe(&line, direct);
        if direct {
          lines.push(line);
        }
      }
      physical.push((index, native, lines.len() - start));
    }
    let mut reference = reference(&self.path, &header);
    reference.message_count = summary.message_count;
    reference.title = summary.title;
    reference.preview = summary.preview;
    let mut batches = normalize::normalize_batches(&header, lines, assembled).into_iter();
    let started = batches.next().unwrap_or_default();
    let mut records = Vec::new();
    if first == 0 {
      records.push(NormalizedRecord {
        record_id: format!("session:{}", header.id),
        native: native_header,
        events: started,
      });
    }
    for (index, native, count) in physical {
      records.push(NormalizedRecord {
        record_id: format!("row:{index}"),
        native,
        events: batches.by_ref().take(count).flatten().collect(),
      });
    }
    Ok(SessionRecords {
      reference,
      records,
      history_status: if seed_length > 0 {
        SessionHistoryStatus::FilteredSubagent
      } else {
        SessionHistoryStatus::Complete
      },
    })
  }
}

impl TranscriptDecoder for DshDecoder {
  fn checkpoint(&self) -> TranscriptCheckpoint {
    self.checkpoint
  }

  fn decode(&mut self, bytes: &[u8]) -> Result<Option<SessionRecords>, String> {
    let first = self.checkpoint.records;
    let mut input = bytes.split_inclusive(|b| *b == b'\n');
    let mut offset = self.checkpoint.offset;
    let (mut header, native_header) = if let Some(header) = &self.header {
      (header.clone(), serde_json::Value::Null)
    } else {
      let bytes = input.next().unwrap_or_default();
      let native: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|error| format!("invalid dsh JSON header: {error}"))?;
      let header = header(
        serde_json::from_value(native.clone()).map_err(|error| error.to_string())?,
        &self.path,
      )?;
      offset += bytes.len();
      self.checkpoint = TranscriptCheckpoint { offset, records: 1 };
      (header, native)
    };
    let mut rows = Vec::new();
    let mut sequence = self.sequence;
    let mut boundary = None;
    let mut highest = self.turn;
    for bytes in input {
      let start = offset;
      offset += bytes.len();
      if bytes.iter().all(u8::is_ascii_whitespace) {
        continue;
      }
      let line: DshSessionLine = serde_json::from_slice(bytes).map_err(|e| format!("invalid dsh JSON: {e}"))?;
      if let Some(turn) = line.native()["data"]["turn"].as_u64() {
        if self.turn.is_some_and(|previous| turn < previous) {
          return Ok(None);
        }
        if highest.is_none_or(|prior| turn > prior) {
          highest = Some(turn);
          boundary = Some((start, rows.len(), sequence, turn));
        } else if highest != Some(turn) {
          // Out-of-order turns in this batch have to remain together.
          boundary = None;
        }
      }
      sequence.push(header.version, &line)?;
      rows.push(line);
    }
    sequence.validate(&mut header, None)?;
    if self
      .header
      .as_ref()
      .is_some_and(|old| old.seed_length != header.seed_length)
    {
      return Ok(None);
    }
    self.header = Some(header.clone());
    let mut seal = 0;
    if let Some((offset, count, sequence, turn)) = boundary {
      seal = count;
      self.checkpoint.offset = offset;
      self.checkpoint.records += count;
      self.sequence = sequence;
      self.turn = Some(turn);
    }
    self
      .normalize(
        storage::Snapshot {
          header,
          native_header,
          rows,
        },
        first,
        seal,
      )
      .map(Some)
  }
}

#[derive(Default, Clone)]
struct DshSessionSummary {
  message_count: usize,
  title: Option<String>,
  preview: Option<String>,
}

impl DshSessionSummary {
  fn observe(&mut self, line: &DshSessionLine, is_direct: bool) {
    // DSH's title projection is a pure last-valid-event-wins fold. Title
    // events inherited in a subagent seed still name that fork, while the
    // fallback preview intentionally starts with the subagent's direct input.
    if let Some(title) = crate::metadata::session_title(line.native()).and_then(non_blank) {
      self.title = Some(title);
    }
    if is_direct && is_message(line) {
      self.message_count += 1;
    }
    if is_direct && self.preview.is_none() {
      self.preview = dsh_user_preview(line);
    }
  }
}

fn dsh_user_preview(line: &DshSessionLine) -> Option<String> {
  let DshSessionItem::Event(SessionEvent::UserMessage(event)) = line.item() else {
    return None;
  };
  if event.data.role != "user" || event.data.source.kind != "user" {
    return None;
  }
  non_blank(
    event
      .data
      .content
      .iter()
      .filter_map(|block| match block {
        ContentBlock::Text(text) => Some(text.text.as_str()),
        _ => None,
      })
      .collect::<Vec<_>>()
      .join("\n"),
  )
}

fn non_blank(value: String) -> Option<String> {
  let value = value.trim();
  (!value.is_empty()).then(|| value.to_string())
}

fn is_message(line: &DshSessionLine) -> bool {
  matches!(
    line.item(),
    DshSessionItem::Event(SessionEvent::UserMessage(_) | SessionEvent::AssistantMessage(_))
  )
}

fn sort_refs(references: &mut [SessionRef]) {
  references.sort_by_key(|reference| {
    (
      std::cmp::Reverse(
        reference
          .timestamp
          .as_deref()
          .and_then(|value| value.parse::<u64>().ok()),
      ),
      reference.path.clone(),
    )
  });
}

fn native_absolute_path(path: &str) -> bool {
  if path.contains('\0') {
    return false;
  }
  if path.starts_with('/') {
    return true;
  }
  let bytes = path.as_bytes();
  if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes[2], b'/' | b'\\') {
    return true;
  }
  if let Some(unc) = path.strip_prefix("\\\\") {
    let mut parts = unc.split('\\');
    return parts.next().is_some_and(|part| !part.is_empty()) && parts.next().is_some_and(|part| !part.is_empty());
  }
  false
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn only_canonical_generation_names_are_discovered() {
    for (name, expected) in [
      ("session.jsonl", Some((0, false))),
      ("session.v4.jsonl.zstd", Some((4, true))),
      ("session.v0.jsonl", None),
      ("session.v04.jsonl", None),
      ("session.V4.jsonl", None),
      ("session.v4.jsonl.tmp", None),
    ] {
      assert_eq!(jsonl_generation(Path::new(name)), expected, "{name}");
    }
  }

  #[test]
  fn resolves_root_precedence_without_mutating_environment() {
    assert_eq!(
      session_root(Some("explicit".into()), Some("custom".into()), Some("home".into())).unwrap(),
      PathBuf::from("explicit")
    );
    assert_eq!(
      session_root(None, Some("custom".into()), Some("home".into())).unwrap(),
      PathBuf::from("custom/sessions")
    );
    assert_eq!(
      session_root(None, Some("".into()), Some("home".into())).unwrap(),
      PathBuf::from("home/.dsh/sessions")
    );
  }
}
