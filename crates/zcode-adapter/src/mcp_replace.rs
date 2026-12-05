//! Explicit replacement of the file-backed MCP configuration on activation.
use super::*;
use tokn_zcode_protocol::rpc::{
  McpConfigurationScope, McpEnvEntry, McpIsolation, McpProtocolVersion, SessionLifecycle, SessionLifecycleState,
  StdioMcpServer,
};

pub(super) struct Configuration {
  pub(super) servers: Value,
  fingerprint: Option<[u8; 32]>,
  isolated_servers: Arc<[String]>,
}

impl Configuration {
  fn checked(adapter: &ZCodeAdapter, servers: &[McpServer]) -> Result<Self, InteractionError> {
    if servers.is_empty() {
      return Err(InteractionError::invalid(
        "ZCode MCP replacement requires at least one server",
      ));
    }
    Self::for_activation(adapter, servers)
  }

  pub(super) fn for_activation(adapter: &ZCodeAdapter, servers: &[McpServer]) -> Result<Self, InteractionError> {
    validate_mcp_replacement(servers)?;
    adapter.require_session_mcp_replacement()?;
    let mut wire = servers.iter().map(stdio_server).collect::<Result<Vec<_>, _>>()?;
    wire.sort_unstable_by_key(|server| server.name);
    let has_replacement = !wire.is_empty();
    let servers =
      serde_json::to_value(&wire).map_err(|_| InteractionError::invalid("Invalid ZCode MCP configuration"))?;
    let encoded =
      serde_json::to_vec(&servers).map_err(|_| InteractionError::invalid("Invalid ZCode MCP configuration"))?;
    Ok(Self {
      servers,
      fingerprint: has_replacement.then(|| Sha256::digest(encoded).into()),
      isolated_servers: wire.iter().map(|server| server.name.to_owned()).collect(),
    })
  }
}

fn stdio_server(server: &McpServer) -> Result<StdioMcpServer<'_>, InteractionError> {
  let McpTransport::Stdio { command, args, env } = &server.transport else {
    return Err(InteractionError::invalid(
      "ZCode MCP replacement requires a local stdio server",
    ));
  };
  let command = command
    .to_str()
    .ok_or_else(|| InteractionError::invalid("Invalid ZCode MCP executable path"))?;
  Ok(StdioMcpServer {
    name: &server.name,
    // The caller explicitly authorizes this as a local application registration.
    scope: McpConfigurationScope::User,
    command,
    args,
    env: env.iter().map(|(name, value)| McpEnvEntry { name, value }).collect(),
    isolation: McpIsolation::Session,
    protocol_version: McpProtocolVersion::Legacy,
    always_load: true,
  })
}

#[derive(Clone)]
pub(super) enum Activation {
  // A lost or cancelled reply can leave a native instance active.
  Pending,
  Confirmed {
    fingerprint: [u8; 32],
    generation: u64,
    isolated_servers: Arc<[String]>,
  },
}

impl ZCodeAdapter {
  pub fn supports_session_mcp_replacement(&self) -> bool {
    self.inner.verified_cli_is_live()
  }

  /// Check the live app-server's startup evidence without issuing any native requests.
  pub fn require_session_mcp_replacement(&self) -> Result<(), InteractionError> {
    self.inner.require_verified_cli("session MCP replacement")
  }

  /// Create a deferred session with an explicit, nonempty replacement of native file-backed MCP servers.
  pub async fn create_session_with_id_and_mcp(
    &self,
    session_id: &str,
    model: Option<ModelIdentity>,
    servers: &[McpServer],
  ) -> Result<CreatedSession, InteractionError> {
    let configuration = Configuration::checked(self, servers)?;
    self
      .create_session_native(session_id, model, Some(configuration), None)
      .await
  }

  /// Apply a nonempty replacement during an exact cold activation. An already
  /// verified resident session can be reused with the identical configuration.
  pub async fn resume_session_with_mcp(
    &self,
    session_id: &str,
    servers: &[McpServer],
  ) -> Result<CreatedSession, InteractionError> {
    self
      .resume_session_with_mcp_native(session_id, Configuration::checked(self, servers)?, None)
      .await
  }

  pub(super) async fn resume_session_with_mcp_native(
    &self,
    session_id: &str,
    configuration: Configuration,
    subagents: Option<subagent_config::Prepared>,
  ) -> Result<CreatedSession, InteractionError> {
    validate_id(session_id)?;
    let inner = &self.inner;
    let _guard = inner.binding.lock().await;
    inner.check_capacity(session_id)?;
    let (snapshot, created) = match inner.mcp_activation(session_id) {
      Some(Activation::Pending) => return Err(unconfirmed_activation()),
      Some(Activation::Confirmed {
        fingerprint,
        generation,
        ..
      }) => {
        if Some(fingerprint) != configuration.fingerprint {
          return Err(resident_configuration_conflict());
        }
        inner.verify_subagent_configuration(session_id, Some(generation), subagents.as_ref())?;
        inner.verify_mcp_generation(session_id, generation).await?;
        let snapshot = inner.snapshot(session_id).await?;
        (
          snapshot,
          inner.existing_session(session_id, std::num::NonZeroU64::new(generation))?,
        )
      }
      None => {
        inner.lookup_session(session_id).await?;
        let before = inner.lifecycle(session_id).await?;
        if before.state != SessionLifecycleState::Unloaded || inner.bound_generation(session_id).is_some() {
          return Err(resident_configuration_conflict());
        }
        let generation = before
          .generation
          .checked_add(1)
          .ok_or_else(|| InteractionError::unavailable("ZCode returned an invalid native session generation"))?;
        let profile_activation = inner.begin_subagent_configuration(session_id, generation, subagents)?;
        inner.reserve_mcp_activation(session_id)?;
        if let Some(activation) = &profile_activation {
          activation.dispatched();
        }
        // The provider's legacy response contains the full restored snapshot.
        // Existing frame and time limits apply; never fall back to ensureReady.
        let snapshot = inner.resume_mcp_snapshot(session_id, &configuration).await?;
        let created = inner
          .bind(session_id, BindGeneration::Required(generation))
          .await
          .map_err(|_| unconfirmed_activation())?;
        if let Some(activation) = profile_activation {
          activation.confirm()?;
        }
        inner.finish_mcp_activation(session_id, &configuration, generation);
        (snapshot, created)
      }
    };
    inner.publish(
      Some(session_id.into()),
      RuntimeEventKind::State(inner.session_state(&snapshot)),
    );
    Ok(created)
  }
}

