use super::ViewerService;
use crate::model::{ViewerProvider, decode_session_key};
use crate::rpc_runtime::{
  RpcRuntimeManager, RpcSessionBinding, session_mcp, zcode_session_identity, zcode_session_mcp,
};
use crate::session_supervisor::{SessionControlRequest, SessionTransport, VerifiedSession};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tokn_grok_protocol::subagents::{GrokSubagent, SESSION_SUBAGENT_PLUGIN_NAME};
use tokn_interaction_core::{
  CodexMcpServerState, Command, ErrorKind, InteractionError, McpReplacementReceiptStatus, McpServer, McpServerCatalog,
  MutationReceiptStatus, Operation, Reply, SessionTarget, Subagent, validate_codex_mcp_server_name,
};
use uuid::Uuid;

#[derive(Clone, Copy)]
enum SavedConfigurationKind {
  Mcp,
  GrokSubagents,
}

enum SavedSessionConfiguration {
  Grok {
    storage: PathBuf,
    native_id: String,
    history: PathBuf,
  },
  ZCode {
    storage: PathBuf,
    identity: zcode_session_identity::Identity,
  },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SessionAttachment {
  pub session_key: String,
  pub instance_id: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CodexMcpServerStatusRequest {
  pub session_key: String,
  pub instance_id: String,
  pub server_name: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CodexMcpServerStatus {
  pub session_key: String,
  pub instance_id: String,
  pub server_name: String,
  pub state: CodexMcpServerState,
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

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CompareSessionMcpConfigurationRequest {
  pub session_key: String,
  pub servers: Vec<McpServer>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SessionMcpConfigurationMatch {
  pub session_key: String,
  pub revision: u64,
  pub matches_current: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SessionGrokSubagentConfiguration {
  pub session_key: String,
  pub revision: u64,
  /// Provider-qualified agent names advertised by the saved configuration.
  pub agent_names: Vec<String>,
}

impl SessionGrokSubagentConfiguration {
  fn from_saved(session_key: String, (revision, names): (u64, Vec<String>)) -> Self {
    Self {
      session_key,
      revision,
      agent_names: names
        .into_iter()
        .map(|name| format!("{SESSION_SUBAGENT_PLUGIN_NAME}:{name}"))
        .collect(),
    }
  }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SetSessionGrokSubagentsRequest {
  pub session_key: String,
  pub expected_revision: u64,
  pub subagents: Vec<GrokSubagent>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CompareSessionGrokSubagentsRequest {
  pub session_key: String,
  pub subagents: Vec<GrokSubagent>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SessionGrokSubagentConfigurationMatch {
  pub session_key: String,
  pub revision: u64,
  pub matches_current: bool,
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

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SessionMcpReplacementReceipt {
  pub session_key: String,
  pub instance_id: String,
  pub request_id: Uuid,
  pub status: McpReplacementReceiptStatus,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct SessionSubagents {
  pub session_key: String,
  pub runtime_id: String,
  pub instance_id: String,
  pub can_cancel: bool,
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub requires_execution_id: bool,
  pub subagents: Vec<Subagent>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CancelSessionSubagentRequest {
  pub session_key: String,
  pub runtime_id: String,
  pub instance_id: String,
  pub request_id: Uuid,
  pub subagent_id: String,
  pub child_session_id: String,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub execution_id: Option<String>,
}

impl ViewerService {
  /// Activate a verified RPC session or refresh its exact live baseline
  /// without sending input.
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
    let service = self.clone();
    tokio::spawn(async move {
      let _guard = guard;
      let sessions = &service.sessions;
      let key = &target.session_key;
      let native_provider = target.provider().map_err(InteractionError::unsupported)?;
      if let Some(binding) = sessions
        .runtimes
        .recover_suspended_session(key, native_provider, &target.input.session_id)
        .await?
      {
        // Suspended ZCode recovery verifies the native activation before
        // publishing this binding. Siblings may still require recovery.
        return Ok(SessionAttachment {
          session_key: binding.session_key,
          instance_id: binding.target.instance_id,
        });
      }
      let bound = sessions
        .ensure_rpc_binding(&target, &Uuid::new_v4().to_string())
        .await?;
      sessions.runtimes.recover_binding_baseline(&bound).await?;
      if provider == ViewerProvider::ZCode {
        let binding = live_binding(&sessions.runtimes, key, Some(&bound.target.instance_id))?;
        // Only a binding with verified apply support can carry an uncertain
        // MCP activation that needs this check.
        if binding.capabilities.session_mcp_apply {
          match sessions.runtimes.inspect_zcode_mcp_activation(&binding).await {
            Ok(_) => {}
            Err(error) if error.kind == ErrorKind::Unsupported => {}
            Err(error) => return Err(error),
          }
        }
        service
          .reconcile_attached_zcode_subagent_settings(target, &binding)
          .await?;
      }
      Ok(SessionAttachment {
        session_key: bound.session_key,
        instance_id: bound.target.instance_id,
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
      .execute_session_extension(request.session_key, None, None, Uuid::new_v4(), Command::ListMcpServers)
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

  /// Read one named server from the exact live binding, without activating Codex.
  pub async fn get_codex_mcp_server_status(
    &self,
    request: CodexMcpServerStatusRequest,
  ) -> Result<CodexMcpServerStatus, InteractionError> {
    validate_codex_mcp_server_name(&request.server_name)?;
    let locator = decode_session_key(&request.session_key).map_err(InteractionError::invalid)?;
    if locator.provider != ViewerProvider::Codex {
      return Err(InteractionError::unsupported(
        "Named Codex MCP status is available for Codex sessions",
      ));
    }
    let target = self
      .control_target(request.session_key.clone())
      .await
      .map_err(|_| InteractionError::unavailable("Could not verify the Codex session history"))?;
    if target.session_key != request.session_key {
      return Err(InteractionError::invalid(
        "Use the exact session key reported by the daemon",
      ));
    }
    let runtimes = &self.sessions.runtimes;
    let binding = runtimes
      .binding(&target.session_key)
      .filter(|binding| {
        binding.target.instance_id == request.instance_id
          && binding.target.session_id.as_deref() == Some(target.input.session_id.as_str())
      })
      .ok_or_else(|| InteractionError::new(ErrorKind::StaleTarget, "The selected Codex thread binding changed"))?;
    let state = runtimes.codex_mcp_server_status(&binding, &request.server_name).await?;
    Ok(CodexMcpServerStatus {
      session_key: binding.session_key,
      instance_id: binding.target.instance_id,
      server_name: request.server_name,
      state,
    })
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

  /// Compare saved settings for the next cold attachment without contacting the runtime.
  pub async fn compare_session_mcp_configuration(
    &self,
    request: CompareSessionMcpConfigurationRequest,
  ) -> Result<SessionMcpConfigurationMatch, InteractionError> {
    let (revision, matches_current) = self
      .access_saved_session_configuration(
        &request.session_key,
        SavedConfigurationKind::Mcp,
        false,
        move |location| match location {
          SavedSessionConfiguration::Grok {
            storage,
            native_id,
            history,
          } => session_mcp::compare(&storage, &native_id, &history, &request.servers),
          SavedSessionConfiguration::ZCode { storage, identity } => {
            zcode_session_mcp::compare(&storage, &identity, &request.servers)
          }
        },
      )
      .await?;
    Ok(SessionMcpConfigurationMatch {
      session_key: request.session_key,
      revision,
      matches_current,
    })
  }

  async fn access_mcp_configuration(
    &self,
    session_key: String,
    update: Option<(u64, Vec<McpServer>)>,
  ) -> Result<SessionMcpConfiguration, InteractionError> {
    let (revision, server_count) = self
      .access_saved_session_configuration(
        &session_key,
        SavedConfigurationKind::Mcp,
        update.is_some(),
        move |location| match location {
          SavedSessionConfiguration::Grok {
            storage,
            native_id,
            history,
          } => match update {
            Some((expected, servers)) => session_mcp::set(&storage, &native_id, &history, expected, servers),
            None => session_mcp::status(&storage, &native_id, &history),
          },
          SavedSessionConfiguration::ZCode { storage, identity } => match update {
            Some((expected, servers)) => zcode_session_mcp::set(&storage, identity, expected, servers),
            None => zcode_session_mcp::status(&storage, &identity),
          },
        },
      )
      .await?;
    Ok(SessionMcpConfiguration {
      session_key,
      revision,
      server_count,
    })
  }

  /// Inspect the next cold attachment's saved Grok subagent configuration.
  pub async fn get_session_grok_subagents(
    &self,
    request: SessionControlRequest,
  ) -> Result<SessionGrokSubagentConfiguration, InteractionError> {
    let saved = self
      .access_grok_configuration(&request.session_key, false, session_mcp::subagent_status)
      .await?;
    Ok(SessionGrokSubagentConfiguration::from_saved(request.session_key, saved))
  }

  /// Replace the entire saved definition set. An empty set clears it.
  pub async fn set_session_grok_subagents(
    &self,
    request: SetSessionGrokSubagentsRequest,
  ) -> Result<SessionGrokSubagentConfiguration, InteractionError> {
    let saved = self
      .access_grok_configuration(&request.session_key, true, move |directory, native_id, history| {
        session_mcp::set_subagents(
          directory,
          native_id,
          history,
          request.expected_revision,
          request.subagents,
        )
      })
      .await?;
    Ok(SessionGrokSubagentConfiguration::from_saved(request.session_key, saved))
  }

  /// Compare the saved definition set without revealing its contents or attaching to Grok.
  pub async fn compare_session_grok_subagents(
    &self,
    request: CompareSessionGrokSubagentsRequest,
  ) -> Result<SessionGrokSubagentConfigurationMatch, InteractionError> {
    let (revision, matches_current) = self
      .access_grok_configuration(&request.session_key, false, move |directory, native_id, history| {
        session_mcp::compare_subagents(directory, native_id, history, request.subagents)
      })
      .await?;
    Ok(SessionGrokSubagentConfigurationMatch {
      session_key: request.session_key,
      revision,
      matches_current,
    })
  }

  async fn access_grok_configuration<T: Send + 'static>(
    &self,
    session_key: &str,
    mutation: bool,
    access: impl FnOnce(&Path, &str, &Path) -> Result<T, InteractionError> + Send + 'static,
  ) -> Result<T, InteractionError> {
    self
      .access_saved_session_configuration(
        session_key,
        SavedConfigurationKind::GrokSubagents,
        mutation,
        move |location| match location {
          SavedSessionConfiguration::Grok {
            storage,
            native_id,
            history,
          } => access(&storage, &native_id, &history),
          SavedSessionConfiguration::ZCode { .. } => Err(InteractionError::unsupported(
            "Saved subagent configuration requires a Grok session",
          )),
        },
      )
      .await
  }

  async fn access_saved_session_configuration<T: Send + 'static>(
    &self,
    session_key: &str,
    kind: SavedConfigurationKind,
    mutation: bool,
    access: impl FnOnce(SavedSessionConfiguration) -> Result<T, InteractionError> + Send + 'static,
  ) -> Result<T, InteractionError> {
    let locator = decode_session_key(session_key).map_err(InteractionError::invalid)?;
    let zcode = match (kind, locator.provider) {
      (_, ViewerProvider::Grok) => false,
      (SavedConfigurationKind::Mcp, ViewerProvider::ZCode) => true,
      (SavedConfigurationKind::Mcp, _) => {
        return Err(InteractionError::unsupported(
          "Saved next-attachment MCP configuration is available for Grok and ZCode sessions",
        ));
      }
      (SavedConfigurationKind::GrokSubagents, _) => {
        return Err(InteractionError::unsupported(
          "Saved next-attachment configuration is available for Grok sessions",
        ));
      }
    };
    if zcode {
      self.check_managed_workspace().map_err(InteractionError::unsupported)?;
    }
    let target = self
      .control_target(session_key.into())
      .await
      .map_err(InteractionError::unavailable)?;
    if target.session_key != session_key {
      return Err(InteractionError::invalid(
        "Use the exact session key reported by the daemon",
      ));
    }
    let storage = self
      .sessions
      .creation_path
      .as_deref()
      .and_then(std::path::Path::parent)
      .map(Path::to_path_buf)
      .ok_or_else(|| InteractionError::unavailable("The private session configuration directory is unavailable"))?;
    let guard = self.sessions.gate(&target).await;
    tokio::task::spawn_blocking(move || {
      let _guard = guard;
      let location = if zcode {
        let identity = exact_zcode_session_identity(&target)?;
        SavedSessionConfiguration::ZCode { storage, identity }
      } else {
        let history = exact_grok_history(&target).map_err(InteractionError::unavailable)?;
        SavedSessionConfiguration::Grok {
          storage: session_mcp::directory(&storage),
          native_id: target.input.session_id,
          history,
        }
      };
      access(location)
    })
    .await
    .map_err(|_| {
      if mutation {
        InteractionError::uncertain(
          "The private session configuration update was interrupted. Recheck the saved revision.",
        )
      } else {
        InteractionError::unavailable("Could not read the private session configuration")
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
        None,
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

  /// Read an exact live replacement receipt without waiting for its mutation
  /// gate or contacting the provider.
  pub async fn get_session_mcp_replacement_receipt(
    &self,
    request: ReplaceSessionMcpServersRequest,
  ) -> Result<SessionMcpReplacementReceipt, InteractionError> {
    if request.request_id.is_nil() {
      return Err(InteractionError::invalid("Use a nonzero request ID"));
    }
    let locator = decode_session_key(&request.session_key).map_err(InteractionError::invalid)?;
    if locator.provider != ViewerProvider::Grok {
      return Err(InteractionError::unsupported(
        "Live MCP replacement receipts are available for Grok sessions",
      ));
    }

    let service = self.clone();
    let key = request.session_key.clone();
    let native_id = tokio::task::spawn_blocking(move || {
      let invalid_history = |_| InteractionError::unavailable("Could not verify the Grok session history");
      let target = service.verified_control_target(&key).map_err(invalid_history)?;
      if target.session_key != key {
        return Err(InteractionError::invalid(
          "Use the exact session key reported by the daemon",
        ));
      }
      exact_grok_history(&target).map_err(invalid_history)?;
      Ok(target.input.session_id)
    })
    .await
    .map_err(|_| InteractionError::unavailable("Could not verify the Grok session history"))??;

    let status = self.sessions.runtimes.mcp_replacement_receipt(
      &native_id,
      &request.instance_id,
      &request.request_id.to_string(),
      &request.servers,
    )?;
    Ok(SessionMcpReplacementReceipt {
      session_key: request.session_key,
      instance_id: request.instance_id,
      request_id: request.request_id,
      status,
    })
  }

  pub async fn list_session_subagents(
    &self,
    request: SessionControlRequest,
  ) -> Result<SessionSubagents, InteractionError> {
    let target = self
      .control_target(request.session_key.clone())
      .await
      .map_err(InteractionError::unavailable)?;
    if target.session_key != request.session_key {
      return Err(InteractionError::invalid(
        "Use the exact session key reported by the daemon",
      ));
    }
    if self
      .sessions
      .transport(&target)
      .await
      .map_err(InteractionError::unavailable)?
      != SessionTransport::Rpc
    {
      return Err(InteractionError::unsupported(
        "Subagent inspection requires a native RPC connection",
      ));
    }

    let manager = &self.sessions.runtimes;
    let binding = live_binding(manager, &target.session_key, None)?;
    let stale = || InteractionError::new(ErrorKind::StaleTarget, "The observed parent session binding changed");
    if binding.target.session_id.as_deref() != Some(target.input.session_id.as_str()) {
      return Err(stale());
    }
    // Inspection can run while a child or parent is awaiting a user interaction.
    let reply = manager
      .execute_binding(&binding, Uuid::new_v4().to_string(), Command::ListSubagents)
      .await;
    let current = live_binding(manager, &target.session_key, Some(&binding.target.instance_id))?;
    if current.target != binding.target || current.profile_id != binding.profile_id {
      return Err(stale());
    }
    match reply? {
      Reply::Subagents(subagents) => Ok(SessionSubagents {
        session_key: current.session_key,
        runtime_id: current.target.runtime_id,
        instance_id: current.target.instance_id,
        can_cancel: current.capabilities.supports(Operation::CancelSubagent),
        requires_execution_id: target.input.provider == ViewerProvider::ZCode,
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
        Some(request.runtime_id),
        request.request_id,
        Command::CancelSubagent {
          subagent_id: request.subagent_id,
          child_session_id: request.child_session_id,
          execution_id: request.execution_id,
        },
      )
      .await?;
    match reply {
      Reply::Acknowledged => Ok(()),
      _ => Err(InteractionError::uncertain(
        "The provider did not acknowledge the subagent cancellation request",
      )),
    }
  }

  pub fn get_subagent_cancellation_receipt(
    &self,
    request: CancelSessionSubagentRequest,
  ) -> Result<MutationReceiptStatus, InteractionError> {
    self.check_managed_workspace().map_err(InteractionError::unavailable)?;
    if request.request_id.is_nil() {
      return Err(InteractionError::invalid("Use a nonzero request ID"));
    }
    // The observation names the original runtime and native parent. The
    // receipt can outlive their connection and does not revalidate history.
    let parent = decode_session_key(&request.session_key).map_err(InteractionError::invalid)?;
    self.sessions.runtimes.subagent_cancellation_receipt(
      &SessionTarget {
        runtime_id: request.runtime_id,
        instance_id: request.instance_id,
        session_id: Some(parent.session_id),
      },
      &request.request_id.to_string(),
      &request.subagent_id,
      &request.child_session_id,
      request.execution_id.as_deref(),
    )
  }

  async fn execute_session_extension(
    &self,
    session_key: String,
    expected_instance: Option<String>,
    expected_runtime: Option<String>,
    request_id: Uuid,
    command: Command,
  ) -> Result<(RpcSessionBinding, Reply), InteractionError> {
    if request_id.is_nil() {
      return Err(InteractionError::invalid("Use a nonzero request ID"));
    }
    let target = self
      .control_target(session_key.clone())
      .await
      .map_err(InteractionError::unavailable)?;
    if expected_runtime.is_some() && target.session_key != session_key {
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
        "This operation requires a native RPC connection",
      ));
    }
    let manager = self.sessions.runtimes.clone();
    let binding = live_binding(&manager, &target.session_key, expected_instance.as_deref())?;
    if binding.target.session_id.as_deref() != Some(target.input.session_id.as_str())
      || expected_runtime
        .as_ref()
        .is_some_and(|runtime| runtime != &binding.target.runtime_id)
    {
      return Err(InteractionError::new(
        ErrorKind::StaleTarget,
        "The observed session runtime changed",
      ));
    }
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

pub(super) fn exact_grok_history(target: &VerifiedSession) -> Result<PathBuf, String> {
  let root = tokn_session_grok::GrokSessionSource::new(None).session_root()?;
  let cwd = target
    .cwd
    .canonicalize()
    .map_err(|_| "Could not verify the Grok working directory")?;
  let id = &target.input.session_id;
  tokn_session_grok::verify_session_path(&root, &cwd, id, &target.input.session_file)?;
  tokn_session_grok::session_path(&root, &cwd, id)
}

pub(super) fn exact_zcode_session_identity(
  target: &VerifiedSession,
) -> Result<zcode_session_identity::Identity, InteractionError> {
  let identity =
    zcode_session_identity::Identity::verified(&target.input.session_id, &target.input.session_file, &target.cwd)?;
  let database = tokn_session_zcode::ZCodeSessionSource::new(None)
    .database_path()
    .map_err(|_| InteractionError::unavailable("Could not verify the local ZCode history database"))?;
  identity.verify_database(&database)?;
  Ok(identity)
}

pub(super) fn live_binding(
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
      "The runtime instance changed. Refresh its status.",
    ));
  }
  let mut binding = binding.ok_or_else(|| InteractionError::unavailable("This session has no live RPC binding"))?;
  let snapshot = manager
    .binding_snapshot(key)
    .filter(|snapshot| {
      snapshot.descriptor.runtime_id == binding.target.runtime_id
        && snapshot.descriptor.instance_id == binding.target.instance_id
        && snapshot.connected
        && !snapshot.recovery_required
        && !snapshot.reattach_required
    })
    .ok_or_else(|| InteractionError::unavailable("The RPC connection needs recovery before this operation"))?;
  // Native capability verification can finish after the binding is published.
  binding.capabilities = snapshot.descriptor.capabilities;
  Ok(binding)
}
