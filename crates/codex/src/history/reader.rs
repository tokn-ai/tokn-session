use super::*;
use crate::storage::{CodexScratchBudget, IdleScratch, ReadWorkBudget, ScratchFile};
use sha2::{Digest, Sha256};
use std::time::{Duration, SystemTime};
use tokn_session_core::{SessionHistoryStatus, SessionRef};

const TAIL_GUARD_BYTES: usize = 4096;

/// Independent limits for record parsing, materialized batches, disk, and work.
/// None of these limits describes the total size of a streamed source.
#[derive(Clone)]
pub struct CodexHistoryLimits {
  pub max_record_bytes: usize,
  pub max_snapshot_bytes: usize,
  /// Total backward I/O for model and token context, independent of the
  /// per-row limit and the amount of history retained in the page.
  pub max_checkpoint_bytes: u64,
  pub scratch: CodexScratchBudget,
  pub max_duration: Duration,
}

impl Default for CodexHistoryLimits {
  fn default() -> Self {
    Self {
      max_record_bytes: DEFAULT_RECORD_BYTES,
      max_snapshot_bytes: 128 * 1024 * 1024,
      max_checkpoint_bytes: 4 * 1024 * 1024,
      scratch: CodexScratchBudget::default(),
      max_duration: Duration::from_secs(120),
    }
  }
}

pub(crate) const DEFAULT_RECORD_BYTES: usize = 128 * 1024 * 1024;

/// Work performed by a reader, useful for diagnosing history amplification.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CodexHistoryReadStats {
  /// Decoded bytes read for normalization. Boundary probes are counted below;
  /// streaming lineage verification and temporary decompression are excluded.
  pub source_bytes_read: u64,
  /// Compressed segments reused from an earlier window.
  pub scratch_hits: u64,
  pub rows_parsed: u64,
  /// Paginated raw results validated without owning their duplicate image URLs.
  pub duplicate_image_rows: u64,
  pub guard_bytes_read: u64,
  pub lineage_resolutions: u64,
  pub boundary_bytes_read: u64,
  pub boundary_rows_scanned: u64,
  pub model_checkpoint_bytes_read: u64,
  pub model_checkpoint_rows_scanned: u64,
}

/// Atomic normalized delta. A reset replaces the previous logical transcript.
pub struct CodexHistoryUpdate {
  pub reference: SessionRef,
  pub records: Vec<NormalizedRecord>,
  pub history_status: SessionHistoryStatus,
  pub reset: bool,
  /// Existing input bytes were retained under the same lineage, including
  /// guarded append-only growth. A wider window can still deduplicate events
  /// differently once it sees more context.
  pub retains_source: bool,
  /// Logical source byte anchor of a lazy range; None for full history.
  pub source_start: Option<u64>,
}

/// Metadata for a successfully validated streaming projection update.
pub struct CodexHistoryProjectionUpdate {
  pub reference: SessionRef,
  pub history_status: SessionHistoryStatus,
  pub reset: bool,
}

/// A full-history cursor that delivers one bounded normalized record at a time.
///
/// Unlike a snapshot, a projection does not retain the complete transcript or
/// impose a source-size limit. `max_record_bytes` bounds complete and incomplete
/// rows; each poll has a separate work deadline. Streaming uses no scratch disk.
pub struct CodexHistoryProjectionReader {
  reader: CodexHistoryReader,
}

impl CodexHistoryProjectionReader {
  pub fn new(path: PathBuf, max_record_bytes: usize) -> Self {
    Self {
      reader: CodexHistoryReader::with_limits(
        path,
        false,
        CodexHistoryLimits {
          max_record_bytes,
          ..Default::default()
        },
      ),
    }
  }

  pub fn with_limits(path: PathBuf, limits: CodexHistoryLimits) -> Self {
    Self {
      reader: CodexHistoryReader::with_limits(path, false, limits),
    }
  }

  pub fn stats(&self) -> CodexHistoryReadStats {
    self.reader.stats()
  }

  /// Fold records into disposable staging state and publish it only after this
  /// call succeeds. Validation can fail after invoking `consume`; an error
  /// invalidates the cursor and the next poll starts again with `reset = true`.
  /// The first (owner) record of a rebuild has `reset = true`; all other records
  /// have `reset = false`. An unchanged source does not invoke `consume`.
  pub fn poll(
    &mut self,
    source: &CodexSessionSource,
    mut consume: impl FnMut(bool, NormalizedRecord),
  ) -> Result<Option<CodexHistoryProjectionUpdate>, String> {
    self
      .reader
      .poll_with(source, &mut ProjectionSink::Stream(&mut consume))
      .map(|update| {
        update.map(|update| CodexHistoryProjectionUpdate {
          reference: update.reference,
          history_status: update.history_status,
          reset: update.reset,
        })
      })
  }

  pub fn invalidate(&mut self) {
    self.reader.invalidate();
  }
}

/// Private staging for one range of history. A dependency can make
/// the reader restart with a wider range. Discard preceding rows on every
/// begin, and do not expose any rows until the reader validates the range.
pub trait CodexHistoryPage {
  /// Raw consumers can address records even if they produce no observations.
  /// An inspector only needs native bytes for rows that yielded an event.
  fn needs_empty_native(&self) -> bool {
    true
  }

  fn begin(&mut self, reference: &SessionRef) -> Result<(), String>;
  /// Source length is a batching hint. The synthesized header has length zero.
  fn push_record(&mut self, record: NormalizedRecord, source_bytes: usize) -> Result<(), String>;
}

impl CodexHistoryPage for Vec<NormalizedRecord> {
  fn begin(&mut self, _: &SessionRef) -> Result<(), String> {
    self.clear();
    Ok(())
  }
  fn push_record(&mut self, record: NormalizedRecord, _: usize) -> Result<(), String> {
    self.push(record);
    Ok(())
  }
}

enum ProjectionSink<'a> {
  Snapshot,
  Stream(&'a mut dyn FnMut(bool, NormalizedRecord)),
  Page(&'a mut dyn CodexHistoryPage),
}

impl ProjectionSink<'_> {
  fn events_only(&self, include_native: bool) -> bool {
    !include_native || matches!(self, Self::Page(page) if !page.needs_empty_native())
  }
}