impl Inner {
  pub(super) async fn resume_mcp_snapshot(
    &self,
    session_id: &str,
    configuration: &Configuration,
  ) -> Result<Snapshot, InteractionError> {
    let snapshot = self
      .transport
      .call(
        "session/resume",
        json!({"sessionId": session_id, "workspace": self.workspace(), "mcpServers": configuration.servers}),
        true,
      )
      .await
      .and_then(|result| wire::decode::<Snapshot>(result, true))
      .map_err(|_| unconfirmed_activation())?;
    self
      .verify_snapshot(&snapshot, session_id, false)
      .map_err(|_| unconfirmed_activation())?;
    Ok(snapshot)
  }

  pub(super) fn mcp_activation(&self, session_id: &str) -> Option<Activation> {
    self.mcp_activations.lock().unwrap().get(session_id).cloned()
  }

  pub(super) fn reserve_mcp_activation(&self, session_id: &str) -> Result<(), InteractionError> {
    use std::collections::btree_map::Entry;
    match self.mcp_activations.lock().unwrap().entry(session_id.into()) {
      Entry::Vacant(entry) => {
        entry.insert(Activation::Pending);
        Ok(())
      }
      Entry::Occupied(entry) => match entry.get() {
        Activation::Pending => Err(unconfirmed_activation()),
        Activation::Confirmed { .. } => Err(resident_configuration_conflict()),
      },
    }
  }

  pub(super) fn finish_mcp_activation(&self, session_id: &str, configuration: &Configuration, generation: u64) {
    let mut activations = self.mcp_activations.lock().unwrap();
    if let Some(fingerprint) = configuration.fingerprint {
      activations.insert(
        session_id.into(),
        Activation::Confirmed {
          fingerprint,
          generation,
          isolated_servers: configuration.isolated_servers.clone(),
        },
      );
    } else {
      activations.remove(session_id);
    }
  }

  pub(super) fn has_isolated_mcp_server(&self, session_id: &str, server: &str) -> bool {
    self.verified_cli_is_live()
      && matches!(
        self.mcp_activation(session_id),
        Some(Activation::Confirmed { generation, isolated_servers, .. })
          if self.bound_generation(session_id).flatten().is_some_and(|bound| bound.get() == generation)
            && isolated_servers.iter().any(|name| name == server)
      )
  }

  pub(super) fn require_inherited_mcp(&self, session_id: &str) -> Result<(), InteractionError> {
    match self.mcp_activation(session_id) {
      None => Ok(()),
      Some(Activation::Pending) => Err(unconfirmed_activation()),
      Some(Activation::Confirmed { .. }) => Err(resident_configuration_conflict()),
    }
  }

  pub(super) async fn verify_managed_mcp_residency(&self, session_id: &str) -> Result<(), InteractionError> {
    match self.mcp_activation(session_id) {
      None => Ok(()),
      Some(Activation::Pending) => Err(unconfirmed_activation()),
      Some(Activation::Confirmed { generation, .. }) => self.verify_mcp_generation(session_id, generation).await,
    }
  }

  pub(super) async fn verify_mcp_generation(&self, session_id: &str, generation: u64) -> Result<(), InteractionError> {
    let current = self.lifecycle(session_id).await?;
    if current.state != SessionLifecycleState::Ready || current.generation != generation {
      return Err(InteractionError::new(
        ErrorKind::Conflict,
        "The ZCode session's native generation changed. Restart its managed runtime before using the saved MCP configuration",
      ));
    }
    Ok(())
  }

  pub(super) async fn lifecycle(&self, session_id: &str) -> Result<SessionLifecycle, InteractionError> {
    let current: SessionLifecycle = wire::decode(
      self
        .transport
        .call("session/lifecycle/getState", json!({"sessionId": session_id}), false)
        .await?,
      false,
    )?;
    if current.session_id != session_id {
      return Err(InteractionError::new(
        ErrorKind::StaleTarget,
        "ZCode returned a different lifecycle session identity",
      ));
    }
    Ok(current)
  }
}

pub(super) fn unconfirmed_activation() -> InteractionError {
  InteractionError::uncertain("Could not confirm ZCode session activation with the requested MCP configuration")
}

fn resident_configuration_conflict() -> InteractionError {
  InteractionError::new(
    ErrorKind::Conflict,
    "ZCode MCP configuration can only change on a cold activation. Restart the managed runtime to apply the saved configuration",
  )
}

#[cfg(all(test, unix))]
mod tests;
