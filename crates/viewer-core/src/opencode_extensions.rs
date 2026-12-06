//! Application-owned extensions layered over a managed OpenCode profile.
use jsonc_parser::{
  ParseOptions,
  ast::Value as AstValue,
  cst::{CstInputValue, CstObject, CstObjectProp, CstRootNode},
  parse_to_ast,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use tokn_interaction_core::{McpServer, McpTransport, validate_mcp_servers};

use crate::rpc_profiles::MAX_RUNTIME_ENVIRONMENT_VALUE_BYTES;

pub(crate) const CONFIG_CONTENT: &str = "OPENCODE_CONFIG_CONTENT";
const MAX_MCP_TOOL_PERMISSIONS: usize = 128;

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
  #[serde(skip_serializing_if = "OpenCodeToolPolicy::is_empty")]
  pub tool_policy: OpenCodeToolPolicy,
}

/// Native tool rules attached to an OpenCode overlay.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct OpenCodeToolPolicy {
  /// Disable the stock model tool and OpenCode's native web-search providers.
  /// MCP search tools retain their own permissions.
  pub deny_native_web_search: bool,
  /// Native permission effects keyed by a server in this overlay and the
  /// tool's normalized name. OpenCode evaluates the resulting exact action
  /// (`server_tool`), with its own agent, session, and managed policy precedence.
  pub mcp_permissions: BTreeMap<String, BTreeMap<String, OpenCodePermissionEffect>>,
}

impl OpenCodeToolPolicy {
  /// Assign or replace the rule for one tool. Names are validated with the overlay.
  pub fn with_mcp_permission(
    mut self,
    server: impl Into<String>,
    tool: impl Into<String>,
    effect: OpenCodePermissionEffect,
  ) -> Self {
    self
      .mcp_permissions
      .entry(server.into())
      .or_default()
      .insert(tool.into(), effect);
    self
  }

  pub fn is_empty(&self) -> bool {
    !self.deny_native_web_search && self.mcp_permissions.is_empty()
  }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenCodePermissionEffect {
  Ask,
  Allow,
  Deny,
}

#[derive(Default)]
struct ToolRules {
  permissions: Vec<Value>,
  policies: Vec<Value>,
}

impl ToolRules {
  fn add(&mut self, action: &str, effect: OpenCodePermissionEffect) {
    self
      .permissions
      .push(json!({"action": action, "resource": "*", "effect": effect}));
    // Agent and session rules can supersede ordinary permissions. The exact
    // tool.use deny also covers those invocations.
    if effect == OpenCodePermissionEffect::Deny {
      self
        .policies
        .push(json!({"action": "tool.use", "resource": format!("{action}:*"), "effect": "deny"}));
    }
  }
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SubagentDefinition {
  pub description: String,
  pub prompt: String,
}

impl OpenCodeExtensions {
  pub fn is_empty(&self) -> bool {
    self.mcp_servers.is_empty()
      && self.subagents.is_empty()
      && !self.deny_native_web_fetch
      && self.tool_policy.is_empty()
  }

