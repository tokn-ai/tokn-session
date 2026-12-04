//! Session-owned MCP configuration and a credential-free native catalog.
use crate::InteractionError;
use serde::{Deserialize, Serialize};
use std::{
  collections::{BTreeMap, BTreeSet},
  fmt,
  path::{Path, PathBuf},
};

/// The daemon's retained outcome for one exact live MCP replacement request.
/// Acknowledgment records the provider's reply. Later configuration and tool
/// readiness are independent of that reply.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum McpReplacementReceiptStatus {
  Pending,
  Acknowledged,
  Uncertain,
  Failed,
  /// There is no matching retained admission in this process.
  Unknown,
}

/// Codex's connection state for one named server on a live native thread.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexMcpServerState {
  NotStarted,
  Starting,
  Connected,
  AuthenticationRequired,
  Failed,
  Cancelled,
  Disabled,
  /// Codex returned the server without a recognized connection state.
  Unknown,
  /// Codex did not return an entry for the requested server.
  NotReported,
}

/// Keep the exact native server name while bounding the selector on the wire.
pub fn validate_codex_mcp_server_name(server_name: &str) -> Result<(), InteractionError> {
  if server_name.is_empty()
    || server_name.len() > 512
    || server_name.trim() != server_name
    || server_name.chars().any(char::is_control)
  {
    return Err(InteractionError::invalid("Invalid Codex MCP server name"));
  }
  Ok(())
}

/// One server supplied by the caller. An existing native configuration with
/// this name is subject to the provider's precedence and permissions.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct McpServer {
  pub name: String,
  pub transport: McpTransport,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "type", deny_unknown_fields)]
pub enum McpTransport {
  Stdio {
    command: PathBuf,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
  },
  Http {
    url: String,
    #[serde(default)]
    headers: BTreeMap<String, String>,
  },
  Sse {
    url: String,
    #[serde(default)]
    headers: BTreeMap<String, String>,
  },
}

impl fmt::Debug for McpTransport {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    let variant = match self {
      Self::Stdio { .. } => "Stdio",
      Self::Http { .. } => "Http",
      Self::Sse { .. } => "Sse",
    };
    formatter.debug_struct(variant).finish_non_exhaustive()
  }
}

impl McpServer {
  pub fn stdio(name: impl Into<String>, command: impl Into<PathBuf>) -> Self {
    Self {
      name: name.into(),
      transport: McpTransport::Stdio {
        command: command.into(),
        args: Vec::new(),
        env: BTreeMap::new(),
      },
    }
  }

  pub fn http(name: impl Into<String>, url: impl Into<String>) -> Self {
    Self {
      name: name.into(),
      transport: McpTransport::Http {
        url: url.into(),
        headers: BTreeMap::new(),
      },
    }
  }
}

pub fn validate_mcp_servers(servers: &[McpServer]) -> Result<(), InteractionError> {
  if servers.len() > 32 {
    return Err(InteractionError::invalid("Provide at most 32 session MCP servers"));
  }
  let mut names = BTreeSet::new();
  let mut bytes = 0;
  for server in servers {
    if server.name.is_empty()
      || server.name.len() > 64
      || !server
        .name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
      || !names.insert(server.name.as_str())
    {
      return Err(InteractionError::invalid(
        "MCP server names must be unique and use letters, digits, hyphens or underscores",
      ));
    }
    let size = match &server.transport {
      McpTransport::Stdio { command, args, env } => validate_stdio(command, args, env)?,
      McpTransport::Http { url, headers } | McpTransport::Sse { url, headers } => validate_remote(url, headers)?,
    };
    bytes += server.name.len() + size;
    if bytes > 64 * 1024 {
      return Err(InteractionError::invalid("Session MCP configuration exceeds 64 KiB"));
    }
  }
  Ok(())
}

fn validate_stdio(command: &Path, args: &[String], env: &BTreeMap<String, String>) -> Result<usize, InteractionError> {
  let command = command
    .to_str()
    .filter(|value| !value.is_empty() && value.len() <= 4096 && !value.chars().any(char::is_control))
    .ok_or_else(|| InteractionError::invalid("MCP requires a valid executable path or command name"))?;
  if args.len() > 64
    || args.iter().any(|value| value.len() > 4096 || value.contains('\0'))
    || env.len() > 32
    || env.iter().any(|(name, value)| {
      name.is_empty() || name.len() > 128 || name.contains(['=', '\0']) || value.len() > 4096 || value.contains('\0')
    })
  {
    return Err(InteractionError::invalid(
      "MCP arguments or environment exceed their limits or contain invalid characters",
    ));
  }
  Ok(command.len() + args.iter().map(String::len).sum::<usize>() + entry_size(env))
}