fn emit_record(
  projection: &mut ProjectionSink<'_>,
  records: &mut Vec<NormalizedRecord>,
  reset: bool,
  source_bytes: usize,
  mut record: NormalizedRecord,
) -> Result<(), String> {
  match projection {
    ProjectionSink::Snapshot => records.push(record),
    ProjectionSink::Stream(consume) => consume(reset, record),
    ProjectionSink::Page(page) => {
      if record.events.is_empty() && !page.needs_empty_native() {
        record.native = None;
      }
      page.push_record(record, source_bytes)?;
    }
  }
  Ok(())
}

/// A verified lineage plus a cursor into its growing active JSONL segment.
///
/// Native rollout growth is treated as append-only. Replacement, truncation,
/// same-size edits, changed inherited files, and changed header/tail guards
/// rebuild the history. Arbitrary edits in the middle followed by growth cannot
/// be detected without rereading that history; they are outside this contract.
/// On any error the cursor is discarded, so retrying cannot skip a failed batch.
pub struct CodexHistoryReader {
  path: PathBuf,
  include_native: bool,
  limits: CodexHistoryLimits,
  state: Option<ReaderState>,
  stats: CodexHistoryReadStats,
  window_turns: Option<usize>,
  expansion: Option<ExpansionGuard>,
  prompt_target: Option<(u64, usize)>,
  page_target: Option<CodexPageTarget>,
  window_checkpoint: Option<WindowCheckpoint>,
  decoded: Option<Vec<CachedSegment>>,
}

struct CachedSegment {
  path: PathBuf,
  end: Option<u64>,
  version: FileVersion,
  file: IdleScratch,
}

/// Retain only file guards while rebuilding a wider range. The normalizer
/// and any large pending row can be released before the next read.
struct ExpansionGuard {
  source_start: u64,
  segments: Vec<CodexHistorySegment>,
  versions: Vec<FileVersion>,
  guards: Vec<PrefixGuard>,
}

impl ExpansionGuard {
  fn from_state(state: &ReaderState) -> Self {
    let mut guards = state.prefix_guards.clone();
    guards.push(PrefixGuard {
      header: state.header_guard.clone(),
      tail: state.tail_guard.clone(),
      cutoff: state.offset,
    });
    Self {
      source_start: state.boundary.source_start,
      segments: state.segments.clone(),
      versions: state.versions.clone(),
      guards,
    }
  }

  fn matches(&self, state: &ReaderState, stats: &mut CodexHistoryReadStats) -> Result<bool, String> {
    if state.segments != self.segments {
      return Ok(false);
    }
    for (index, segment) in self.segments.iter().enumerate() {
      let before = &self.versions[index];
      let after = &state.versions[index];
      if before != after && !guarded_prefix_growth(&segment.path, before, after, &self.guards[index], stats)? {
        return Ok(false);
      }
    }
    Ok(true)
  }
}

struct WindowCheckpoint {
  source_start: u64,
  versions: Vec<FileVersion>,
  baseline: super::window::WindowBaseline,
}

/// Small, opaque seek position. Keep these instead of previously displayed
/// records when paging back towards the live range.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CodexHistoryBoundary {
  source_start: u64,
  first_ordinal: Option<(usize, u64)>,
  page_limited: bool,
}

impl CodexHistoryBoundary {
  pub fn is_start(self) -> bool {
    self.source_start == 0
  }

  /// Long runs of work can fill a page before the next visible prompt.
  pub fn page_limited(self) -> bool {
    self.page_limited
  }
}

struct ReaderState {
  roots: Vec<PathBuf>,
  segments: Vec<CodexHistorySegment>,
  versions: Vec<FileVersion>,
  reference: SessionRef,
  normalizer: CodexNormalizer,
  offset: u64,
  pending: Vec<u8>,
  ordinals: HistoryOrdinals,
  header_guard: HeaderGuard,
  tail_guard: Vec<u8>,
  prefix_guards: Vec<PrefixGuard>,
  boundary: CodexHistoryBoundary,
  // A prepend can widen the journal without reseeding the live decoder.
  // A future result that needs older context still requires a rebuild.
  normalizer_start: u64,
  dependencies: super::window::Dependencies,
}

#[derive(Clone)]
struct HeaderGuard {
  length: u64,
  digest: [u8; 32],
}

#[derive(Clone)]
struct PrefixGuard {
  header: HeaderGuard,
  tail: Vec<u8>,
  cutoff: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct FileVersion {
  length: u64,
  modified: SystemTime,
  #[cfg(unix)]
  identity: (u64, u64),
  #[cfg(unix)]
  changed: (i64, i64),
  #[cfg(not(unix))]
  identity: Option<SystemTime>,
}

impl FileVersion {
  fn read(path: &Path) -> Result<Self, String> {
    let metadata = std::fs::metadata(path).map_err(|err| format!("failed to inspect {}: {err}", path.display()))?;
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    Ok(Self {
      length: metadata.len(),
      modified: metadata.modified().map_err(|err| err.to_string())?,
      #[cfg(unix)]
      identity: (metadata.dev(), metadata.ino()),
      #[cfg(unix)]
      changed: (metadata.ctime(), metadata.ctime_nsec()),
      #[cfg(not(unix))]
      identity: metadata.created().ok(),
    })
  }
}

impl CodexHistoryReader {
  pub fn new(path: PathBuf, include_native: bool, max_bytes: usize) -> Self {
    Self::with_limits(
      path,
      include_native,
      CodexHistoryLimits {
        max_snapshot_bytes: max_bytes,
        ..Default::default()
      },
    )
  }

  pub fn with_limits(path: PathBuf, include_native: bool, limits: CodexHistoryLimits) -> Self {
    Self {
      path,
      include_native,
      limits,
      state: None,
      stats: CodexHistoryReadStats::default(),
      window_turns: None,
      expansion: None,
      prompt_target: None,
      page_target: None,
      window_checkpoint: None,
      decoded: None,
    }
  }

