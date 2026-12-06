export type JsonValue =
  | null
  | boolean
  | number
  | string
  | JsonValue[]
  | { [key: string]: JsonValue };

export type DashboardWorkspaceError =
  | "invalid_profile" | "access_revoked" | "unavailable" | "cursor_reset" | "protocol_error" | "closed" | "busy";

export interface OpenDashboardWorkspaceRequest {
  profile_dir: string;
  port: number;
}

export interface WatchDashboardWorkspaceRequest {
  connection_id: string;
  after: number;
}

export interface InspectDashboardWorktreeRequest {
  connection_id: string;
  job: string;
  state_dir?: string;
}

export type DashboardWorktreeInspectionError = DashboardWorkspaceError | "not_local_runner" | "invalid_state_dir";

export interface DashboardLocalWorktree {
  job: string;
  task: string;
  checkout_path: string;
  status: "missing" | "unavailable" | "detached" | "changed" | "active" | "dirty" | "ready" | "safe_to_clean_up";
  checkout_branch: string | null;
  checkout_head: string | null;
  cleanup_reason: string;
  safe_to_clean_up: boolean;
}

export interface OpenedDashboardWorkspace {
  connection_id: string;
  snapshot: DashboardWorkspaceSnapshot;
}

export interface DashboardWorkspaceSnapshot {
  project_id: string;
  member_id: string;
  revision: number;
  board_revision: number;
  brief: string;
  members: DashboardWorkspaceMember[];
  tasks: DashboardWorkspaceTask[];
  jobs: DashboardWorkspaceJob[];
  prepared_worktrees: DashboardWorkspacePreparedWorktree[];
  reviews: DashboardWorkspaceReview[];
  artifacts: DashboardWorkspaceArtifact[];
  attention: DashboardWorkspaceAttentionItem[];
  integration_completions?: DashboardIntegrationCompletion[];
}

export interface DashboardWorkspaceAttentionItem {
  kind: "worker_needs_input" | "task_blocker" | "worktree_missing" | "job_failed" | "job_stopped"
    | "job_unavailable" | "job_report_stale" | "ci_failing" | "open_review" | "review_unobserved" | "integration_pending";
  task: string;
  job: string | null;
  blocker: string | null;
  review: DashboardReviewPin | null;
  integration?: DashboardIntegrationPin;
}

export interface DashboardWorkspaceMember {
  id: string;
  name: string;
  owner: boolean;
}

export interface DashboardWorkspaceTask {
  id: string;
  assignee: string;
  prompt: string;
  completed: boolean;
}

export const DASHBOARD_DISPATCH_PROVIDERS = ["grok", "opencode", "pi", "codex", "zcode", "qoder", "dsh"] as const;
export type DashboardDispatchProvider = typeof DASHBOARD_DISPATCH_PROVIDERS[number];

export type DashboardDispatchCheckout =
  | { kind: "prepared"; revision: number }
  | { kind: "local"; path: string; base: string; remote?: string };

export interface DashboardDispatchSelection {
  task: string;
  provider: DashboardDispatchProvider;
  board_revision: number;
  checkout: DashboardDispatchCheckout;
}

export interface DashboardDispatchPreviewRequest {
  connection_id: string;
  selection: DashboardDispatchSelection;
  state_dir?: string;
}

export interface DashboardDispatchPreview {
  task: string;
  assignee: string;
  provider: DashboardDispatchProvider;
  board_revision: number;
  request_id: string;
  preparation_revision: number | null;
  repository: string | null;
  checkout_path: string;
  branch: string | null;
  head: string;
  base_ref: string;
  base_head: string;
  dirty: boolean;
}

export interface DashboardDispatchRequest {
  connection_id: string;
  task: string;
  request_id: string;
  state_dir?: string;
}

export interface DashboardDispatchStatus {
  task: string;
  request_id: string;
  job: string | null;
  approval_saved: boolean;
  project: "not_admitted" | "admitted" | "unavailable";
  worker: "not_checked" | "not_found" | "unavailable" | "confirmed";
}

export type DashboardDispatchError = DashboardWorkspaceError | "not_local_runner" | "invalid_state_dir" | "dispatch_changed" | "dispatch_unassigned"
  | "dispatch_target_unavailable" | "dispatch_request_unavailable" | "dispatch_unconfirmed" | "dispatch_observer_unavailable";

export interface DashboardPrivateCoordinator {
  coordinator_id: string;
  provider: string;
  status: "pending" | "ready" | "unavailable";
  tools_enabled: boolean;
}

export interface DashboardCoordinatorConversationRequest {
  connection_id: string;
  coordinator_id: string;
}

export interface DashboardCoordinatorConversation {
  coordinator_id: string;
  request_id: string;
  session: Pick<SessionSummary, "session_id" | "provider" | "title" | "is_running">;
  timeline: {
    events: Pick<EventSummary, "event_key" | "type" | "timestamp" | "role" | "title" | "summary" | "summary_truncated" | "is_bookkeeping">[];
    has_earlier: boolean;
    total_events: number;
  };
}

export interface DashboardCoordinatorConversationWatchRequest extends DashboardCoordinatorConversationRequest {
  watch_id: string;
}

export type DashboardCoordinatorConversationUpdate =
  | { type: "snapshot"; conversation: DashboardCoordinatorConversation | null; refresh_interactions: boolean }
  | { type: "stale" };

export const DASHBOARD_COORDINATOR_PROVIDERS = ["grok", "opencode"] as const;
export type DashboardCoordinatorProviderName = typeof DASHBOARD_COORDINATOR_PROVIDERS[number];

export interface DashboardCoordinatorStartSelection {
  provider: DashboardCoordinatorProviderName;
  checkout_path: string;
  base: string;
  remote?: string;
  tools_enabled: boolean;
  board_revision: number;
}

export interface DashboardCoordinatorStartPreview {
  request_id: string;
  provider: DashboardCoordinatorProviderName;
  tools_enabled: boolean;
  board_revision: number;
  repository: string | null;
  checkout_path: string;
  branch: string | null;
  head: string;
  base_ref: string;
  base_head: string;
  dirty: boolean;
}

export interface DashboardCoordinatorStartIntent {
  request_id: string;
  first_message: string;
}

export interface DashboardCoordinatorStartStatus {
  request_id: string;
  preview: DashboardCoordinatorStartPreview;
  status: "previewed" | "reserved" | "pending" | "ready" | "unavailable";
}

export type DashboardCoordinatorStartError = DashboardCoordinatorError | "coordinator_start_conflict" | "coordinator_start_changed"
  | "coordinator_start_target_unavailable";

