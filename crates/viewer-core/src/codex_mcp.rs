//! Managed Codex MCP definitions and their credential-free public identities.
use crate::rpc_profiles::valid_environment_key;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fmt, path::PathBuf};
use tokn_interaction_core::{McpServer, McpTransport, validate_mcp_servers};
use uuid::{Uuid, Variant};

/// The caller-facing alias and connection settings for a managed Codex MCP server.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CodexMcpServer {
  pub name: String,
  pub transport: CodexMcpTransport,
}

/// Credentials are referenced by key in the profile's saved private environment.
#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum CodexMcpTransport {
  Stdio {
    command: PathBuf,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env_vars: Vec<String>,
  },
  StreamableHttp {
    url: String,
    #[serde(default)]
    env_http_headers: BTreeMap<String, String>,
  },
}

impl fmt::Debug for CodexMcpTransport {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    let variant = match self {
      Self::Stdio { .. } => "Stdio",
      Self::StreamableHttp { .. } => "StreamableHttp",
    };
    formatter.debug_struct(variant).finish_non_exhaustive()
  }
}

impl CodexMcpTransport {
  fn all_environment_keys(&self, mut check: impl FnMut(&str) -> bool) -> bool {
    match self {
      Self::Stdio { env_vars, .. } => env_vars.iter().all(|name| check(name)),
      Self::StreamableHttp { env_http_headers, .. } => env_http_headers.values().all(|name| check(name)),
    }
  }

  fn validation_transport(&self) -> Result<McpTransport, String> {
    if !self.all_environment_keys(valid_environment_key) {
      return Err("Codex MCP environment references must be valid environment keys".into());
    }
    match self {
      Self::Stdio {
        command,
        args,
        env_vars,
      } => {
        let env: BTreeMap<_, _> = env_vars.iter().cloned().map(|name| (name, String::new())).collect();
        if env.len() != env_vars.len() {
          return Err("Codex MCP stdio environment references must be unique".into());
        }
        Ok(McpTransport::Stdio {
          command: command.clone(),
          args: args.clone(),
          env,
        })
      }
      Self::StreamableHttp { url, env_http_headers } => Ok(McpTransport::Http {
        url: url.clone(),
        headers: env_http_headers.clone(),
      }),
    }
  }
}

/// Public profile metadata. The definition and environment references stay private.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CodexMcpServerInfo {
  pub name: String,
  pub native_name: String,
}

pub fn validate_codex_mcp_servers(servers: &[CodexMcpServer]) -> Result<(), String> {
  validate_definitions(servers.iter())
}

pub(crate) fn validate_definitions<'a>(
  servers: impl ExactSizeIterator<Item = &'a CodexMcpServer>,
) -> Result<(), String> {
  if servers.len() > 32 {
    return Err("Provide at most 32 Codex MCP servers".into());
  }
  let bounded = servers
    .map(|server| {
      Ok(McpServer {
        name: server.name.clone(),
        transport: server.transport.validation_transport()?,
      })
    })
    .collect::<Result<Vec<_>, String>>()?;
  validate_mcp_servers(&bounded).map_err(|error| error.message)
}

