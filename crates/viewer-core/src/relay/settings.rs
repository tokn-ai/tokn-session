use serde::{Deserialize, Serialize};
use tokn_session_service::protocol::{DEFAULT_SERVICE_ENDPOINT, local_endpoint};

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RelayMode {
  #[default]
  Automatic,
  External,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RelaySettings {
  pub mode: RelayMode,
  /// Saved external endpoint, kept while using the embedded service.
  pub endpoint: String,
  pub include_native: bool,
}

impl Default for RelaySettings {
  fn default() -> Self {
    Self {
      mode: RelayMode::Automatic,
      endpoint: DEFAULT_SERVICE_ENDPOINT.into(),
      include_native: false,
    }
  }
}

impl RelaySettings {
  pub fn validate(&self) -> Result<(), String> {
    if self.mode == RelayMode::External {
      local_endpoint(&self.endpoint)?;
    }
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn settings_round_trip_and_reject_removed_modes() {
    let settings = RelaySettings::default();
    assert_eq!(settings.mode, RelayMode::Automatic);
    let mut json = serde_json::to_value(&settings).unwrap();
    let saved: RelaySettings = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(saved, settings);
    json["mode"] = "local".into();
    assert!(serde_json::from_value::<RelaySettings>(json).is_err());
  }

  #[test]
  fn embedded_mode_does_not_require_a_working_external_endpoint() {
    let mut settings = RelaySettings {
      mode: RelayMode::Automatic,
      endpoint: "invalid".into(),
      ..Default::default()
    };
    assert!(settings.validate().is_ok());
    settings.mode = RelayMode::External;
    assert!(settings.validate().is_err());
  }
}
