use chrono::DateTime;
use serde::{Deserialize, Serialize};
pub use tokn_session_service::delivery::MessageDeliveryMode;
pub use tokn_session_service::model::{Provider as ViewerProvider, *};
pub use tokn_session_source::identity::{SessionLocator, decode_session_key, encode_session_key};

pub const DEFAULT_PAGE_LIMIT: usize = 50;
pub const MAX_PAGE_LIMIT: usize = 200;
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

/// A cheap, in-memory snapshot of the background session-index worker.
///
/// This intentionally contains counts and provider identities only. Detailed
/// error text remains part of the existing index-backed sidebar response, so
/// a status-bar poll or progress event never leaks provider paths or causes a
/// provider read.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct SessionIndexProgress {
  /// A monotonic decimal string. Keeping this as text avoids JavaScript's
  /// integer precision boundary and lets the frontend discard stale events.
  pub revision: String,
  pub is_refreshing: bool,
  pub activity: IndexActivity,
  pub catalog: CatalogIndexProgress,
  pub body: BodyIndexProgress,
  /// A scheduler-level failure category. Provider-specific readable failures
  /// remain in the existing sidebar source errors instead of this live status
  /// payload.
  pub worker_error: Option<IndexWorkerError>,
  /// Epoch milliseconds for a scheduler-selected retry, when known. `None`
  /// also represents an immediately queued manual retry.
  pub retry_at_ms: Option<i64>,
}