  pub fn stats(&self) -> CodexHistoryReadStats {
    self.stats
  }

  /// Start at the requested number of latest provable turns, leaving older history on disk.
  /// Formats without checkpoints and dependencies can require a wider range.
  pub fn new_window(path: PathBuf, include_native: bool, max_bytes: usize, turns: usize) -> Self {
    Self::new_window_with_limits(
      path,
      include_native,
      CodexHistoryLimits {
        max_snapshot_bytes: max_bytes,
        ..Default::default()
      },
      turns,
    )
  }

  pub fn new_window_with_limits(path: PathBuf, include_native: bool, limits: CodexHistoryLimits, turns: usize) -> Self {
    let mut reader = Self::with_limits(path, include_native, limits);
    reader.window_turns = Some(turns.max(1));
    reader
  }

  /// Reuse decoded, seekable files between adjacent windows of a live view.
  /// Idle files are anonymous, evictable under the shared quota, and released
  /// when the reader is invalidated, dropped, or reaches the beginning.
  pub fn with_scratch_reuse(mut self) -> Self {
    self.decoded = Some(Vec::new());
    self
  }

  /// Viewer pages are measured in visible prompts. Earlier non-paginated
  /// rollouts use user_message for this, independent of execution starts.
  /// Raw callers may still want to move by executions alone.
  pub fn with_prompt_boundaries(mut self, target: CodexPageTarget) -> Self {
    self.page_target = Some(target);
    if let Some(turns) = &mut self.window_turns {
      self.prompt_target = Some((u64::MAX, *turns));
      // Several prompts can land in one execution. After reaching the
      // prompt target, stop at the first complete execution boundary.
      *turns = 1;
    }
    self
  }

  /// Stage a wider read without moving the active cursor or its normalizer.
  /// Install the candidate only after its journal commits. On failure the
  /// original reader can continue following even when older rows are invalid.
  pub fn staged_window(&mut self) -> Self {
    let mut candidate = Self::with_limits(self.path.clone(), self.include_native, self.limits.clone());
    candidate.window_turns = self.window_turns;
    candidate.page_target = self.page_target;
    candidate.stats = self.stats;
    candidate.expansion = self.state.as_ref().map(ExpansionGuard::from_state);
    candidate.decoded = self.decoded.as_mut().map(std::mem::take);
    candidate
  }

  /// Stage only the rows preceding an unchanged, single-segment window. The
  /// callback publishes the page atomically and may decline a short page.
  /// False asks the caller to use ordinary expansion (e.g. changed lineage).
  /// An error or a declined page leaves the live decoder and cursor untouched.
  pub fn try_prepend(
    &mut self,
    source: &CodexSessionSource,
    prompts: usize,
    turns: usize,
    publish: impl FnOnce(SessionRef, Vec<NormalizedRecord>, u64) -> Result<bool, String>,
  ) -> Result<bool, String> {
    self.try_prepend_into(source, prompts, turns, Vec::new(), publish)
  }

  /// Stage each normalized row immediately, limiting the lifetime of large
  /// provider payloads. Validation, size limits and publication are identical
  /// to try_prepend. Failed or rejected pages are dropped without advancing.
  pub fn try_prepend_into<P: CodexHistoryPage>(
    &mut self,
    source: &CodexSessionSource,
    prompts: usize,
    turns: usize,
    mut staging: P,
    publish: impl FnOnce(SessionRef, P, u64) -> Result<bool, String>,
  ) -> Result<bool, String> {
    let Some(current) = self.state.as_ref() else {
      return Ok(false);
    };
    if current.boundary.source_start == 0 || current.segments.len() != 1 || self.window_turns.is_none() {
      return Ok(false);
    }
    let path = &current.segments[0].path;
    if crate::storage::resolve_path(&self.path) != *path || FileVersion::read(path)? != current.versions[0] {
      return Ok(false);
    }
    let boundary = current.boundary;
    let Some((reference, earlier, turns)) = self.read_before(source, boundary, prompts, turns, &mut staging)? else {
      return Ok(false);
    };
    if !publish(reference.clone(), staging, earlier.source_start)? {
      return Ok(false);
    }
    let current = self.state.as_mut().unwrap();
    current.boundary = earlier;
    current.reference.model_baseline = reference.model_baseline;
    current.reference.message_count += reference.message_count;
    self.window_turns = self.window_turns.map(|a| a.saturating_add(turns));
    if earlier.is_start()
      && let Some(cache) = &mut self.decoded
    {
      cache.clear();
    }
    Ok(true)
  }

  /// Bookmark the first byte of the live range. Detached reads never move
  /// this edge or reseed its normalizer, even at the beginning of the file.
  pub fn window_boundary(&self) -> Option<CodexHistoryBoundary> {
    self.window_turns?;
    self.state.as_ref().map(|state| state.boundary)
  }

  /// Read just the provider page ending at a previously returned boundary.
  /// The caller owns staging and must discard it on failure. A bookmark is
  /// valid only under the same reader generation.
  pub fn read_before_into(
    &mut self,
    source: &CodexSessionSource,
    boundary: CodexHistoryBoundary,
    prompts: usize,
    turns: usize,
    staging: &mut impl CodexHistoryPage,
  ) -> Result<CodexHistoryBoundary, String> {
    self
      .read_before(source, boundary, prompts, turns, staging)?
      .map(|(_, start, _)| start)
      .ok_or_else(|| "Codex history changed while reading a page".to_owned())
  }

