//! Codex's thread-scoped feature discovery.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const EXPERIMENTAL_FEATURE_LIST: &str = "experimentalFeature/list";
pub const CONFIG_REQUIREMENTS_READ: &str = "configRequirements/read";

#[derive(Deserialize)]
pub struct FeatureRequirementsResponse {
  pub requirements: Option<FeatureRequirements>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeatureRequirements {
  pub feature_requirements: Option<BTreeMap<String, bool>>,
}

/// Selects whether a managed Codex thread exposes its stock image viewer.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexViewImagePolicy {
  #[default]
  Inherit,
  Disabled,
}

impl CodexViewImagePolicy {
  pub const fn is_inherited(&self) -> bool {
    matches!(self, Self::Inherit)
  }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadFeatureListParams<'a> {
  pub thread_id: &'a str,
  pub limit: u16,
}

/// The private caller projects only fields needed to verify a feature.
#[derive(Deserialize)]
pub struct ThreadFeatureList {
  pub data: Vec<ThreadFeature>,
}

#[derive(Deserialize)]
pub struct ThreadFeature {
  pub name: String,
  pub stage: ThreadFeatureStage,
  pub enabled: bool,
}

#[derive(Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum ThreadFeatureStage {
  Stable,
  #[serde(other)]
  Other,
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  #[test]
  fn view_image_policy_has_an_explicit_disabled_value() {
    assert!(CodexViewImagePolicy::default().is_inherited());
    assert_eq!(serde_json::to_value(CodexViewImagePolicy::Inherit).unwrap(), "inherit");
    assert_eq!(
      serde_json::to_value(CodexViewImagePolicy::Disabled).unwrap(),
      "disabled"
    );
    assert!(serde_json::from_value::<CodexViewImagePolicy>(json!("enabled")).is_err());
  }
}