export interface DashboardCoordinatorTaskIntent {
  coordinator_id: string;
  task: string;
  board_revision: number;
  request_id: string;
  outcome: string;
}

export interface DashboardCoordinatorTaskStatusRequest {
  connection_id: string;
  coordinator_id: string;
  request_id: string;
}

export interface DashboardCoordinatorTaskReceipt {
  coordinator_id: string;
  request_id: string;
  status: "accepted" | "not_sent" | "pending" | "unknown";
}

export type DashboardCoordinatorError = DashboardWorkspaceError | "coordinator_unavailable" | "coordinator_changed"
  | "coordinator_task_changed" | "invalid_coordinator_outcome" | "coordinator_request_unavailable"
  | "coordinator_unconfirmed" | "coordinator_incompatible" | "invalid_state_dir";

export interface DashboardWorkspaceJob {
  id: string;
  task: string;
  owner: string;
  provider: string;
  target: DashboardWorkspaceTarget;
  preparation_revision: number | null;
  observed_at: number | null;
  report_stale: boolean;
  observation: {
    status: "starting" | "running" | "idle" | "stopping" | "stopped" | "failed" | "unavailable";
    worktree: "clean" | "dirty" | "changed" | "missing" | "unavailable";
    needs_input: boolean;
    has_session: boolean;
    head: string | null;
  } | null;
}

export interface DashboardWorkspaceTarget {
  repository: string | null;
  branch: string | null;
  head: string;
  base_ref: string;
  base_head: string;
  dirty: boolean;
}

export interface DashboardWorkspacePreparedWorktree {
  task: string;
  owner: string;
  target: DashboardWorkspaceTarget;
  revision: number;
  verified_at: number;
  linked_job: string | null;
}

export interface DashboardWorkspaceReview {
  job: string;
  link: DashboardWorkspaceReviewLink;
  epoch: number;
  evidence: DashboardWorkspaceReviewStatus | null;
  pending_feedback: number;
}

export interface DashboardWorkspaceReviewLink {
  repository: string;
  number: number;
  base_branch: string;
  head_branch: string;
}

export interface DashboardWorkspaceReviewStatus {
  base_sha: string;
  head_sha: string;
  ci: "pending" | "failing" | "passing" | "none" | "unknown";
  failure_diagnostics?: {
    checks: DashboardWorkspaceCiFailure[];
    omitted_count: number;
  };
  open: boolean;
  draft: boolean;
  merged: boolean;
  merge_commit?: string;
}

export type DashboardReviewReadError =
  | DashboardWorkspaceError | "review_unavailable" | "review_changed" | "forge_unavailable" | "cancelled";

export interface CancelDashboardReviewReadRequest {
  connection_id: string;
  request_id: string;
}

export interface DashboardReviewHistoryRequest extends CancelDashboardReviewReadRequest {
  job: string;
}

export interface DashboardReviewPin {
  epoch: number;
  base_sha: string;
  head_sha: string;
}

export interface DashboardIntegrationPin extends DashboardReviewPin {
  job: string;
  merge_commit: string;
}

export interface DashboardIntegrationSelection {
  task: string;
  board_revision: number;
  pin: DashboardIntegrationPin;
  link: DashboardWorkspaceReviewLink;
}

export interface DashboardIntegrationRequest {
  request_id: string;
  selection: DashboardIntegrationSelection;
}

export interface DashboardIntegrationPreview {
  request: DashboardIntegrationRequest;
  worktree: {
    owner: string;
    provider: string;
    target: DashboardWorkspaceTarget;
    preparation_revision: number | null;
    observed_head: string | null;
    status: NonNullable<DashboardWorkspaceJob["observation"]>["worktree"] | null;
  };
}

export interface DashboardIntegrationCompletion {
  task: string;
  completed_by: string;
  completed_by_name: string;
  link: DashboardWorkspaceReviewLink;
  integration: DashboardIntegrationPin;
}

export type DashboardIntegrationError = DashboardReviewReadError
  | "integration_changed" | "integration_not_assignee" | "integration_unavailable" | "integration_unconfirmed" | "integration_wrong_parent";

export type DashboardReviewAction = "approve" | "squash_merge";

export interface DashboardReviewActionTarget {
  job: string;
  pin: DashboardReviewPin;
  action: DashboardReviewAction;
  link: DashboardWorkspaceReviewLink;
}

export interface DashboardReviewActionRequest extends DashboardReviewActionTarget {
  request_id: string;
}

export interface DashboardReviewActionPreview extends DashboardReviewActionRequest {
  github_account: string;
}

export interface DashboardReviewActionReceipt extends DashboardReviewActionRequest {
  status: "unknown" | "not_sent" | "approved" | "merged" | "pending" | "queued" | "wrong_parent";
  review_id: number | null;
  merge_commit: string | null;
  merge_parent: string | null;
  shared_review_published: boolean;
}

export type DashboardReviewActionError = DashboardReviewReadError
  | "invalid_state_dir" | "review_action_account_changed" | "review_action_unavailable" | "review_action_unconfirmed";

export type DashboardReviewFeedbackError = DashboardWorkspaceError | "invalid_feedback" | "feedback_rejected"
  | "review_changed" | "review_unavailable" | "forge_unavailable";

export interface DashboardReviewFeedbackStatusRequest {
  connection_id: string;
  job: string;
  request_id: string;
  pin: DashboardReviewPin;
}

export interface DashboardSendReviewFeedbackRequest extends DashboardReviewFeedbackStatusRequest {
  note: string;
  route_to_worker: boolean;
}

export interface DashboardReviewFeedbackReceipt extends DashboardReviewPin {
  job: string;
  id: string;
  route_to_worker: boolean;
  historical: boolean;
  delivery: "pending" | "claimed" | "delivered" | "not_sent" | "uncertain";
}

export interface InspectDashboardReviewRequest extends DashboardReviewHistoryRequest {
  pin: DashboardReviewPin;
}

export interface DashboardReviewRevision {
  epoch: number;
  evidence: DashboardWorkspaceReviewStatus;
}

export interface DashboardReviewHistory {
  job: string;
  link: DashboardWorkspaceReviewLink;
  current_epoch: number;
  revisions: DashboardReviewRevision[];
}

type DashboardReviewSide = "left" | "right";
type DashboardReviewAnchor =
  | { kind: "current"; side: DashboardReviewSide; line: number; start_side?: DashboardReviewSide | null; start_line?: number | null }
  | { kind: "historical"; line: number; start_line?: number | null }
  | { kind: "unavailable" };

export interface DashboardInlineReviewComment {
  id: string;
  path: string;
  author: string | null;
  body: string;
  reply_to: string | null;
  anchor: DashboardReviewAnchor;
}

