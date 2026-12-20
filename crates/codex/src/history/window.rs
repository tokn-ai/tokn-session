//! Backward boundary discovery skips payload materialization and normalization.
//! Explicit turn starts are safe normalization boundaries. Older formats with
//! no provable boundary retain the full-reader correctness fallback.
use super::*;
use crate::records::TokenBaseline;
use crate::storage::{ReadWorkBudget, ScratchFile};
use serde::Deserialize;
use tokn_session_core::{ModelIdentity, ModelObservation, ModelOrigin};

const CHECKPOINT_ROW_BYTES: u64 = 1024 * 1024;
const HEADER_LOOKBEHIND_BYTES: u64 = 64 * 1024;

#[derive(Clone, Default)]
pub(super) struct WindowBaseline {
  pub model: Option<ModelObservation>,
  pub tokens: TokenBaseline,
}

/// Only fields that can establish state at the window boundary. Ignored
/// payloads are skipped without materializing transcript bodies or tool data.
#[derive(Default, Deserialize)]
struct BaselineProbe {
  #[serde(default, rename = "type")]
  kind: String,
  #[serde(default)]
  payload: BaselinePayload,
}

#[derive(Default, Deserialize)]
struct BaselinePayload {
  #[serde(default, rename = "type")]
  kind: String,
  model: Option<String>,
  model_provider: Option<String>,
  thread_settings: Option<ModelSettings>,
  item: Option<ItemKind>,
}

#[derive(Deserialize)]
struct ItemKind {
  #[serde(rename = "type")]
  kind: Option<String>,
}

#[derive(Default, Deserialize)]
struct ModelSettings {
  model: Option<String>,
  model_provider_id: Option<String>,
}

/// Find state immediately before the retained range. This is separate from
/// event normalization and never manufactures source rows or changes offsets.
pub(super) fn baseline(
  files: &mut [ScratchFile],
  lengths: &[u64],
  source_start: u64,
  limits: &CodexHistoryLimits,
  work: &ReadWorkBudget,
  stats: &mut CodexHistoryReadStats,
) -> Result<WindowBaseline, String> {
  let mut logical = lengths.iter().sum::<u64>();
  let mut model = None;
  let mut provider = None;
  let mut tokens = None;
  let mut reset_usage = false;
  let mut probes = CodexHistoryReadStats::default();
  for (file, length) in files.iter_mut().zip(lengths).rev() {
    logical -= length;
    let end = source_start.saturating_sub(logical).min(*length);
    if end == 0 {
      continue;
    }
    // The boundary is already known, so unavailable older model context must
    // never make opening a retained window read an unbounded tool/image row.
    let remaining = limits.max_checkpoint_bytes.saturating_sub(probes.boundary_bytes_read);
    if remaining == 0 {
      break;
    }
    let per_row = CHECKPOINT_ROW_BYTES.min(limits.max_record_bytes as u64);
    let floor = end.saturating_sub(remaining);
    let mut lines = ReverseLines::within(
      file,
      end,
      end.saturating_sub(per_row).max(floor),
      limits.max_record_bytes,
      work,
    );
    while let Some(offset) = lines.advance(&mut probes)? {
      // Only complete rows extend the probe. A settings change can follow
      // the latest usage snapshot, so keep looking for both independently.
      // After finding the model, skip older large bodies entirely.
      let lookbehind = if model.is_none() {
        per_row
      } else {
        per_row.min(HEADER_LOOKBEHIND_BYTES)
      };
      lines.lower_bound = offset.saturating_sub(lookbehind).max(floor).min(lines.position);
      stats.model_checkpoint_rows_scanned += 1;
      let row = lines.row();
      let Ok(probe) = serde_json::from_slice::<BaselineProbe>(row) else {
        continue;
      };
      let kind = (probe.kind.as_str(), probe.payload.kind.as_str());
      if tokens.is_none() {
        match kind {
          ("event_msg", "token_count") => {
            let record = serde_json::from_slice::<PayloadProbe<serde_json::Value>>(row).ok();
            tokens = record.and_then(|record| TokenBaseline::from_payload(&record.payload, reset_usage));
          }
          ("event_msg", "thread_rolled_back" | "context_compacted")
          | ("compacted", _)
          | ("response_item", "compaction" | "context_compaction") => reset_usage = true,
          ("event_msg", "item_completed")
            if probe.payload.item.as_ref().and_then(|i| i.kind.as_deref()) == Some("ContextCompaction") =>
          {
            reset_usage = true
          }
          _ => {}
        }
      }
      if model.is_some() {
        if tokens.is_some() {
          break;
        }
        continue;
      }
      let (model_id, model_provider, origin) = match kind {
        ("turn_context", _) => (probe.payload.model, None, ModelOrigin::Request),
        ("event_msg", "thread_settings_applied") => {
          let settings = probe.payload.thread_settings.unwrap_or_default();
          (settings.model, settings.model_provider_id, ModelOrigin::Selection)
        }
        ("session_meta", _) => (None, probe.payload.model_provider, ModelOrigin::Catalog),
        _ => continue,
      };
      if provider.is_none() {
        provider = model_provider.filter(|provider| !provider.trim().is_empty());
      }
      model = model_id
        .filter(|model| !model.trim().is_empty())
        .map(|model_id| (model_id, origin));
      // A per-turn observation need not repeat its provider. Do not scan the
      // entire older transcript merely to qualify it: an earlier selection
      // may belong to a different model, and an initial header can be stale.
      if model.is_some() {
        if tokens.is_some() {
          break;
        }
        lines.lower_bound = offset
          .saturating_sub(per_row.min(HEADER_LOOKBEHIND_BYTES))
          .max(floor)
          .min(lines.position);
      }
    }
    // Crossing to a parent is safe only after reaching this segment's
    // beginning. A budget cut can hide a newer setting or a usage reset.
    if (model.is_some() && tokens.is_some()) || lines.lower_bound > 0 {
      break;
    }
  }
  stats.model_checkpoint_bytes_read += probes.boundary_bytes_read;
  Ok(WindowBaseline {
    model: model.map(|(model_id, origin)| ModelObservation {
      model: ModelIdentity {
        model_provider: provider,
        model_id,
      },
      origin,
    }),
    tokens: tokens.unwrap_or_default(),
  })
}

