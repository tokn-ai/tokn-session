//! List entries, timeline items and inspection payloads shared by reading clients.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::borrow::Cow;
pub use tokn_session_core::{Provider, SessionHistoryStatus as HistoryStatus};
pub use tokn_session_source::{ProjectContext, SessionContext};

/// Where the committed window came from. This describes observation only.
/// A native reader can be read-only, and a storage reader can queue input.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HistorySource {
  Storage,
  Native,
}

pub mod images {
  use serde::{Deserialize, Serialize};
  /// UTF-16 offsets of one complete Markdown image node in canonical message text.
  /// JavaScript uses these host-derived ranges to bind inline images without paths.
  #[derive(Clone, Debug, Deserialize, Serialize)]
  pub struct MarkdownImageRange {
    pub start: usize,
    pub end: usize,
  }

  #[derive(Clone, Debug, Deserialize, Serialize)]
  pub struct MessageImageSummary {
    pub image_id: String,
    /// Exact source record owning this resource when its card is assembled
    /// from several tool events. Absent for ordinary message/raw source rows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_event_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub markdown_range: Option<MarkdownImageRange>,
    pub mime_type: Option<String>,
    pub name: Option<String>,
    pub availability: ImageAvailability,
  }

  #[derive(Clone, Copy, Debug, Deserialize, Serialize)]
  #[serde(rename_all = "snake_case")]
  pub enum ImageAvailability {
    Available,
    Unavailable,
  }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionOrder {
  #[default]
  Time,
  Project,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct SessionQuery {
  #[serde(default)]
  pub order: SessionOrder,
  #[serde(default)]
  pub activity: SessionActivityFilter,
  #[serde(default)]
  pub providers: Vec<Provider>,
  pub search: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionActivityFilter {
  #[default]
  All,
  NeedsInput,
  Running,
  Unread,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct ListSessionsRequest {
  #[serde(default)]
  pub query: SessionQuery,
  pub cursor: Option<String>,
  pub offset: Option<usize>,
  pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ListSessionsResponse {
  pub sessions: Vec<SessionSummary>,
  pub next_cursor: Option<String>,
  /// Providers without a published page yet. File sources become readable
  /// after their first verified batch, while discovery continues.
  pub pending_providers: Vec<Provider>,
  pub source_errors: Vec<SourceError>,
}

/// A bounded, metadata-only page of direct descendants for one session.
///
/// The sidebar loads these on demand rather than materializing an entire
/// session family in the root listing. That keeps a single unusually broad
/// delegation tree from making the initial IPC response unbounded.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ListSessionChildrenRequest {
  pub parent_session_key: String,
  pub cursor: Option<String>,
  pub offset: Option<usize>,
  pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ListSessionChildrenResponse {
  pub sessions: Vec<SessionSummary>,
  pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SourceError {
  pub provider: Provider,
  pub message: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SessionSummary {
  pub session_key: String,
  pub session_id: String,
  pub provider: Provider,
  /// Reading is safe. Wait for provider reconciliation before requesting input.
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub discovery_pending: bool,
  pub title: Option<String>,
  pub preview: Option<String>,
  pub project: Option<String>,
  pub project_order_ms: Option<i64>,
  pub project_key: Option<String>,
  pub cwd: Option<String>,
  pub updated_at_ms: Option<i64>,
  pub timestamp: Option<String>,
  pub parent_session_id: Option<String>,
  /// True only when the parent relation resolves to a canonical header in the
  /// same provider. Orphaned and cycle-broken records retain their raw parent
  /// ID but remain visible as roots.
  pub is_subagent: bool,
  pub agent_path: Option<String>,
  pub agent_nickname: Option<String>,
  pub agent_role: Option<String>,
  /// Number of direct, canonical descendants known from metadata-only
  /// discovery. It is intentionally not a runtime state or event count.
  pub child_count: usize,
  /// Whether a final reply in this session still needs acknowledgement.
  pub has_unread: bool,
  pub unread_final_count: u64,
  pub is_running: bool,
  pub has_running_descendant: bool,
  pub question_attention: QuestionAttention,
}

pub use tokn_session_engine::QuestionAttention;

#[derive(Debug, Deserialize, Serialize)]
pub struct OutstandingQuestion {
  pub event_key: String,
  pub requires_input: bool,
  pub unanswered_count: usize,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct QuestionSelectionSummary {
  pub question_id: String,
  pub option_indices: Vec<usize>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub written_answer: Option<String>,
  pub written_answer_truncated: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GoalPresentation {
  Prompt,
  Work,
  Completed {
    #[serde(skip_serializing_if = "Option::is_none")]
    duration_ms: Option<String>,
  },
}

/// One file reference in the original message, in UTF-16 code units.
/// The host retains the destination. A client can only name the recorded span.
#[derive(Debug, Deserialize, Serialize)]
pub struct MessageFileLink {
  pub start: usize,
  pub end: usize,
  pub file_id: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct TimelineItem {
  #[serde(skip_serializing_if = "Option::is_none")]
  pub goal: Option<GoalPresentation>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub model_change: Option<Box<ModelChangeSummary>>,
  /// Provider-recorded metadata for a finished final assistant reply.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub response_metadata: Option<tokn_session_core::ResponseMetadata>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub images: Option<Vec<images::MessageImageSummary>>,
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub file_links: Vec<MessageFileLink>,
  /// Recorded selections only; absent when no reply can be correlated safely.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub question_selections: Option<Vec<QuestionSelectionSummary>>,
  /// Ordered semantic children of a work group; independent of Inspector limits.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub child_keys: Option<Vec<String>>,
  /// A group containing a single visible tool and optional bookkeeping.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub single_tool_key: Option<String>,
  /// Additional visible content from the same provider prompt.
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub prompt_continuation: bool,
  /// Positional presentation slot across generation replacement. Never use
  /// this as a detail/cache identity; event_key owns that generation.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub slot_key: Option<String>,
  pub compaction: Option<Box<CompactionCardSummary>>,
  pub event_key: String,
  #[serde(rename = "type")]
  pub event_type: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub delivery: Option<String>,
  pub provider: Provider,
  pub timestamp: Option<String>,
  pub phase: Option<String>,
  pub role: Option<String>,
  pub title: String,
  pub summary: String,
  pub summary_truncated: bool,
  /// Content identity for a truncated message or a row with bound image resources.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub content_revision: Option<String>,
  pub is_hidden: bool,
  /// A routine lifecycle/configuration row or intermediate usage record that
  /// can be hidden without loading detail. Final accounting, content, unknown
  /// diagnostics, and exceptional lifecycle outcomes remain visible.
  pub is_bookkeeping: bool,
  pub is_error: Option<bool>,
  // Keep infrequent card data out of the inline footprint of every message.
  // In particular, an activity can itself include two session summaries.
  pub tool: Option<Box<ToolCardSummary>>,
  pub usage: Option<Box<UsageCardSummary>>,
  pub reasoning: Option<ReasoningCardSummary>,
  /// Aggregate metadata for a synthetic, contiguous work trajectory. The
  /// individual normalized entries remain available through the trajectory
  /// page and retain their own `event.v1.*` detail keys.
  pub trajectory: Option<Box<TrajectoryCardSummary>>,
  /// Safe historical activity metadata. A target is present only when the
  /// activity's provider-native target ID resolves to a canonical direct child
  /// of the session being viewed.
  pub agent_activity: Option<Box<AgentActivityCardSummary>>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ModelChangeSummary {
  pub previous: tokn_interaction_core::ModelIdentity,
  pub current: tokn_interaction_core::ModelIdentity,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct CompactionCardSummary {
  pub state: String,
  pub trigger: Option<String>,
  pub reason: Option<String>,
  pub has_summary: bool,
  pub summary_opaque: bool,
  pub measurements: Vec<CompactionTokenSummary>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct CompactionTokenSummary {
  pub scope: String,
  pub tokens: String,
  pub estimated: Option<bool>,
}

/// Bounded, source-neutral presentation metadata for one collapsed run of
/// historical work. Counts describe visible base-timeline entries; one tool
/// operation can therefore represent several provider source records.
///
/// Timestamp strings come only from parseable provider event timestamps in
/// source chronology. `duration_ms` is a decimal string so a renderer never
/// loses precision when a provider reports a large interval.
#[derive(Debug, Deserialize, Serialize)]
pub struct TrajectoryCardSummary {
  /// Displayed work-segment state. Earlier segments can complete while their
  /// turn continues; unknown is not evidence of a running process.
  pub status: Cow<'static, str>,
  pub event_count: usize,
  pub source_event_count: usize,
  pub reasoning_count: usize,
  pub tool_count: usize,
  /// Short display labels for up to three recent logical operations, in timeline order.
  pub tool_previews: Vec<TrajectoryToolPreview>,
  pub agent_activity_count: usize,
  pub lifecycle_count: usize,
  pub usage_count: usize,
  pub error_count: usize,
  pub unknown_count: usize,
  pub started_at: Option<String>,
  pub ended_at: Option<String>,
  pub duration_ms: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct TrajectoryToolPreview {
  pub kind: Cow<'static, str>,
  pub label: String,
  pub status: Cow<'static, str>,
}

/// Bounded presentation metadata for one historical agent-activity record.
///
/// Target navigation uses a verified direct child. Communication sender
/// navigation uses a unique canonical session in the current task tree.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AgentActivityCardSummary {
  pub kind: String,
  pub event_id: Option<String>,
  pub target_session_id: Option<String>,
  pub target_agent_path: Option<String>,
  pub target: Option<SessionSummary>,
  pub actor_session_id: Option<String>,
  pub actor_agent_path: Option<String>,
  pub actor: Option<SessionSummary>,
  pub communication: Option<AgentCommunicationCardSummary>,
}

/// Readable message bodies stay in lazy event detail, never in timeline pages.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AgentCommunicationCardSummary {
  pub has_text: bool,
  pub has_encrypted_content: bool,
  pub trigger_turn: Option<bool>,
}

/// Source-neutral token accounting for a usage event.
///
/// Token counts intentionally cross the IPC boundary as decimal strings:
/// JavaScript `number` cannot represent every `u64` exactly.
#[derive(Debug, Deserialize, Serialize)]
pub struct UsageCardSummary {
  pub kind: String,
  pub input_tokens: String,
  pub output_tokens: String,
  pub total_tokens: Option<String>,
  pub cache_read_tokens: Option<String>,
  pub cache_write_tokens: Option<String>,
  pub reasoning_tokens: Option<String>,
  pub turn_id: Option<String>,
  pub step_id: Option<String>,
}

/// Safe reasoning metadata for a collapsed event card.
///
/// Raw encrypted reasoning, signatures, and full reasoning text deliberately
/// remain out of this projection. The viewer can use the boolean flags to
/// select an appropriate disclosure state without exposing opaque payloads.
#[derive(Debug, Deserialize, Serialize)]
pub struct ReasoningCardSummary {
  pub preview: Option<String>,
  pub has_summary: bool,
  pub has_text: bool,
  pub has_encrypted_content: bool,
  pub is_redacted: bool,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ToolCardSummary {
  pub kind: String,
  pub tool_name: Option<String>,
  pub tool_call_id: Option<String>,
  /// Derived operation state, not the source record's transport phase.
  pub status: String,
  pub provider_tool_name: Option<String>,
  pub language: Option<String>,
  pub command: Option<String>,
  pub cwd: Option<String>,
  pub terminal_session_id: Option<String>,
  pub terminal_action: Option<String>,
  pub chars_len: Option<u64>,
  pub wait_ms: Option<u64>,
  pub path: Option<String>,
  /// Bound to the complete path in this operation, even if the label is truncated.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub file_id: Option<String>,
  pub query: Option<String>,
  pub url: Option<String>,
  pub task_title: Option<String>,
  pub exit_code: Option<i64>,
  pub bytes: Option<u64>,
  pub added: Option<u64>,
  pub removed: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SessionItemRequest {
  pub session_key: String,
  pub event_key: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct EventDetail {
  pub event_key: String,
  pub event: Value,
  /// Matches the summary revision for a truncated message or bound image resources.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub content_revision: Option<String>,
  pub native: Option<Value>,
  pub is_hidden: bool,
  pub tool_output: Option<ToolOutputPreview>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ToolOutputPreview {
  pub sections: Vec<ToolOutputSection>,
  pub truncated: bool,
  pub original_size_bytes: usize,
  pub source_event_key: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ToolOutputSection {
  pub label: Option<String>,
  pub text: String,
  pub format: String,
}
