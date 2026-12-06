//! Managed declarations and reverse-call envelopes for native Codex dynamic tools.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
  collections::{BTreeMap, BTreeSet},
  fmt,
};

pub const DYNAMIC_TOOL_CALL: &str = "item/tool/call";

const MAX_TOOLS: usize = 32;
const MAX_DESCRIPTION_BYTES: usize = 2048;
const MAX_SCHEMA_BYTES: usize = 16 * 1024;
const MAX_SCHEMA_DEPTH: usize = 24;
const MAX_SCHEMA_NODES: usize = 4096;
const MAX_ENCODED_BYTES: usize = 128 * 1024;

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CodexDynamicTool {
  pub namespace: String,
  pub name: String,
  pub description: String,
  pub input_schema: Value,
}

impl fmt::Debug for CodexDynamicTool {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter
      .debug_struct("CodexDynamicTool")
      .field("namespace", &self.namespace)
      .field("name", &self.name)
      .finish_non_exhaustive()
  }
}

pub fn validate_codex_dynamic_tools(tools: &[CodexDynamicTool]) -> Result<(), String> {
  if tools.len() > MAX_TOOLS {
    return Err("Too many managed Codex dynamic tools".into());
  }
  let mut names = BTreeSet::new();
  for tool in tools {
    if !valid_identifier(&tool.namespace, 64)
      || !valid_identifier(&tool.name, 128)
      || reserved_namespace(&tool.namespace)
      || !names.insert((&tool.namespace, &tool.name))
    {
      return Err("Managed Codex dynamic tool names must be unique within a valid application namespace".into());
    }
    if tool.description.trim().is_empty()
      || tool.description.len() > MAX_DESCRIPTION_BYTES
      || tool
        .description
        .chars()
        .any(|character| character.is_control() && !matches!(character, '\n' | '\r' | '\t'))
    {
      return Err("Managed Codex dynamic tool description is empty, oversized, or invalid".into());
    }
    if tool.input_schema["type"].as_str() != Some("object")
      || !bounded_schema(&tool.input_schema)
      || serde_json::to_vec(&tool.input_schema).map_or(true, |schema| schema.len() > MAX_SCHEMA_BYTES)
    {
      return Err("Managed Codex dynamic tool input must be a bounded object schema with local references".into());
    }
  }
  if serde_json::to_vec(tools).map_or(true, |encoded| encoded.len() > MAX_ENCODED_BYTES) {
    return Err("Managed Codex dynamic tool declarations exceed the encoded size limit".into());
  }
  Ok(())
}

fn valid_identifier(name: &str, max: usize) -> bool {
  name.len() <= max
    && name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
    && name
      .bytes()
      .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-'))
    && name != "mcp"
    && !name.starts_with("mcp__")
}

fn reserved_namespace(name: &str) -> bool {
  matches!(
    name,
    "api_tool"
      | "browser"
      | "collaboration"
      | "computer"
      | "container"
      | "file_search"
      | "functions"
      | "image_gen"
      | "multi_tool_use"
      | "python"
      | "python_user_visible"
      | "submodel_delegator"
      | "terminal"
      | "tool_search"
      | "web"
  )
}

fn bounded_schema(schema: &Value) -> bool {
  let mut stack = vec![(schema, 0)];
  let mut remaining = MAX_SCHEMA_NODES;
  while let Some((node, depth)) = stack.pop() {
    remaining -= 1;
    if depth > MAX_SCHEMA_DEPTH {
      return false;
    }
    let available = remaining.saturating_sub(stack.len());
    match node {
      Value::Object(object) => {
        if object.len() > available
          || object
            .get("$ref")
            .is_some_and(|reference| !reference.as_str().is_some_and(|value| value.starts_with('#')))
          || object.keys().any(|key| key.len() > MAX_SCHEMA_BYTES)
        {
          return false;
        }
        stack.extend(object.values().map(|value| (value, depth + 1)));
      }
      Value::Array(items) => {
        if items.len() > available {
          return false;
        }
        stack.extend(items.iter().map(|value| (value, depth + 1)));
      }
      Value::String(value) if value.len() > MAX_SCHEMA_BYTES => return false,
      _ => {}
    }
  }
  true
}

