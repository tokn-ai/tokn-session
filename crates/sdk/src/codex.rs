//! Configure stock web search for managed Codex runtime profiles.

use crate::{Client, Error, Provider, RuntimeMode, RuntimeProfileInput, RuntimeProfiles};
use tokn_viewer_core::rpc_profiles::{RpcSaveCodexProfileRequest, RpcSetCodexWebSearchPolicyRequest};

pub use tokn_viewer_core::rpc_profiles::CodexWebSearchPolicy;

impl Client {
  /// Save a managed Codex runtime profile and its stock web search policy in
  /// one revision. The new setting applies when a new runtime starts.
  pub async fn save_codex_runtime_profile(
    &self,
    expected_revision: u64,
    profile: RuntimeProfileInput,
    web_search_policy: CodexWebSearchPolicy,
  ) -> Result<RuntimeProfiles, Error> {
    if profile.provider != Provider::Codex || profile.mode != RuntimeMode::Managed {
      return Err(Error::InvalidRequest(
        "Codex web search policy requires a managed Codex runtime profile.".into(),
      ));
    }
    let profile_id = profile.profile_id.clone();
    let saved = self
      .request(
        "save_codex_runtime_profile",
        RpcSaveCodexProfileRequest {
          expected_revision,
          profile,
          web_search_policy,
        },
      )
      .await?;
    checked_codex_policy(saved, expected_revision, profile_id.as_deref(), web_search_policy)
  }

  /// Change the saved Codex policy while retaining the rest of the profile.
  /// Read `runtime_profiles` to verify the saved policy after a lost response.
  pub async fn set_codex_web_search_policy(
    &self,
    expected_revision: u64,
    profile_id: &str,
    web_search_policy: CodexWebSearchPolicy,
  ) -> Result<RuntimeProfiles, Error> {
    let saved = self
      .request(
        "set_codex_web_search_policy",
        RpcSetCodexWebSearchPolicyRequest {
          expected_revision,
          profile_id: profile_id.into(),
          web_search_policy,
        },
      )
      .await?;
    checked_codex_policy(saved, expected_revision, Some(profile_id), web_search_policy)
  }
}

fn checked_codex_policy(
  saved: RuntimeProfiles,
  expected_revision: u64,
  profile_id: Option<&str>,
  policy: CodexWebSearchPolicy,
) -> Result<RuntimeProfiles, Error> {
  let matched = saved.profiles.iter().any(|profile| {
    profile_id.is_none_or(|expected| profile.profile_id == expected)
      && profile.provider == Provider::Codex
      && profile.mode == RuntimeMode::Managed
      && profile.codex_web_search_policy == policy
  });
  if !matched || expected_revision.checked_add(1) != Some(saved.revision) {
    return Err(Error::InvalidResponse(
      "The daemon returned a different Codex profile, web search policy, or revision.".into(),
    ));
  }
  Ok(saved)
}
