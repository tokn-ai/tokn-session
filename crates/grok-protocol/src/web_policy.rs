//! Native web tool policy for a dedicated Grok Build runtime.

use serde::{Deserialize, Serialize};

/// Selects how a managed Grok process configures its native web tools.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GrokWebPolicy {
  /// Use the provider's resolved settings.
  #[default]
  Inherit,
  /// Disable Grok's built-in web search and fetch.
  DisableSearchAndFetch,
}

impl GrokWebPolicy {
  pub const fn is_inherited(&self) -> bool {
    matches!(self, Self::Inherit)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn web_policy_uses_explicit_stable_wire_values() {
    for (policy, wire) in [
      (GrokWebPolicy::Inherit, r#""inherit""#),
      (GrokWebPolicy::DisableSearchAndFetch, r#""disable_search_and_fetch""#),
    ] {
      assert_eq!(serde_json::to_string(&policy).unwrap(), wire);
      assert_eq!(serde_json::from_str::<GrokWebPolicy>(wire).unwrap(), policy);
    }
    assert!(GrokWebPolicy::default().is_inherited());
    assert!(!GrokWebPolicy::DisableSearchAndFetch.is_inherited());
    assert!(serde_json::from_str::<GrokWebPolicy>(r#""disable_fetch""#).is_err());
  }
}