impl SessionIndexProgress {
  pub(crate) fn initial(body_batch_size: usize) -> Self {
    Self {
      revision: "0".to_owned(),
      is_refreshing: false,
      activity: IndexActivity::Idle,
      catalog: CatalogIndexProgress {
        scope: CatalogRefreshScope::Full,
        active_provider: None,
        discovery: None,
        processed_providers: 0,
        total_providers: ViewerProvider::ALL.len(),
        // Before the first durable catalog pass, every provider is pending.
        pending_providers: ViewerProvider::ALL.to_vec(),
        error_providers: Vec::new(),
      },
      body: BodyIndexProgress {
        active_provider: None,
        pending_jobs: 0,
        failed_jobs: 0,
        completed_in_run: 0,
        stale_in_run: 0,
        batch_size: body_batch_size,
        providers: ViewerProvider::ALL
          .into_iter()
          .map(|provider| ProviderBody {
            provider,
            in_progress: false,
            total_jobs: 0,
            completed_jobs: 0,
            pending_jobs: 0,
            failed_jobs: 0,
          })
          .collect(),
      },
      worker_error: None,
      retry_at_ms: None,
    }
  }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexActivity {
  Idle,
  Catalog,
  Body,
  WaitingForFiles,
  WaitingToRetry,
  WaitingForIndexer,
}

/// A sanitized failure from the scheduler task itself rather than a single
/// provider catalog/body job. It intentionally carries no platform error text
/// or path information across the Tauri boundary.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexWorkerError {
  RefreshFailed,
  TaskFailed,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct CatalogIndexProgress {
  /// Whether this is a complete provider discovery pass or a targeted
  /// follow-up for known changed session files. The UI uses this to describe
  /// a normal lightweight refresh without implying a full rescan.
  pub scope: CatalogRefreshScope,
  pub active_provider: Option<ViewerProvider>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub discovery: Option<FileDiscoveryProgress>,
  pub processed_providers: usize,
  pub total_providers: usize,
  /// Providers without a committed durable catalog sentinel.
  pub pending_providers: Vec<ViewerProvider>,
  /// Providers whose most recent catalog attempt failed. Detail text stays in
  /// `ListSessionsResponse.source_errors`.
  pub error_providers: Vec<ViewerProvider>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FileDiscoveryProgress {
  /// Only known once directory enumeration has completed. Files and sessions
  /// need not be one-to-one (reverts, incomplete writes, unreadable files).
  pub total_files: Option<usize>,
  pub checked_files: usize,
  pub available_sessions: usize,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogRefreshScope {
  Full,
  Targeted,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct BodyIndexProgress {
  /// At most one provider is actively loading a body job because the index
  /// scheduler has a single bounded global queue. Providers with pending jobs
  /// other than this one are queued, not concurrently loading.
  pub active_provider: Option<ViewerProvider>,
  /// Pending work after the latest observed queue reconciliation. Failed jobs
  /// remain pending and are counted again in `failed_jobs`.
  pub pending_jobs: usize,
  pub failed_jobs: usize,
  /// Successfully committed session baselines in the current bounded batch.
  pub completed_in_run: usize,
  /// Discarded attempts in the current batch, separate from completed work.
  pub stale_in_run: usize,
  pub batch_size: usize,
  pub providers: Vec<ProviderBody>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct ProviderBody {
  pub provider: ViewerProvider,
  /// This worker has started draining the provider's current queue. Stays
  /// true between commits and while other providers take a turn.
  pub in_progress: bool,
  /// Present session baselines in the current catalog, completed or queued.
  /// New/removed sessions change this total; source revisions can requeue
  /// completed work without changing the number of present sessions.
  pub total_jobs: usize,
  /// Present sessions with a durably completed baseline. Unchanged catalogs
  /// and process restarts retain these completions; discarded attempts do
  /// not contribute to the count.
  pub completed_jobs: usize,
  /// Remaining queued or retryable work. A nonzero count does not imply this
  /// provider is active; compare `BodyIndexProgress.active_provider`.
  pub pending_jobs: usize,
  /// Failed jobs are still pending and are therefore a subset of
  /// `pending_jobs`.
  pub failed_jobs: usize,
}

/// One desktop window/browser tab's short-lived cache lease. Candidates are
/// already scoped by the sidebar's project and filters; they are not reads.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SessionViewRequest {
  pub view_id: String,
  pub revision: u64,
  pub session_key: Option<String>,
  #[serde(default)]
  pub candidate_session_keys: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SessionInputStatusRequest {
  pub session_key: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionInputStatus {
  pub available: bool,
  pub message: String,
  pub max_length: usize,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub delivery_modes: Option<Vec<tokn_interaction_core::DeliveryMode>>,
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub per_input_tool_visibility: bool,
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub resume_required: bool,
  pub images_available: bool,
  pub images_stageable: bool,
  pub max_images: usize,
  pub max_image_bytes: usize,
  pub max_total_image_bytes: usize,
  pub image_mime_types: Vec<String>,
}

pub use tokn_interaction_core::admission::{
  InputDeliveryStatus, SubmitSessionInputRequest, SubmitSessionInputResponse,
};

#[derive(Debug, Serialize)]
pub(crate) struct TimelineWindow {
  pub current_model: crate::models::SessionModelState,
  pub events: Vec<TimelineItem>,
  pub next_cursor: Option<String>,
  pub previous_cursor: Option<String>,
  pub total_events: usize,
  pub history_status: HistoryStatus,
  /// Current follow failure, if the window is showing a last-good snapshot.
  pub follow_error: Option<String>,
  /// Opaque snapshot of the session's indexed attention state. The frontend
  /// acknowledges this only after React has committed the update, preventing a
  /// stale request from consuming a newer update.
  pub attention_revision: Option<String>,
  pub outstanding_questions: Vec<OutstandingQuestion>,
}

/// Acknowledges the exact attention revision represented by an accepted event
/// page. Revisions cross IPC as decimal strings so they never lose precision
/// in JavaScript.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AcknowledgeSessionAttentionRequest {
  pub session_key: String,
  pub attention_revision: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct AcknowledgeSessionAttentionResponse {
  pub changed: bool,
}

use tokn_session_service::cursor::decode_cursor;
pub(crate) use tokn_session_service::cursor::{
  decode_event_key, decode_trajectory_key, encode_event_key, encode_trajectory_key,
};
pub(crate) fn encode_list_cursor(offset: usize) -> String {
  format!("sessions.v1.{offset:x}")
}

pub(crate) fn decode_list_cursor(cursor: &str) -> Result<usize, String> {
  decode_cursor(cursor, "sessions.v1.")
}

pub(crate) fn bounded_limit(limit: Option<usize>) -> Result<usize, String> {
  let limit = limit.unwrap_or(DEFAULT_PAGE_LIMIT);
  if limit == 0 {
    return Err("limit must be greater than zero".to_string());
  }
  Ok(limit.min(MAX_PAGE_LIMIT))
}

pub(crate) fn requested_offset(
  cursor: Option<&str>,
  offset: Option<usize>,
  decode: fn(&str) -> Result<usize, String>,
) -> Result<Option<usize>, String> {
  match (cursor, offset) {
    (Some(_), Some(_)) => Err("cursor and offset cannot be used together".to_string()),
    (Some(cursor), None) => decode(cursor).map(Some),
    (None, offset) => Ok(offset),
  }
}

pub(crate) fn parse_updated_at_ms(timestamp: Option<&str>) -> Option<i64> {
  let timestamp = timestamp?.trim();
  if timestamp.is_empty() {
    return None;
  }
  timestamp
    .parse::<i64>()
    .ok()
    .or_else(|| {
      DateTime::parse_from_rfc3339(timestamp)
        .ok()
        .map(|value| value.timestamp_millis())
    })
    .filter(|value| (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(value))
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::path::PathBuf;

  #[test]
  fn session_keys_round_trip_source_identity() {
    let locator = SessionLocator {
      version: 1,
      provider: ViewerProvider::OpenCode,
      session_id: "session/a".to_string(),
      source_path: PathBuf::from("/stores/one/opencode.db"),
    };

    let key = encode_session_key(&locator).expect("key should encode");

    assert!(!key.contains("session/a"));
    assert_eq!(decode_session_key(&key).unwrap(), locator);
  }

  #[test]
  fn keys_reject_unknown_versions_and_malformed_payloads() {
    assert!(decode_session_key("session.v2.00").is_err());
    assert!(decode_session_key("session.v1.not-hex").is_err());

    let locator = SessionLocator {
      version: 2,
      provider: ViewerProvider::Pi,
      session_id: "session".to_string(),
      source_path: PathBuf::from("/tmp/session.jsonl"),
    };
    assert!(decode_session_key(&encode_session_key(&locator).unwrap()).is_err());
  }

  #[test]
  fn timestamps_retain_provider_milliseconds_and_parse_rfc3339() {
    assert_eq!(parse_updated_at_ms(Some("1787157590000")), Some(1_787_157_590_000));
    assert_eq!(
      parse_updated_at_ms(Some("2026-06-04T00:00:00Z")),
      Some(1_780_531_200_000)
    );
    assert_eq!(parse_updated_at_ms(Some("not-a-time")), None);
    assert_eq!(parse_updated_at_ms(Some("9007199254740992")), None);
  }

  #[test]
  fn provider_wire_names_match_the_frontend_contract() {
    for (provider, wire_name) in [
      (ViewerProvider::Codex, "codex"),
      (ViewerProvider::Pi, "pi"),
      (ViewerProvider::OpenCode, "opencode"),
      (ViewerProvider::ZCode, "zcode"),
      (ViewerProvider::Qoder, "qoder"),
      (ViewerProvider::Grok, "grok"),
      (ViewerProvider::WorkBuddy, "workbuddy"),
      (ViewerProvider::Dsh, "dsh"),
    ] {
      assert_eq!(serde_json::to_value(provider).unwrap(), wire_name);
      assert_eq!(
        serde_json::from_value::<ViewerProvider>(wire_name.into()).unwrap(),
        provider
      );
    }
  }

  #[test]
  fn index_progress_uses_the_snake_case_status_center_contract() {
    let progress = SessionIndexProgress::initial(8);
    let value = serde_json::to_value(progress).expect("progress should serialize");

    assert_eq!(value["revision"], "0");
    assert_eq!(value["is_refreshing"], false);
    assert_eq!(value["activity"], "idle");
    assert_eq!(value["catalog"]["scope"], "full");
    assert_eq!(serde_json::to_value(CatalogRefreshScope::Targeted).unwrap(), "targeted");
    assert_eq!(value["catalog"]["total_providers"], ViewerProvider::ALL.len());
    assert_eq!(value["catalog"]["pending_providers"][0], "codex");
    assert_eq!(value["body"]["batch_size"], 8);
    assert_eq!(value["body"]["providers"][0]["provider"], "codex");
    assert_eq!(value["body"]["providers"][0]["total_jobs"], 0);
    assert_eq!(value["body"]["providers"][0]["completed_jobs"], 0);
    assert_eq!(value["body"]["providers"][0]["pending_jobs"], 0);
    assert_eq!(value["worker_error"], serde_json::Value::Null);
    assert!(value.get("isRefreshing").is_none());
  }

  #[test]
  fn limit_is_bounded_and_cursor_cannot_mix_with_offset() {
    assert_eq!(bounded_limit(Some(MAX_PAGE_LIMIT + 1)).unwrap(), MAX_PAGE_LIMIT);
    assert!(bounded_limit(Some(0)).is_err());
    assert!(requested_offset(Some("sessions.v1.1"), Some(1), decode_list_cursor).is_err());
  }

  #[test]
  fn trajectory_keys_are_separate_from_raw_event_keys() {
    let key = encode_trajectory_key(42);
    assert_eq!(key, "trajectory.v1.2a");
    assert_eq!(decode_trajectory_key(&key).unwrap(), 42);
    assert!(decode_event_key(&key).is_err());
  }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionQuestionStatusRequest {
  pub session_key: String,
  pub question_request_id: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SessionQuestionStatus {
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub secret_question_ids: Vec<String>,
  pub available: bool,
  pub message: String,
  pub question_ids: Vec<String>,
  pub max_length: usize,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionQuestionAnswer {
  pub question_id: String,
  pub option_index: Option<usize>,
  pub text: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SubmitSessionQuestionAnswersRequest {
  pub session_key: String,
  pub question_request_id: String,
  pub request_id: String,
  pub answers: Vec<SessionQuestionAnswer>,
}