  /// Render the standalone configuration used by caller-owned environments.
  pub fn to_inline_config(&self) -> Result<String, String> {
    let rules = self.tool_rules()?;
    let mut config = Map::new();
    if self.deny_native_web_fetch {
      config.insert("permission".into(), json!({"webfetch": "deny"}));
    }
    if self.tool_policy.deny_native_web_search {
      config.insert("websearch".into(), Value::Bool(false));
    }
    if !rules.permissions.is_empty() {
      config.insert("permissions".into(), Value::Array(rules.permissions));
    }
    if !rules.policies.is_empty() {
      config.insert("policies".into(), Value::Array(rules.policies));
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
    let rules = self.tool_rules()?;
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
    for (name, agent) in &self.subagents {
      apply_subagent(&document, name, agent)?;
    }
    if self.tool_policy.deny_native_web_search {
      set_property(&document, "websearch", Value::Bool(false));
    }
    append_rules(&document, "permissions", rules.permissions)?;
    append_rules(&document, "policies", rules.policies)?;
    check_size(root.to_string()).map(Some)
  }

  pub(crate) fn validate(&self) -> Result<(), String> {
    self.tool_rules().map(|_| ())
  }

  fn tool_rules(&self) -> Result<ToolRules, String> {
    validate_mcp_servers(&self.mcp_servers).map_err(|error| error.message)?;
    if self.subagents.len() > 32 {
      return Err("Provide at most 32 OpenCode subagent definitions".into());
    }
    for (name, agent) in &self.subagents {
      validate_subagent(name, agent)?;
    }
    let mut rules = ToolRules::default();
    if self.deny_native_web_fetch {
      rules.add("webfetch", OpenCodePermissionEffect::Deny);
    }
    if self.tool_policy.deny_native_web_search {
      rules.add("websearch", OpenCodePermissionEffect::Deny);
      rules
        .policies
        .push(json!({"action": "websearch.use", "resource": "*", "effect": "deny"}));
    }
    let mut actions = BTreeSet::new();
    for (server, tools) in &self.tool_policy.mcp_permissions {
      if !self.mcp_servers.iter().any(|configured| configured.name == *server) {
        return Err("OpenCode tool permissions require a server in the same MCP overlay".into());
      }
      if tools.is_empty() {
        return Err("Provide at least one OpenCode tool permission for each selected MCP server".into());
      }
      for (tool, effect) in tools {
        if tool.is_empty()
          || tool.len() > 128
          || !tool
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
          return Err("OpenCode tool permissions require an exact normalized MCP tool name".into());
        }
        let action = format!("{server}_{tool}");
        if !actions.insert(action.to_ascii_lowercase()) {
          return Err("OpenCode MCP tool permissions must have distinct native action names".into());
        }
        if actions.len() > MAX_MCP_TOOL_PERMISSIONS {
          return Err("Provide at most 128 OpenCode MCP tool permissions".into());
        }
        rules.add(&action, *effect);
      }
    }
    Ok(rules)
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
  object.properties().into_iter().rfind(|prop| named(prop, key))
}

fn named(property: &CstObjectProp, key: &str) -> bool {
  property
    .name()
    .is_some_and(|name| name.decoded_value().is_ok_and(|name| name == key))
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

fn append_rules(object: &CstObject, key: &str, rules: Vec<Value>) -> Result<(), String> {
  if rules.is_empty() {
    return Ok(());
  }
  let existing = property(object, key)
    .unwrap_or_else(|| object.append(key, CstInputValue::Array(Vec::new())))
    .array_value()
    .ok_or_else(|| format!("Inline OpenCode {key} setting must be an array"))?;
  for rule in rules {
    existing.append(to_cst_value(rule));
  }
  Ok(())
}

fn agent_section(document: &CstObject, name: &str) -> Option<CstObject> {
  property(document, name).and_then(|section| section.object_value())
}

fn apply_subagent(document: &CstObject, name: &str, agent: &SubagentDefinition) -> Result<(), String> {
  // The normalizer uses whole entries, in precedence order: agents, mode, agent.
  if let Some(entry) = agent_section(document, "agents").and_then(|agents| property(&agents, name)) {
    patch_agent_entry(&entry, "system", agent)?;
    return Ok(());
  }

  let legacy = agent_section(document, "agent").and_then(|agents| property(&agents, name));
  if let Some((modes, entry)) =
    agent_section(document, "mode").and_then(|modes| property(&modes, name).map(|entry| (modes, entry)))
  {
    // A malformed mode is ignored before precedence is applied. Leave competing
    // legacy definitions alone rather than guessing which permission set wins.
    if legacy.is_some() {
      return Err("Cannot override a subagent defined in both legacy OpenCode mode and agent settings".into());
    }
    let content = patch_agent_entry(&entry, "prompt", agent)?.to_string();
    let copied = parse_to_ast(&content, &Default::default(), &Default::default())
      .ok()
      .and_then(|parsed| parsed.value)
      .ok_or("Could not copy the legacy OpenCode mode entry")?;
    for entry in modes.properties().into_iter().filter(|entry| named(entry, name)) {
      entry.remove();
    }
    // OpenCode forces mode entries primary. Move just this entry to the
    // ordinary legacy map so OpenCode still migrates its other fields.
    object_property(document, "agent")?.append(name, ordered_value(copied));
    return Ok(());
  }

  if let Some(entry) = legacy {
    patch_agent_entry(&entry, "prompt", agent)?;
  } else {
    set_property(
      &object_property(document, "agents")?,
      name,
      json!({"mode":"subagent", "description":agent.description, "system":agent.prompt, "disabled":false}),
    );
  }
  Ok(())
}

fn patch_agent_entry(entry: &CstObjectProp, prompt_key: &str, agent: &SubagentDefinition) -> Result<CstObject, String> {
  let entry = entry
    .object_value()
    .ok_or("Inline OpenCode agent entry must be an object")?;
  // Leave malformed entries alone so the override cannot revive a higher-priority definition.
  for key in ["description", prompt_key, "mode"] {
    let Some(value) = property(&entry, key) else { continue };
    let value = value
      .value()
      .and_then(|value| value.as_string_lit())
      .ok_or_else(|| format!("Inline OpenCode agent {key} setting is invalid"))?;
    if key == "mode"
      && !value
        .decoded_value()
        .is_ok_and(|mode| matches!(mode.as_ref(), "subagent" | "primary" | "all"))
    {
      return Err("Inline OpenCode agent mode setting is invalid".into());
    }
  }
  set_property(&entry, "mode", json!("subagent"));
  set_property(&entry, "description", json!(agent.description));
  set_property(&entry, prompt_key, json!(agent.prompt));
  Ok(entry)
}

// The AST retains property order and repeated keys. Sorting a legacy
// permission object can change which of its matching rules wins.
fn ordered_value(value: AstValue<'_>) -> CstInputValue {
  match value {
    AstValue::NullKeyword(_) => CstInputValue::Null,
    AstValue::BooleanLit(value) => CstInputValue::Bool(value.value),
    AstValue::NumberLit(value) => CstInputValue::Number(value.value.into()),
    AstValue::StringLit(value) => CstInputValue::String(value.value.into_owned()),
    AstValue::Array(value) => CstInputValue::Array(value.elements.into_iter().map(ordered_value).collect()),
    AstValue::Object(value) => CstInputValue::Object(
      value
        .properties
        .into_iter()
        .map(|property| (property.name.into_string(), ordered_value(property.value)))
        .collect(),
    ),
  }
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
      ..Default::default()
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
      ..Default::default()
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
  fn older_overlays_round_trip_without_an_empty_tool_policy() {
    let saved = json!({"mcp_servers": [], "subagents": {}, "deny_native_web_fetch": true});
    let extensions: OpenCodeExtensions = serde_json::from_value(saved.clone()).unwrap();
    assert!(extensions.tool_policy.is_empty());
    assert_eq!(serde_json::to_value(extensions).unwrap(), saved);
  }

  #[test]
  fn appends_exact_tool_permissions_and_native_search_guards_to_jsonc() {
    let base = r#"{
      // Retain the caller's legacy and ordered settings.
      "permission": {"docs_*":"deny", "*":"ask"},
      "permissions": [{"action":"docs_lookup", "resource":"*", "effect":"deny"}],
      "policies": [{"action":"provider.use", "resource":"example", "effect":"deny"}],
      "websearch": {"provider":"exa"},
      "mcp": {"servers": {"docs": {"type":"remote", "url":"https://example.org/old"}}},
    }"#;
    let extensions = OpenCodeExtensions {
      mcp_servers: vec![McpServer::http("docs", "https://example.org/new")],
      tool_policy: OpenCodeToolPolicy {
        deny_native_web_search: true,
        ..Default::default()
      }
      .with_mcp_permission("docs", "lookup", OpenCodePermissionEffect::Allow)
      .with_mcp_permission("docs", "lookup_private", OpenCodePermissionEffect::Deny)
      .with_mcp_permission("docs", "lookup_sensitive", OpenCodePermissionEffect::Ask),
      ..Default::default()
    };
    let composed = extensions.compose(Some(base)).unwrap().unwrap();
    assert!(composed.contains("// Retain the caller's legacy and ordered settings."));
    assert!(composed.contains(r#""permission": {"docs_*":"deny", "*":"ask"}"#));
    assert!(composed.contains(r#""websearch": false"#));
    let root = parse_document(&composed).unwrap().object_value().unwrap();
    let permissions: Value = serde_json::from_str(&root.array_value("permissions").unwrap().to_string()).unwrap();
    let policies: Value = serde_json::from_str(&root.array_value("policies").unwrap().to_string()).unwrap();
    assert_eq!(
      permissions,
      json!([
        {"action":"docs_lookup", "resource":"*", "effect":"deny"},
        {"action":"websearch", "resource":"*", "effect":"deny"},
        {"action":"docs_lookup", "resource":"*", "effect":"allow"},
        {"action":"docs_lookup_private", "resource":"*", "effect":"deny"},
        {"action":"docs_lookup_sensitive", "resource":"*", "effect":"ask"},
      ])
    );
    assert_eq!(
      policies,
      json!([
        {"action":"provider.use", "resource":"example", "effect":"deny"},
        {"action":"tool.use", "resource":"websearch:*", "effect":"deny"},
        {"action":"websearch.use", "resource":"*", "effect":"deny"},
        {"action":"tool.use", "resource":"docs_lookup_private:*", "effect":"deny"},
      ])
    );

    let inline: Value = serde_json::from_str(&extensions.to_inline_config().unwrap()).unwrap();
    assert_eq!(
      inline["permissions"].as_array().unwrap(),
      &permissions.as_array().unwrap()[1..]
    );
    assert_eq!(
      inline["policies"].as_array().unwrap(),
      &policies.as_array().unwrap()[1..]
    );
    assert_eq!(inline["websearch"], false);
  }

  #[test]
  fn rejects_permissions_for_other_servers_patterns_and_ambiguous_native_actions() {
    let mut extensions = OpenCodeExtensions {
      mcp_servers: vec![
        McpServer::http("docs", "https://example.org/a"),
        McpServer::http("docs_lookup", "https://example.org/b"),
      ],
      ..Default::default()
    };
    extensions.tool_policy =
      OpenCodeToolPolicy::default().with_mcp_permission("external", "lookup", OpenCodePermissionEffect::Allow);
    assert!(extensions.validate().unwrap_err().contains("same MCP overlay"));

    for tool in ["*", "lookup?private", "lookup.private", ""] {
      extensions.tool_policy =
        OpenCodeToolPolicy::default().with_mcp_permission("docs", tool, OpenCodePermissionEffect::Allow);
      assert!(extensions.validate().unwrap_err().contains("exact normalized"));
    }

    extensions.tool_policy = OpenCodeToolPolicy::default()
      .with_mcp_permission("docs", "lookup_private", OpenCodePermissionEffect::Deny)
      .with_mcp_permission("docs_lookup", "private", OpenCodePermissionEffect::Allow);
    assert!(extensions.validate().unwrap_err().contains("distinct native action"));
  }

  fn subagent_overlay(names: &[&str]) -> OpenCodeExtensions {
    OpenCodeExtensions {
      subagents: names
        .iter()
        .map(|name| {
          (
            (*name).into(),
            SubagentDefinition {
              description: "New configured description".into(),
              prompt: "New configured prompt".into(),
            },
          )
        })
        .collect(),
      ..Default::default()
    }
  }

  #[test]
  fn keeps_fields_and_explicit_rule_order_in_the_winning_native_agent() {
    let base = r#"{
      "agent": {"explore": {"permission": "allow"}},
      "mode": {"explore": {"permission": "allow"}},
      "agents": {"explore": {
        "mode": "all", "description": "Previous", "system": "Previous",
        "model": {"providerID": "local", "model": "selected", "variant": "fast"},
        "hidden": true, "disabled": true,
        "permissions": [
          {"action": "shell", "resource": "safe", "effect": "allow"},
          {"action": "shell", "resource": "*", "effect": "deny"}
        ]
      }}
    }"#;
    let composed = subagent_overlay(&["explore"]).compose(Some(base)).unwrap().unwrap();
    let after: Value = serde_json::from_str(&composed).unwrap();
    let before: Value = serde_json::from_str(base).unwrap();
    let winning = &after["agents"]["explore"];
    assert_eq!(winning["mode"], "subagent");
    assert_eq!(winning["system"], "New configured prompt");
    assert_eq!(winning["description"], "New configured description");
    for key in ["model", "hidden", "disabled", "permissions"] {
      assert_eq!(winning[key], before["agents"]["explore"][key]);
    }
    assert_eq!(after["mode"], before["mode"]);
    assert_eq!(after["agent"], before["agent"]);
  }

  #[test]
  fn overrides_an_ordinary_legacy_agent_in_place_with_its_permissions() {
    let base = r#"{
      // Caller settings and permission order.
      "agent": {"explore": {
        "prompt": "Previous", "model": "local/selected", "hidden": true, "disable": true,
        "permission": {"bash": {"safe": "allow", "*": "deny"}, "*": "deny"}
      }},
      "agents": {"other": {"system": "Leave this alone"}},
    }"#;
    let composed = subagent_overlay(&["explore"]).compose(Some(base)).unwrap().unwrap();
    assert!(composed.contains("// Caller settings and permission order."));
    assert!(composed.contains(r#""permission": {"bash": {"safe": "allow", "*": "deny"}, "*": "deny"}"#));
    assert!(composed.contains(r#""model": "local/selected", "hidden": true, "disable": true"#));
    let root = parse_document(&composed).unwrap().object_value().unwrap();
    let entry = property(&agent_section(&root, "agent").unwrap(), "explore")
      .unwrap()
      .object_value()
      .unwrap();
    assert!(entry.to_string().contains(r#""prompt": "New configured prompt""#));
    assert!(entry.to_string().contains(r#""mode": "subagent""#));
    assert!(property(&agent_section(&root, "agents").unwrap(), "explore").is_none());
  }

  #[test]
  fn moves_standalone_legacy_modes_preserving_order_and_duplicate_permission_rules() {
    let base = r#"{
      // Preserve unrelated UTF-8 content: café.
      "agent": { "existing": {"prompt": "Keep the existing agent"} },
      "mode": {
        "explore": {"prompt":"Ignored duplicate"},
        "explore": {
          // This comment belongs to the moved entry.
          "prompt":"Previous", "hidden":true, "disable":true, "model":"local/selected",
          "permission": {"bash": {"safe": "allow", "*": "ask", "*": "deny"}, "*": "deny"}
        },
        "inspect": {"permission": "deny"},
        "other": {"prompt": "Keep the primary mode"}
      }
    }"#;
    let composed = subagent_overlay(&["explore", "inspect"])
      .compose(Some(base))
      .unwrap()
      .unwrap();
    assert!(composed.contains("// Preserve unrelated UTF-8 content: café."));
    let root = parse_document(&composed).unwrap().object_value().unwrap();
    let modes = agent_section(&root, "mode").unwrap();
    assert!(property(&modes, "explore").is_none());
    assert!(property(&modes, "inspect").is_none());
    assert!(property(&modes, "other").is_some());
    let agents = agent_section(&root, "agent").unwrap();
    assert!(property(&agents, "existing").is_some());
    let explore = property(&agents, "explore").unwrap().object_value().unwrap();
    let fields: Value = serde_json::from_str(&explore.to_string()).unwrap();
    assert_eq!(fields["mode"], "subagent");
    assert_eq!(fields["model"], "local/selected");
    assert_eq!(fields["hidden"], true);
    assert_eq!(fields["disable"], true);
    let permission = property(&explore, "permission").unwrap().object_value().unwrap();
    let bash = property(&permission, "bash").unwrap().object_value().unwrap();
    let rules: Vec<_> = bash
      .properties()
      .into_iter()
      .map(|rule| {
        let key = rule.name().unwrap().decoded_value().unwrap();
        let effect = rule.value().unwrap().as_string_lit().unwrap().decoded_value().unwrap();
        (key, effect)
      })
      .collect();
    assert_eq!(
      rules,
      [
        ("safe".to_owned(), "allow".to_owned()),
        ("*".to_owned(), "ask".to_owned()),
        ("*".to_owned(), "deny".to_owned())
      ]
    );
    let inspect = property(&agents, "inspect").unwrap().object_value().unwrap();
    let inspect: Value = serde_json::from_str(&inspect.to_string()).unwrap();
    assert_eq!(inspect["permission"], "deny");
    assert_eq!(inspect["mode"], "subagent");
  }

  #[test]
  fn declines_ambiguous_or_invalid_existing_entries_before_changing_the_winner() {
    let extensions = subagent_overlay(&["explore"]);
    let duplicate = r#"{"mode":{"explore":{"permission":"allow"}},"agent":{"explore":{"permission":"deny"}}}"#;
    let malformed = r#"{"agents":{"explore":{"mode":false}},"agent":{"explore":{"permission":"deny"}}}"#;
    assert!(extensions.compose(Some(duplicate)).unwrap_err().contains("both legacy"));
    assert!(
      extensions
        .compose(Some(malformed))
        .unwrap_err()
        .contains("mode setting is invalid")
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