  fn read_before(
    &mut self,
    source: &CodexSessionSource,
    boundary: CodexHistoryBoundary,
    prompts: usize,
    turns: usize,
    staging: &mut impl CodexHistoryPage,
  ) -> Result<Option<(SessionRef, CodexHistoryBoundary, usize)>, String> {
    let Some(current) = self.window_boundary() else {
      return Ok(None);
    };
    if boundary.is_start() || boundary.source_start > current.source_start {
      return Ok(None);
    }
    let mut page = self.staged_window();
    page.window_turns = Some(turns.max(1));
    page.prompt_target = Some((boundary.source_start, prompts.max(1)));
    let work = ReadWorkBudget::new(self.limits.max_duration);
    let update = page.rebuild_range(source, &mut ProjectionSink::Page(staging), &work, Some(boundary))?;
    let earlier = page.state.unwrap();
    let current = self.state.as_ref().unwrap();
    self.stats = page.stats;
    self.decoded = page.decoded;
    if earlier.roots != current.roots || !page.expansion.unwrap().matches(&earlier, &mut self.stats)? {
      return Ok(None);
    }
    if !earlier.pending.is_empty() || earlier.boundary.source_start >= boundary.source_start {
      return Err("Invalid Codex history boundary between pages".into());
    }
    Ok(Some((update.reference, earlier.boundary, page.window_turns.unwrap())))
  }

  /// Older ranges are explicit; ordinary polls never slide an open window.
  pub fn expand(&mut self, turns: Option<usize>) {
    self.prompt_target = None;
    self.window_turns = turns.map(|turns| self.window_turns.unwrap_or(0).saturating_add(turns));
    if let Some(state) = self.state.take() {
      self.expansion = Some(ExpansionGuard::from_state(&state));
    }
  }

  /// Widen past native continuations without repeatedly decoding the same
  /// suffix. A paginated rollout has explicit completed user items. The
  /// Viewer also recognizes older user_message records before normalizing.
  pub fn expand_before_prompts(&mut self, prompts: usize, fallback_turns: usize) {
    let before = self
      .state
      .as_ref()
      .map(|state| state.boundary.source_start)
      .or_else(|| self.expansion.as_ref().map(|guard| guard.source_start));
    self.expand(Some(fallback_turns.max(1)));
    self.prompt_target = before.map(|before| (before, prompts.max(1)));
  }

  /// Forces the next successful read to replace the current snapshot.
  pub fn invalidate(&mut self) {
    self.state = None;
    self.expansion = None;
    self.prompt_target = None;
    if let Some(cache) = &mut self.decoded {
      cache.clear();
    }
  }

  pub fn poll(&mut self, source: &CodexSessionSource) -> Result<Option<CodexHistoryUpdate>, String> {
    self.poll_with(source, &mut ProjectionSink::Snapshot)
  }

  /// Open a new window directly into private staging. On success the update
  /// describes the committed cursor and the page owns the records. On error
  /// the caller must discard the page. Subsequent polls use the same cursor.
  pub fn open_window_into(
    &mut self,
    source: &CodexSessionSource,
    page: &mut impl CodexHistoryPage,
  ) -> Result<CodexHistoryUpdate, String> {
    if self.state.is_some() || self.window_turns.is_none() {
      return Err("Expected a new Codex history window".into());
    }
    self
      .poll_with(source, &mut ProjectionSink::Page(page))?
      .ok_or_else(|| "Missing initial Codex history window".into())
  }

  fn poll_with(
    &mut self,
    source: &CodexSessionSource,
    projection: &mut ProjectionSink<'_>,
  ) -> Result<Option<CodexHistoryUpdate>, String> {
    let work = ReadWorkBudget::new(self.limits.max_duration);
    let result = self.poll_budgeted(source, projection, &work);
    if result.is_err() {
      self.invalidate();
    }
    result
  }

  fn poll_budgeted(
    &mut self,
    source: &CodexSessionSource,
    projection: &mut ProjectionSink<'_>,
    work: &ReadWorkBudget,
  ) -> Result<Option<CodexHistoryUpdate>, String> {
    // Take the state before doing fallible work. Only a fully successful read
    // returns it to the cache; callers retain their last-good published records.
    let previous = self.state.take();
    work.check()?;
    let Some(mut state) = previous else {
      let mut update = self.rebuild(source, projection, work)?;
      if let (Some(previous), Some(current)) = (self.expansion.take(), &self.state) {
        update.retains_source = previous.matches(current, &mut self.stats)?;
      }
      return Ok(Some(update));
    };
    if source.history_roots(&self.path)? != state.roots {
      return self.rebuild(source, projection, work).map(Some);
    }
    if state
      .segments
      .iter()
      .any(|segment| crate::storage::resolve_path(&segment.path) != segment.path)
    {
      return self.rebuild(source, projection, work).map(Some);
    }
    let versions = state
      .segments
      .iter()
      .map(|segment| FileVersion::read(&segment.path))
      .collect::<Result<Vec<_>, _>>();
    // Native compression can retire a plain physical file while preserving
    // every decoded byte. Resolve the replacement before reporting it missing.
    let Ok(versions) = versions else {
      return self.rebuild(source, projection, work).map(Some);
    };
    if versions == state.versions {
      work.check()?;
      self.state = Some(state);
      return Ok(None);
    }
    if state
      .segments
      .iter()
      .zip(&state.versions)
      .zip(&versions)
      .any(|((segment, before), after)| crate::storage::is_compressed(&segment.path) && before != after)
    {
      // Compressed offsets describe decoded bytes, so physical growth cannot
      // use the append cursor. Rebuild and validate the entire selected range.
      return self.rebuild(source, projection, work).map(Some);
    }
    let head = versions.last().unwrap();
    let previous = state.versions.last().unwrap();
    for (index, guard) in state.prefix_guards.iter().enumerate() {
      let before = &state.versions[index];
      let after = &versions[index];
      if after == before {
        continue;
      }
      if !guarded_prefix_growth(&state.segments[index].path, before, after, guard, &mut self.stats)? {
        return self.rebuild(source, projection, work).map(Some);
      }
    }
    if head == previous {
      // A referenced parent can keep growing beyond this child's exclusive
      // cutoff. Its new rows do not change this already verified history.
      state.versions = versions;
      work.check()?;
      self.state = Some(state);
      return Ok(None);
    }
    if head.identity != previous.identity || head.length <= state.offset {
      return self.rebuild(source, projection, work).map(Some);
    }
    if !matches!(projection, ProjectionSink::Stream(_))
      && (state.pending.len() as u64).saturating_add(head.length - state.offset) > self.limits.max_snapshot_bytes as u64
    {
      return Err("Codex history exceeds the snapshot size limit".into());
    }
    let mut file = File::open(&state.segments.last().unwrap().path).map_err(|err| err.to_string())?;
    if !guards_match(
      &mut file,
      &state.header_guard,
      &state.tail_guard,
      state.offset,
      &mut self.stats,
    )? {
      return self.rebuild(source, projection, work).map(Some);
    }
    let mut records = Vec::new();
    let mut emitted = false;
    let head_index = state.segments.len() - 1;
    let events_only = projection.events_only(self.include_native);
    read_rows(
      &mut file,
      state.offset,
      head.length - state.offset,
      &mut state.pending,
      self.limits.max_record_bytes,
      work,
      &mut self.stats,
      Some(&mut state.tail_guard),
      |row, row_offset, stats| {
        let line = parse_row(
          row,
          &self.path,
          row_offset,
          stats,
          events_only.then_some(&state.normalizer),
        )?;
        state.ordinals.accept(&line, &self.path, row_offset)?;
        if matches!(line.item(), RolloutItem::SessionMeta(_)) {
          return Ok(());
        }
        if let Some(turns) = &mut self.window_turns {
          if super::window::is_turn_start(&line) {
            *turns = turns.saturating_add(1);
          }
          state.dependencies.observe(&line);
        }
        emit_record(
          projection,
          &mut records,
          false,
          row.len(),
          normalize_record(
            line,
            head_index,
            row_offset,
            self.include_native,
            false,
            &mut state.normalizer,
            &mut state.reference,
          ),
        )?;
        emitted = true;
        Ok(())
      },
    )?;
    state.offset = head.length;
    if state.normalizer_start > 0 && (state.dependencies.missing || state.normalizer.missing_goal_origin()) {
      self.widen_dependencies();
      return self.rebuild(source, projection, work).map(Some);
    }
    validate_versions(&state.segments, &versions, &state.prefix_guards, &mut self.stats)?;
    state.versions = versions;
    work.check()?;
    let update = emitted.then(|| CodexHistoryUpdate {
      reference: state.reference.clone(),
      records,
      history_status: state.normalizer.history_status(),
      reset: false,
      retains_source: true,
      source_start: self.window_turns.map(|_| state.boundary.source_start),
    });
    self.state = Some(state);
    Ok(update)
  }

