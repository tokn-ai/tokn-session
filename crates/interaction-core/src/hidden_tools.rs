use crate::{DeliveryMode, InteractionError};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeSet;

const MAX_HIDDEN_TOOLS: usize = 64;
const MAX_TOOL_NAME_BYTES: usize = 128;

/// A bounded set of exact, case-sensitive provider model-tool names.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub struct HiddenTools(Vec<String>);

impl HiddenTools {
  pub fn new(names: impl IntoIterator<Item = impl Into<String>>) -> Result<Self, InteractionError> {
    let mut canonical = BTreeSet::new();
    for name in names {
      let name = name.into();
      if canonical.len() == MAX_HIDDEN_TOOLS {
        return Err(InteractionError::invalid("Too many hidden tools"));
      }
      if name.is_empty()
        || name.len() > MAX_TOOL_NAME_BYTES
        || !name
          .bytes()
          .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
      {
        return Err(InteractionError::invalid(
          "Hidden tools require exact model-tool names with letters, digits, underscores, or hyphens",
        ));
      }
      if let Some(suffix) = name.strip_prefix("mcp__")
        && !suffix
          .split_once("__")
          .is_some_and(|(server, tool)| !server.is_empty() && !tool.is_empty())
      {
        return Err(InteractionError::invalid(
          "Hidden MCP tools require the full model-visible name, including server and tool",
        ));
      }
      if !canonical.insert(name) {
        return Err(InteractionError::invalid("Hidden tool names must be unique"));
      }
    }
    Ok(Self(canonical.into_iter().collect()))
  }

  pub fn as_slice(&self) -> &[String] {
    &self.0
  }

  pub fn is_empty(&self) -> bool {
    self.0.is_empty()
  }

  pub fn validate_delivery(&self, delivery: Option<DeliveryMode>) -> Result<(), InteractionError> {
    if !self.is_empty() && delivery != Some(DeliveryMode::Queue) {
      return Err(InteractionError::invalid(
        "Hiding tools requires explicit Queue delivery",
      ));
    }
    Ok(())
  }
}

impl<'de> Deserialize<'de> for HiddenTools {
  fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
    Self::new(Vec::<String>::deserialize(deserializer)?).map_err(serde::de::Error::custom)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn names_are_bounded_canonical_and_case_sensitive() {
    let tools = HiddenTools::new(["mcp__test-server__lookup_1", "WebSearch", "webSearch"]).unwrap();
    assert_eq!(
      tools.as_slice(),
      ["WebSearch", "mcp__test-server__lookup_1", "webSearch"]
    );
    for invalid in [
      "",
      " WebSearch",
      "Write(*)",
      "mcp__test-*",
      "mcp__test-server",
      "team:tool",
      "élan",
    ] {
      assert!(HiddenTools::new([invalid]).is_err());
    }
    assert!(HiddenTools::new(["x".repeat(MAX_TOOL_NAME_BYTES + 1)]).is_err());
    assert!(HiddenTools::new((0..=MAX_HIDDEN_TOOLS).map(|index| format!("tool{index}"))).is_err());
    assert!(serde_json::from_str::<HiddenTools>(r#"["WebSearch","WebSearch"]"#).is_err());
    assert_eq!(
      serde_json::from_str::<HiddenTools>(r#"["webSearch","mcp__test-server__lookup_1","WebSearch"]"#).unwrap(),
      tools
    );
  }
}
