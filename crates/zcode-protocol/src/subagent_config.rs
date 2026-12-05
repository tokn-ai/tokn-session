//! Daemon-owned subagent definitions and the pinned ZCode reverse RPC snapshot.
use crate::rpc::{ModelOptions, ModelSelection};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::HashSet, fmt};

const MAX_PROFILES: usize = 32;
const MAX_TOOLS: usize = 64;
const MAX_WIRE_BYTES: usize = 256 * 1024;

#[derive(Clone, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ZCodeSubagentConfiguration {
  /// Read ZCode's ordinary local disk and plugin configuration.
  #[default]
  Inherit,
  /// Replace local disk profiles with this snapshot. ZCode still loads native plugins.
  Managed {
    profiles: Vec<ZCodeSubagentProfile>,
    #[serde(default)]
    stock_models: ZCodeStockSubagentModels,
  },
  /// Select ZCode's built-ins without loading local disk profiles or plugins.
  BuiltInOnly,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ZCodeSubagentSource {
  Inherit,
  Managed,
  BuiltInOnly,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ZCodeSubagentProfile {
  pub name: String,
  pub description: String,
  pub instructions: String,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub model: Option<ZCodeSubagentModel>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub tools: Option<Vec<String>>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ZCodeSubagentModel {
  pub provider_id: String,
  pub model_id: String,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub reasoning_level: Option<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ZCodeStockSubagentModels {
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub explore: Option<ZCodeSubagentModel>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub general_purpose: Option<ZCodeSubagentModel>,
}

impl ZCodeSubagentSource {
  pub fn is_hosted(self) -> bool {
    self != Self::Inherit
  }
}

impl fmt::Debug for ZCodeSubagentConfiguration {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter
      .debug_struct("ZCodeSubagentConfiguration")
      .field("source", &self.source())
      .finish_non_exhaustive()
  }
}

impl fmt::Debug for ZCodeSubagentProfile {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter.debug_struct("ZCodeSubagentProfile").finish_non_exhaustive()
  }
}

impl ZCodeSubagentConfiguration {
  pub fn source(&self) -> ZCodeSubagentSource {
    match self {
      Self::Inherit => ZCodeSubagentSource::Inherit,
      Self::Managed { .. } => ZCodeSubagentSource::Managed,
      Self::BuiltInOnly => ZCodeSubagentSource::BuiltInOnly,
    }
  }

  pub fn validate(&self) -> Result<(), String> {
    self.native_snapshot().map(drop)
  }

  /// The adapter sends this complete validated snapshot only to its trusted native process.
  #[doc(hidden)]
  pub fn native_snapshot(&self) -> Result<Option<Value>, String> {
    let (profiles, stock_models) = match self {
      Self::Inherit => return Ok(None),
      Self::BuiltInOnly => return Ok(Some(json!({"kind": "built-in-fallback"}))),
      Self::Managed { profiles, stock_models } => (profiles, stock_models),
    };
    if profiles.len() > MAX_PROFILES {
      return Err("A ZCode session supports at most 32 managed subagent profiles".into());
    }
    let mut names = HashSet::new();
    let mut native_profiles = Vec::with_capacity(profiles.len());
    for profile in profiles {
      if !names.insert(profile.name.as_str()) {
        return Err("ZCode subagent profile names must be unique".into());
      }
      native_profiles.push(profile.native()?);
    }
    let mut stock = serde_json::Map::new();
    if let Some(model) = &stock_models.explore {
      stock.insert("Explore".into(), json!(model.native()?));
    }
    if let Some(model) = &stock_models.general_purpose {
      stock.insert("general-purpose".into(), json!(model.native()?));
    }
    let snapshot = json!({
      "kind": "ready",
      "profiles": native_profiles,
      "builtInModelSelectionOverrides": stock,
      "pluginAgentModelSelectionOverrides": {},
    });
    if serde_json::to_vec(&snapshot)
      .map_err(|_| "Could not encode ZCode subagent profiles")?
      .len()
      > MAX_WIRE_BYTES
    {
      return Err("ZCode subagent configuration exceeds 256 KiB".into());
    }
    Ok(Some(snapshot))
  }
}

impl ZCodeSubagentProfile {
  fn native(&self) -> Result<Value, String> {
    if self.name.len() > 64
      || !self.name.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
      || !self
        .name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
    {
      return Err("ZCode subagent profile names must use letters, digits, underscores or hyphens".into());
    }
    if !bounded_text(&self.description, 1024) || !bounded_text(&self.instructions, 16 * 1024) {
      return Err(
        "ZCode subagent profile descriptions or instructions exceed their size limits or contain invalid characters"
          .into(),
      );
    }
    let mut value = json!({
      "name": self.name,
      "source": "project",
      "description": self.description,
      "systemPrompt": self.instructions,
    });
    if let Some(model) = &self.model {
      value["modelSelection"] = json!(model.native()?);
    }
    if let Some(tools) = &self.tools {
      let mut names = HashSet::new();
      if tools.len() > MAX_TOOLS
        || tools.iter().any(|tool| {
          !names.insert(tool)
            || !bounded_token(tool, 128)
            || !(tool == "*"
              || tool
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte)))
        })
      {
        return Err("ZCode subagent tools must be unique native tool names".into());
      }
      value["tools"] = json!(tools);
    }
    Ok(value)
  }
}