  fn open_window_files(
    &mut self,
    segments: &[CodexHistorySegment],
    versions: &[FileVersion],
    work: &ReadWorkBudget,
  ) -> Result<Vec<ScratchFile>, String> {
    let mut cached = self.decoded.as_mut().map(std::mem::take).unwrap_or_default();
    segments
      .iter()
      .zip(versions)
      .map(|(segment, version)| {
        work.check()?;
        if let Some(index) = cached.iter().position(|entry| {
          entry.path == segment.path && entry.end == segment.end_byte_offset && entry.version == *version
        }) && let Some(mut file) = cached.swap_remove(index).file.claim()
        {
          file.rewind().map_err(|err| err.to_string())?;
          self.stats.scratch_hits += 1;
          return Ok(file);
        }
        crate::storage::seekable(&segment.path, segment.end_byte_offset, &self.limits.scratch, work)
      })
      .collect()
  }

  fn rebuild(
    &mut self,
    source: &CodexSessionSource,
    projection: &mut ProjectionSink<'_>,
    work: &ReadWorkBudget,
  ) -> Result<CodexHistoryUpdate, String> {
    self.rebuild_range(source, projection, work, None)
  }

  fn rebuild_range(
    &mut self,
    source: &CodexSessionSource,
    projection: &mut ProjectionSink<'_>,
    work: &ReadWorkBudget,
    before: Option<CodexHistoryBoundary>,
  ) -> Result<CodexHistoryUpdate, String> {
    let roots = source.history_roots(&self.path)?;
    let segments = if before.is_some()
      && let Some(live) = &self.expansion
    {
      // A bookmark belongs to the live reader's exact lineage. Resolving
      // from scratch would walk every rollout directory and decompress the
      // inherited cutoffs again for each page. Validate versions, headers
      // and append guards against the same files as an ordinary poll.
      if live
        .segments
        .last()
        .is_none_or(|head| crate::storage::resolve_path(&self.path) != head.path)
      {
        return Err("Codex history changed while reopening its prefix".into());
      }
      live.segments.clone()
    } else {
      self.stats.lineage_resolutions += 1;
      source.history_segments_with_budget(&self.path, self.limits.max_record_bytes, work)?
    };
    let versions = segments
      .iter()
      .map(|segment| FileVersion::read(&segment.path))
      .collect::<Result<Vec<_>, _>>()?;
    let owner = history_header_with_budget(&self.path, work)?;
    if segments
      .last()
      .is_none_or(|segment| segment.header_key != header_key(&owner))
    {
      return Err("Codex history changed while resolving its prefix".into());
    }
    let paginated = owner.native()["payload"]["history_mode"].as_str() == Some("paginated");
    let prompt_target = self
      .prompt_target
      .take()
      .filter(|_| paginated || self.page_target.is_some())
      .map(|(edge, remaining)| super::window::PromptTarget {
        before: edge,
        // An explicit expansion of the live range has its own requested span.
        page: self.page_target.filter(|_| before.is_some() || edge == u64::MAX),
        remaining,
        paginated,
      });
    let thread_spawn =
      matches!(owner.item(), RolloutItem::SessionMeta(meta) if crate::normalize::requires_thread_spawn_boundary(meta));
    let mut reference = crate::session_source::inspect_session_header_with_budget(&self.path, work)?;
    if owner.native()["payload"]["id"].as_str() != Some(reference.id.as_str()) {
      return Err("Codex history owner changed while reading its metadata".into());
    }
    source.apply_indexed_metadata(std::slice::from_mut(&mut reference));
    work.check()?;
    // Only backward discovery needs seekable decoded storage. Projections and
    // full snapshots stream each source directly, with no total-source budget.
    let mut files = if self.window_turns.is_some() && !thread_spawn {
      Some(self.open_window_files(&segments, &versions, work)?)
    } else {
      None
    };
    let mut lengths = match &files {
      Some(files) => segments
        .iter()
        .zip(files)
        .map(|(segment, file)| {
          segment.end_byte_offset.map_or_else(
            || {
              file
                .metadata()
                .map(|metadata| metadata.len())
                .map_err(|err| err.to_string())
            },
            Ok,
          )
        })
        .collect::<Result<Vec<_>, _>>()?,
      None => Vec::new(),
    };
    if let Some(boundary) = before {
      // Clip the concatenated lineage without changing segment identities.
      let mut remaining = boundary.source_start;
      for length in &mut lengths {
        *length = (*length).min(remaining);
        remaining -= *length;
      }
      if remaining > 0 {
        return Err("Codex history changed while reading an earlier page".into());
      }
    }
    // Thread-spawn filtering requires an earlier trigger. Its full range is
    // streamed until a provider checkpoint can safely seed that boundary.
    let source_start = match (&mut files, &mut self.window_turns) {
      (Some(files), Some(turns)) => super::window::start(
        files,
        &lengths,
        turns,
        prompt_target,
        self.limits.max_record_bytes,
        work,
        &mut self.stats,
      )?,
      _ => 0,
    };
    let baseline = if source_start == 0 {
      super::window::WindowBaseline::default()
    } else if let Some(checkpoint) = self
      .window_checkpoint
      .as_ref()
      .filter(|checkpoint| checkpoint.source_start == source_start && checkpoint.versions == versions)
    {
      checkpoint.baseline.clone()
    } else {
      let baseline = super::window::baseline(
        files.as_mut().unwrap(),
        &lengths,
        source_start,
        &self.limits,
        work,
        &mut self.stats,
      )?;
      self.window_checkpoint = Some(WindowCheckpoint {
        source_start,
        versions: versions.clone(),
        baseline: baseline.clone(),
      });
      baseline
    };
    let mut normalizer = CodexNormalizer::new_historical();
    let (owner_events, owner_native) = normalizer.normalize_with_native(owner);
    reference.model_baseline = baseline.model;
    normalizer.seed_window(reference.model_baseline.as_ref(), baseline.tokens);
    let mut records = Vec::new();
    if let ProjectionSink::Page(page) = projection {
      page.begin(&reference)?;
    }
    if source_start == 0 {
      emit_record(
        projection,
        &mut records,
        true,
        0,
        NormalizedRecord {
          record_id: format!("session:{}", reference.id),
          native: self.include_native.then_some(owner_native),
          events: owner_events,
        },
      )?;
    }
    let mut dependencies = super::window::Dependencies::default();
    let mut consumed = 0u64;
    let mut selected_bytes = 0u64;
    let rows_before = self.stats.rows_parsed;
    let mut head_state = None;
    let mut first_ordinal = None;
    let mut prefix_guards = Vec::new();
    let events_only = projection.events_only(self.include_native);
    for (index, segment) in segments.iter().enumerate() {
      work.check()?;
      let known_length = files
        .as_ref()
        .map(|_| lengths[index])
        .or(segment.end_byte_offset)
        .or_else(|| (!crate::storage::is_compressed(&segment.path)).then_some(versions[index].length));
      let start = source_start.saturating_sub(consumed).min(known_length.unwrap_or(0));
      let header_guard = read_header_guard_stream(crate::storage::reader_with_budget(&segment.path, work)?)?;
      let header = history_header_with_budget(&segment.path, work)?;
      if header_key(&header) != segment.header_key {
        return Err("Codex history changed while reading its prefix".into());
      }
      let mut tail_guard = Vec::new();
      let sequential = files.is_none();
      let mut input: Box<dyn BufRead + '_> = match &mut files {
        Some(files) => {
          let file = &mut *files[index];
          let length = known_length.unwrap();
          tail_guard = read_range(
            file,
            length.saturating_sub(TAIL_GUARD_BYTES as u64),
            length.min(TAIL_GUARD_BYTES as u64),
          )?;
          file.seek(SeekFrom::Start(start)).map_err(|err| err.to_string())?;
          Box::new(BufReader::new(Read::by_ref(file).take(length - start)))
        }
        None => {
          let input = crate::storage::reader_with_budget(&segment.path, work)?;
          match known_length {
            Some(length) => Box::new(input.take(length)),
            None => input,
          }
        }
      };
      let snapshot_remaining = (!matches!(projection, ProjectionSink::Stream(_)))
        .then(|| (self.limits.max_snapshot_bytes as u64).saturating_sub(selected_bytes));
      if known_length.is_some_and(|length| snapshot_remaining.is_some_and(|remaining| length - start > remaining)) {
        return Err("Codex history exceeds the snapshot size limit".into());
      }
      let mut pending = Vec::new();
      let mut ordinals = HistoryOrdinals::new(segment.header_key.paginated);
      let inherited_parent = thread_spawn && header.native()["payload"]["id"].as_str() != Some(reference.id.as_str());
      let bytes = read_stream_rows(
        &mut input,
        start,
        &mut pending,
        self.limits.max_record_bytes,
        snapshot_remaining,
        work,
        &mut self.stats,
        // Seekable input already supplied its exact tail, including omitted
        // bytes if this segment is outside the selected window.
        sequential.then_some(&mut tail_guard),
        |row, row_offset, stats| {
          let line = parse_row(
            row,
            &segment.path,
            row_offset,
            stats,
            events_only.then_some(&normalizer),
          )?;
          ordinals.accept(&line, &segment.path, row_offset)?;
          if first_ordinal.is_none() {
            first_ordinal = ordinals.last.map(|ordinal| (index, ordinal));
          }
          if matches!(line.item(), RolloutItem::SessionMeta(_)) {
            return Ok(());
          }
          if self.window_turns.is_some() {
            dependencies.observe(&line);
          }
          emit_record(
            projection,
            &mut records,
            false,
            row.len(),
            normalize_record(
              line,
              index,
              row_offset,
              self.include_native,
              inherited_parent,
              &mut normalizer,
              &mut reference,
            ),
          )
        },
      )?;
      drop(input);
      let length = start + bytes;
      if known_length.is_some_and(|expected| length != expected) {
        return Err("Codex history changed while reading its prefix".into());
      }
      selected_bytes += bytes;
      if let Some((segment_index, ordinal)) = before.and_then(|edge| edge.first_ordinal)
        && index == segment_index
        && ordinals.last.is_some_and(|last| last > ordinal)
      {
        return Err("Invalid Codex history boundary between pages".into());
      }
      if segment.end_byte_offset.is_some() && !pending.is_empty() {
        return Err("invalid Codex history lineage: cutoff is not a complete record".into());
      }
      if start < length
        && segment
          .end_ordinal_exclusive
          .is_some_and(|end| !ordinals.ends_before(end))
      {
        return Err("invalid Codex history lineage: cutoff ordinal disagrees with its bytes".into());
      }
      if segment.end_byte_offset.is_none() {
        head_state = Some((length, pending, ordinals, header_guard, tail_guard));
      } else {
        prefix_guards.push(PrefixGuard {
          header: header_guard,
          tail: tail_guard,
          cutoff: length,
        });
      }
      consumed += length;
    }
    // A result can arrive after its invocation's turn. Widen only when that
    // dependency is actually needed, before publishing a partial operation.
    if source_start > 0 && (dependencies.missing || normalizer.missing_goal_origin()) {
      self.widen_dependencies();
      if before.is_some() && self.window_turns.is_none() {
        // A prefix must remain seekable, even when every older turn is needed.
        self.window_turns = Some(usize::MAX);
      }
      // A retry must release its decoded files before reserving a wider range.
      drop(files);
      return self.rebuild_range(source, projection, work, before);
    }
    validate_versions(&segments, &versions, &prefix_guards, &mut self.stats)?;
    work.check()?;
    let update = CodexHistoryUpdate {
      reference: reference.clone(),
      records,
      history_status: normalizer.history_status(),
      reset: true,
      retains_source: false,
      source_start: self.window_turns.map(|_| source_start),
    };
    if let Some(cache) = &mut self.decoded {
      cache.clear();
      if (source_start > 0 || before.is_some())
        && let Some(files) = files
      {
        for ((segment, version), file) in segments.iter().zip(&versions).zip(files) {
          if let Some(file) = file.park() {
            cache.push(CachedSegment {
              path: segment.path.clone(),
              end: segment.end_byte_offset,
              version: version.clone(),
              file,
            });
          }
        }
      }
    }
    let (offset, pending, ordinals, header_guard, tail_guard) = head_state.unwrap();
    self.state = Some(ReaderState {
      roots,
      segments,
      versions,
      reference,
      normalizer,
      offset,
      pending,
      ordinals,
      header_guard,
      tail_guard,
      prefix_guards,
      boundary: CodexHistoryBoundary {
        source_start,
        first_ordinal,
        page_limited: self
          .page_target
          .is_some_and(|target| target.reached(selected_bytes, self.stats.rows_parsed - rows_before)),
      },
      normalizer_start: source_start,
      dependencies,
    });
    Ok(update)
  }