#[derive(Default, Deserialize)]
struct Probe {
  #[serde(default, rename = "type")]
  kind: String,
  #[serde(default)]
  payload: Payload,
}

#[derive(Default, Deserialize)]
struct Payload {
  #[serde(default, rename = "type")]
  kind: String,
  turn_id: Option<String>,
  #[serde(default, rename = "turnId")]
  legacy_turn_id: Option<String>,
}

// Decode only these small fields on the candidate boundary rows. The generic
// reverse scan never needs to retain message bodies, attachments, or tool data.
#[derive(Deserialize)]
struct PayloadProbe<T> {
  payload: T,
}

#[derive(Deserialize)]
struct GoalTurnProbe {
  turn_attribution: TurnTrigger,
}

#[derive(Deserialize)]
struct TurnTrigger {
  turn_trigger: String,
}

#[derive(Deserialize)]
struct GoalMessageProbe {
  internal_chat_message_metadata_passthrough: ContentKinds,
}

#[derive(Deserialize)]
struct ContentKinds {
  content_item_kinds: [String; 1],
}

fn is_goal_message(row: &[u8]) -> bool {
  serde_json::from_slice::<PayloadProbe<GoalMessageProbe>>(row).is_ok_and(|probe| {
    probe
      .payload
      .internal_chat_message_metadata_passthrough
      .content_item_kinds[0]
      == tokn_session_core::MessageEvent::CODEX_USER_GOAL
  })
}

/// Soft targets for a prompt-based page. Always finish the execution and
/// include its dependencies, even when it exceeds either target.
#[derive(Clone, Copy, Debug)]
pub struct CodexPageTarget {
  pub decoded_bytes: u64,
  pub records: u64,
}

impl CodexPageTarget {
  pub(super) fn reached(self, decoded_bytes: u64, records: u64) -> bool {
    decoded_bytes >= self.decoded_bytes || records >= self.records
  }
}

pub(super) struct PromptTarget {
  pub before: u64,
  pub remaining: usize,
  pub paginated: bool,
  pub page: Option<CodexPageTarget>,
}

impl PromptTarget {
  fn matches(&self, kind: &str, row: &[u8]) -> bool {
    if !self.paginated {
      return kind == "user_message"
        && serde_json::from_slice::<PayloadProbe<serde_json::Value>>(row)
          .is_ok_and(|item| crate::normalize::is_legacy_prompt(&item.payload));
    }
    kind == "item_completed"
      && serde_json::from_slice::<PayloadProbe<CompletedItem>>(row)
        .is_ok_and(|item| item.payload.item.kind.as_deref() == Some("UserMessage"))
      && serde_json::from_slice::<PayloadProbe<serde_json::Value>>(row)
        .is_ok_and(|item| crate::normalize::is_canonical_prompt(&item.payload))
  }
}