export interface DashboardReviewDocument {
  job: string;
  link: DashboardWorkspaceReviewLink;
  current_epoch: number;
  revision: DashboardReviewRevision;
  diff: string;
  discussion: {
    observed_base_sha: string;
    observed_head_sha: string;
    diff_source: "pull_request" | "compare";
    comments: DashboardInlineReviewComment[];
  };
}

export interface DashboardWorkspaceCiFailure {
  source: "check_run" | "commit_status";
  label: string;
  conclusion: "failure" | "error" | "cancelled" | "action_required" | "startup_failure" | "stale" | "timed_out";
}

export interface DashboardWorkspaceArtifact {
  id: string;
  task: string;
  title: string;
  author: string;
  revision: number;
  latest_decision: { outcome: "accepted" | "superseded" } | null;
}

/** A remembered encryption identity; readable names never replace its pin. */
export interface HubMachineSelection {
  kind: "hub";
  hub_url: string;
  host_id: string;
}

export interface SshMachineSelection {
  kind: "ssh";
  alias: string;
}

export type MachineSelection = { kind: "local" } | HubMachineSelection | SshMachineSelection;

/** Network path inside a Hub connection, independent of viewer lifecycle. */
export interface TransportState {
  kind: "direct" | "relay";
  reason?: string;
}

/** Navigation metadata only. Encryption identities stay in device storage. */
export interface MachinePreferences {
  version: 1;
  selected_machine: MachineSelection | null;
  hub_urls: string[];
  ssh_aliases?: string[];
}

/** Display defaults owned by this viewing device, never by a session host. */
export interface ViewerPreferences {
  version: 1;
  sidebar_order: SessionOrder;
  background_updates_scope: BackgroundUpdatesScope;
  background_update_level: BackgroundUpdateLevel;
  conversation_update_level: ConversationUpdateLevel;
  show_lifecycle: boolean;
}

/** Native viewing-device configuration, independent of the selected machine. */
export interface DevicePreferencesSnapshot {
  version: 1;
  revision: number;
  viewer_preferences: ViewerPreferences;
  machine_preferences: MachinePreferences;
}

/** Ordered updates within this desktop app, shared across its native windows. */
export interface NativePreferenceUpdate<T> {
  revision: number;
  write_id: string;
  preferences: T;
}

export interface InitializeDevicePreferencesRequest {
  viewer_preferences: ViewerPreferences | null;
  machine_preferences: MachinePreferences | null;
}

export interface SavedHubHost {
  host_id: string;
  host_public_key: string;
  machine_address?: string;
  name?: string;
  discovery_group?: DiscoveryGroup;
}

/** A group reference learned from an authenticated machine pairing. */
export interface DiscoveryGroup {
  namespace: string;
  secret_digest: string;
}

/** Discovery candidates require their own machine pairing before use. */
export interface DiscoveredMachine {
  host_id: string;
  name: string;
  online: boolean;
  machine_address?: string;
}

export interface DiscoveryResult extends DiscoveryGroup {
  machines: DiscoveredMachine[];
  retired?: boolean;
}

/** Advisory Hub connector presence; never a saved identity or authorization. */
export interface PresenceRequest {
  host_ids: string[];
}

export interface MachinePresence {
  host_id: string;
  online: boolean;
  connector_version?: string;
}

export interface PresenceResult {
  machines: MachinePresence[];
}

/** Public Hub routing metadata. It deliberately contains no encryption key. */
export interface ResolvedMachine {
  host_id: string;
  machine_address: string;
  name: string;
  online: boolean;
}

/** Availability of the viewer's local translation engine. */
export interface TranslationStatus {
  available: boolean;
  reason: string | null;
}

export type TranslationRecovery = "translation_settings";

/** Native failures may offer a local recovery action without inferring one from text. */
export interface TranslationFailure {
  message: string;
  recovery: TranslationRecovery | null;
}

export interface TranslateTextRequest {
  request_id: string;
  texts: string[];
  target_language: "zh-Hans";
}

export interface TranslateTextResponse {
  texts: string[];
}

export const PROVIDERS = ["codex", "pi", "opencode", "zcode", "qoder", "grok", "workbuddy", "dsh"] as const;

export type ViewerProvider = (typeof PROVIDERS)[number];

export type EventType =
  | "session_started"
  | "provider_changed"
  | "session_settings_applied"
  | "model_changed"
  | "message"
  | "reasoning"
  | "compaction"
  | "goal_updated"
  | "agent_activity"
  | "question_request"
  | "question_reply"
  | "tool_call"
  | "lifecycle"
  | "usage"
  | "metadata"
  | "error"
  | "unknown"
  /** A projected whole-turn timeline entry with lazily loaded source events. */
  | "trajectory";

export type EventPhase = "started" | "delta" | "updated" | "finished";
export type MessageRole = "user" | "assistant" | "system" | "tool" | "unknown";

export type ToolKind =
  | "code_execution"
  | "shell"
  | "terminal"
  | "file_read"
  | "file_write"
  | "file_edit"
  | "search"
  | "web"
  | "task"
  | "unknown";

export type ToolOperationStatus = "pending" | "running" | "completed" | "failed";

export interface ToolCardSummary {
  kind: ToolKind | string;
  tool_name: string | null;
  tool_call_id: string | null;
  /** Derived operation state; absent only when connected to an older backend. */
  status?: ToolOperationStatus | string;
  provider_tool_name?: string | null;
  language?: string | null;
  command: string | null;
  cwd: string | null;
  terminal_session_id?: string | null;
  terminal_action?: "send" | "wait" | string | null;
  chars_len?: number | null;
  wait_ms?: number | null;
  path: string | null;
  query: string | null;
  url: string | null;
  task_title: string | null;
  exit_code: number | null;
  bytes: number | null;
  added: number | null;
  removed: number | null;
}

/**
 * Token counters cross IPC as decimal strings so Rust u64 values retain their
 * exact value in a JavaScript renderer.
 */
export interface UsageCardSummary {
  kind: string;
  input_tokens: string;
  output_tokens: string;
  total_tokens: string | null;
  cache_read_tokens: string | null;
  cache_write_tokens: string | null;
  reasoning_tokens: string | null;
  turn_id: string | null;
  step_id: string | null;
}

/** Safe presentation metadata only; detailed reasoning stays behind event detail. */
export interface ReasoningCardSummary {
  preview: string | null;
  has_summary: boolean;
  has_text: boolean;
  has_encrypted_content: boolean;
  is_redacted: boolean;
}

export type ToolOutputFormat = "text" | "json";

export interface ToolOutputSection {
  label: string | null;
  text: string;
  format: ToolOutputFormat;
}