  fn widen_dependencies(&mut self) {
    // Bound repeated parsing for distant or absent invocations.
    self.window_turns = self
      .window_turns
      .and_then(|turns| (turns < 32).then_some((turns * 2).min(32)));
  }
}

fn read_header_guard_stream(input: impl Read) -> Result<HeaderGuard, String> {
  let mut reader = BufReader::new(input.take(MAX_HEADER_BYTES));
  let mut bytes = Vec::new();
  loop {
    let mut row = Vec::new();
    if reader.read_until(b'\n', &mut row).map_err(|e| e.to_string())? == 0 {
      return Err("Codex history metadata is not yet complete".into());
    }
    bytes.extend_from_slice(&row);
    if !row.iter().all(u8::is_ascii_whitespace) {
      let line: CodexLine = serde_json::from_slice(&row).map_err(|e| e.to_string())?;
      if matches!(line.item(), RolloutItem::SessionMeta(_)) {
        return Ok(HeaderGuard {
          length: bytes.len() as u64,
          digest: Sha256::digest(&bytes).into(),
        });
      }
    }
  }
}

fn read_range(file: &mut File, offset: u64, length: u64) -> Result<Vec<u8>, String> {
  file.seek(SeekFrom::Start(offset)).map_err(|err| err.to_string())?;
  let mut bytes = Vec::new();
  Read::by_ref(file)
    .take(length)
    .read_to_end(&mut bytes)
    .map_err(|err| err.to_string())?;
  if bytes.len() as u64 != length {
    return Err("Codex history changed while reading its prefix".into());
  }
  Ok(bytes)
}