/// Translate a canonical set to Codex's native grouped `dynamicTools` parameter.
pub fn encode_codex_dynamic_tools(tools: &[CodexDynamicTool]) -> Result<Value, String> {
  validate_codex_dynamic_tools(tools)?;
  let mut namespaces = BTreeMap::<&str, Vec<&CodexDynamicTool>>::new();
  for tool in tools {
    namespaces.entry(&tool.namespace).or_default().push(tool);
  }
  Ok(Value::Array(
    namespaces
      .into_iter()
      .map(|(namespace, mut tools)| {
        tools.sort_unstable_by_key(|tool| &tool.name);
        let functions = tools
          .into_iter()
          .map(|tool| {
            json!({
              "type":"function", "name":tool.name, "description":tool.description, "inputSchema":tool.input_schema,
            })
          })
          .collect::<Vec<_>>();
        json!({"type":"namespace", "name":namespace, "description":"Application tools", "tools":functions})
      })
      .collect(),
  ))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DynamicToolCallParams {
  pub thread_id: String,
  pub turn_id: String,
  pub call_id: String,
  pub namespace: String,
  pub tool: String,
  pub arguments: Value,
}

pub fn dynamic_tool_text_result(success: bool, text: &str) -> Value {
  json!({"success":success, "contentItems":[{"type":"inputText", "text":text}]})
}

#[cfg(test)]
mod tests {
  use super::*;

  fn tool(namespace: &str, name: &str) -> CodexDynamicTool {
    CodexDynamicTool {
      namespace: namespace.into(),
      name: name.into(),
      description: "Private fixture definition".into(),
      input_schema: json!({"type":"object", "properties":{}}),
    }
  }

  #[test]
  fn dynamic_tools_encode_pinned_namespace_and_function_shapes() {
    let declaration = tool("fixture", "lookup");
    assert!(!format!("{declaration:?}").contains("Private"));
    let native = encode_codex_dynamic_tools(&[tool("fixture", "search"), declaration]).unwrap();
    assert_eq!(native.as_array().unwrap().len(), 1);
    assert_eq!(native[0]["type"], "namespace");
    assert_eq!(native[0]["name"], "fixture");
    assert_eq!(
      native[0]["tools"][0],
      json!({
        "type":"function", "name":"lookup", "description":"Private fixture definition", "inputSchema":{"type":"object", "properties":{}},
      })
    );
    assert_eq!(
      dynamic_tool_text_result(true, "fixture"),
      json!({
        "success":true, "contentItems":[{"type":"inputText", "text":"fixture"}],
      })
    );
  }

  #[test]
  fn dynamic_tools_reject_ambiguous_namespaces_and_unbounded_or_external_schemas() {
    for namespace in ["", "wrong case", "mcp__external", "collaboration", "web", "bad.path"] {
      assert!(validate_codex_dynamic_tools(&[tool(namespace, "lookup")]).is_err());
    }
    assert!(validate_codex_dynamic_tools(&[tool("fixture", "lookup"), tool("fixture", "lookup")]).is_err());
    assert!(validate_codex_dynamic_tools(&[tool("first", "lookup"), tool("second", "lookup")]).is_ok());
    for bad in [
      json!({"type":"array"}),
      json!({"type":"object", "$ref":"https://invalid.example/schema"}),
      json!({"type":"object", "description":"x".repeat(MAX_SCHEMA_BYTES)}),
    ] {
      assert!(
        validate_codex_dynamic_tools(&[CodexDynamicTool {
          input_schema: bad,
          ..tool("fixture", "lookup")
        }])
        .is_err()
      );
    }
  }
}