export interface ToolOutputPreview {
  sections: ToolOutputSection[];
  truncated: boolean;
  original_size_bytes: number;
  source_event_key: string;
}

export type SessionHistoryStatus =
  | "complete"
  | "filtered_subagent"
  | "subagent_body_unavailable";

export interface SessionSummary {
  session_key: string;
  session_id: string;
  parent_session_id: string | null;
  /** True only when the source-neutral parent link resolved safely. */
  is_subagent: boolean;
  provider: ViewerProvider;
  title: string | null;
  preview: string | null;
  latest_assistant_preview?: string | null;
  project: string | null;
  project_order_ms?: number | null;
  project_key?: string | null;
  cwd: string | null;
  updated_at_ms: number | null;
  timestamp: string | null;
  agent_path: string | null;
  agent_nickname: string | null;
  agent_role: string | null;
  /** Direct descendants discovered from headers; this is not runtime status. */
  child_count: number;
  /** Null for metadata-only listings; event pages provide total_events. */
  message_count: number | null;
  event_count: number | null;
  history_status: SessionHistoryStatus | null;
  /** True when this session has a visible message the viewer has not opened. */
  has_unread: boolean;
  /** Legacy compatibility field; ignored. New servers always return false. */
  has_unread_descendant?: boolean;
  /** Additive fields: older remote hosts still expose the boolean indicator. */
  unread_final_count?: number;
  /** Legacy compatibility field; ignored. New servers always return zero. */
  unread_descendant_count?: number;
  is_running?: boolean;
  has_running_descendant?: boolean;
  question_attention?: { required_count: number; available_count: number };
}

export type SessionOrder = "time" | "project";

export interface RegisteredProject {
  project_id: string;
  group_key: string;
  folder_path: string;
  name: string;
  created_at_ms: number;
  available: boolean;
  origin?: "manual" | "discovered";
  discovery_state?: "present" | "absent" | "unknown";
  unavailable_reason?: string | null;
}

export interface ProjectWorkspaceSnapshot {
  available: boolean;
  unavailable_reason: string | null;
  projects: RegisteredProject[];
}

export interface RegisterProjectRequest { folder_path: string; name?: string | null }
export interface CreateProjectSessionRequest {
  request_id: string; project_id: string; prompt: string; image_ids?: string[];
  provider?: RpcProvider; runtime_profile_id?: string | null; runtime_revision?: number | null;
  runtime_plan_id?: string | null;
  model?: SessionCreationModelSelection | null;
}
export interface ListSessionCreationModelsRequest extends SessionCreationSelection { project_id: string }
export interface SessionCreationModels {
  models: ModelChoice[]; catalog_revision: string | null; reason: string | null;
  runtime_profile_id: string | null; runtime_revision: number | null;
  runtime_plan_id?: string | null;
}
export interface SessionCreationModelSelection {
  model_provider: string | null; model_id: string; catalog_revision: string;
  runtime_profile_id?: string | null; runtime_revision?: number | null;
  runtime_plan_id?: string | null;
}
export interface SessionCreationRuntime { profile_id: string; revision: number; name: string; available: boolean; reason: string | null; runtime_plan_id?: string | null }
export interface SessionCreationProvider {
  provider: RpcProvider; available: boolean; reason: string | null; supports_images: boolean;
  default_profile_id: string | null; runtimes: SessionCreationRuntime[];
  runtime_plan_id?: string | null;
}
export interface SessionCreationOptions { project_id: string; providers: SessionCreationProvider[] }
export interface SessionCreationSelection { provider: RpcProvider; runtime_profile_id?: string | null; runtime_revision?: number | null; runtime_plan_id?: string | null }
export interface SessionCreationError { message: string; may_have_started: boolean }
export type ManagedSessionStatus = "starting" | "running" | "idle" | "stopping" | "stopped" | "failed";
export interface ManagedSessionDialog {
  dialog_id: string;
  kind: string;
  title: string;
  message: string | null;
  options: string[];
  initial_value: string | null;
}
export interface ManagedSessionSnapshot {
  revision: number;
  request_id: string;
  project_id: string;
  provider: string;
  status: ManagedSessionStatus;
  session_id: string | null;
  session_key: string | null;
  session: SessionSummary | null;
  message: string | null;
  /** A provider turn failure can leave its RPC process healthy and idle. */
  last_turn_error?: string | null;
  pending_dialog: ManagedSessionDialog | null;
  creation_input_state?: "not_attempted" | "uncertain" | "accepted" | "rejected" | null;
  creation_phase?: "admitted" | "native_create_uncertain" | "native_known" | "first_input_uncertain" | "history_pending" | "ready" | "failed" | null;
}
export interface ManagedSessionRequest { request_id?: string | null; session_key?: string | null }
export interface ManagedSessionDialogResponse {
  request_id: string;
  dialog_id: string;
  value?: string | null;
  confirmed?: boolean | null;
  cancelled: boolean;
}

export type SessionActivityFilter = "all" | "needs_input" | "running" | "unread";

export interface SessionListQuery {
  order?: SessionOrder;
  activity?: SessionActivityFilter;
  providers?: ViewerProvider[];
  search?: string;
}

export interface SessionInputStatusRequest {
  session_key: string;
}

export type SessionTransport = "rpc" | "desktop";
export interface SessionControlRequest { session_key: string }
export interface SetSessionControlRequest extends SessionControlRequest {
  request_id: string;
  transport: SessionTransport;
}
export interface CancelSessionTurnRequest extends SessionControlRequest { request_id: string }
export interface SessionControlStatus {
  session_key: string;
  provider: ViewerProvider;
  transport: SessionTransport;
  can_select: boolean;
  can_cancel: boolean;
  is_running?: boolean;
  live_output?: SessionLiveOutput;
  available: boolean;
  message: string;
  runtime_id: string | null;
  instance_id: string | null;
}

export interface SessionLiveOutput {
  prompt_id: string;
  parts: { kind: "text" | "reasoning" | "tool"; text: string; status?: string }[];
  truncated: boolean;
}

export interface SessionInteractionQuestion {
  question_id: string;
  prompt: string;
  options: { label: string; description: string | null }[];
  allows_free_text: boolean;
  allows_option_notes: boolean;
  is_secret: boolean;
  multiple: boolean;
}
export type SessionPermissionDecision = "allow_once" | "deny";
export interface SessionInteraction {
  interaction_id: string;
  kind: "question" | "permission" | "confirm" | "select" | "input" | "editor";
  title: string;
  details: string | null;
  response_pending: boolean;
  questions: SessionInteractionQuestion[];
  permission_decisions: SessionPermissionDecision[];
}
export interface SessionInteractionsResponse {
  session_key: string;
  runtime_id: string | null;
  instance_id: string | null;
  interactions: SessionInteraction[];
}
export type SessionInteractionResponse =
  | { type: "answers"; answers: { question_id: string; answers: string[]; custom?: string }[] }
  | { type: "permission"; decision: SessionPermissionDecision }
  | { type: "reject" };