pub(crate) fn validate_environment_references<'a>(
  servers: impl IntoIterator<Item = &'a CodexMcpServer>,
  environment: &BTreeMap<String, String>,
) -> Result<(), String> {
  for server in servers {
    if !server
      .transport
      .all_environment_keys(|name| environment.contains_key(name))
    {
      return Err("Codex MCP environment references must exist in the saved private profile environment".into());
    }
    if let CodexMcpTransport::StreamableHttp { env_http_headers, .. } = &server.transport
      && env_http_headers
        .values()
        .filter_map(|name| environment.get(name))
        .any(|value| value.len() > 4096 || value.chars().any(char::is_control))
    {
      return Err(
        "Codex MCP HTTP headers require bounded, valid values in the saved private profile environment".into(),
      );
    }
  }
  Ok(())
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredCodexMcpServer {
  pub(crate) native_name: String,
  pub(crate) server: CodexMcpServer,
}

impl StoredCodexMcpServer {
  pub(crate) fn new(server: CodexMcpServer) -> Self {
    Self {
      native_name: new_native_name(),
      server,
    }
  }

  pub(crate) fn info(&self) -> CodexMcpServerInfo {
    CodexMcpServerInfo {
      name: self.server.name.clone(),
      native_name: self.native_name.clone(),
    }
  }

  pub(crate) fn valid_native_name(&self) -> bool {
    let Some(suffix) = self.native_name.strip_prefix("tokn_") else {
      return false;
    };
    suffix.len() == 32
      && Uuid::parse_str(suffix).is_ok_and(|id| {
        id.get_version_num() == 4 && id.get_variant() == Variant::RFC4122 && id.simple().to_string() == suffix
      })
  }

  pub(crate) fn rotate_if_environment_changed(
    &mut self,
    previous: &BTreeMap<String, String>,
    current: &BTreeMap<String, String>,
  ) {
    if !self
      .server
      .transport
      .all_environment_keys(|name| previous.get(name) == current.get(name))
    {
      self.native_name = new_native_name();
    }
  }

  /// Render only the native provider's connection fields, using references
  /// rather than substituting the profile's private environment values.
  pub(crate) fn native_table(&self) -> Value {
    match &self.server.transport {
      CodexMcpTransport::Stdio {
        command,
        args,
        env_vars,
      } => json!({"command":command,"args":args,"env_vars":env_vars}),
      CodexMcpTransport::StreamableHttp { url, env_http_headers } => {
        json!({"url":url,"env_http_headers":env_http_headers})
      }
    }
  }
}

fn new_native_name() -> String {
  format!("tokn_{}", Uuid::new_v4().simple())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn public_definitions_only_accept_bounded_references_and_redact_debug_transport_fields() {
    let stdio: CodexMcpServer = serde_json::from_value(json!({
      "name":"local", "transport":{"type":"stdio", "command":"fixture-tools"}
    }))
    .unwrap();
    assert!(validate_codex_mcp_servers(&[stdio]).is_ok());
    let remote: CodexMcpServer = serde_json::from_value(json!({
      "name":"remote", "transport":{
        "type":"streamable_http", "url":"http://localhost/private-endpoint", "env_http_headers":{"Authorization":"PRIVATE_FIXTURE"}
      }
    }))
    .unwrap();
    assert!(validate_codex_mcp_servers(std::slice::from_ref(&remote)).is_ok());
    let debug = format!("{remote:?}");
    assert!(
      !debug.contains("private-endpoint") && !debug.contains("Authorization") && !debug.contains("PRIVATE_FIXTURE")
    );

    for transport in [
      json!({"type":"stdio", "command":"fixture-tools", "env":{"SECRET":"value"}}),
      json!({"type":"streamable_http", "url":"http://localhost", "http_headers":{"Authorization":"value"}}),
      json!({"type":"sse", "url":"http://localhost"}),
    ] {
      assert!(serde_json::from_value::<CodexMcpServer>(json!({"name":"fixture", "transport":transport})).is_err());
    }
    for transport in [
      json!({"type":"stdio", "command":"fixture-tools", "env_vars":["PRIVATE_FIXTURE","PRIVATE_FIXTURE"]}),
      json!({"type":"stdio", "command":"fixture-tools", "env_vars":["invalid=assignment"]}),
      json!({"type":"streamable_http", "url":"http://localhost", "env_http_headers":{"Authorization":"FIRST","authorization":"SECOND"}}),
      json!({"type":"streamable_http", "url":"http://embedded:secret@localhost"}),
    ] {
      let server = serde_json::from_value::<CodexMcpServer>(json!({"name":"fixture", "transport":transport})).unwrap();
      assert!(validate_codex_mcp_servers(&[server]).is_err());
    }
  }
}
