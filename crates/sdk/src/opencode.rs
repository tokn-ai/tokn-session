//! Application-provided overrides for a managed OpenCode runtime.
use crate::{
  AgentRuntime, Client, Error, InteractionError, McpServer, Provider, RuntimeMode, RuntimeProfileInput, RuntimeProfiles,
};
use std::collections::BTreeMap;
use tokn_viewer_core::{
  opencode_extensions::OpenCodeExtensions,
  rpc_profiles::{RpcCompareOpenCodeExtensionsRequest, RpcSetOpenCodeExtensionsRequest},
  rpc_runtime::RpcOpenCodeMcpStatusRequest,
};

pub use tokn_interaction_core::RuntimeMcpServerStatus;
pub use tokn_viewer_core::opencode_extensions::{
  OpenCodePermissionEffect as PermissionEffect, OpenCodeToolPolicy as ToolPolicy, SubagentDefinition,
};
pub use tokn_viewer_core::rpc_profiles::RpcOpenCodeExtensionsMatch as OpenCodeExtensionsMatch;
pub use tokn_viewer_core::rpc_runtime::RpcOpenCodeMcpStatus as RuntimeMcpStatus;

const CONFIG_CONTENT: &str = "OPENCODE_CONFIG_CONTENT";

/// Tools and agents to load before a managed OpenCode runtime starts.
/// OpenCode applies its own configuration precedence and permissions.
#[derive(Default)]
pub struct Extensions {
  pub mcp_servers: Vec<McpServer>,
  pub subagents: BTreeMap<String, SubagentDefinition>,
  /// Deny the native `webfetch` tool through OpenCode permission and policy rules.
  /// Provide a separately named alternative through an MCP server.
  pub deny_native_web_fetch: bool,
}

impl Extensions {
  /// Configure a caller-owned environment before saving a profile. Use
  /// `Client::set_opencode_extensions` for daemon-managed updates.
  pub fn apply_to(&self, profile: &mut RuntimeProfileInput) -> Result<(), Error> {
    self.apply_to_with_tool_policy(profile, &ToolPolicy::default())
  }

  /// Configure a caller-owned environment with these extensions and tool rules.
  pub fn apply_to_with_tool_policy(&self, profile: &mut RuntimeProfileInput, policy: &ToolPolicy) -> Result<(), Error> {
    if profile.provider != Provider::OpenCode || profile.mode != RuntimeMode::Managed {
      return Err(Error::InvalidRequest(
        "OpenCode extensions require a managed OpenCode runtime profile".into(),
      ));
    }
    if profile.profile_id.is_some() && profile.environment.is_none() {
      return Err(Error::InvalidRequest(
        "Supply the complete environment or use Client::set_opencode_extensions".into(),
      ));
    }
    if profile
      .environment
      .as_ref()
      .is_some_and(|env| env.contains_key(CONFIG_CONTENT))
    {
      return Err(Error::InvalidRequest(
        "This profile already has inline OpenCode configuration. Use Client::set_opencode_extensions.".into(),
      ));
    }
    let content = self.to_inline_config_with_tool_policy(policy)?;
    profile
      .environment
      .get_or_insert_with(BTreeMap::new)
      .insert(CONFIG_CONTENT.into(), content);
    Ok(())
  }

  /// Render an inline OpenCode configuration for applications composing
  /// their own runtime profile. It can contain connection credentials.
  pub fn to_inline_config(&self) -> Result<String, Error> {
    self.to_inline_config_with_tool_policy(&ToolPolicy::default())
  }

  /// Render caller-owned OpenCode configuration with explicit tool permissions.
  pub fn to_inline_config_with_tool_policy(&self, policy: &ToolPolicy) -> Result<String, Error> {
    self
      .to_overlay(policy)
      .to_inline_config()
      .map_err(Error::InvalidRequest)
  }

  fn to_overlay(&self, policy: &ToolPolicy) -> OpenCodeExtensions {
    OpenCodeExtensions {
      mcp_servers: self.mcp_servers.clone(),
      subagents: self.subagents.clone(),
      deny_native_web_fetch: self.deny_native_web_fetch,
      tool_policy: policy.clone(),
    }
  }
}

impl Client {
  /// Read MCP connection states for an observed OpenCode runtime. This can
  /// run before the first session and never starts or attaches a Tokn runtime.
  pub async fn opencode_mcp_servers(&self, runtime: &AgentRuntime) -> Result<RuntimeMcpStatus, Error> {
    if runtime.provider != Provider::OpenCode {
      return Err(InteractionError::unsupported("This MCP status query requires an OpenCode runtime").into());
    }
    let result: Result<RuntimeMcpStatus, InteractionError> = self
      .request(
        "list_opencode_runtime_mcp_servers",
        RpcOpenCodeMcpStatusRequest {
          runtime_id: runtime.runtime_id.clone(),
          expected_instance_id: runtime.instance_id.clone(),
        },
      )
      .await?;
    let status = result?;
    if status.runtime_id != runtime.runtime_id || status.instance_id != runtime.instance_id {
      return Err(Error::InvalidResponse(
        "The daemon returned MCP status for a different runtime".into(),
      ));
    }
    Ok(status)
  }

  /// Replace all daemon-managed extensions for a saved managed OpenCode profile.
  /// An empty overlay restores the profile's original inline configuration.
  /// The revision comes from `runtime_profiles`; existing processes keep their
  /// current configuration until closed and started at the new revision.
  pub async fn set_opencode_extensions(
    &self,
    expected_revision: u64,
    profile_id: &str,
    extensions: &Extensions,
  ) -> Result<RuntimeProfiles, Error> {
    self
      .set_opencode_extensions_with_tool_policy(expected_revision, profile_id, extensions, &ToolPolicy::default())
      .await
  }

  /// Replace the saved overlay and its native tool permissions in one revision.
  /// The profile's settings apply together the next time its runtime starts.
  pub async fn set_opencode_extensions_with_tool_policy(
    &self,
    expected_revision: u64,
    profile_id: &str,
    extensions: &Extensions,
    policy: &ToolPolicy,
  ) -> Result<RuntimeProfiles, Error> {
    self
      .request(
        "set_opencode_runtime_extensions",
        RpcSetOpenCodeExtensionsRequest {
          expected_revision,
          profile_id: profile_id.into(),
          extensions: extensions.to_overlay(policy),
        },
      )
      .await
  }

  /// Check whether the saved overlay exactly matches the desired configuration.
  /// Use this after an uncertain write to observe the current revision and
  /// matching state. A write still in progress may change that state later.
  pub async fn compare_opencode_extensions(
    &self,
    profile_id: &str,
    extensions: &Extensions,
  ) -> Result<OpenCodeExtensionsMatch, Error> {
    self
      .compare_opencode_extensions_with_tool_policy(profile_id, extensions, &ToolPolicy::default())
      .await
  }

  /// Compare the complete saved overlay, including its exact tool permissions.
  pub async fn compare_opencode_extensions_with_tool_policy(
    &self,
    profile_id: &str,
    extensions: &Extensions,
    policy: &ToolPolicy,
  ) -> Result<OpenCodeExtensionsMatch, Error> {
    let observed: OpenCodeExtensionsMatch = self
      .request(
        "compare_opencode_runtime_extensions",
        RpcCompareOpenCodeExtensionsRequest {
          profile_id: profile_id.into(),
          extensions: extensions.to_overlay(policy),
        },
      )
      .await?;
    if observed.profile_id != profile_id {
      return Err(Error::InvalidResponse(
        "The daemon compared extensions for a different profile.".into(),
      ));
    }
    Ok(observed)
  }
}