export interface RespondSessionInteractionRequest {
  session_key: string;
  request_id: string;
  runtime_id: string;
  instance_id: string;
  interaction_id: string;
  response: SessionInteractionResponse;
}

export interface ModelIdentity {
  model_provider: string | null;
  model_id: string;
  display_name: string | null;
}

export interface SessionModelState {
  model: ModelIdentity | null;
  source: "live" | "recorded" | "catalog" | "unknown";
  revision: string;
}

export interface SessionModelStatusRequest { session_key: string }
export interface SessionModelStatus {
  state: SessionModelState;
  can_select: boolean;
  can_list: boolean;
  reason: string | null;
  runtime_generation: string | null;
  updates_pi_default: boolean;
  /** Omitted by older hosts; draft model selection then remains read-only. */
  supports_model_input?: boolean;
  /** A choice stays with its message, including active guidance and queued input. */
  model_input_mode?: "per_input";
}
export interface ModelChoice { model: ModelIdentity; supports_images: boolean }
export interface ListSessionModelsResponse { status: SessionModelStatus; models: ModelChoice[] }
export interface MessageModelSelection {
  model_provider: string | null;
  model_id: string;
  expected_revision: string;
  runtime_generation: string | null;
  model_input_mode?: "per_input";
}
export interface MessageModelResult {
  outcome: "unchanged" | "applied" | "ignored_while_running";
  state: SessionModelState;
}

export interface SessionInputStatus {
  available: boolean;
  message: string;
  /** Sending will start the saved managed process before delivering text. */
  resume_required?: boolean;
  /** Maximum number of Unicode code points in one message. */
  max_length: number;
  /** Omitted by older hosts, which must remain text-only. */
  images_available?: boolean;
  /** Upload staging is independent of the current model's image support. */
  images_stageable?: boolean;
  max_images?: number;
  max_image_bytes?: number;
  max_total_image_bytes?: number;
  image_mime_types?: string[];
  /** Omitted by older hosts, which keep the existing Send action. */
  delivery_modes?: SessionInputDeliveryMode[];
}

export type SessionInputDeliveryMode = "start" | "guide" | "queue" | "prompt";

export interface SubmitSessionInputRequest {
  session_key: string;
  request_id: string;
  text: string;
  image_ids?: string[];
  model_selection?: MessageModelSelection;
  delivery?: SessionInputDeliveryMode;
}

export interface SessionInputReceiptHandle {
  session_key: string;
  request_id: string;
  fingerprint: number[];
}

export interface SubmitSessionInputResponse {
  request_id: string;
  status: "accepted" | "not_sent" | "unknown" | "pending";
  message: string;
  model_result?: MessageModelResult;
}

export interface ListSessionsRequest {
  query: SessionListQuery;
  cursor?: string;
  offset?: number;
  limit?: number;
}

export interface SourceError {
  provider: ViewerProvider;
  message: string;
}

export interface ListSessionsResponse {
  sessions: SessionSummary[];
  next_cursor: string | null;
  source_errors: SourceError[];
  /** Selected provider catalogs that have not completed their first durable index pass. */
  pending_providers: ViewerProvider[];
}

export interface ListSessionChildrenRequest {
  parent_session_key: string;
  cursor?: string;
  offset?: number;
  limit?: number;
}

export interface ListSessionChildrenResponse {
  sessions: SessionSummary[];
  next_cursor: string | null;
}

export interface OpenSessionListRequest {
  subscription_id: string;
  query?: SessionListQuery;
  parent_session_key?: string;
  offset?: number;
  limit: number;
  /** Last cutoff applied to this list. */
  since?: string;
}

export interface SessionListEntry {
  session: SessionSummary;
  /** Content revision of the session summary visible to this viewer. */
  revision: string;
}

export interface SessionListUpdate {
  subscription_id: string;
  base_cursor: string | null;
  synced_through: string;
  sessions: SessionListEntry[];
  removed_keys: string[];
  next_cursor: string | null;
  pending_providers: ViewerProvider[];
  source_errors: SourceError[];
}

/**
 * Metadata-only signal emitted after a durable sidebar index refresh.
 * The keys identify only sessions with newly eligible visible messages; they
 * let an already open matching timeline refresh without disturbing one that
 * belongs to an unrelated provider or source.
 */
export interface SessionIndexChangedEvent {
  catalog_refresh_required?: boolean;
  updated_session_keys?: string[];
  changed: boolean;
  attention_session_keys: string[];
}

export type RelayMode = "automatic" | "external" | "local";
export interface RelaySettings { mode: RelayMode; endpoint: string; include_native: boolean; }
export interface RelayStatus {
  settings: RelaySettings;
  active_endpoint: string | null;
  phase: "local" | "starting" | "connecting" | "live" | "reconnecting" | "retrying" | "failed";
  native: boolean;
  error: string | null;
}

/** Machine-owned metadata, never viewer preferences or pairing credentials. */
export interface MachineSettingsSnapshot {
  version: 1;
  reader: { status: RelayStatus; editable: boolean; edit_reason: string | null };
  sources: {
    provider: ViewerProvider;
    locations: { path: string; kind: "directory" | "database"; exists: boolean }[];
    error: string | null;
  }[];
  sources_editable: boolean;
  sources_edit_reason: string | null;
  hosting: { available: boolean; editable: boolean; reason: string | null };
}
export interface RelayChange { session_key: string | null; reset: boolean; }

export type RuntimeKind = "pi" | "reader" | "hosting" | "hub_connection" | "background_api" | "background_connector";
export interface RuntimeInfo {
  runtime_id: string;
  instance_id: string;
  name: string;
  kind: RuntimeKind;
  execution_kind: "subprocess" | "embedded" | "external";
  ownership: "daemon" | "viewer" | "external";
  status: string;
  pid: number | null;
  started_at_ms: number | null;
  session_key: string | null;
  session_id: string | null;
  project_id: string | null;
  working_directory: string | null;
  endpoint: string | null;
  detail: string | null;
  last_error: string | null;
  can_restart: boolean;
  restart_disabled_reason: string | null;
}
/** Older Viewer hosts report their own managed runtimes as "viewer". */
export function canRestartRuntime(runtime: RuntimeInfo): boolean {
  return runtime.can_restart && (runtime.ownership === "daemon" || runtime.ownership === "viewer");
}
export interface RuntimeInventory { version: 1; runtimes: RuntimeInfo[]; }
export interface RuntimeRestartRequest { request_id: string; runtime_id: string; expected_instance_id: string; }
export interface RuntimeRestartResponse { request_id: string; runtime_id: string; message: string; }

