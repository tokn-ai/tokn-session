use super::ViewerService;
use crate::model::{ViewerProvider, decode_session_key};
use crate::rpc_runtime::{RpcRuntimeManager, RpcSessionBinding, session_mcp};
use crate::session_supervisor::{SessionControlRequest, SessionTransport, VerifiedSession};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tokn_interaction_core::{Command, ErrorKind, InteractionError, McpServer, McpServerCatalog, Reply, Subagent};
use uuid::Uuid;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SessionAttachment {
  pub session_key: String,
  pub instance_id: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SessionMcpConfiguration {
  pub session_key: String,
  pub revision: u64,
  pub server_count: usize,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SetSessionMcpConfigurationRequest {
  pub session_key: String,
  pub expected_revision: u64,
  pub servers: Vec<McpServer>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct SessionMcpCatalog {
  pub instance_id: String,
  pub mcp_servers: McpServerCatalog,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReplaceSessionMcpServersRequest {
  pub session_key: String,
  pub instance_id: String,
  pub request_id: Uuid,
  pub servers: Vec<McpServer>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct SessionSubagents {
  pub instance_id: String,
  pub subagents: Vec<Subagent>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CancelSessionSubagentRequest {
  pub session_key: String,
  pub instance_id: String,
  pub request_id: Uuid,
  pub subagent_id: String,
  pub child_session_id: String,
}

impl ViewerService {
  /// Explicitly activate an existing RPC session without sending input.
  pub async fn attach_session(&self, request: SessionControlRequest) -> Result<SessionAttachment, InteractionError> {
    let provider = decode_session_key(&request.session_key)
      .map_err(InteractionError::invalid)?
      .provider;
    if matches!(provider, ViewerProvider::Pi | ViewerProvider::WorkBuddy) {
      return Err(InteractionError::unsupported(
        "This provider does not support explicit RPC session attachment",
      ));
    }
    let target = self
      .control_target(request.session_key.clone())
      .await
      .map_err(InteractionError::unavailable)?;
    if target.session_key != request.session_key {
      return Err(InteractionError::invalid(
        "Use the exact session key reported by the daemon",
      ));
    }
    let guard = self.sessions.gate(&target).await;
    if self
      .sessions
      .transport(&target)
      .await
      .map_err(InteractionError::unavailable)?
      != SessionTransport::Rpc
    {
      return Err(InteractionError::unsupported(
        "Explicit session attachment requires the native RPC connection",
      ));
    }
    let sessions = self.sessions.clone();
    tokio::spawn(async move {
      let _guard = guard;
      let key = &target.session_key;
      let bound = sessions
        .ensure_rpc_binding(&target, &Uuid::new_v4().to_string())
        .await?;
      let binding = live_binding(&sessions.runtimes, key, Some(&bound.target.instance_id))?;
      Ok(SessionAttachment {
        session_key: binding.session_key,
        instance_id: binding.target.instance_id,
      })
    })
    .await
    .map_err(|_| InteractionError::uncertain("Session attachment was interrupted. Inspect its live status."))?
  }

  pub async fn list_session_mcp_servers(
    &self,
    request: SessionControlRequest,
  ) -> Result<SessionMcpCatalog, InteractionError> {
    let (binding, reply) = self
      .execute_session_extension(request.session_key, None, Uuid::new_v4(), Command::ListMcpServers)
      .await?;
    match reply {
      Reply::McpServers(mcp_servers) => Ok(SessionMcpCatalog {
        instance_id: binding.target.instance_id,
        mcp_servers,
      }),
      _ => Err(InteractionError::unavailable(
        "The provider returned an unexpected MCP catalog response",
      )),
    }
  }

  pub async fn session_mcp_configuration(
    &self,
    request: SessionControlRequest,
  ) -> Result<SessionMcpConfiguration, InteractionError> {
    self.access_mcp_configuration(request.session_key, None).await
  }

  pub async fn set_session_mcp_configuration(
    &self,
    request: SetSessionMcpConfigurationRequest,
  ) -> Result<SessionMcpConfiguration, InteractionError> {
    tokn_interaction_core::validate_mcp_servers(&request.servers)?;
    self
      .access_mcp_configuration(request.session_key, Some((request.expected_revision, request.servers)))
      .await
  }

  async fn access_mcp_configuration(
    &self,
    session_key: String,
    update: Option<(u64, Vec<McpServer>)>,
  ) -> Result<SessionMcpConfiguration, InteractionError> {
    let locator = decode_session_key(&session_key).map_err(InteractionError::invalid)?;
    if locator.provider != ViewerProvider::Grok {
      return Err(InteractionError::unsupported(
        "Saved next-attachment MCP configuration is available for Grok sessions",
      ));
    }
    let target = self
      .control_target(session_key.clone())
      .await
      .map_err(InteractionError::unavailable)?;
    if target.session_key != session_key {
      return Err(InteractionError::invalid(
        "Use the exact session key reported by the daemon",
      ));
    }
    let directory = self
      .sessions
      .creation_path
      .as_deref()
      .and_then(std::path::Path::parent)
      .map(session_mcp::directory)
      .ok_or_else(|| InteractionError::unavailable("The private Grok MCP configuration directory is unavailable"))?;
    let guard = self.sessions.gate(&target).await;
    let mutation = update.is_some();
    tokio::task::spawn_blocking(move || {
      let _guard = guard;
      let history = exact_grok_history(&target).map_err(InteractionError::unavailable)?;
      let native_id = &target.input.session_id;
      let (revision, server_count) = match update {
        Some((expected, servers)) => session_mcp::set(&directory, native_id, &history, expected, servers)?,
        None => session_mcp::status(&directory, native_id, &history)?,
      };
      Ok(SessionMcpConfiguration {
        session_key,
        revision,
        server_count,
      })
    })
    .await
    .map_err(|_| {
      if mutation {
        InteractionError::uncertain(
          "The private Grok MCP configuration update was interrupted. Recheck the saved revision.",
        )
      } else {
        InteractionError::unavailable("Could not read the private Grok MCP configuration")
      }
    })?
  }

  pub async fn replace_session_mcp_servers(
    &self,
    request: ReplaceSessionMcpServersRequest,
  ) -> Result<(), InteractionError> {
    let (_, reply) = self
      .execute_session_extension(
        request.session_key,
        Some(request.instance_id),
        request.request_id,
        Command::ReplaceMcpServers {
          servers: request.servers,
        },
      )
      .await?;
    match reply {
      Reply::Acknowledged => Ok(()),
      _ => Err(InteractionError::uncertain(
        "The provider did not confirm the MCP server change",
      )),
    }
  }

  pub async fn list_session_subagents(
    &self,
    request: SessionControlRequest,
  ) -> Result<SessionSubagents, InteractionError> {
    let (binding, reply) = self
      .execute_session_extension(request.session_key, None, Uuid::new_v4(), Command::ListSubagents)
      .await?;
    match reply {
      Reply::Subagents(subagents) => Ok(SessionSubagents {
        instance_id: binding.target.instance_id,
        subagents,
      }),
      _ => Err(InteractionError::unavailable(
        "The provider returned an unexpected subagent response",
      )),
    }
  }

  pub async fn cancel_session_subagent(&self, request: CancelSessionSubagentRequest) -> Result<(), InteractionError> {
    let (_, reply) = self
      .execute_session_extension(
        request.session_key,
        Some(request.instance_id),
        request.request_id,
        Command::CancelSubagent {
          subagent_id: request.subagent_id,
          child_session_id: request.child_session_id,
        },
      )
      .await?;
    match reply {
      Reply::Acknowledged => Ok(()),
      _ => Err(InteractionError::uncertain(
        "The provider did not confirm subagent cancellation",
      )),
    }
  }

  async fn execute_session_extension(
    &self,
    session_key: String,
    expected_instance: Option<String>,
    request_id: Uuid,
    command: Command,
  ) -> Result<(RpcSessionBinding, Reply), InteractionError> {
    if request_id.is_nil() {
      return Err(InteractionError::invalid("Use a nonzero request ID"));
    }
    let target = self
      .control_target(session_key)
      .await
      .map_err(InteractionError::unavailable)?;
    let guard = self.sessions.gate(&target).await;
    if self
      .sessions
      .transport(&target)
      .await
      .map_err(InteractionError::unavailable)?
      != SessionTransport::Rpc
    {
      return Err(InteractionError::unsupported(
        "This operation requires a native RPC connection",
      ));
    }
    let manager = self.sessions.runtimes.clone();
    let binding = live_binding(&manager, &target.session_key, expected_instance.as_deref())?;
    // A caller can cancel its HTTP request while the provider owns the change.
    tokio::spawn(async move {
      let _guard = guard;
      let reply = manager
        .execute_binding(&binding, request_id.to_string(), command)
        .await?;
      Ok((binding, reply))
    })
    .await
    .map_err(|_| {
      InteractionError::uncertain("The native request was interrupted. Inspect the session before retrying.")
    })?
  }
}

fn exact_grok_history(target: &VerifiedSession) -> Result<PathBuf, String> {
  let root = tokn_session_grok::GrokSessionSource::new(None).session_root()?;
  let cwd = target
    .cwd
    .canonicalize()
    .map_err(|_| "Could not verify the Grok working directory")?;
  let id = &target.input.session_id;
  tokn_session_grok::verify_session_path(&root, &cwd, id, &target.input.session_file)?;
  tokn_session_grok::session_path(&root, &cwd, id)
}

fn live_binding(
  manager: &RpcRuntimeManager,
  key: &str,
  expected_instance: Option<&str>,
) -> Result<RpcSessionBinding, InteractionError> {
  let binding = manager.binding(key);
  if let Some(instance) = expected_instance
    && !binding.as_ref().is_some_and(|live| live.target.instance_id == instance)
  {
    return Err(InteractionError::new(
      ErrorKind::StaleTarget,
      "The runtime instance changed. Refresh its state before making a change.",
    ));
  }
  let binding = binding.ok_or_else(|| InteractionError::unavailable("This session has no live RPC binding"))?;
  if !manager.binding_snapshot(key).is_some_and(|snapshot| {
    snapshot.descriptor.instance_id == binding.target.instance_id
      && snapshot.connected
      && !snapshot.recovery_required
      && !snapshot.reattach_required
  }) {
    return Err(InteractionError::unavailable(
      "The RPC connection needs recovery before this operation",
    ));
  }
  Ok(binding)
}
