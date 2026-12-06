//! Private saved and live subagent settings for verified ZCode root sessions.
use super::{ViewerService, session_extensions::exact_zcode_session_identity};
use crate::{
  model::{ViewerProvider, decode_session_key},
  rpc_runtime::{
    RpcSessionBinding,
    zcode_subagent_config::{self, Saved},
  },
  session_supervisor::{SessionControlRequest, VerifiedSession},
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tokn_interaction_core::{ErrorKind, InteractionError};
pub use tokn_zcode_protocol::subagent_config::{
  ZCodeStockSubagentModels, ZCodeSubagentConfiguration, ZCodeSubagentModel, ZCodeSubagentProfile, ZCodeSubagentSource,
};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ZCodeSubagentAttachment {
  Detached,
  Attached {
    active_revision: u64,
    delivered_revision: Option<u64>,
  },
  RequiresColdActivation {
    active_revision: u64,
    delivered_revision: Option<u64>,
  },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SessionZCodeSubagentConfiguration {
  pub session_key: String,
  pub revision: u64,
  pub mode: ZCodeSubagentSource,
  pub agent_names: Vec<String>,
  pub attachment: ZCodeSubagentAttachment,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CompareSessionZCodeSubagentConfigurationRequest {
  pub session_key: String,
  pub configuration: ZCodeSubagentConfiguration,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SessionZCodeSubagentConfigurationMatch {
  pub session_key: String,
  pub revision: u64,
  pub matches_current: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SetSessionZCodeSubagentConfigurationRequest {
  pub session_key: String,
  pub expected_revision: u64,
  pub configuration: ZCodeSubagentConfiguration,
}

impl ViewerService {
  pub async fn get_session_zcode_subagent_configuration(
    &self,
    request: SessionControlRequest,
  ) -> Result<SessionZCodeSubagentConfiguration, InteractionError> {
    let (target, storage) = self.zcode_subagent_settings_scope(request.session_key).await?;
    let _guard = self.sessions.gate(&target).await;
    let (target, saved) = read_saved_settings(target, storage).await?;
    let attachment = self.zcode_subagent_attachment(&target, &saved, false).await?;
    Ok(configuration_status(target.session_key, saved, attachment))
  }

  pub async fn compare_session_zcode_subagent_configuration(
    &self,
    request: CompareSessionZCodeSubagentConfigurationRequest,
  ) -> Result<SessionZCodeSubagentConfigurationMatch, InteractionError> {
    let configuration = zcode_subagent_config::canonicalize(request.configuration)?;
    let (target, storage) = self.zcode_subagent_settings_scope(request.session_key).await?;
    let _guard = self.sessions.gate(&target).await;
    tokio::task::spawn_blocking(move || {
      let identity = exact_zcode_session_identity(&target)?;
      let saved = zcode_subagent_config::load(&storage, &identity)?;
      Ok(SessionZCodeSubagentConfigurationMatch {
        session_key: target.session_key,
        revision: saved.revision,
        matches_current: saved.configuration == configuration,
      })
    })
    .await
    .map_err(|_| InteractionError::unavailable("Could not compare the private ZCode subagent settings"))?
  }

  pub async fn set_session_zcode_subagent_configuration(
    &self,
    request: SetSessionZCodeSubagentConfigurationRequest,
  ) -> Result<SessionZCodeSubagentConfiguration, InteractionError> {
    let configuration = request.configuration;
    let (target, storage) = self.zcode_subagent_settings_scope(request.session_key).await?;
    let guard = self.sessions.gate(&target).await;
    let service = self.clone();
    let expected_revision = request.expected_revision;
    // A closed client connection cannot end the operation between the durable
    // save and the warm snapshot publication. Attach and MCP apply wait here.
    tokio::spawn(async move {
      let _guard = guard;
      let (target, saved) = tokio::task::spawn_blocking(move || {
        let identity = exact_zcode_session_identity(&target)?;
        let saved = zcode_subagent_config::set(&storage, identity, expected_revision, configuration)?;
        Ok::<_, InteractionError>((target, saved))
      })
      .await
      .map_err(|_| interrupted_save())??;
      let attachment = service.zcode_subagent_attachment(&target, &saved, true).await?;
      Ok(configuration_status(target.session_key, saved, attachment))
    })
    .await
    .map_err(|_| interrupted_save())?
  }

  async fn zcode_subagent_settings_scope(&self, key: String) -> Result<(VerifiedSession, PathBuf), InteractionError> {
    self.check_managed_workspace().map_err(InteractionError::unsupported)?;
    if decode_session_key(&key).map_err(InteractionError::invalid)?.provider != ViewerProvider::ZCode {
      return Err(InteractionError::unsupported(
        "Subagent profile settings require a managed ZCode session",
      ));
    }
    let target = self
      .control_target(key.clone())
      .await
      .map_err(InteractionError::unavailable)?;
    if target.session_key != key {
      return Err(InteractionError::invalid(
        "Use the exact session key reported by the daemon",
      ));
    }
    let storage = self
      .zcode_subagent_settings_directory()
      .ok_or_else(|| InteractionError::unavailable("The private session configuration directory is unavailable"))?;
    Ok((target, storage))
  }

  fn zcode_subagent_settings_directory(&self) -> Option<PathBuf> {
    self
      .sessions
      .creation_path
      .as_deref()
      .and_then(Path::parent)
      .map(Path::to_path_buf)
  }

  /// The caller holds the session gate and has established this exact live binding.
  pub(super) async fn reconcile_attached_zcode_subagent_settings(
    &self,
    target: VerifiedSession,
    binding: &RpcSessionBinding,
  ) -> Result<(), InteractionError> {
    let Some(storage) = self.zcode_subagent_settings_directory() else {
      return Ok(());
    };
    let (_, saved) = read_saved_settings(target, storage).await?;
    let inherited = saved.configuration == ZCodeSubagentConfiguration::Inherit;
    if saved.revision == 0 && inherited {
      return Ok(());
    }
    match self
      .sessions
      .runtimes
      .zcode_subagent_configuration_status(binding, Some(&saved))
      .await
    {
      Ok(_) => Ok(()),
      Err(error) if inherited && error.kind == ErrorKind::Unsupported => Ok(()),
      Err(error) => Err(error),
    }
  }

  async fn zcode_subagent_attachment(
    &self,
    target: &VerifiedSession,
    saved: &Saved,
    publish: bool,
  ) -> Result<ZCodeSubagentAttachment, InteractionError> {
    let manager = &self.sessions.runtimes;
    let Some(binding) = manager.binding(&target.session_key) else {
      return Ok(ZCodeSubagentAttachment::Detached);
    };
    if binding.target.session_id.as_deref() != Some(target.input.session_id.as_str()) {
      return Ok(ZCodeSubagentAttachment::Detached);
    }
    let active = match manager
      .zcode_subagent_configuration_status(&binding, publish.then_some(saved))
      .await
    {
      Ok(active) => active,
      Err(error)
        if matches!(
          error.kind,
          ErrorKind::Unsupported | ErrorKind::StaleTarget | ErrorKind::Unavailable
        ) =>
      {
        return Ok(ZCodeSubagentAttachment::Detached);
      }
      Err(_) if publish => return Err(interrupted_save()),
      Err(error) => return Err(error),
    };
    let requires_cold_activation =
      active.requires_cold_activation || active.source.is_hosted() != saved.configuration.source().is_hosted();
    let active_revision = active.active_revision;
    let delivered_revision = active.delivered_revision;
    Ok(if requires_cold_activation {
      ZCodeSubagentAttachment::RequiresColdActivation {
        active_revision,
        delivered_revision,
      }
    } else {
      ZCodeSubagentAttachment::Attached {
        active_revision,
        delivered_revision,
      }
    })
  }
}

async fn read_saved_settings(
  target: VerifiedSession,
  storage: PathBuf,
) -> Result<(VerifiedSession, Saved), InteractionError> {
  tokio::task::spawn_blocking(move || {
    let identity = exact_zcode_session_identity(&target)?;
    let saved = zcode_subagent_config::load(&storage, &identity)?;
    Ok((target, saved))
  })
  .await
  .map_err(|_| InteractionError::unavailable("Could not read the private ZCode subagent settings"))?
}

fn configuration_status(
  session_key: String,
  saved: Saved,
  attachment: ZCodeSubagentAttachment,
) -> SessionZCodeSubagentConfiguration {
  let mode = saved.configuration.source();
  let agent_names = match saved.configuration {
    ZCodeSubagentConfiguration::Managed { profiles, .. } => profiles.into_iter().map(|profile| profile.name).collect(),
    _ => Vec::new(),
  };
  SessionZCodeSubagentConfiguration {
    session_key,
    revision: saved.revision,
    mode,
    agent_names,
    attachment,
  }
}

fn interrupted_save() -> InteractionError {
  InteractionError::uncertain(
    "Could not confirm the ZCode subagent update. Compare the saved settings before retrying.",
  )
}