export type RpcProvider = "codex" | "pi" | "open_code" | "zcode" | "qoder" | "grok" | "dsh";
export type RpcRuntimeMode = "managed" | "attached";
export interface RpcRuntimeProfile {
  profile_id: string;
  name: string;
  provider: RpcProvider;
  mode: RpcRuntimeMode;
  executable: string | null;
  arguments: string[];
  working_directory: string | null;
  endpoint: string | null;
  environment_keys: string[];
  credential_kind: "bearer" | "basic" | null;
  is_default: boolean;
}
export type RpcRuntimeCredentials = { type: "none" } | { type: "bearer"; token: string } | { type: "basic"; username: string; password: string };
export interface RpcRuntimeProfileInput {
  profile_id: string | null;
  name: string;
  provider: RpcProvider;
  mode: RpcRuntimeMode;
  executable: string | null;
  arguments: string[];
  working_directory: string | null;
  endpoint: string | null;
  environment: Record<string, string> | null;
  credentials: RpcRuntimeCredentials | null;
  is_default: boolean;
}
export interface RpcRuntimeProfilesSnapshot { version: 1; revision: number; profiles: RpcRuntimeProfile[]; }
export interface SaveRpcRuntimeProfileRequest { expected_revision: number; profile: RpcRuntimeProfileInput; }
export interface DeleteRpcRuntimeProfileRequest { expected_revision: number; profile_id: string; }
export interface RpcRuntimeProfileValidation {
  valid: boolean;
  issues: { field: string; message: string }[];
  executable_exists: boolean | null;
  working_directory_exists: boolean | null;
}
export type RpcOperation = "metadata" | "state" | "models" | "message" | "steer" | "guide" | "queue" | "cancel_turn" | "respond" | "pending_interactions";
export interface RpcRuntimeInfo {
  runtime_id: string;
  instance_id: string;
  profile_id: string;
  profile_revision: number;
  name: string;
  provider: RpcProvider;
  ownership: "managed" | "attached";
  status: "connected" | "disconnected" | "recovery_required" | "closing" | "cleanup_failed";
  capabilities: {
    operations: Partial<Record<RpcOperation, { supported: boolean; reason: string | null }>>;
    atomic_model_on_send: boolean;
    per_input_model?: boolean;
    image_input?: boolean;
  };
  session_count: number;
  last_error: string | null;
}
export interface RpcRuntimeInventory { version: 1; runtimes: RpcRuntimeInfo[]; session_workers?: RuntimeInfo[]; }
export interface StartRpcRuntimeRequest { request_id: string; profile_id: string; expected_revision: number; }
export interface CloseRpcRuntimeRequest { request_id: string; runtime_id: string; expected_instance_id: string; }
export interface CloseRpcRuntimeResponse { runtime_id: string; instance_id: string; closed: true; }
export interface RpcRuntimeAccess { available: boolean; enabled: boolean; reason: string | null; }

export interface ToolCopy {
  source: "bundled" | "tokn_installed" | "external";
  path: string;
  version: string | null;
  generation: string | null;
  selected: boolean;
  ready: boolean;
}

export interface InventoryTool {
  id: string;
  name: string;
  group: "tokn" | "agents" | "common";
  installable: boolean;
  install_changes_default?: boolean;
  copies: ToolCopy[];
  issue?: string | null;
}

export interface ToolInventory {
  tools: InventoryTool[];
  endpoints?: { name: string; url: string }[];
}
export interface InstalledToolRequest { tool: string; source: "tokn_installed"; generation: string; }

/**
 * One in-memory operational snapshot for the durable session index.
 *
 * `revision` is a decimal string because it originates from an in-memory,
 * monotonic progress-store counter and must not lose precision in the browser. It protects
 * an event that arrives while the initial command snapshot is still in flight
 * from being replaced by that older snapshot.
 */
export type SessionIndexActivity = "idle" | "catalog" | "body" | "waiting_to_retry" | "waiting_for_indexer";
/** Whether a catalog activity is complete discovery or a targeted change check. */
export type SessionIndexCatalogScope = "full" | "targeted";
/** Sanitized scheduler-wide failure categories; no provider path or raw error crosses IPC. */
export type SessionIndexWorkerError = "refresh_failed" | "task_failed";

export interface SessionIndexCatalogProgress {
  /**
   * Older hot-reloaded backends omit this field; treat that conservatively as
   * a complete discovery pass in the UI.
   */
  scope?: SessionIndexCatalogScope;
  active_provider: ViewerProvider | null;
  processed_providers: number;
  total_providers: number;
  pending_providers: ViewerProvider[];
  error_providers: ViewerProvider[];
}

export interface SessionIndexBodyProviderProgress {
  provider: ViewerProvider;
  pending_jobs: number;
  failed_jobs: number;
  /** Present sessions whose detail baseline is durably current. */
  completed_jobs: number;
  /** Present sessions with a current or pending detail baseline. */
  total_jobs: number;
}

export interface SessionIndexBodyProgress {
  active_provider: ViewerProvider | null;
  pending_jobs: number;
  failed_jobs: number;
  /** Successful commits in the current or most recent refresh batch. */
  completed_in_run: number;
  /** Outdated attempts in that batch; these do not count as completed jobs. */
  stale_in_run: number;
  batch_size: number;
  providers: SessionIndexBodyProviderProgress[];
}

export interface SessionIndexProgress {
  revision: string;
  is_refreshing: boolean;
  activity: SessionIndexActivity;
  catalog: SessionIndexCatalogProgress;
  body: SessionIndexBodyProgress;
  worker_error: SessionIndexWorkerError | null;
  /** Unix milliseconds for a scheduled retry, or null when no retry is queued. */
  retry_at_ms: number | null;
}

/** Local sidebar state for one lazily loaded direct-child page sequence. */
export interface SessionChildrenState {
  sessions: SessionSummary[];
  next_cursor: string | null;
  is_loading: boolean;
  is_loading_more: boolean;
  error: string | null;
}

/**
 * Compact, historical delegation metadata for an `agent_activity` event.
 *
 * `target` is present only when the backend can prove that the activity
 * points at a known direct child in the same provider. It is deliberately not
 * a live subagent-state assertion.
 */