/// Keep only one source record, including a previous incomplete fragment.
/// `take` bounds both the file snapshot and each read_until allocation before
/// parsing. A fragmented long row is scanned only in its newly appended bytes.
#[allow(clippy::too_many_arguments)]
fn read_rows(
  file: &mut File,
  offset: u64,
  length: u64,
  pending: &mut Vec<u8>,
  max_record_bytes: usize,
  work: &ReadWorkBudget,
  stats: &mut CodexHistoryReadStats,
  tail: Option<&mut Vec<u8>>,
  consume: impl FnMut(&[u8], u64, &mut CodexHistoryReadStats) -> Result<(), String>,
) -> Result<(), String> {
  file.seek(SeekFrom::Start(offset)).map_err(|err| err.to_string())?;
  let mut reader = BufReader::new(Read::by_ref(file).take(length));
  let consumed = read_stream_rows(
    &mut reader,
    offset,
    pending,
    max_record_bytes,
    None,
    work,
    stats,
    tail,
    consume,
  )?;
  if consumed != length {
    return Err("Codex history changed while reading its prefix".into());
  }
  Ok(())
}

#[allow(clippy::too_many_arguments)]
fn read_stream_rows(
  reader: &mut dyn BufRead,
  offset: u64,
  pending: &mut Vec<u8>,
  max_record_bytes: usize,
  max_snapshot_bytes: Option<u64>,
  work: &ReadWorkBudget,
  stats: &mut CodexHistoryReadStats,
  mut tail: Option<&mut Vec<u8>>,
  mut consume: impl FnMut(&[u8], u64, &mut CodexHistoryReadStats) -> Result<(), String>,
) -> Result<u64, String> {
  let mut row_offset = offset - pending.len() as u64;
  let initial_row_offset = row_offset;
  let mut consumed = 0u64;
  loop {
    work.check()?;
    let previous = pending.len();
    let mut allowance = max_record_bytes.saturating_sub(previous).saturating_add(1) as u64;
    if let Some(limit) = max_snapshot_bytes {
      allowance = allowance.min(limit.saturating_sub(consumed).saturating_add(1));
    }
    let read = Read::take(&mut *reader, allowance)
      .read_until(b'\n', pending)
      .map_err(|err| err.to_string())?;
    consumed += read as u64;
    stats.source_bytes_read += read as u64;
    if max_snapshot_bytes.is_some_and(|limit| consumed > limit) {
      return Err("Codex history exceeds the snapshot size limit".into());
    }
    if pending.len() > max_record_bytes {
      return Err("Codex history record exceeds the record size limit".into());
    }
    if read == 0 {
      break;
    }
    if let Some(tail) = &mut tail {
      update_tail(tail, &pending[previous..]);
    }
    if pending.last() == Some(&b'\n') {
      if !pending.iter().all(u8::is_ascii_whitespace) {
        consume(pending, row_offset, stats)?;
      }
      row_offset += pending.len() as u64;
      pending.clear();
      // A single inline image can grow the line buffer to tens of MiB.
      // Release it before scanning the rest of a long activity stream.
      if pending.capacity() > 1024 * 1024 {
        *pending = Vec::new();
      }
    }
  }
  // Do not cache the allocation for a completed large record. Keep only the
  // unfinished suffix, without repeatedly copying an ever-growing fragment.
  if row_offset != initial_row_offset {
    pending.shrink_to_fit();
  }
  Ok(consumed)
}

