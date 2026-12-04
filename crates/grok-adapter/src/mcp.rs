//! MCP settings for one resident Grok session. Provider and administrator
//! policy still govern the effective configuration and connection status.
use super::*;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{path::Path, time::Duration};

const INITIAL_MCP_TIMEOUT: Duration = Duration::from_secs(15);
const INITIAL_MCP_POLL_INTERVAL: Duration = Duration::from_millis(250);

pub(super) struct McpBaseline {
  pub(super) fingerprint: [u8; 32],
  pub(super) pending: Vec<RequiredMcpServer>,
}

#[derive(Clone)]
pub(super) struct RequiredMcpServer {
  name: String,
  endpoint: [u8; 32],
}

#[derive(Serialize)]
enum Endpoint<'a> {
  Stdio {
    command: &'a Path,
    args: &'a [String],
    env: BTreeMap<&'a str, &'a str>,
  },
  RemoteUrl(&'a str),
}

impl McpBaseline {
  pub(super) fn new(servers: &[McpServer]) -> Result<Self, InteractionError> {
    validate_mcp_servers(servers)?;
    let pending = servers
      .iter()
      .map(|server| {
        let endpoint = match &server.transport {
          McpTransport::Stdio { command, args, env } => Endpoint::Stdio {
            command,
            args,
            env: env
              .iter()
              .map(|(name, value)| (name.as_str(), value.as_str()))
              .collect(),
          },
          McpTransport::Http { url, .. } | McpTransport::Sse { url, .. } => Endpoint::RemoteUrl(url),
        };
        Ok(RequiredMcpServer {
          name: server.name.clone(),
          endpoint: fingerprint(&endpoint)?,
        })
      })
      .collect::<Result<_, InteractionError>>()?;
    // Include the headers in the authorized baseline, even though Grok's
    // readable catalog omits them. No credentials remain in the bound Session.
    Ok(Self {
      fingerprint: fingerprint(servers)?,
      pending,
    })
  }
}

impl Inner {
  pub(super) async fn list_mcp_servers(&self, session_id: &str) -> Result<McpServerCatalog, InteractionError> {
    let (resolved, servers) = self.native_mcp_catalog(session_id).await?;
    Ok(McpServerCatalog {
      resolved,
      servers: servers
        .into_iter()
        .filter(|server| valid_catalog_name(&server.name))
        .take(512)
        .map(project_server)
        .collect(),
    })
  }

  async fn native_mcp_catalog(
    &self,
    session_id: &str,
  ) -> Result<(bool, Vec<grok_acp::McpCatalogEntry>), InteractionError> {
    let reply = self
      .extension_call(
        Operation::ListMcpServers,
        grok_acp::LIST_MCP_METHOD,
        json!({ "sessionId": session_id }),
        false,
      )
      .await?;
    let catalog: grok_acp::McpCatalog = decode(reply, false)?;
    let resolved = catalog
      .session_mcp_resolved
      .ok_or_else(|| InteractionError::unavailable("Grok did not return an MCP catalog for the bound session"))?;
    Ok((resolved, catalog.servers))
  }

  pub(super) fn wire_mcp_servers<'a>(
    &self,
    servers: &'a [McpServer],
  ) -> Result<Vec<acp::McpServer<'a>>, InteractionError> {
    let native = self.native.lock().unwrap();
    servers
      .iter()
      .map(|server| wire_server(server, &native.mcp_capabilities))
      .collect()
  }

  pub(super) async fn wait_for_initial_mcp(
    &self,
    session_id: &str,
    required: &[RequiredMcpServer],
  ) -> Result<(), InteractionError> {
    if required.is_empty() {
      return Ok(());
    }
    tokio::time::timeout(INITIAL_MCP_TIMEOUT, async {
      loop {
        let (_, catalog) = self.native_mcp_catalog(session_id).await?;
        let mut ready = true;
        for server in required {
          let mut candidates = catalog.iter().filter(|entry| entry.name == server.name);
          let proof = match (candidates.next(), candidates.next()) {
            (Some(entry), None) => endpoint_proof(entry, server),
            _ => EndpointProof::Pending,
          };
          match proof {
            EndpointProof::Ready => {}
            EndpointProof::Pending => ready = false,
            EndpointProof::Conflict => {
              return Err(InteractionError::new(
                ErrorKind::Conflict,
                format!(
                  "Grok's catalog cannot verify the requested MCP endpoint for '{}'. Use a unique session MCP server name.",
                  server.name
                ),
              ));
            }
          }
        }
        if ready {
          return Ok(());
        }
        tokio::time::sleep(INITIAL_MCP_POLL_INTERVAL).await;
      }
    })
    .await
    .map_err(|_| {
      InteractionError::unavailable("The requested Grok MCP servers did not become ready before the prompt")
    })?
  }

  pub(super) async fn replace_mcp_servers(
    &self,
    session_id: &str,
    servers: &[McpServer],
  ) -> Result<(), InteractionError> {
    let operation = Operation::ReplaceMcpServers;
    self.check_extension_operation(operation)?;
    validate_mcp_servers(servers)?;
    let wire = self.wire_mcp_servers(servers)?;
    // Serialize native tool configuration with prompt dispatch, after observing
    // the latest execution state. A model turn never changes its tool set here.
    let _dispatch = self.dispatch.lock().await;
    let idle = self
      .sessions
      .lock()
      .unwrap()
      .get(session_id)
      .is_some_and(|session| session.prompts.is_empty() && session.state.status == ExecutionState::Idle);
    if !idle {
      return Err(InteractionError::new(
        ErrorKind::Conflict,
        "Grok MCP changes require an idle bound session",
      ));
    }
    let reply = self
      .extension_call(
        operation,
        grok_acp::REPLACE_MCP_METHOD,
        json!({ "sessionId": session_id, "mcpServers": wire }),
        true,
      )
      .await?;
    if reply["ok"] != true {
      return Err(InteractionError::uncertain(
        "Grok did not confirm the MCP update; inspect its catalog before retrying",
      ));
    }
    if let Some(baseline) = self
      .sessions
      .lock()
      .unwrap()
      .get_mut(session_id)
      .and_then(|session| session.initial_mcp.as_mut())
    {
      baseline.pending.clear();
    }
    Ok(())
  }
}