#[derive(Deserialize)]
struct CompletedItem {
  item: ItemKind,
}

pub(super) fn start(
  files: &mut [ScratchFile],
  lengths: &[u64],
  turns: &mut usize,
  mut target: Option<PromptTarget>,
  max_record_bytes: usize,
  work: &ReadWorkBudget,
  stats: &mut CodexHistoryReadStats,
) -> Result<u64, String> {
  let end = lengths.iter().sum::<u64>();
  let mut logical = end;
  let mut scanned = 0;
  let mut seen_turns = 0;
  let mut boundary = None;
  let mut goal_prelude = false;
  let mut lookbehind = max_record_bytes as u64;
  for (file, length) in files.iter_mut().zip(lengths).rev() {
    logical -= length;
    let lower = if boundary.is_some() {
      length.saturating_sub(lookbehind)
    } else {
      0
    };
    let mut lines = ReverseLines::within(file, *length, lower, max_record_bytes, work);
    while let Some(offset) = lines.advance(stats)? {
      let row = lines.row();
      stats.boundary_rows_scanned += 1;
      scanned += 1;
      let probe = serde_json::from_slice::<Probe>(row);
      if let Some(start) = boundary {
        // Headers alone do not form an earlier turn. Keep a goal's authored
        // prelude attached to its execution, including across segments.
        let Ok(probe) = probe else { return Ok(start) };
        match (probe.kind.as_str(), probe.payload.kind.as_str()) {
          ("session_meta", _) => continue,
          ("event_msg", "thread_goal_updated") if goal_prelude => {
            boundary = Some(logical + offset);
            lines.limit_lookbehind(offset, lookbehind);
            continue;
          }
          ("response_item", "message") if goal_prelude && is_goal_message(row) => {
            boundary = Some(logical + offset);
            goal_prelude = false;
            lookbehind = HEADER_LOOKBEHIND_BYTES.min(max_record_bytes as u64);
            lines.limit_lookbehind(offset, lookbehind);
            continue;
          }
          _ => {}
        }
        return Ok(start);
      }
      let Ok(probe) = probe else { continue };
      // Count only displayed user items before the retained window. Raw
      // response messages include injected context on promptless executions.
      // The engine still verifies the normalized user boundary before commit.
      if let Some(target) = &mut target
        && target.remaining > 0
        && logical + offset < target.before
        && probe.kind == "event_msg"
        && target.matches(&probe.payload.kind, row)
      {
        target.remaining -= 1;
      }
      if probe.kind == "event_msg"
        && matches!(probe.payload.kind.as_str(), "task_started" | "turn_started")
        && probe
          .payload
          .turn_id
          .or(probe.payload.legacy_turn_id)
          .is_some_and(|id| !id.trim().is_empty())
      {
        seen_turns += 1;
        if seen_turns >= *turns
          && target.as_ref().is_none_or(|target| {
            target.remaining == 0
              || target
                .page
                .is_some_and(|page| page.reached(end - (logical + offset), scanned))
          })
        {
          *turns = seen_turns;
          boundary = Some(logical + offset);
          goal_prelude = serde_json::from_slice::<PayloadProbe<GoalTurnProbe>>(row)
            .is_ok_and(|probe| probe.payload.turn_attribution.turn_trigger == "goal");
          lookbehind = if goal_prelude {
            max_record_bytes as u64
          } else {
            HEADER_LOOKBEHIND_BYTES.min(max_record_bytes as u64)
          };
          lines.limit_lookbehind(offset, lookbehind);
        }
      }
    }
    if let Some(start) = boundary.filter(|_| lines.lower_bound > 0) {
      return Ok(start);
    }
  }
  // Reaching the beginning through headers means the selected turn is the
  // oldest one. Include those headers instead of offering an empty last page.
  Ok(0)
}

pub(super) fn is_turn_start(line: &CodexLine) -> bool {
  let native = line.native();
  let payload = &native["payload"];
  native["type"] == "event_msg"
    && matches!(payload["type"].as_str(), Some("task_started" | "turn_started"))
    && payload["turn_id"]
      .as_str()
      .or_else(|| payload["turnId"].as_str())
      .is_some_and(|id| !id.trim().is_empty())
}

