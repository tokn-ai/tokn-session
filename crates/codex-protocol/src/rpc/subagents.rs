//! Bounded role definitions installed by an owner of a Codex app-server.
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, fmt};

const MAX_ROLES: usize = 32;
const MAX_DESCRIPTION_BYTES: usize = 2 * 1024;
const MAX_INSTRUCTIONS_BYTES: usize = 32 * 1024;
const MAX_ENCODED_BYTES: usize = 128 * 1024;

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CodexSubagent {
  pub name: String,
  pub description: String,
  pub developer_instructions: String,
}

impl fmt::Debug for CodexSubagent {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter
      .debug_struct("CodexSubagent")
      .field("name", &self.name)
      .finish_non_exhaustive()
  }
}

pub fn validate_codex_subagents(roles: &[CodexSubagent]) -> Result<(), String> {
  if roles.len() > MAX_ROLES {
    return Err("Too many managed Codex subagent roles".into());
  }
  let mut names = BTreeSet::new();
  for role in roles {
    if !valid_role_name(&role.name) || !names.insert(&role.name) {
      return Err(
        "Managed Codex subagent role names must be unique lowercase names and cannot be native settings".into(),
      );
    }
    if !valid_text(&role.description, MAX_DESCRIPTION_BYTES)
      || !valid_text(&role.developer_instructions, MAX_INSTRUCTIONS_BYTES)
    {
      return Err(
        "Managed Codex subagent descriptions or instructions are empty, oversized, or contain invalid text".into(),
      );
    }
  }
  let encoded = serde_json::to_vec(roles).map_err(|_| "Could not encode the managed Codex subagent roles")?;
  if encoded.len() > MAX_ENCODED_BYTES {
    return Err("Managed Codex subagent definitions exceed the encoded size limit".into());
  }
  Ok(())
}

fn valid_role_name(name: &str) -> bool {
  let bytes = name.as_bytes();
  bytes.len() <= 64
    && bytes.first().is_some_and(u8::is_ascii_lowercase)
    && bytes.iter().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-'))
    // Native Codex flattens role definitions into the same table as these settings.
    && !matches!(
      name,
      "enabled"
        | "max_concurrent_threads_per_session"
        | "max_threads"
        | "max_depth"
        | "default_subagent_model"
        | "default_subagent_reasoning_effort"
        | "job_max_runtime_seconds"
        | "interrupt_message"
    )
}

fn valid_text(text: &str, max: usize) -> bool {
  text.len() <= max
    && !text.trim().is_empty()
    && text
      .chars()
      .all(|character| matches!(character, '\n' | '\r' | '\t') || !character.is_control())
}

#[cfg(test)]
mod tests {
  use super::*;

  fn role(name: &str) -> CodexSubagent {
    CodexSubagent {
      name: name.into(),
      description: "Private fixture description".into(),
      developer_instructions: "Private fixture instructions".into(),
    }
  }

  #[test]
  fn literal_builtin_names_are_valid_and_opaque_payload_is_redacted() {
    let definitions = [role("explorer"), role("worker"), role("default"), role("fixture-role")];
    assert!(validate_codex_subagents(&definitions).is_ok());
    let debug = format!("{definitions:?}");
    assert!(debug.contains("explorer"));
    assert!(!debug.contains("Private"));
    for invalid in ["", "../elsewhere", "Evil", "a.b", "9role", "max_threads", "enabled"] {
      assert!(validate_codex_subagents(&[role(invalid)]).is_err(), "{invalid}");
    }
    assert!(validate_codex_subagents(&[role("worker"), role("worker")]).is_err());
    let raw = serde_json::json!({"name":"worker","description":"a","developer_instructions":"b","features":{}});
    assert!(serde_json::from_value::<CodexSubagent>(raw).is_err());
  }

  #[test]
  fn encoded_size_is_bounded_before_persistence() {
    let definitions: Vec<_> = (0..5)
      .map(|index| CodexSubagent {
        developer_instructions: "\n".repeat(MAX_INSTRUCTIONS_BYTES - 1) + "x",
        ..role(&format!("test-{index}"))
      })
      .collect();
    assert!(
      definitions
        .iter()
        .all(|role| validate_codex_subagents(std::slice::from_ref(role)).is_ok())
    );
    assert!(
      validate_codex_subagents(&definitions)
        .unwrap_err()
        .contains("encoded size limit")
    );
  }
}
