use super::ViewerService;
use crate::rpc_runtime::{RpcRuntimeManager, RpcSessionBinding};
use crate::session_supervisor::{SessionControlRequest, SessionTransport};
use serde::{Deserialize, Serialize};
use tokn_interaction_core::{Command, ErrorKind, InteractionError, McpServer, McpServerCatalog, Reply, Subagent};
use uuid::Uuid;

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