impl ZCodeSubagentModel {
  fn native(&self) -> Result<ModelSelection, String> {
    if !bounded_token(&self.provider_id, 128)
      || !bounded_token(&self.model_id, 256)
      || self
        .reasoning_level
        .as_deref()
        .is_some_and(|level| !bounded_token(level, 64))
    {
      return Err("Invalid ZCode subagent provider, model or reasoning selection".into());
    }
    Ok(ModelSelection {
      provider_id: self.provider_id.clone(),
      model_id: self.model_id.clone(),
      options: self.reasoning_level.as_ref().map(|level| ModelOptions {
        reasoning_level: Some(level.clone()),
      }),
    })
  }
}

fn bounded_text(value: &str, max: usize) -> bool {
  value.len() <= max
    && value
      .chars()
      .all(|character| !character.is_control() || matches!(character, '\r' | '\n' | '\t'))
}

fn bounded_token(value: &str, max: usize) -> bool {
  !value.is_empty() && value.len() <= max && value.trim() == value && !value.chars().any(char::is_control)
}

#[doc(hidden)]
pub mod wire {
  use serde::Deserialize;

  pub const RUNTIME_PREFERENCES: &str = "session/requestRuntimePreferences";
  pub const READ_RUNTIME_CONFIG: &str = "subagents/readRuntimeConfig";

  #[derive(Deserialize)]
  #[serde(rename_all = "camelCase", deny_unknown_fields)]
  pub struct LocalWorkspace {
    pub workspace_key: String,
    pub workspace_path: String,
    pub workspace_identity: Option<String>,
    pub remote_session_id: Option<String>,
  }

  #[derive(Clone, Copy, Deserialize, Eq, PartialEq)]
  #[serde(rename_all = "kebab-case")]
  pub enum PreferencesScope {
    RuntimeMaterialization,
    UserExecution,
  }

  #[derive(Deserialize)]
  #[serde(rename_all = "camelCase", deny_unknown_fields)]
  pub struct RuntimePreferencesRequest {
    pub session_id: String,
    pub scope: PreferencesScope,
    pub workspace: Option<LocalWorkspace>,
    pub directory_session_id: Option<String>,
  }

  #[derive(Deserialize)]
  #[serde(rename_all = "camelCase", deny_unknown_fields)]
  pub struct ReadRuntimeConfigRequest {
    pub session_id: String,
    pub workspace: Option<LocalWorkspace>,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn profile() -> ZCodeSubagentProfile {
    ZCodeSubagentProfile {
      name: "Explore".into(),
      description: "Fixture-only description".into(),
      instructions: "Fixture-only instructions".into(),
      model: None,
      tools: Some(vec!["Read".into()]),
    }
  }

  #[test]
  fn managed_snapshot_preserves_exact_stock_names_and_redacts_profile_debug() {
    let model = ZCodeSubagentModel {
      provider_id: "fixture".into(),
      model_id: "fixture-stock".into(),
      reasoning_level: Some("disabled".into()),
    };
    let configuration = ZCodeSubagentConfiguration::Managed {
      profiles: vec![profile()],
      stock_models: ZCodeStockSubagentModels {
        explore: Some(model),
        general_purpose: None,
      },
    };
    let wire = configuration.native_snapshot().unwrap().unwrap();
    assert_eq!(wire["profiles"][0]["name"], "Explore");
    assert_eq!(wire["profiles"][0]["source"], "project");
    assert_eq!(
      wire["builtInModelSelectionOverrides"]["Explore"]["options"]["reasoningLevel"],
      "disabled"
    );
    assert!(!format!("{configuration:?} {:?}", profile()).contains("Fixture-only"));
    assert_eq!(ZCodeSubagentConfiguration::Inherit.native_snapshot().unwrap(), None);
    assert_eq!(
      ZCodeSubagentConfiguration::BuiltInOnly.native_snapshot().unwrap(),
      Some(json!({"kind":"built-in-fallback"}))
    );
  }

  #[test]
  fn configuration_rejects_duplicate_or_plugin_qualified_profiles_and_oversize_snapshots() {
    let managed = |profiles| ZCodeSubagentConfiguration::Managed {
      profiles,
      stock_models: Default::default(),
    };
    assert!(managed(vec![profile(), profile()]).validate().is_err());
    assert!(
      managed(vec![ZCodeSubagentProfile {
        name: "plugin:Explore".into(),
        ..profile()
      }])
      .validate()
      .is_err()
    );
    assert!(
      managed(
        (0..32)
          .map(|i| ZCodeSubagentProfile {
            name: format!("fixture-{i}"),
            instructions: "x".repeat(16 * 1024),
            ..profile()
          })
          .collect()
      )
      .validate()
      .is_err()
    );
  }
}
