//! Application-owned extensions layered over a managed OpenCode profile.
use jsonc_parser::{
  ParseOptions,
  cst::{CstInputValue, CstObject, CstObjectProp, CstRootNode},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use tokn_interaction_core::{McpServer, McpTransport, validate_mcp_servers};

use crate::rpc_profiles::MAX_RUNTIME_ENVIRONMENT_VALUE_BYTES;

pub(crate) const CONFIG_CONTENT: &str = "OPENCODE_CONFIG_CONTENT";
const WEBFETCH_POLICY: &str = "webfetch:*";

/// Tools and agents to load before a managed OpenCode runtime starts.
/// OpenCode applies its own configuration precedence and permissions.
#[derive(Clone, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct OpenCodeExtensions {
  pub mcp_servers: Vec<McpServer>,
  pub subagents: BTreeMap<String, SubagentDefinition>,
  /// Deny the native `webfetch` tool through OpenCode permission and policy rules.
  /// Provide a separately named alternative through an MCP server.
  pub deny_native_web_fetch: bool,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SubagentDefinition {
  pub description: String,
  pub prompt: String,
}

impl OpenCodeExtensions {
  pub fn is_empty(&self) -> bool {
    self.mcp_servers.is_empty() && self.subagents.is_empty() && !self.deny_native_web_fetch
  }

  /// Render the standalone configuration used by caller-owned environments.
  pub fn to_inline_config(&self) -> Result<String, String> {
    self.validate()?;
    let mut config = Map::new();
    if self.deny_native_web_fetch {
      config.insert("permission".into(), json!({"webfetch": "deny"}));
      // Per-agent permissions can supersede global visibility rules. This
      // policy also prevents execution when such an agent advertises webfetch.
      config.insert("policies".into(), json!([webfetch_policy()]));
    }
    if !self.mcp_servers.is_empty() {
      let servers = self
        .mcp_servers
        .iter()
        .map(|server| Ok((server.name.clone(), open_code_server(&server.transport)?)))
        .collect::<Result<Map<_, _>, String>>()?;
      config.insert("mcp".into(), Value::Object(servers));
    }
    if !self.subagents.is_empty() {
      let agents = self
        .subagents
        .iter()
        .map(|(name, agent)| {
          (
            name.clone(),
            json!({"mode":"subagent","description":agent.description,"prompt":agent.prompt,"disable":false}),
          )
        })
        .collect::<Map<_, _>>();
      config.insert("agent".into(), Value::Object(agents));
    }
    check_size(Value::Object(config).to_string())
  }

  /// Apply a complete overlay to private JSON or JSONC, preserving caller
  /// rules in their original order. The stored base is never written here.
  pub(crate) fn compose(&self, base: Option<&str>) -> Result<Option<String>, String> {
    if self.is_empty() {
      return Ok(base.map(str::to_owned));
    }
    self.validate()?;
    let root = parse_document(base.unwrap_or("{}"))?;
    let document = root
      .object_value()
      .ok_or("Inline OpenCode configuration must be an object")?;
    if !self.mcp_servers.is_empty() {
      let mcp = object_property(&document, "mcp")?;
      let legacy_servers = is_legacy_mcp_entry(&mcp, "servers");
      // A V1 server may itself be named `servers`. In that case the native
      // nested map would displace the caller's unrelated server.
      let entries = if legacy_servers {
        mcp.clone()
      } else {
        object_property(&mcp, "servers")?
      };
      for server in &self.mcp_servers {
        if legacy_servers
          && server.name == "timeout"
          && property(&mcp, "timeout").is_some()
          && !is_legacy_mcp_entry(&mcp, "timeout")
        {
          return Err("Inline OpenCode MCP timeout conflicts with the managed server named timeout".into());
        }
        let mut entry = open_code_server(&server.transport)?;
        if !legacy_servers && let Some(entry) = entry.as_object_mut() {
          entry.remove("enabled");
          entry.insert("disabled".into(), Value::Bool(false));
        }
        set_property(&entries, &server.name, entry);
      }
    }
    if !self.subagents.is_empty() {
      let agents = object_property(&document, "agents")?;
      for (name, agent) in &self.subagents {
        set_property(
          &agents,
          name,
          json!({
            "mode":"subagent", "description":agent.description, "system":agent.prompt, "disabled":false,
          }),
        );
      }
    }
    if self.deny_native_web_fetch {
      append_rule(
        &document,
        "permissions",
        json!({"action":"webfetch", "resource":"*", "effect":"deny"}),
      )?;
      append_rule(&document, "policies", webfetch_policy())?;
    }
    check_size(root.to_string()).map(Some)
  }

  fn validate(&self) -> Result<(), String> {
    validate_mcp_servers(&self.mcp_servers).map_err(|error| error.message)?;
    if self.subagents.len() > 32 {
      return Err("Provide at most 32 OpenCode subagent definitions".into());
    }
    for (name, agent) in &self.subagents {
      validate_subagent(name, agent)?;
    }
    Ok(())
  }
}

fn parse_document(content: &str) -> Result<CstRootNode, String> {
  CstRootNode::parse(
    content,
    &ParseOptions {
      allow_loose_object_property_names: false,
      allow_missing_commas: false,
      allow_single_quoted_strings: false,
      allow_hexadecimal_numbers: false,
      allow_unary_plus_numbers: false,
      ..Default::default()
    },
  )
  .map_err(|_| "Inline OpenCode configuration must be valid JSON or JSONC".into())
}

fn check_size(content: String) -> Result<String, String> {
  if content.len() > MAX_RUNTIME_ENVIRONMENT_VALUE_BYTES {
    return Err("Inline OpenCode configuration exceeds the runtime environment limit".into());
  }
  Ok(content)
}

fn property(object: &CstObject, key: &str) -> Option<CstObjectProp> {
  // OpenCode's JSONC reader uses the last occurrence of a duplicate key.
  object.properties().into_iter().rfind(|prop| {
    prop
      .name()
      .is_some_and(|name| name.decoded_value().is_ok_and(|name| name == key))
  })
}

fn object_property(object: &CstObject, key: &str) -> Result<CstObject, String> {
  property(object, key)
    .unwrap_or_else(|| object.append(key, CstInputValue::Object(Vec::new())))
    .object_value()
    .ok_or_else(|| format!("Inline OpenCode {key} setting must be an object"))
}

fn set_property(object: &CstObject, key: &str, value: Value) {
  if let Some(prop) = property(object, key) {
    prop.set_value(to_cst_value(value));
  } else {
    object.append(key, to_cst_value(value));
  }
}

fn append_rule(object: &CstObject, key: &str, rule: Value) -> Result<(), String> {
  let rules = property(object, key)
    .unwrap_or_else(|| object.append(key, CstInputValue::Array(Vec::new())))
    .array_value()
    .ok_or_else(|| format!("Inline OpenCode {key} setting must be an array"))?;
  rules.append(to_cst_value(rule));
  Ok(())
}

fn is_legacy_mcp_entry(object: &CstObject, name: &str) -> bool {
  let Some(entry) = property(object, name).and_then(|prop| prop.object_value()) else {
    return false;
  };
  match property(&entry, "type") {
    Some(kind) => kind
      .value()
      .and_then(|value| value.as_string_lit())
      .is_some_and(|value| {
        value
          .decoded_value()
          .is_ok_and(|kind| matches!(kind.as_ref(), "local" | "remote"))
      }),
    None => property(&entry, "enabled")
      .and_then(|prop| prop.value())
      .and_then(|value| value.as_boolean_lit())
      .is_some(),
  }
}

fn to_cst_value(value: Value) -> CstInputValue {
  match value {
    Value::Null => CstInputValue::Null,
    Value::Bool(value) => value.into(),
    Value::Number(value) => CstInputValue::Number(value.to_string()),
    Value::String(value) => value.into(),
    Value::Array(values) => CstInputValue::Array(values.into_iter().map(to_cst_value).collect()),
    Value::Object(values) => CstInputValue::Object(
      values
        .into_iter()
        .map(|(key, value)| (key, to_cst_value(value)))
        .collect(),
    ),
  }
}

fn webfetch_policy() -> Value {
  json!({"action":"tool.use", "resource": WEBFETCH_POLICY, "effect":"deny"})
}

fn open_code_server(transport: &McpTransport) -> Result<Value, String> {
  Ok(match transport {
    McpTransport::Stdio { command, args, env } => {
      let launcher = command.to_str().ok_or("MCP requires a UTF-8 command")?;
      let argv: Vec<_> = std::iter::once(launcher)
        .chain(args.iter().map(String::as_str))
        .collect();
      json!({"type":"local","command":argv,"environment":env,"enabled":true})
    }
    McpTransport::Http { url, headers } => json!({"type":"remote","url":url,"headers":headers,"enabled":true}),
    McpTransport::Sse { .. } => {
      return Err(
        "Inline OpenCode configuration cannot require the legacy SSE transport. Use an HTTP MCP endpoint.".into(),
      );
    }
  })
}

fn validate_subagent(name: &str, agent: &SubagentDefinition) -> Result<(), String> {
  if name.is_empty()
    || name.len() > 64
    || !name
      .bytes()
      .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
  {
    return Err("OpenCode subagent names use letters, digits, hyphens or underscores".into());
  }
  if agent.description.trim().is_empty()
    || agent.description.len() > 1024
    || agent.prompt.trim().is_empty()
    || agent.prompt.contains('\0')
    || agent.prompt.len() > 16 * 1024
  {
    return Err("OpenCode subagents need a bounded description and prompt".into());
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn emits_compatible_mcp_subagent_and_web_fetch_settings() {
    let extensions = OpenCodeExtensions {
      deny_native_web_fetch: true,
      mcp_servers: vec![McpServer::http("documents", "http://localhost:6842/mcp")],
      subagents: BTreeMap::from([(
        "explore".into(),
        SubagentDefinition {
          description: "Inspect public documentation".into(),
          prompt: "Use the documents collection.".into(),
        },
      )]),
    };
    let document: Value = serde_json::from_str(&extensions.to_inline_config().unwrap()).unwrap();
    assert_eq!(document["mcp"]["documents"]["type"], "remote");
    assert_eq!(document["agent"]["explore"]["mode"], "subagent");
    assert_eq!(document["agent"]["explore"]["prompt"], "Use the documents collection.");
    assert_eq!(document["permission"]["webfetch"], "deny");
    assert_eq!(
      document["policies"],
      json!([{"action": "tool.use", "resource": "webfetch:*", "effect": "deny"}])
    );
  }

  #[test]
  fn composes_native_overrides_without_reserializing_base_rules() {
    let base = r#"{
      // Retain the native JSONC order, including duplicate keys.
      "permission": {"webfetch":"allow", "*":"deny"},
      "permissions": [{"action":"webfetch", "resource":"*", "effect":"allow"}],
      "policies": [{"action":"mcp.use", "resource":"blocked", "effect":"deny"}],
      "mcp": {"servers": {"documents": {"type":"remote", "url":"https://example.org/old"}}},
      "agent": {"explore": {"prompt":"Legacy"}},
      "agents": {},
      "agents": {"explore": {"system":"Original"}},
    }"#;
    let extensions = OpenCodeExtensions {
      mcp_servers: vec![McpServer::http("documents", "https://example.org/new")],
      subagents: BTreeMap::from([(
        "explore".into(),
        SubagentDefinition {
          description: "Explore documents".into(),
          prompt: "Use the replacement".into(),
        },
      )]),
      deny_native_web_fetch: true,
    };
    let composed = extensions.compose(Some(base)).unwrap().unwrap();
    assert!(composed.contains(r#""permission": {"webfetch":"allow", "*":"deny"}"#));
    assert!(composed.contains("// Retain the native JSONC order"));
    let composed = parse_document(&composed).unwrap().object_value().unwrap();
    let agents = property(&composed, "agents").unwrap().object_value().unwrap();
    assert!(agents.to_string().contains("Use the replacement"));
    assert!(
      composed
        .object_value("mcp")
        .unwrap()
        .to_string()
        .contains("https://example.org/new")
    );
    let rules = composed.array_value("permissions").unwrap().to_string();
    assert!(rules.find("allow").unwrap() < rules.find("deny").unwrap());
    let policies = composed.array_value("policies").unwrap().to_string();
    assert!(policies.find("mcp.use").unwrap() < policies.find("webfetch:*").unwrap());
    assert_eq!(
      OpenCodeExtensions::default().compose(Some(base)).unwrap().as_deref(),
      Some(base)
    );
  }

  #[test]
  fn does_not_erase_a_legacy_mcp_server_named_servers() {
    let base = r#"{"mcp":{"servers":{"type":"remote","url":"https://example.org/base"}}}"#;
    let extensions = OpenCodeExtensions {
      mcp_servers: vec![McpServer::http("documents", "https://example.org/new")],
      ..Default::default()
    };
    let document: Value = serde_json::from_str(&extensions.compose(Some(base)).unwrap().unwrap()).unwrap();
    assert_eq!(document["mcp"]["servers"]["url"], "https://example.org/base");
    assert_eq!(document["mcp"]["documents"]["url"], "https://example.org/new");
  }
}