struct ReverseLines<'a> {
  file: &'a mut File,
  position: u64,
  lower_bound: u64,
  buffer: Vec<u8>,
  row_start: usize,
  discard_partial: bool,
  first: bool,
  max_record_bytes: usize,
  work: &'a ReadWorkBudget,
}

impl<'a> ReverseLines<'a> {
  fn within(
    file: &'a mut File,
    length: u64,
    lower_bound: u64,
    max_record_bytes: usize,
    work: &'a ReadWorkBudget,
  ) -> Self {
    Self {
      file,
      position: length,
      lower_bound,
      buffer: Vec::new(),
      row_start: 0,
      discard_partial: false,
      first: true,
      max_record_bytes,
      work,
    }
  }

  // Optional preambles and headers never force loading an oversized unrelated
  // record before the selected window.
  fn limit_lookbehind(&mut self, end: u64, bytes: u64) {
    self.lower_bound = end.saturating_sub(bytes).min(self.position);
  }

  fn row(&self) -> &[u8] {
    let bytes = &self.buffer[self.row_start..];
    bytes.strip_suffix(b"\n").unwrap_or(bytes)
  }

  // Leave the current row in the read buffer until the next advance.
  fn advance(&mut self, stats: &mut CodexHistoryReadStats) -> Result<Option<u64>, String> {
    loop {
      self.work.check()?;
      self.buffer.truncate(self.row_start);
      let end = self
        .buffer
        .len()
        .saturating_sub(usize::from(self.buffer.last() == Some(&b'\n')));
      if let Some(previous) = memchr::memrchr(b'\n', &self.buffer[..end]) {
        let start = previous + 1;
        if self.buffer.len() - start > self.max_record_bytes {
          return Err("Codex history record exceeds the record size limit".into());
        }
        self.row_start = start;
        if std::mem::take(&mut self.discard_partial) {
          continue;
        }
        return Ok(Some(self.position + start as u64));
      }
      if self.position == self.lower_bound {
        // A budget boundary can bisect a row. That row is incomplete and
        // cannot establish a checkpoint; do not parse its trailing fragment.
        if self.buffer.is_empty() || self.lower_bound != 0 {
          return Ok(None);
        }
        if self.buffer.len() > self.max_record_bytes {
          return Err("Codex history record exceeds the record size limit".into());
        }
        self.row_start = 0;
        if std::mem::take(&mut self.discard_partial) {
          return Ok(None);
        }
        return Ok(Some(0));
      }
      // Grow reads for long rows, avoiding quadratic prefix copying.
      if self.buffer.len() > self.max_record_bytes {
        return Err("Codex history record exceeds the record size limit".into());
      }
      let length = (self.position - self.lower_bound)
        .min(self.buffer.len().max(64 * 1024) as u64)
        .min(self.max_record_bytes.saturating_add(1) as u64);
      self.position -= length;
      self
        .file
        .seek(SeekFrom::Start(self.position))
        .map_err(|e| e.to_string())?;
      let partial = self.buffer.len();
      self.buffer.resize(partial + length as usize, 0);
      self.buffer.copy_within(..partial, length as usize);
      self
        .file
        .read_exact(&mut self.buffer[..length as usize])
        .map_err(|e| e.to_string())?;
      stats.boundary_bytes_read += length;
      if self.first {
        self.discard_partial = self.buffer.last() != Some(&b'\n');
        self.first = false;
      }
      self.row_start = self.buffer.len();
    }
  }
}

/// Completed lifecycle items are self-contained snapshots. Only split wire
/// invocation/output records require an earlier invocation for decoding.
#[derive(Default)]
pub(super) struct Dependencies {
  calls: HashSet<String>,
  pub missing: bool,
}

impl Dependencies {
  pub fn observe(&mut self, line: &CodexLine) {
    let native = line.native();
    if native["type"] != "response_item" {
      return;
    }
    let payload = &native["payload"];
    let Some(id) = payload["call_id"].as_str() else {
      return;
    };
    match payload["type"].as_str() {
      Some("function_call" | "custom_tool_call") => {
        self.calls.insert(id.to_owned());
      }
      Some("function_call_output" | "custom_tool_call_output") => {
        self.missing |= !self.calls.contains(id);
      }
      _ => {}
    }
  }
}
