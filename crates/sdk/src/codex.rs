//! Configure stock web search and MCP servers for managed Codex profiles.

use crate::{Client, Error, Provider, RuntimeMode, RuntimeProfileInput, RuntimeProfiles};
use tokn_viewer_core::{
  codex_mcp::validate_codex_mcp_servers,
  rpc_profiles::{
    RpcCompareCodexMcpServersRequest, RpcSaveCodexProfileRequest, RpcSetCodexMcpServersRequest,
    RpcSetCodexWebSearchPolicyRequest,
  },
};

pub use tokn_viewer_core::codex_mcp::{CodexMcpServer, CodexMcpServerInfo, CodexMcpTransport};
pub use tokn_viewer_core::rpc_profiles::{CodexMcpConfigurationMatch, CodexWebSearchPolicy};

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

  /// Replace the list managed by Tokn for the next runtime. An empty list
  /// clears those registrations. The result maps app aliases to native names.
  pub async fn set_codex_mcp_servers(
    &self,
    expected_revision: u64,
    profile_id: &str,
    servers: Vec<CodexMcpServer>,
  ) -> Result<RuntimeProfiles, Error> {
    validate_codex_mcp_servers(&servers).map_err(Error::InvalidRequest)?;
    let expected_names: Vec<_> = servers.iter().map(|server| server.name.clone()).collect();
    let saved: RuntimeProfiles = self
      .request(
        "set_codex_mcp_servers",
        RpcSetCodexMcpServersRequest {
          expected_revision,
          profile_id: profile_id.into(),
          servers,
        },
      )
      .await?;
    let matched = saved.profiles.iter().any(|profile| {
      profile.profile_id == profile_id
        && profile.provider == Provider::Codex
        && profile.mode == RuntimeMode::Managed
        && profile
          .codex_mcp_servers
          .iter()
          .map(|server| server.name.as_str())
          .eq(expected_names.iter().map(String::as_str))
    });
    if !matched || expected_revision.checked_add(1) != Some(saved.revision) {
      return Err(Error::InvalidResponse(
        "The daemon returned a different Codex profile, MCP server list, or revision.".into(),
      ));
    }
    Ok(saved)
  }

  /// Compare the exact ordered list with the saved revision after a lost
  /// response. This reads the profile without launching Codex or saving changes.
  pub async fn compare_codex_mcp_servers(
    &self,
    profile_id: &str,
    servers: &[CodexMcpServer],
  ) -> Result<CodexMcpConfigurationMatch, Error> {
    validate_codex_mcp_servers(servers).map_err(Error::InvalidRequest)?;
    let compared: CodexMcpConfigurationMatch = self
      .request(
        "compare_codex_mcp_servers",
        RpcCompareCodexMcpServersRequest {
          profile_id: profile_id.into(),
          servers: servers.to_vec(),
        },
      )
      .await?;
    if compared.profile_id != profile_id {
      return Err(Error::InvalidResponse(
        "The daemon returned a comparison for a different Codex profile.".into(),
      ));
    }
    Ok(compared)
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