export interface AgentActivityCardSummary {
  kind: string;
  event_id: string | null;
  actor_session_id?: string | null;
  actor_agent_path?: string | null;
  /** Present only when the sender resolves unambiguously relative to this task. */
  actor?: SessionSummary | null;
  target_session_id: string | null;
  target_agent_path: string | null;
  target: SessionSummary | null;
  /** Safe metadata only; readable message text stays behind event detail. */
  communication?: AgentCommunicationCardSummary | null;
}

export interface AgentCommunicationCardSummary {
  has_text: boolean;
  has_encrypted_content: boolean;
  trigger_turn: boolean | null;
}

/**
 * Compact aggregate metadata for a projected whole-turn trajectory.
 *
 * `duration_ms` stays a decimal string because the backend may calculate a
 * duration larger than JavaScript can represent exactly as a Number.
 */
export interface TrajectoryCardSummary {
  status?: "working" | "complete" | "unknown";
  event_count: number;
  tool_count: number;
  /** The most recent operations in recorded order, included with the folded turn. */
  tool_previews?: { kind: ToolKind | string; label: string; status: ToolOperationStatus | string }[];
  reasoning_count: number;
  agent_activity_count: number;
  error_count: number;
  unknown_count: number;
  started_at: string | null;
  ended_at: string | null;
  duration_ms: string | null;
}

export interface QuestionSelectionSummary {
  question_id: string;
  option_indices: number[];
  written_answer?: string;
  written_answer_truncated?: boolean;
}

export interface MessageImageSummary {
  /** Exact full-message Markdown span, measured in UTF-16 code units. */
  markdown_range?: { start: number; end: number };
  /** Raw owner of an image projected into a grouped tool operation. */
  source_event_key?: string;
  image_id: string;
  mime_type: string | null;
  name: string | null;
  availability: "available" | "unavailable";
}

export interface LoadSessionImageRequest {
  session_key: string;
  event_key: string;
  image_id: string;
  variant: "thumbnail" | "full";
}
export interface LoadSessionImageResponse {
  mime_type: string;
  data_base64: string;
  width: number | null;
  height: number | null;
}
export type ImageUploadTarget = { type: "session"; session_key: string } | { type: "project"; project_id: string };
export interface UploadImageChunkRequest {
  target: ImageUploadTarget;
  upload_id: string;
  offset: number;
  total_bytes: number;
  mime_type: string;
  name: string | null;
  data_base64: string;
}
export interface UploadImageChunkResponse {
  upload_id: string;
  received_bytes: number;
  image_id: string | null;
}
export interface ReleaseImageUploadRequest { target: ImageUploadTarget; upload_id: string }

export interface EventSummary {
  /** Recorded goal associations for the prompt, its work, and its final reply. */
  goal?: { kind: "prompt" } | { kind: "work" } | { kind: "completed"; duration_ms?: string | null };
  model_change?: { previous: ModelIdentity; current: ModelIdentity };
  response_metadata?: {
    model?: { model: Pick<ModelIdentity, "model_provider" | "model_id">; origin: "request" | "response" };
    fast_mode?: "requested" | "reported";
  };
  images?: MessageImageSummary[];
  question_selections?: QuestionSelectionSummary[];
  child_keys?: string[];
  /** Activity group containing one visible operation and otherwise only routine records. */
  single_tool_key?: string;
  delivery?: "commentary" | "final" | "unspecified";
  event_key: string;
  /** Stable source slot, used only to restore disclosure after a generation reset. */
  slot_key?: string | null;
  type: EventType | string;
  provider: ViewerProvider;
  timestamp: string | null;
  phase: EventPhase | string | null;
  role: MessageRole | string | null;
  title: string;
  summary: string;
  summary_truncated: boolean;
  /** Digest of the full message text when the summary is truncated. */
  content_revision?: string | null;
  is_hidden: boolean;
  is_error: boolean | null;
  /** Explicit backend classification; absent on older servers. */
  is_bookkeeping?: boolean;
  /** Optional while the viewer remains compatible with older backends. */
  agent_activity?: AgentActivityCardSummary | null;
  /** Present only for a projected whole-turn timeline entry. */
  trajectory?: TrajectoryCardSummary | null;
  compaction?: CompactionCardSummary | null;
  tool: ToolCardSummary | null;
  usage: UsageCardSummary | null;
  reasoning: ReasoningCardSummary | null;
}

export interface CompactionCardSummary {
  state: string;
  trigger: string | null;
  reason: string | null;
  has_summary: boolean;
  summary_opaque: boolean;
  measurements: {
    scope: string;
    tokens: string;
    estimated: boolean | null;
  }[];
}

export type EventPageDirection = "forward" | "backward";

export type LoadEventPageRequest = {
  session_key: string;
  limit?: number;
} & ({
  window_mode?: undefined;
  cursor?: string;
  offset?: number;
  direction?: EventPageDirection;
} | {
  /** Retain complete user turns until this session is evicted. */
  window_mode: "retained";
  direction: "backward";
  cursor?: never;
  offset?: never;
} | {
  window_mode: "earlier";
  direction: "backward";
  cursor: string;
  offset?: never;
});

export interface SessionViewRequest {
  view_id: string;
  session_key: string | null;
  candidate_session_keys: string[];
  revision: number;
}

export interface AcknowledgeSessionAttentionRequest {
  session_key: string;
  /** Decimal string to retain an arbitrary SQLite revision exactly. */
  attention_revision: string;
}

export interface AcknowledgeSessionAttentionResponse {
  changed: boolean;
}

export interface EventPageResponse {
  current_model?: SessionModelState;
  is_running?: boolean;
  source_revision?: string;
  events: EventSummary[];
  next_cursor: string | null;
  previous_cursor: string | null;
  total_events: number;
  history_status: SessionHistoryStatus;
  /** Last follow failure while the server keeps its previous good snapshot. */
  follow_error?: string | null;
  /** Opaque indexed snapshot; absent while connected to an older backend. */
  attention_revision?: string | null;
  outstanding_questions?: OutstandingQuestion[];
}

export interface OutstandingQuestion {
  event_key: string;
  requires_input: boolean;
  unanswered_count: number;
}

export interface LoadTrajectoryEventPageRequest {
  session_key: string;
  trajectory_key: string;
  cursor?: string;
  direction?: EventPageDirection;
  limit?: number;
}

export interface TrajectoryEventPageResponse {
  events: EventSummary[];
  next_cursor: string | null;
  previous_cursor: string | null;
  total_events: number;
}

/** Complete semantic children used to identify independently loaded inner groups. */
export interface TrajectoryEventPageState {
  events: EventSummary[];
  total_events: number | null;
  has_loaded: boolean;
  is_loading: boolean;
  error: string | null;
}

