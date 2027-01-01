//! Session-scoped ZCode subagent settings.

use crate::{Error, Session};
use tokn_interaction_core::InteractionError;
use tokn_session_service::interaction::SessionControlRequest;
use tokn_viewer_core::service::{
  CompareSessionZCodeSubagentConfigurationRequest, SetSessionZCodeSubagentConfigurationRequest,
};

pub use tokn_viewer_core::service::{
  SessionZCodeSubagentConfiguration, SessionZCodeSubagentConfigurationMatch, ZCodeStockSubagentModels,
  ZCodeSubagentAttachment, ZCodeSubagentConfiguration, ZCodeSubagentModel, ZCodeSubagentProfile, ZCodeSubagentSource,
};

impl Session {
  /// Read the saved revision, profile names, and attachment status without
  /// activating the session. Profile instructions stay in private storage.
  pub async fn zcode_subagent_configuration(&self) -> Result<SessionZCodeSubagentConfiguration, Error> {
    let session_key = self.session_key().await?;
    let result: Result<SessionZCodeSubagentConfiguration, InteractionError> = self
      .client
      .request(
        "get_session_zcode_subagent_configuration",
        SessionControlRequest {
          session_key: session_key.clone(),
        },
      )
      .await?;
    let saved = result?;
    check_session_key(&session_key, &saved.session_key)?;
    Ok(saved)
  }

  /// Compare the full saved configuration with the supplied settings. Use
  /// this to reconcile an interrupted save without reading private definitions.
  pub async fn compare_zcode_subagent_configuration(
    &self,
    configuration: &ZCodeSubagentConfiguration,
  ) -> Result<SessionZCodeSubagentConfigurationMatch, Error> {
    configuration.validate().map_err(Error::InvalidRequest)?;
    let session_key = self.session_key().await?;
    let result: Result<SessionZCodeSubagentConfigurationMatch, InteractionError> = self
      .client
      .request(
        "compare_session_zcode_subagent_configuration",
        CompareSessionZCodeSubagentConfigurationRequest {
          session_key: session_key.clone(),
          configuration: configuration.clone(),
        },
      )
      .await?;
    let comparison = result?;
    check_session_key(&session_key, &comparison.session_key)?;
    Ok(comparison)
  }

  /// Replace the entire saved configuration using the observed revision. A
  /// session already using host settings receives updates on its next native
  /// configuration read. Switching into or out of native inheritance takes
  /// effect at the next cold activation.
  pub async fn set_zcode_subagent_configuration(
    &self,
    expected: &SessionZCodeSubagentConfiguration,
    configuration: &ZCodeSubagentConfiguration,
  ) -> Result<SessionZCodeSubagentConfiguration, Error> {
    configuration.validate().map_err(Error::InvalidRequest)?;
    let session_key = self.session_key().await?;
    if session_key != expected.session_key {
      return Err(Error::InvalidRequest(
        "This ZCode subagent configuration belongs to a different session.".into(),
      ));
    }
    let mut names: Vec<_> = match configuration {
      ZCodeSubagentConfiguration::Managed { profiles, .. } => {
        profiles.iter().map(|profile| profile.name.as_str()).collect()
      }
      _ => Vec::new(),
    };
    names.sort_unstable();
    let result: Result<SessionZCodeSubagentConfiguration, InteractionError> = self
      .client
      .request(
        "set_session_zcode_subagent_configuration",
        SetSessionZCodeSubagentConfigurationRequest {
          session_key: session_key.clone(),
          expected_revision: expected.revision,
          configuration: configuration.clone(),
        },
      )
      .await?;
    let saved = result?;
    check_session_key(&session_key, &saved.session_key)?;
    if saved.revision < expected.revision || saved.mode != configuration.source() || saved.agent_names != names {
      return Err(Error::InvalidResponse(
        "The daemon returned different saved ZCode subagent settings.".into(),
      ));
    }
    Ok(saved)
  }
}

fn check_session_key(expected: &str, actual: &str) -> Result<(), Error> {
  if expected != actual {
    return Err(Error::InvalidResponse(
      "The daemon returned ZCode subagent configuration for a different session.".into(),
    ));
  }
  Ok(())
}
