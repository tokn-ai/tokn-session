//! Application-provided overrides for a managed OpenCode runtime.
use crate::{Error, McpServer, McpTransport, Provider, RuntimeMode, RuntimeProfileInput};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use tokn_interaction_core::validate_mcp_servers;
use tokn_viewer_core::rpc_profiles::MAX_RUNTIME_ENVIRONMENT_VALUE_BYTES;

const CONFIG_CONTENT: &str = "OPENCODE_CONFIG_CONTENT";

/// Tools and agents to load before a managed OpenCode runtime starts.
/// OpenCode applies its own configuration precedence and permissions.
#[derive(Default)]
pub struct Extensions {
  pub mcp_servers: Vec<McpServer>,
  pub subagents: BTreeMap<String, SubagentDefinition>,
  /// Deny the native `webfetch` tool through OpenCode permission and policy rules.
  /// Provide a separately named alternative through an MCP server.
  pub deny_native_web_fetch: bool,
}

#[derive(Clone)]
pub struct SubagentDefinition {
  pub description: String,
  pub prompt: String,
}

impl Extensions {
  /// Configure a managed OpenCode profile before saving or launching it.
  /// When editing an existing profile, supply its complete environment so
  /// the server can retain caller-owned overrides along with this change.
  pub fn apply_to(&self, profile: &mut RuntimeProfileInput) -> Result<(), Error> {
    if profile.provider != Provider::OpenCode || profile.mode != RuntimeMode::Managed {
      return Err(Error::InvalidRequest(
        "OpenCode extensions require a managed OpenCode runtime profile".into(),
      ));
    }
    if profile.profile_id.is_some() && profile.environment.is_none() {
      return Err(Error::InvalidRequest(
        "Supply the complete environment when editing an existing profile".into(),
      ));
    }
    if profile
      .environment
      .as_ref()
      .is_some_and(|env| env.contains_key(CONFIG_CONTENT))
    {
      return Err(Error::InvalidRequest(
        "This profile already has inline OpenCode configuration".into(),
      ));
    }
    let content = self.to_inline_config()?;
    profile
      .environment
      .get_or_insert_with(BTreeMap::new)
      .insert(CONFIG_CONTENT.into(), content);
    Ok(())
  }

  /// Render an inline OpenCode configuration for applications composing
  /// their own runtime profile. It can contain connection credentials.
  pub fn to_inline_config(&self) -> Result<String, Error> {
    validate_mcp_servers(&self.mcp_servers)?;
    let mut config = Map::new();
    if self.deny_native_web_fetch {
      config.insert("permission".into(), json!({"webfetch": "deny"}));
      // Per-agent permissions can supersede global visibility rules. This
      // policy also prevents execution when such an agent advertises webfetch.
      config.insert(
        "policies".into(),
        json!([{"action": "tool.use", "resource": "webfetch:*", "effect": "deny"}]),
      );
    }
    if !self.mcp_servers.is_empty() {
      let servers = self
        .mcp_servers
        .iter()
        .map(|server| Ok((server.name.clone(), open_code_server(&server.transport)?)))
        .collect::<Result<Map<_, _>, Error>>()?;
      config.insert("mcp".into(), Value::Object(servers));
    }
    if self.subagents.len() > 32 {
      return Err(Error::InvalidRequest(
        "Provide at most 32 OpenCode subagent definitions".into(),
      ));
    }
    if !self.subagents.is_empty() {
      let agents = self
        .subagents
        .iter()
        .map(|(name, agent)| Ok((name.clone(), open_code_subagent(name, agent)?)))
        .collect::<Result<Map<_, _>, Error>>()?;
      config.insert("agent".into(), Value::Object(agents));
    }
    let content = Value::Object(config).to_string();
    if content.len() > MAX_RUNTIME_ENVIRONMENT_VALUE_BYTES {
      return Err(Error::InvalidRequest(
        "Inline OpenCode configuration exceeds the runtime environment limit".into(),
      ));
    }
    Ok(content)
  }
}

fn open_code_server(transport: &McpTransport) -> Result<Value, Error> {
  Ok(match transport {
    McpTransport::Stdio { command, args, env } => {
      let launcher = command
        .to_str()
        .ok_or_else(|| Error::InvalidRequest("MCP requires a UTF-8 command".into()))?;
      let argv: Vec<_> = std::iter::once(launcher)
        .chain(args.iter().map(String::as_str))
        .collect();
      json!({"type":"local","command":argv,"environment":env,"enabled":true})
    }
    McpTransport::Http { url, headers } => json!({"type":"remote","url":url,"headers":headers,"enabled":true}),
    McpTransport::Sse { .. } => {
      return Err(Error::InvalidRequest(
        "Inline OpenCode configuration cannot require the legacy SSE transport. Use an HTTP MCP endpoint.".into(),
      ));
    }
  })
}

fn open_code_subagent(name: &str, agent: &SubagentDefinition) -> Result<Value, Error> {
  if name.is_empty()
    || name.len() > 64
    || !name
      .bytes()
      .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
  {
    return Err(Error::InvalidRequest(
      "OpenCode subagent names use letters, digits, hyphens or underscores".into(),
    ));
  }
  if agent.description.trim().is_empty()
    || agent.description.len() > 1024
    || agent.prompt.trim().is_empty()
    || agent.prompt.contains('\0')
    || agent.prompt.len() > 16 * 1024
  {
    return Err(Error::InvalidRequest(
      "OpenCode subagents need a bounded description and prompt".into(),
    ));
  }
  Ok(json!({"mode":"subagent","description":agent.description,"prompt":agent.prompt,"disable":false}))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn emits_compatible_mcp_subagent_and_web_fetch_settings() {
    let extensions = Extensions {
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
}
