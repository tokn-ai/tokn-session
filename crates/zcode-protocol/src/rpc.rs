//! ZCode app-server JSON wire types.
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The CLI banner for the native sendText schema and tool visibility behavior
/// tested on the matching pinned release.
pub const TESTED_TOOL_VISIBILITY_VERSION: &str = "0.18.0";

/// ZCode's --version command returns a bare version on one line.
pub fn supports_tool_visibility_banner(stdout: &[u8]) -> bool {
  let banner = stdout.strip_suffix(b"\r\n").or_else(|| stdout.strip_suffix(b"\n"));
  banner == Some(TESTED_TOOL_VISIBILITY_VERSION.as_bytes())
}

pub fn is_response(frame: &Value) -> bool {
  frame.is_object()
    && frame.get("method").is_none()
    && frame.get("id").and_then(Value::as_u64).is_some()
    && match (frame.get("result"), frame.get("error")) {
      (Some(_), None) => true,
      (None, Some(error)) => {
        error.is_object()
          && error.get("code").and_then(Value::as_i64).is_some()
          && error.get("message").and_then(Value::as_str).is_some()
      }
      _ => false,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Workspace {
  pub workspace_path: String,
  pub workspace_key: String,
  pub workspace_identity: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeSession {
  pub session_id: String,
  pub workspace: Workspace,
  pub session_kind: String,
  pub model: Option<ModelSelection>,
}

#[derive(Deserialize)]
pub struct SessionDirectory {
  pub sessions: Vec<NativeSession>,
}

/// Visible direct children from the passive legacy `session/subagents` read.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSubagents {
  pub child_session_ids: Vec<String>,
  pub running: Vec<RunningSubagent>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunningSubagent {
  pub child_session_id: String,
  pub agent_id: Option<String>,
  pub tool_call_id: Option<String>,
  pub subagent_type: String,
  pub title: String,
  pub status: RunningSubagentStatus,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RunningSubagentStatus {
  Running,
  Waiting,
  Blocked,
}

/// Scoped facts from the pinned provider's continuous legacy event feed.
/// Native subagent lifecycle events map to `session.updated` on this wire.
pub struct SubagentEvent<S> {
  pub sequence: u64,
  pub child_session_id: S,
  pub task_id: S,
  pub tool_call_id: S,
  pub change: SubagentChange<S>,
}

pub enum SubagentChange<S> {
  Started {
    execution_id: S,
    agent_type: S,
    description: S,
    resumed: bool,
  },
  Stopped {
    execution_id: S,
  },
  BackgroundCompleted,
}

impl<'a> SubagentEvent<&'a str> {
  pub fn from_notification(parent: &str, event: &'a Value) -> Option<Self> {
    if event["type"] != "session.updated"
      || event["deliveryKind"] != "desktop-continuous"
      || event["sessionId"] != parent
    {
      return None;
    }
    let payload = &event["payload"];
    let (task_id, tool_call_id, change) = match payload["status"].as_str()? {
      "running" => {
        let task_id = payload["taskId"].as_str()?;
        if payload["agentId"] != task_id {
          return None;
        }
        (
          task_id,
          payload["parentToolCallId"].as_str()?,
          SubagentChange::Started {
            execution_id: payload["executionId"].as_str()?,
            agent_type: payload["agentType"].as_str()?,
            description: payload["description"].as_str()?,
            resumed: payload["resumed"] == true,
          },
        )
      }
      "completed" | "failed" | "stopped" if payload.get("executionId").is_some() => (
        // The pinned runner uses agentId as taskId. SubagentStopped omits taskId.
        payload["agentId"].as_str()?,
        payload["parentToolCallId"].as_str()?,
        SubagentChange::Stopped {
          execution_id: payload["executionId"].as_str()?,
        },
      ),
      "completed" | "failed" | "cancelled" | "lost" | "timed_out" | "spawn_error"
        if payload["taskKind"] == "subagent" && payload["cancellable"] == false =>
      {
        (
          payload["taskId"].as_str()?,
          payload["toolCallId"].as_str()?,
          SubagentChange::BackgroundCompleted,
        )
      }
      _ => return None,
    };
    Some(Self {
      sequence: event["seq"].as_u64()?,
      child_session_id: payload["childSessionId"].as_str()?,
      task_id,
      tool_call_id,
      change,
    })
  }
}

/// A host-authorized stdio server scoped to one native session.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StdioMcpServer<'a> {
  pub name: &'a str,
  pub scope: McpConfigurationScope,
  pub command: &'a str,
  pub args: &'a [String],
  pub env: Vec<McpEnvEntry<'a>>,
  pub isolation: McpIsolation,
  pub protocol_version: McpProtocolVersion,
  pub always_load: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub enum McpConfigurationScope {
  User,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub enum McpIsolation {
  Session,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub enum McpProtocolVersion {
  Legacy,
}

#[derive(Serialize)]
pub struct McpEnvEntry<'a> {
  pub name: &'a str,
  pub value: &'a str,
}

#[derive(Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SessionLifecycle {
  pub session_id: String,
  pub state: SessionLifecycleState,
  pub generation: u64,
  pub revision: u64,
}

#[derive(Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum SessionLifecycleState {
  Unloaded,
  Starting,
  Ready,
  Stopping,
  Faulted,
  #[serde(other)]
  Unknown,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionLifecycleCompletion {
  pub completed: bool,
}

/// The activity fields from the native read-only deletion preview. File and
/// artifact details are intentionally omitted from this projection.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionActivityPreview {
  pub session_id: String,
  pub session_ids: Vec<String>,
  pub blocked_reason: Option<String>,
  pub incomplete: bool,
  pub completed: bool,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelSelection {
  pub provider_id: String,
  pub model_id: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub options: Option<ModelOptions>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelOptions {
  #[serde(skip_serializing_if = "Option::is_none")]
  pub reasoning_level: Option<String>,
}

#[derive(Deserialize)]
pub struct Snapshot {
  pub protocol: Protocol,
  pub session: NativeSession,
  pub runtime: Runtime,
  pub settings: Settings,
  pub projection: Projection,
  #[serde(rename = "slashCommands", default)]
  pub commands: Vec<SlashCommand>,
}

#[derive(Deserialize)]
pub struct Protocol {
  pub name: String,
  pub version: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Runtime {
  pub active_turn_id: Option<String>,
  pub state_revision: u64,
  pub pending_request_ids: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Projection {
  pub session_id: String,
  pub status: String,
  pub turn_count: u64,
  pub target: Option<SessionGoal>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionGoal {
  pub session_id: String,
  pub status: String,
}

impl Projection {
  pub fn matches_session(&self, id: &str) -> bool {
    // The native reducer has no session event to project before the first turn.
    // The caller independently checks the authoritative session record's ID.
    self.session_id == id || (self.session_id == "unknown" && self.turn_count == 0 && self.status == "idle")
  }
}

#[derive(Deserialize)]
pub struct Settings {
  pub model: ModelSettings,
}

#[derive(Deserialize)]
pub struct ModelSettings {
  pub current: Option<ModelSelection>,
  pub available: Vec<NativeModel>,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeModel {
  #[serde(rename = "ref")]
  pub selection: ModelSelection,
  pub label: String,
  pub disabled_reason: Option<String>,
  pub properties: Option<ModelProperties>,
  pub reasoning: Option<ModelReasoning>,
}

#[derive(Clone, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ModelProperties {
  pub input_format: ModelInputFormat,
}

#[derive(Clone, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ModelInputFormat {
  #[serde(default)]
  pub supports_image: bool,
}

#[derive(Clone, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ModelReasoning {
  pub levels: Vec<ReasoningLevel>,
  pub default_level: Option<String>,
}

#[derive(Clone, Deserialize, PartialEq)]
pub struct ReasoningLevel {
  pub value: String,
}

impl NativeModel {
  pub fn same_identity(&self, other: &Self) -> bool {
    self.selection.provider_id == other.selection.provider_id && self.selection.model_id == other.selection.model_id
  }

  pub fn same_configuration(&self, other: &Self) -> bool {
    self.label == other.label
      && self.disabled_reason == other.disabled_reason
      && self.properties == other.properties
      && self.reasoning == other.reasoning
  }

  pub fn supports_images(&self) -> bool {
    self
      .properties
      .as_ref()
      .is_some_and(|properties| properties.input_format.supports_image)
  }
}

#[derive(Deserialize)]
pub struct SlashCommand {
  pub name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandAck {
  pub command_id: String,
  pub status: String,
  #[serde(rename = "revisionAtDecision")]
  pub _revision_at_decision: u64,
  pub reason_code: Option<String>,
  pub result: Option<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputAccepted {
  #[serde(rename = "type")]
  pub kind: String,
  pub delivery: String,
  pub input_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationRowsRange {
  pub rows: Vec<ConversationRow>,
  pub has_more: bool,
  #[serde(flatten)]
  pub revision: ConversationRevision,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ConversationRevision {
  pub at_revision: u64,
  pub at_log_epoch: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationRow {
  pub row_id: u64,
  pub entity_id: Option<String>,
  pub kind: String,
  pub origin: Option<String>,
  pub actions: Option<ConversationRowActions>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationRowActions {
  #[serde(default)]
  pub can_edit: bool,
  pub edit_disposition: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EditUserQueryResult {
  #[serde(rename = "type")]
  pub kind: String,
  pub disposition: String,
  pub session_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadState {
  pub upload_id: String,
  pub state: String,
  pub next_chunk_index: usize,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChunkState {
  pub upload_id: String,
  pub next_chunk_index: usize,
}

#[derive(Deserialize)]
pub struct Committed {
  #[serde(rename = "ref")]
  pub artifact_ref: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallbackParams {
  pub request_id: String,
  pub session_id: String,
  pub turn_id: Option<String>,
  pub tool_call_id: Option<String>,
  pub tool_name: String,
  pub reason: Option<String>,
  pub prompt: Option<String>,
  pub risk_level: Option<String>,
  #[serde(default)]
  pub input: Value,
  pub options: Option<Vec<PermissionOption>>,
  pub questions: Option<Vec<NativeQuestion>>,
  pub schema: Option<Value>,
  pub origin: Option<Value>,
}

/// The broker addresses form answers by the original JS property index.
/// `serde_json::Value` does not always retain the wire's object order.
pub fn mcp_form_property_order(frame: &[u8]) -> Option<Vec<String>> {
  #[derive(Deserialize)]
  struct Frame {
    params: FormParams,
  }
  #[derive(Deserialize)]
  struct FormParams {
    input: SchemaContainer,
    schema: SchemaContainer,
  }
  #[derive(Deserialize)]
  #[serde(rename_all = "camelCase")]
  struct SchemaContainer {
    requested_schema: RequestedSchema,
  }
  #[derive(Deserialize)]
  struct RequestedSchema {
    #[serde(deserialize_with = "ordered_property_names")]
    properties: Vec<String>,
  }

  let frame: Frame = serde_json::from_slice(frame).ok()?;
  let fields = frame.params.input.requested_schema.properties;
  (fields == frame.params.schema.requested_schema.properties).then_some(fields)
}

fn ordered_property_names<'de, D: serde::Deserializer<'de>>(decoder: D) -> Result<Vec<String>, D::Error> {
  struct PropertyNames;
  impl<'de> serde::de::Visitor<'de> for PropertyNames {
    type Value = Vec<String>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
      formatter.write_str("an object of unique MCP form properties")
    }

    fn visit_map<M: serde::de::MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
      let mut names = Vec::new();
      while let Some((key, _)) = map.next_entry::<String, serde::de::IgnoredAny>()? {
        if names.len() >= 64 || names.contains(&key) {
          return Err(serde::de::Error::custom("too many or duplicate MCP form properties"));
        }
        names.push(key);
      }
      Ok(names)
    }
  }

  decoder.deserialize_map(PropertyNames)
}

#[derive(Deserialize)]
pub struct PermissionOption {
  pub kind: String,
  pub response: Value,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeQuestion {
  pub question: String,
  pub header: String,
  pub options: Vec<NativeOption>,
  #[serde(default)]
  pub multi_select: bool,
}

#[derive(Clone, Deserialize)]
pub struct NativeOption {
  pub label: String,
  pub value: String,
  pub description: Option<String>,
  pub preview: Option<String>,
}

#[derive(Deserialize)]
pub struct QuestionInput {
  pub questions: Vec<InputQuestion>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputQuestion {
  pub question: String,
  pub header: String,
  pub options: Vec<InputOption>,
  #[serde(default)]
  pub multi_select: bool,
}

#[derive(Deserialize)]
pub struct InputOption {
  pub label: String,
  pub description: Option<String>,
  pub preview: Option<String>,
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  #[test]
  fn form_property_order_checks_both_native_schema_copies() {
    let decode = |input: &str, schema: &str| {
      let frame = format!(
        r#"{{"params":{{"input":{{"requestedSchema":{{"properties":{input}}}}},"schema":{{"requestedSchema":{{"properties":{schema}}}}}}}}}"#
      );
      mcp_form_property_order(frame.as_bytes())
    };
    let ordered = r#"{"z":{},"a":{}}"#;
    assert_eq!(decode(ordered, ordered), Some(vec!["z".into(), "a".into()]));
    assert_eq!(decode(ordered, r#"{"a":{},"z":{}}"#), None);
    assert_eq!(decode(r#"{"z":{},"z":{}}"#, ordered), None);
  }

  #[test]
  fn tool_visibility_requires_the_exact_verified_version_banner() {
    assert!(supports_tool_visibility_banner(b"0.18.0\n"));
    assert!(supports_tool_visibility_banner(b"0.18.0\r\n"));
    for unsupported in [
      b"0.17.1\n".as_slice(),
      b"0.18.1\n",
      b"0.18.0-rc.1\n",
      b"0.18.0\nextra",
      b"ZCode 0.18.0\n",
      b"0.18.0",
    ] {
      assert!(!supports_tool_visibility_banner(unsupported));
    }
  }

  #[test]
  fn rpc_response_envelopes_must_be_unambiguous_and_errors_must_be_well_formed() {
    for valid in [
      json!({"id":1,"result":null}),
      json!({"jsonrpc":"2.0","id":2,"error":{"code":-32602,"message":"invalid"}}),
    ] {
      assert!(is_response(&valid));
    }
    for malformed in [
      json!({"id":1,"result":{},"error":{"code":-32602,"message":"invalid"}}),
      json!({"id":1,"error":{"code":-32602}}),
      json!({"id":1,"error":{"code":"-32602","message":"invalid"}}),
      json!({"id":1,"error":null}),
      json!({"id":1,"method":"unexpected","result":{}}),
      json!({"id":-1,"result":{}}),
      json!({"id":1}),
    ] {
      assert!(!is_response(&malformed), "{malformed}");
    }
  }
}