fn guards_match(
  file: &mut File,
  header_guard: &HeaderGuard,
  tail_guard: &[u8],
  offset: u64,
  stats: &mut CodexHistoryReadStats,
) -> Result<bool, String> {
  let header = read_range(file, 0, header_guard.length)?;
  stats.guard_bytes_read += header.len() as u64;
  if <[u8; 32]>::from(Sha256::digest(&header)) != header_guard.digest {
    return Ok(false);
  }
  let tail = read_range(file, offset - tail_guard.len() as u64, tail_guard.len() as u64)?;
  stats.guard_bytes_read += tail.len() as u64;
  Ok(tail == tail_guard)
}

fn guarded_prefix_growth(
  path: &Path,
  before: &FileVersion,
  after: &FileVersion,
  guard: &PrefixGuard,
  stats: &mut CodexHistoryReadStats,
) -> Result<bool, String> {
  if crate::storage::is_compressed(path) || after.identity != before.identity || after.length <= before.length {
    return Ok(false);
  }
  let mut file = File::open(path).map_err(|err| err.to_string())?;
  guards_match(&mut file, &guard.header, &guard.tail, guard.cutoff, stats)
}

fn update_tail(tail: &mut Vec<u8>, appended: &[u8]) {
  if appended.len() >= TAIL_GUARD_BYTES {
    tail.clear();
    tail.extend_from_slice(&appended[appended.len() - TAIL_GUARD_BYTES..]);
  } else {
    tail.extend_from_slice(appended);
    let excess = tail.len().saturating_sub(TAIL_GUARD_BYTES);
    tail.drain(..excess);
  }
}

fn parse_row(
  row: &[u8],
  path: &Path,
  offset: u64,
  stats: &mut CodexHistoryReadStats,
  events_only: Option<&CodexNormalizer>,
) -> Result<CodexLine, String> {
  stats.rows_parsed += 1;
  if row.len() >= 64 * 1024
    && let Some(line) = events_only.and_then(|normalizer| normalizer.duplicate_image_output(row))
  {
    stats.duplicate_image_rows += 1;
    return Ok(line);
  }
  serde_json::from_slice(row).map_err(|err| format!("invalid Codex history at {} byte {offset}: {err}", path.display()))
}

fn normalize_record(
  line: CodexLine,
  segment: usize,
  offset: u64,
  include_native: bool,
  inherited_parent: bool,
  normalizer: &mut CodexNormalizer,
  reference: &mut SessionRef,
) -> NormalizedRecord {
  let (events, native) = if inherited_parent {
    (Vec::new(), line.into_native())
  } else {
    normalizer.normalize_with_native(line)
  };
  reference.message_count += events
    .iter()
    .filter(|event| matches!(event, AgentEvent::Message(_)))
    .count();
  NormalizedRecord {
    // The resolved lineage is ordered and scoped to one session. Its index
    // includes skipped ancestors and is unchanged by paging, appends, or
    // compression. Avoid copying a source path into every observation.
    record_id: format!("segment:{segment}:{offset}"),
    native: include_native.then_some(native),
    events,
  }
}

fn validate_versions(
  segments: &[CodexHistorySegment],
  versions: &[FileVersion],
  guards: &[PrefixGuard],
  stats: &mut CodexHistoryReadStats,
) -> Result<(), String> {
  for (index, (segment, before)) in segments.iter().zip(versions).enumerate() {
    if crate::storage::resolve_path(&segment.path) != segment.path {
      return Err("Codex history changed while reading its prefix".into());
    }
    let after = FileVersion::read(&segment.path)?;
    let valid = if crate::storage::is_compressed(&segment.path) {
      after == *before
    } else if segment.end_byte_offset.is_some() {
      after == *before || guarded_prefix_growth(&segment.path, before, &after, &guards[index], stats)?
    } else {
      after.identity == before.identity && (after == *before || after.length > before.length)
    };
    if !valid {
      return Err("Codex history changed while reading its prefix".into());
    }
  }
  Ok(())
}