enum EndpointProof {
  Pending,
  Ready,
  Conflict,
}

fn endpoint_proof(entry: &grok_acp::McpCatalogEntry, required: &RequiredMcpServer) -> EndpointProof {
  if !entry.session.as_ref().is_some_and(|state| {
    state.enabled && !state.auth_required && !state.setup_required && state.status.as_deref() == Some("ready")
  }) {
    return EndpointProof::Pending;
  }
  use grok_acp::McpCatalogEndpoint;
  let endpoint = match &entry.endpoint {
    // Grok adds this stub only for a client-supplied server that has live
    // session status and no matching global or workspace catalog entry.
    Some(McpCatalogEndpoint::Stdio { command, args, env })
      if command.as_os_str().is_empty() && args.is_empty() && env.is_empty() =>
    {
      return EndpointProof::Ready;
    }
    Some(McpCatalogEndpoint::Stdio { command, args, env }) => Endpoint::Stdio {
      command,
      args,
      env: env
        .iter()
        .map(|entry| (entry.name.as_str(), entry.value.as_str()))
        .collect(),
    },
    Some(McpCatalogEndpoint::Http { url }) => Endpoint::RemoteUrl(url),
    _ => return EndpointProof::Pending,
  };
  match fingerprint(&endpoint) {
    Ok(actual) if actual == required.endpoint => EndpointProof::Ready,
    Ok(_) => EndpointProof::Conflict,
    Err(_) => EndpointProof::Pending,
  }
}

fn fingerprint(value: &(impl Serialize + ?Sized)) -> Result<[u8; 32], InteractionError> {
  let encoded = serde_json::to_vec(value).map_err(|_| InteractionError::invalid("Invalid Grok MCP configuration"))?;
  Ok(Sha256::digest(&encoded).into())
}

fn wire_server<'a>(
  server: &'a McpServer,
  capabilities: &acp::McpCapabilities,
) -> Result<acp::McpServer<'a>, InteractionError> {
  let name = server.name.as_str();
  let map_entries = |entries: &'a BTreeMap<String, String>| {
    entries
      .iter()
      .map(|(name, value)| acp::McpNameValue { name, value })
      .collect()
  };
  match &server.transport {
    McpTransport::Stdio { command, args, env } => Ok(acp::McpServer::Stdio {
      name,
      command,
      args,
      env: map_entries(env),
    }),
    McpTransport::Http { url, headers } if capabilities.http => {
      Ok(acp::McpServer::Remote(acp::McpRemoteServer::Http {
        name,
        url,
        headers: map_entries(headers),
      }))
    }
    McpTransport::Sse { url, headers } if capabilities.sse => Ok(acp::McpServer::Remote(acp::McpRemoteServer::Sse {
      name,
      url,
      headers: map_entries(headers),
    })),
    _ => Err(InteractionError::unsupported(
      "Grok did not negotiate the requested MCP transport",
    )),
  }
}

fn project_server(server: grok_acp::McpCatalogEntry) -> McpServerStatus {
  let Some(session) = server.session else {
    return McpServerStatus {
      name: server.name,
      state: McpServerState::Unresolved,
      tools: Vec::new(),
    };
  };
  let state = match (
    session.auth_required,
    session.setup_required,
    session.enabled,
    session.status.as_deref(),
  ) {
    (true, _, _, _) => McpServerState::NeedsAuthentication,
    (_, true, _, _) | (_, _, _, Some("setuprequired")) => McpServerState::NeedsSetup,
    (_, _, false, _) => McpServerState::Disabled,
    (_, _, _, Some("ready")) => McpServerState::Ready,
    (_, _, _, Some("initializing")) => McpServerState::Starting,
    (_, _, _, Some("unavailable")) => McpServerState::Unavailable,
    _ => McpServerState::Unresolved,
  };
  let tools = session
    .tools
    .into_iter()
    .filter(|tool| valid_catalog_name(&tool.name))
    .take(512)
    .map(|tool| McpToolStatus {
      name: tool.name,
      enabled: tool.enabled,
    })
    .collect();
  McpServerStatus {
    name: server.name,
    state,
    tools,
  }
}

fn valid_catalog_name(name: &str) -> bool {
  !name.is_empty() && name.len() <= 256 && !name.chars().any(char::is_control)
}
