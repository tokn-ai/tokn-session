//! Exact app-owned native tool callbacks. These are separate from human approvals.
use crate::InteractionError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;

const MAX_CALLS: usize = 128;
// The adapter bounds pending arguments to 512 KiB. Leave room for the
// serialized call IDs, turn IDs and tool names in that same roster.
const MAX_CALL_BYTES: usize = 1024 * 1024;
const MAX_RESULT_BYTES: usize = 64 * 1024;

#[derive(Clone, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AppToolCall {
  pub id: String,
  pub turn_id: String,
  pub namespace: String,
  pub name: String,
  pub arguments: Value,
}

impl std::fmt::Debug for AppToolCall {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    formatter
      .debug_struct("AppToolCall")
      .field("id", &self.id)
      .finish_non_exhaustive()
  }
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AppToolResult {
  pub success: bool,
  pub text: String,
}

impl std::fmt::Debug for AppToolResult {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    formatter
      .debug_struct("AppToolResult")
      .field("success", &self.success)
      .finish_non_exhaustive()
  }
}

/// Retained evidence about the reverse RPC write, not native tool completion.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AppToolReceiptStatus {
  Pending,
  Sent,
  Unknown,
}

pub(crate) fn validate_response(
  call_id: &str,
  request_id: &str,
  result: &AppToolResult,
) -> Result<(), InteractionError> {
  if !valid_id(call_id)
    || !uuid::Uuid::parse_str(request_id).is_ok_and(|id| !id.is_nil() && id.to_string() == request_id)
    || result.text.len() > MAX_RESULT_BYTES
  {
    return Err(InteractionError::invalid(
      "Invalid app tool call identity, request ID, or result size",
    ));
  }
  Ok(())
}

pub fn validate_roster(calls: &[AppToolCall]) -> Result<(), InteractionError> {
  let mut seen = HashSet::new();
  if calls.len() > MAX_CALLS
    || calls.iter().any(|call| {
      !valid_id(&call.id)
        || !valid_id(&call.turn_id)
        || !valid_id(&call.namespace)
        || !valid_id(&call.name)
        || !seen.insert(&call.id)
    })
    || serde_json::to_vec(calls).map_or(true, |payload| payload.len() > MAX_CALL_BYTES)
  {
    return Err(InteractionError::unavailable(
      "The runtime returned an invalid app tool call roster",
    ));
  }
  Ok(())
}

fn valid_id(id: &str) -> bool {
  !id.is_empty() && id.len() <= 512 && id.trim() == id && !id.chars().any(char::is_control)
}