fn validate_remote(url: &str, headers: &BTreeMap<String, String>) -> Result<usize, InteractionError> {
  if url.len() > 4096 || url.chars().any(char::is_control) {
    return Err(InteractionError::invalid("Invalid MCP server URL"));
  }
  let endpoint = url::Url::parse(url).map_err(|_| InteractionError::invalid("Invalid MCP server URL"))?;
  if !matches!(endpoint.scheme(), "http" | "https")
    || endpoint.host().is_none()
    || !endpoint.username().is_empty()
    || endpoint.password().is_some()
    || endpoint.fragment().is_some()
  {
    return Err(InteractionError::invalid(
      "MCP requires an HTTP(S) URL without embedded credentials or a fragment",
    ));
  }
  let mut names = BTreeSet::new();
  if headers.len() > 32
    || headers.iter().any(|(name, value)| {
      name.is_empty()
        || name.len() > 128
        || !name
          .bytes()
          .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
        || !names.insert(name.to_ascii_lowercase())
        || value.len() > 4096
        || value.chars().any(char::is_control)
    })
  {
    return Err(InteractionError::invalid(
      "MCP headers must have unique valid names and bounded values",
    ));
  }
  Ok(url.len() + entry_size(headers))
}

fn entry_size(entries: &BTreeMap<String, String>) -> usize {
  entries.iter().map(|(name, value)| name.len() + value.len()).sum()
}

/// Connection status reported by an existing runtime. No session tools,
/// endpoint settings, native errors, or authentication details are disclosed.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RuntimeMcpStatus {
  pub servers: Vec<RuntimeMcpServerStatus>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RuntimeMcpServerStatus {
  pub name: String,
  pub state: McpServerState,
}

impl RuntimeMcpStatus {
  pub fn validate(&self) -> Result<(), InteractionError> {
    let mut names = BTreeSet::new();
    if self.servers.len() > 512
      || self.servers.iter().any(|server| {
        let name = &server.name;
        name.len() > 128 || name.trim().is_empty() || name.chars().any(char::is_control) || !names.insert(name)
      })
    {
      return Err(InteractionError::unavailable(
        "Runtime returned an invalid or oversized MCP status list",
      ));
    }
    Ok(())
  }
}

/// Observed provider state. A server can be requested before it is ready.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct McpServerCatalog {
  pub resolved: bool,
  pub servers: Vec<McpServerStatus>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct McpServerStatus {
  pub name: String,
  pub state: McpServerState,
  pub tools: Vec<McpToolStatus>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum McpServerState {
  Unresolved,
  Disabled,
  Starting,
  Ready,
  NeedsAuthentication,
  NeedsSetup,
  Unavailable,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct McpToolStatus {
  pub name: String,
  pub enabled: bool,
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn bounds_runtime_status_labels_without_changing_valid_server_names() {
    let mut status = RuntimeMcpStatus {
      servers: vec![RuntimeMcpServerStatus {
        name: "Public reference (日本語)".into(),
        state: McpServerState::NeedsAuthentication,
      }],
    };
    assert!(status.validate().is_ok());
    status.servers.push(status.servers[0].clone());
    assert_eq!(status.validate().unwrap_err().kind, crate::ErrorKind::Unavailable);
    status.servers.pop();
    for name in ["\n", "   ", "bad\0name", &"日".repeat(43)] {
      status.servers[0].name = name.into();
      assert_eq!(status.validate().unwrap_err().kind, crate::ErrorKind::Unavailable);
    }
  }

  #[test]
  fn rejects_duplicates_oversize_or_unsafe_endpoint_shapes() {
    let endpoint = McpServer::http("reference", "http://localhost:8765/mcp");
    assert!(validate_mcp_servers(&[endpoint.clone()]).is_ok());
    assert!(validate_mcp_servers(&[endpoint.clone(), endpoint]).is_err());
    assert!(validate_mcp_servers(&[McpServer::http("reference", "http://user:secret@localhost/mcp")]).is_err());
    assert!(validate_mcp_servers(&[McpServer::http("reference", "file:///mcp")]).is_err());
    assert!(validate_mcp_servers(&[McpServer::stdio("invalid space", "mcp")]).is_err());
    let mut oversized = McpServer::stdio("reference", "mcp");
    let McpTransport::Stdio { args, .. } = &mut oversized.transport else {
      unreachable!()
    };
    *args = vec!["a".repeat(4096); 18];
    assert!(validate_mcp_servers(&[oversized]).is_err());
  }

  #[test]
  fn diagnostic_format_hides_credentials() {
    let endpoint = McpServer {
      name: "reference".into(),
      transport: McpTransport::Http {
        url: "http://localhost/mcp?token=fixture-credential".into(),
        headers: BTreeMap::from([("Authorization".into(), "Bearer fixture-credential".into())]),
      },
    };
    assert!(validate_mcp_servers(&[endpoint.clone()]).is_ok());
    assert!(!format!("{endpoint:?}").contains("fixture-credential"));
  }
}