export interface LoadEventDetailRequest {
  session_key: string;
  event_key: string;
}

export interface EventDetail {
  event_key: string;
  event: JsonValue;
  /** Content revision shared with the message preview or bound image resources. */
  content_revision?: string | null;
  native: JsonValue | null;
  is_hidden: boolean;
  tool_output: ToolOutputPreview | null;
}

export interface AsyncState<T> {
  data: T;
  error: string | null;
  is_loading: boolean;
}

export interface ExpandedActivityState {
  detail: EventDetail | null;
  error: string | null;
  is_loading: boolean;
}

export type ConversationUpdateLevel = "final" | "messages" | "steps" | "all";
export interface SessionUpdateItem {
  item_id: string;
  kind: "user_message" | "assistant_message" | "notification" | "tool_summary" | "detail" | "work_summary" | "event";
  level: ConversationUpdateLevel | "details";
  summary?: EventSummary;
  event_key?: string;
  detail?: EventDetail;
  event?: EventDetail;
  notification?: { type: string; message: string };
}
export interface SessionUpdate {
  subscription_id: string;
  session_key: string;
  level: ConversationUpdateLevel;
  generation: string;
  base_revision: string | null;
  revision: string;
  state_hash: string;
  base_state_hash: string | null;
  snapshot: boolean;
  items: SessionUpdateItem[];
  groups?: SessionUpdateItem[];
  semantic_order?: string[] | null;
  event_order?: string[] | null;
  removed_items: string[];
  item_order?: string[] | null;
  order_edits?: Partial<Record<"item_order" | "semantic_order" | "event_order", SessionOrderEdit>> | null;
  state: Omit<EventPageResponse, "events"> & { is_running?: boolean; error?: string; scope?: SessionUpdateScope };
}
export interface SessionOrderEdit {
  start: number;
  delete_count: number;
  insert: string[];
}
export interface SessionUpdateScope {
  history: "latest_turn" | "recent_turns" | "retained";
  turn_key?: string | null;
  group_keys: string[];
}
export interface OpenSessionRequest {
  resume?: { subscription_id: string; generation: string; revision: string; state_hash: string };
  subscription_id: string;
  session_key: string;
  level: ConversationUpdateLevel;
  scope?: SessionUpdateScope;
  history_cursor?: string | null;
}

export type ReleaseSessionRequest = Pick<OpenSessionRequest, "subscription_id" | "session_key">;

export interface SessionSubscriptionRenewal {
  renewed_ids: string[];
  missing_ids: string[];
}

export interface SessionSubscriptionLoss {
  subscription_ids: string[];
}

export interface SessionSubscriptionReconnect {
  subscription_ids?: string[];
  background_subscription_ids?: string[];
}

export interface SessionNotification {
  session_key: string;
  has_unread: boolean;
  unread_final_count: number;
  is_running: boolean;
  /** Additive for compatibility with hosts that only report direct activity. */
  has_running_descendant?: boolean;
  question_attention: SessionSummary["question_attention"];
}

/** Compact live interests never imply historical or detail loading. */
export type BackgroundUpdatesScope = "all" | "sidebar";
export type BackgroundUpdateLevel = "final" | "messages";
export interface BackgroundUpdatesRequest {
  subscription_id: string;
  scope: BackgroundUpdatesScope;
  /** Omitted for the default messages preset to support older hosts. */
  level?: BackgroundUpdateLevel;
  session_keys: string[];
  unsubscribe?: boolean;
}
export interface BackgroundUpdatesSubscription {
  subscription_id: string;
  generation: string;
  revision: string;
  scope: BackgroundUpdatesScope;
  level?: BackgroundUpdateLevel;
  subscribed?: boolean;
  unsubscribed?: boolean;
}
export interface BackgroundAssistantMessage {
  message_id: string | null;
  delivery: string | null;
  phase: string | null;
  preview: string | null;
}
export interface BackgroundSessionUpdate extends SessionNotification {
  level?: BackgroundUpdateLevel;
  removed?: boolean;
  subscription_id: string;
  generation: string;
  revision: string;
  latest_assistant_message: BackgroundAssistantMessage | null;
  message_revision: string | null;
}

export interface BackgroundServiceStatus {
  registered: boolean;
  loaded: boolean;
  running: boolean;
  verified: boolean;
  error: string | null;
}
export interface LocalHostStatus {
  machine_address?: string | null;
  machine_name?: string | null;
  account_username?: string | null;
  login?: LocalHostLogin | null;
  background_services?: { api: BackgroundServiceStatus; connector: BackgroundServiceStatus };
  external_remove_supported?: boolean;
  external_stop_supported?: boolean;
  phase: "stopped" | "external" | "background" | "unavailable" | "signing_in" | "registering" | "renaming" | "connecting" | "online" | "reconnecting" | "error";
  hub_url: string;
  name: string;
  allow_control: boolean;
  machine_reference: string | null;
  error: string | null;
}
export interface LocalHostLogin {
  verification_url: string;
  user_code: string;
  expires_at: number;
}
export interface StartLocalHostRequest {
  hub_url: string;
  name: string;
  machine_name?: string;
  allow_control: boolean;
}
export interface RenameLocalHostRequest {
  machine_name: string;
}
export interface LocalHostPairing {
  discovery_group?: DiscoveryGroup | null;
  machine_reference: string;
  qr_data_url: string;
  setup_uri: string;
  current_code: string;
  host_time: number;
  expires_at: number;
}

/** Read-only projection of normalized question details. */
export interface QuestionDisplayOption {
  option_index: number;
  label: string;
  description: string | null;
  is_recommended: boolean;
  is_selected: boolean;
}

export interface QuestionDisplayItem {
  question_id: string | null;
  header: string | null;
  question: string | null;
  options: QuestionDisplayOption[];
  answers: string[];
  written_answer: string | null;
  written_answer_truncated: boolean;
  allows_free_text: boolean;
  is_secret: boolean;
}

export interface QuestionDisplay {
  request_id: string | null;
  kind: "request" | "reply";
  is_blocking: boolean | null;
  questions: QuestionDisplayItem[];
}

export interface SessionQuestionStatusRequest {
  session_key: string;
  question_request_id: string;
}
export interface SessionQuestionStatus {
  available: boolean;
  message: string;
  question_ids: string[];
  /** Live callbacks can request secrecy absent from the recorded projection. */
  secret_question_ids?: string[];
  max_length: number;
}
export interface SessionQuestionAnswer {
  question_id: string;
  option_index?: number;
  text?: string;
}
export interface SubmitSessionQuestionAnswersRequest extends SessionQuestionStatusRequest {
  request_id: string;
  answers: SessionQuestionAnswer[];
}
