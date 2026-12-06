use crate::{CodexMcpServerState, HiddenTools, McpServer, McpServerCatalog, RuntimeMcpStatus};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, future::Future, pin::Pin};
use tokio::sync::broadcast;

pub type AdapterFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
  Codex,
  Pi,
  OpenCode,
  #[serde(rename = "zcode")]
  ZCode,
  Qoder,
  Grok,
  Dsh,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Ownership {
  Managed,
  Attached,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
  Metadata,
  State,
  Models,
  Message,
  EditLastMessage,
  Steer,
  Guide,
  Queue,
  CancelTurn,
  Respond,
  PendingInteractions,
  ChildInteractions,
  ListMcpServers,
  ReplaceMcpServers,
  ListSubagents,
  CancelSubagent,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Capability {
  pub supported: bool,
  pub reason: Option<String>,
}
impl Capability {
  pub fn supported() -> Self {
    Self {
      supported: true,
      reason: None,
    }
  }
  pub fn unavailable(reason: impl Into<String>) -> Self {
    Self {
      supported: false,
      reason: Some(reason.into()),
    }
  }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Capabilities {
  pub operations: BTreeMap<Operation, Capability>,
  /// True only if the runtime can atomically apply model intent on a new turn
  /// while ignoring it when the same admission steers an existing turn.
  pub atomic_model_on_send: bool,
  /// Native input admission captures explicit model intent for this input,
  /// including guidance and queued work; an in-flight model call is unchanged.
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub per_input_model: bool,
  /// The runtime can hide exact model-tool names for a queued or idle-starting input.
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub per_input_tool_visibility: bool,
  /// The runtime supports applying saved MCP settings to an idle bound session.
  /// Session eligibility is verified separately for each apply request.
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub session_mcp_apply: bool,
  /// The runtime supports reading native connection state for one named MCP
  /// server in an exact bound session.
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub named_mcp_server_status: bool,
  /// The runtime negotiated support for image prompt content independently of
  /// a model catalog. This does not assert a particular model's vision support.
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub image_input: bool,
}
impl Capabilities {
  pub fn supports(&self, operation: Operation) -> bool {
    self
      .operations
      .get(&operation)
      .is_some_and(|capability| capability.supported)
  }
  pub fn with(mut self, operation: Operation) -> Self {
    self.operations.insert(operation, Capability::supported());
    self
  }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RuntimeDescriptor {
  pub runtime_id: String,
  pub instance_id: String,
  pub provider: Provider,
  pub ownership: Ownership,
  pub capabilities: Capabilities,
}

/// A specific connected runtime, independent of any native session.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeTarget {
  pub runtime_id: String,
  pub expected_instance_id: String,
  pub provider: Provider,
}

impl RuntimeTarget {
  pub fn matches(&self, descriptor: &RuntimeDescriptor) -> bool {
    self.runtime_id == descriptor.runtime_id
      && self.expected_instance_id == descriptor.instance_id
      && self.provider == descriptor.provider
  }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SessionTarget {
  pub runtime_id: String,
  pub instance_id: String,
  pub session_id: Option<String>,
}

/// An observed running child, scoped to the selected parent session.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Subagent {
  pub id: String,
  pub session_id: String,
  pub kind: String,
  pub description: String,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub codex: Option<CodexChildStatus>,
  /// Native execution observed for an execution-fenced cancellation.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub execution_id: Option<String>,
}

/// Native status details for an active Codex child thread.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CodexChildStatus {
  pub nickname: Option<String>,
  pub ephemeral: bool,
  pub waiting_on_approval: bool,
  pub waiting_on_user_input: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ModelIdentity {
  pub model_provider: Option<String>,
  pub model_id: String,
  pub display_name: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ModelChoice {
  pub model: ModelIdentity,
  pub supports_images: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Metadata {
  pub name: Option<String>,
  pub version: Option<String>,
  pub model: Option<ModelIdentity>,
  pub commands: Vec<String>,
  #[serde(default)]
  pub agents: Vec<String>,
  #[serde(default)]
  pub providers: Vec<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionState {
  Unknown,
  Idle,
  Running,
  Stopping,
  Stopped,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SessionState {
  pub session_id: Option<String>,
  pub status: ExecutionState,
  pub model: Option<ModelIdentity>,
  pub pending_inputs: Option<u64>,
  pub revision: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ImageInput {
  pub mime_type: String,
  pub data: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct MessageInput {
  pub text: String,
  #[serde(default)]
  pub images: Vec<ImageInput>,
  pub model: Option<ModelIdentity>,
  pub expected_revision: Option<String>,
  #[serde(default, skip_serializing_if = "HiddenTools::is_empty")]
  pub hidden_tools: HiddenTools,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryMode {
  /// Submit an ordinary native prompt without an atomic idle, steering or queue
  /// guarantee. The adapter may reject overlapping host-managed prompts.
  Prompt,
  /// Start only if native admission can guarantee idle state; otherwise reject.
  Start,
  /// Steer only an active turn; never silently start or queue on an idle runtime.
  Steer,
  /// Native admission starts if idle, steers if busy, and reports its outcome.
  StartOrSteer,
  /// Advisory current-turn guidance; native admission may start idle or queue a follow-up.
  Guide,
  /// Admit input to the provider's native follow-up handling. Execution may
  /// begin immediately when idle. Grok settings can combine queued prompts or
  /// promote them into an active turn.
  Queue,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct QuestionOption {
  pub label: String,
  pub description: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct QuestionItem {
  pub question_id: String,
  pub prompt: String,
  pub options: Vec<QuestionOption>,
  pub allows_free_text: bool,
  /// Native notes may accompany a single selected option, rather than replacing it.
  #[serde(default)]
  pub allows_option_notes: bool,
  #[serde(default)]
  pub is_secret: bool,
  pub multiple: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionKind {
  Question,
  McpForm,
  Permission,
  Confirm,
  Select,
  Input,
  Editor,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PendingInteraction {
  pub interaction_id: String,
  pub session_id: Option<String>,
  pub kind: InteractionKind,
  pub title: String,
  pub questions: Vec<QuestionItem>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub mcp_form: Option<crate::mcp_forms::McpForm>,
  /// Native correlation metadata stays host-side; UI projections must allowlist it.
  pub native: Value,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct QuestionAnswer {
  pub question_id: String,
  pub answers: Vec<String>,
  #[serde(default)]
  pub custom: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionDecision {
  AllowOnce,
  AllowAlways,
  Deny,
  /// Decline the action and cancel its native turn.
  Cancel,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InteractionResponse {
  Answers {
    answers: Vec<QuestionAnswer>,
  },
  McpForm {
    response: crate::mcp_forms::McpFormResponse,
  },
  Permission {
    decision: PermissionDecision,
  },
  Dialog {
    value: Option<String>,
    confirmed: Option<bool>,
    cancelled: bool,
  },
  Reject,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Command {
  Metadata,
  State,
  Models,
  Message {
    input: MessageInput,
    delivery: DeliveryMode,
  },
  /// Replace and rerun the latest authored user message, preserving workspace files.
  /// The adapter must verify the native message identity before editing.
  EditLastMessage {
    text: String,
    expected_message_id: String,
  },
  PendingInteractions,
  Respond {
    interaction_id: String,
    response: InteractionResponse,
  },
  /// Inspect requests from direct native children of this bound parent.
  PendingChildInteractions,
  /// Answer one exact child request. The adapter must verify the live parent,
  /// child relationship, and the native owner of the pending callback.
  RespondChild {
    child_session_id: String,
    interaction_id: String,
    response: InteractionResponse,
  },
  /// Observe the credential-free catalog of one bound session.
  ListMcpServers,
  /// Replace the caller-supplied set for one bound session. Provider-managed
  /// policy still applies; fetch the catalog to check tool readiness.
  ReplaceMcpServers {
    servers: Vec<McpServer>,
  },
  ListSubagents,
  /// Cancel the specific native child seen in the parent session's roster.
  CancelSubagent {
    subagent_id: String,
    child_session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    execution_id: Option<String>,
  },
  CancelTurn,
}
impl Command {
  pub fn operation(&self) -> Operation {
    match self {
      Self::Metadata => Operation::Metadata,
      Self::State => Operation::State,
      Self::Models => Operation::Models,
      Self::Message {
        delivery: DeliveryMode::Steer,
        ..
      } => Operation::Steer,
      Self::Message {
        delivery: DeliveryMode::Guide,
        ..
      } => Operation::Guide,
      Self::Message {
        delivery: DeliveryMode::Queue,
        ..
      } => Operation::Queue,
      Self::Message { .. } => Operation::Message,
      Self::EditLastMessage { .. } => Operation::EditLastMessage,
      Self::PendingInteractions => Operation::PendingInteractions,
      Self::Respond { .. } => Operation::Respond,
      Self::PendingChildInteractions | Self::RespondChild { .. } => Operation::ChildInteractions,
      Self::ListMcpServers => Operation::ListMcpServers,
      Self::ReplaceMcpServers { .. } => Operation::ReplaceMcpServers,
      Self::ListSubagents => Operation::ListSubagents,
      Self::CancelSubagent { .. } => Operation::CancelSubagent,
      Self::CancelTurn => Operation::CancelTurn,
    }
  }
  pub fn is_mutation(&self) -> bool {
    matches!(
      self,
      Self::Message { .. }
        | Self::EditLastMessage { .. }
        | Self::Respond { .. }
        | Self::RespondChild { .. }
        | Self::ReplaceMcpServers { .. }
        | Self::CancelSubagent { .. }
        | Self::CancelTurn
    )
  }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct InteractionRequest {
  pub request_id: String,
  pub target: SessionTarget,
  pub command: Command,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InputDisposition {
  Started,
  Steered,
  Queued,
  Accepted,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct InputReceipt {
  pub disposition: InputDisposition,
  pub model: Option<ModelIdentity>,
  pub model_ignored: bool,
  pub native_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum Reply {
  Metadata(Metadata),
  State(SessionState),
  Models(Vec<ModelChoice>),
  Interactions(Vec<PendingInteraction>),
  ChildInteractions(Vec<PendingInteraction>),
  McpServers(McpServerCatalog),
  Subagents(Vec<Subagent>),
  Admission(InputReceipt),
  Acknowledged,
  Pending,
}

/// The daemon's retained outcome for one exact native change. Acknowledgment
/// describes the provider's reply; later runtime activity has its own state.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MutationReceiptStatus {
  Pending,
  Acknowledged,
  Uncertain,
  Failed,
  /// There is no matching retained admission in this process.
  Unknown,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
  Unsupported,
  Unavailable,
  InvalidRequest,
  StaleTarget,
  Rejected,
  /// Input was rejected until the user decides how to handle a held native queue.
  QueueHeld,
  Conflict,
  Uncertain,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct InteractionError {
  pub kind: ErrorKind,
  pub message: String,
}
impl InteractionError {
  pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
    Self {
      kind,
      message: message.into(),
    }
  }
  pub fn unsupported(message: impl Into<String>) -> Self {
    Self::new(ErrorKind::Unsupported, message)
  }
  pub fn unavailable(message: impl Into<String>) -> Self {
    Self::new(ErrorKind::Unavailable, message)
  }
  pub fn invalid(message: impl Into<String>) -> Self {
    Self::new(ErrorKind::InvalidRequest, message)
  }
  pub fn uncertain(message: impl Into<String>) -> Self {
    Self::new(ErrorKind::Uncertain, message)
  }
}
impl std::fmt::Display for InteractionError {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    self.message.fmt(formatter)
  }
}
impl std::error::Error for InteractionError {}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RuntimeEvent {
  pub runtime_id: String,
  pub instance_id: String,
  pub session_id: Option<String>,
  pub sequence: u64,
  pub kind: RuntimeEventKind,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum RuntimeEventKind {
  State(SessionState),
  InteractionRequested(PendingInteraction),
  InteractionResolved {
    interaction_id: String,
  },
  /// Re-read the app-owned callback roster for the explicit native session ID.
  AppToolCallsChanged,
  Native(Value),
  Disconnected {
    reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    detail: Option<RuntimeDisconnect>,
  },
}

impl RuntimeEventKind {
  pub fn disconnected(reason: impl Into<String>) -> Self {
    Self::Disconnected {
      reason: reason.into(),
      detail: None,
    }
  }
}

/// Bounded details for an exact runtime disconnect. Freeform provider errors
/// stay out of retained runtime diagnostics.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RuntimeDisconnect {
  pub cause: RuntimeDisconnectCause,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub owned_process: Option<RuntimeProcessState>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeDisconnectCause {
  EventStreamUnavailable,
  EventStreamEnded,
  EventStreamTimedOut,
  EventStreamInterrupted,
  InvalidEventStream,
  ActivityReadRejected,
  #[serde(other)]
  Unknown,
}

impl RuntimeDisconnectCause {
  pub fn message(self) -> &'static str {
    match self {
      Self::EventStreamUnavailable => "The native event stream could not be opened.",
      Self::EventStreamEnded => "The native event stream closed.",
      Self::EventStreamTimedOut => "The native event stream stopped sending data.",
      Self::EventStreamInterrupted => "The native event stream was interrupted.",
      Self::InvalidEventStream => "The native event stream returned invalid data.",
      Self::ActivityReadRejected => "The native runtime rejected its activity read.",
      Self::Unknown => "The disconnect cause is unavailable.",
    }
  }
}

/// The owned child state observed at the disconnect boundary.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeProcessState {
  Running,
  Exited,
  #[serde(other)]
  Unknown,
}

impl RuntimeProcessState {
  pub fn message(self) -> &'static str {
    match self {
      Self::Running => "The owned process was still running when the connection failed.",
      Self::Exited => "The owned process had exited when the connection failed.",
      Self::Unknown => "The owned process state could not be verified when the connection failed.",
    }
  }
}

/// Native admission remains authoritative. A host lock alone cannot fence
/// other clients of an attached runtime, so adapters must report real guarantees.
pub trait InteractionAdapter: Send + Sync + 'static {
  fn descriptor(&self) -> RuntimeDescriptor;
  fn execute(&self, request: InteractionRequest) -> AdapterFuture<'_, Result<Reply, InteractionError>>;
  /// Read names and connection states for the exact existing runtime. This
  /// must not start, reconnect, authenticate, or activate a session.
  fn runtime_mcp_status<'a>(
    &'a self,
    _target: &'a RuntimeTarget,
  ) -> AdapterFuture<'a, Result<RuntimeMcpStatus, InteractionError>> {
    Box::pin(async {
      Err(InteractionError::unsupported(
        "This runtime cannot inspect MCP server status",
      ))
    })
  }
  /// Read one server's native connection state from an already bound Codex
  /// thread. Codex may refresh its MCP connections while serving the query.
  fn codex_mcp_server_status<'a>(
    &'a self,
    _target: &'a SessionTarget,
    _server_name: &'a str,
  ) -> AdapterFuture<'a, Result<CodexMcpServerState, InteractionError>> {
    Box::pin(async {
      Err(InteractionError::unsupported(
        "This runtime cannot inspect Codex thread MCP server status",
      ))
    })
  }
  /// Read current app-owned calls without contacting or activating an agent.
  fn pending_app_tool_calls<'a>(
    &'a self,
    _target: &'a SessionTarget,
  ) -> AdapterFuture<'a, Result<Vec<crate::app_tools::AppToolCall>, InteractionError>> {
    Box::pin(async {
      Err(InteractionError::unsupported(
        "This runtime does not expose app-owned tool calls",
      ))
    })
  }
  /// Respond to one exact provider callback through its original envelope.
  fn respond_to_app_tool_call<'a>(
    &'a self,
    _target: &'a SessionTarget,
    _call_id: &'a str,
    _request_id: &'a str,
    _result: &'a crate::app_tools::AppToolResult,
  ) -> AdapterFuture<'a, Result<crate::app_tools::AppToolReceiptStatus, InteractionError>> {
    Box::pin(async {
      Err(InteractionError::unsupported(
        "This runtime does not accept app-owned tool results",
      ))
    })
  }
  /// Read a retained exact result receipt without replaying the callback.
  fn app_tool_receipt<'a>(
    &'a self,
    _target: &'a SessionTarget,
    _call_id: &'a str,
    _request_id: &'a str,
    _result: &'a crate::app_tools::AppToolResult,
  ) -> AdapterFuture<'a, Result<crate::app_tools::AppToolReceiptStatus, InteractionError>> {
    Box::pin(async {
      Err(InteractionError::unsupported(
        "This runtime does not retain app-owned tool results",
      ))
    })
  }
  fn subscribe(&self) -> broadcast::Receiver<RuntimeEvent>;
  /// Detach attached endpoints; terminate only children this adapter owns.
  fn close(&self) -> AdapterFuture<'_, Result<(), InteractionError>>;
}
