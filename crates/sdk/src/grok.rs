//! Configure Grok Build web tools and managed subagent definitions.

mod project;

use crate::{Client, Error, Provider, RuntimeMode, RuntimeProfileInput, RuntimeProfiles, Session};
use tokn_grok_protocol::subagents::{
  GrokSubagent as NativeDefinition, SESSION_SUBAGENT_PLUGIN_NAME, SubagentError, validate_session_subagents,
};
use tokn_session_service::interaction::SessionControlRequest;
use tokn_viewer_core::{
  rpc_profiles::{RpcSaveGrokProfileRequest, RpcSetGrokWebPolicyRequest},
  service::{CompareSessionGrokSubagentsRequest, SetSessionGrokSubagentsRequest},
};

pub use project::{GrokProjectSubagentConfiguration, GrokProjectSubagentConfigurationMatch, GrokProjectSubagentState};
pub use tokn_grok_protocol::GrokWebPolicy;
pub use tokn_grok_protocol::subagents::{
  GrokBuiltinSubagent, GrokMcpInheritance, GrokPromptMode, GrokSubagentArtifact,
};
pub use tokn_viewer_core::service::{SessionGrokSubagentConfiguration, SessionGrokSubagentConfigurationMatch};

impl Client {
  /// Save a managed Grok runtime profile and its web tool policy in one update.
  /// Use the returned revision when preparing a launch or starting the profile.
  pub async fn save_grok_runtime_profile(
    &self,
    expected_revision: u64,
    profile: RuntimeProfileInput,
    web_policy: GrokWebPolicy,
  ) -> Result<RuntimeProfiles, Error> {
    if profile.provider != Provider::Grok || profile.mode != RuntimeMode::Managed {
      return Err(Error::InvalidRequest(
        "Grok web policy requires a managed Grok runtime profile.".into(),
      ));
    }
    self
      .request(
        "save_grok_runtime_profile",
        RpcSaveGrokProfileRequest {
          expected_revision,
          profile,
          web_policy,
        },
      )
      .await
  }

  /// Change a saved Grok profile's web tool policy. This takes effect when a
  /// new runtime starts. After an interrupted save, read `runtime_profiles`
  /// and check the exact profile's `grok_web_policy` and the saved revision.
  pub async fn set_grok_web_policy(
    &self,
    expected_revision: u64,
    profile_id: &str,
    web_policy: GrokWebPolicy,
  ) -> Result<RuntimeProfiles, Error> {
    let saved: RuntimeProfiles = self
      .request(
        "set_grok_web_policy",
        RpcSetGrokWebPolicyRequest {
          expected_revision,
          profile_id: profile_id.into(),
          web_policy,
        },
      )
      .await?;
    let matched = saved.profiles.iter().any(|profile| {
      profile.profile_id == profile_id
        && profile.provider == Provider::Grok
        && profile.mode == RuntimeMode::Managed
        && profile.grok_web_policy == web_policy
    });
    if !matched || expected_revision.checked_add(1) != Some(saved.revision) {
      return Err(Error::InvalidResponse(
        "The daemon returned a different Grok profile, web policy, or revision.".into(),
      ));
    }
    Ok(saved)
  }
}

/// A named Grok definition that can be rendered for a project or installed as
/// a qualified custom subagent for a managed session.
#[derive(Clone)]
pub struct GrokSubagent {
  name: String,
  builtin_override: Option<GrokBuiltinSubagent>,
  pub description: String,
  pub prompt: String,
  pub prompt_mode: GrokPromptMode,
  /// Set at least one native tool selector to request an explicit allowlist.
  pub allow_tools: Option<Vec<String>>,
  pub deny_tools: Vec<String>,
  pub mcp_inheritance: GrokMcpInheritance,
}

impl GrokSubagent {
  pub fn new(
    name: impl Into<String>,
    description: impl Into<String>,
    prompt: impl Into<String>,
  ) -> Result<Self, Error> {
    let definition = NativeDefinition::new(name, description, prompt)?;
    Ok(Self::from_native(definition, None))
  }

  /// Prepare a project artifact that customizes a built-in. Explore and Plan
  /// retain their native inspection tools and plan permission mode.
  pub fn override_builtin(
    builtin: GrokBuiltinSubagent,
    description: impl Into<String>,
    prompt: impl Into<String>,
  ) -> Self {
    Self::from_native(
      NativeDefinition::override_builtin(builtin, description, prompt),
      Some(builtin),
    )
  }

  pub fn name(&self) -> &str {
    &self.name
  }

  /// Render the relative project path and exact Markdown for review.
  pub fn render(&self) -> Result<GrokSubagentArtifact, Error> {
    Ok(self.clone().into_native()?.render()?)
  }

  fn from_native(native: NativeDefinition, builtin_override: Option<GrokBuiltinSubagent>) -> Self {
    Self {
      name: native.name().into(),
      builtin_override,
      description: native.description,
      prompt: native.prompt,
      prompt_mode: native.prompt_mode,
      allow_tools: native.allow_tools,
      deny_tools: native.deny_tools,
      mcp_inheritance: native.mcp_inheritance,
    }
  }

  fn into_native(self) -> Result<NativeDefinition, Error> {
    let mut native = match self.builtin_override {
      Some(builtin) => NativeDefinition::override_builtin(builtin, self.description, self.prompt),
      None => NativeDefinition::new(self.name, self.description, self.prompt)?,
    };
    native.prompt_mode = self.prompt_mode;
    native.allow_tools = self.allow_tools;
    native.deny_tools = self.deny_tools;
    native.mcp_inheritance = self.mcp_inheritance;
    Ok(native)
  }
}

impl From<SubagentError> for Error {
  fn from(error: SubagentError) -> Self {
    Self::InvalidRequest(error.to_string())
  }
}

pub(crate) fn session_definitions(agents: Vec<GrokSubagent>) -> Result<Vec<NativeDefinition>, Error> {
  let definitions = agents
    .into_iter()
    .map(GrokSubagent::into_native)
    .collect::<Result<Vec<_>, _>>()?;
  validate_session_subagents(&definitions)?;
  Ok(definitions)
}

impl Session {
  /// Read the saved revision and qualified names for this Grok session's
  /// next attachment. Prompt text stays in the daemon's private configuration.
  pub async fn grok_subagent_configuration(&self) -> Result<SessionGrokSubagentConfiguration, Error> {
    let session_key = self.session_key().await?;
    let result: Result<_, tokn_interaction_core::InteractionError> = self
      .client
      .request(
        "get_session_grok_subagents",
        SessionControlRequest {
          session_key: session_key.clone(),
        },
      )
      .await?;
    check_configuration(&session_key, result?)
  }

  /// Compare the complete saved configuration with the supplied definitions.
  /// Use this to reconcile a write whose response was lost.
  pub async fn compare_grok_subagent_configuration(
    &self,
    agents: Vec<GrokSubagent>,
  ) -> Result<SessionGrokSubagentConfigurationMatch, Error> {
    let subagents = session_definitions(agents)?;
    let session_key = self.session_key().await?;
    let result: Result<SessionGrokSubagentConfigurationMatch, tokn_interaction_core::InteractionError> = self
      .client
      .request(
        "compare_session_grok_subagents",
        CompareSessionGrokSubagentsRequest {
          session_key: session_key.clone(),
          subagents,
        },
      )
      .await?;
    let comparison = result?;
    check_session_key(&session_key, &comparison.session_key)?;
    Ok(comparison)
  }

  /// Replace the complete saved configuration using the observed revision. An
  /// empty list clears it. A later native attachment sees the saved definitions.
  pub async fn set_grok_subagent_configuration(
    &self,
    expected: &SessionGrokSubagentConfiguration,
    agents: Vec<GrokSubagent>,
  ) -> Result<SessionGrokSubagentConfiguration, Error> {
    let subagents = session_definitions(agents)?;
    let session_key = self.session_key().await?;
    if expected.session_key != session_key {
      return Err(Error::InvalidRequest(
        "This Grok subagent configuration belongs to a different session.".into(),
      ));
    }
    let mut names: Vec<_> = subagents
      .iter()
      .map(|agent| format!("{SESSION_SUBAGENT_PLUGIN_NAME}:{}", agent.name()))
      .collect();
    names.sort_unstable();
    let result: Result<_, tokn_interaction_core::InteractionError> = self
      .client
      .request(
        "set_session_grok_subagents",
        SetSessionGrokSubagentsRequest {
          session_key: session_key.clone(),
          expected_revision: expected.revision,
          subagents,
        },
      )
      .await?;
    let saved = check_configuration(&session_key, result?)?;
    if saved.agent_names != names {
      return Err(Error::InvalidResponse(
        "The daemon returned different saved Grok subagent names.".into(),
      ));
    }
    Ok(saved)
  }
}

fn check_configuration(
  session_key: &str,
  configuration: SessionGrokSubagentConfiguration,
) -> Result<SessionGrokSubagentConfiguration, Error> {
  check_session_key(session_key, &configuration.session_key)?;
  Ok(configuration)
}

fn check_session_key(expected: &str, actual: &str) -> Result<(), Error> {
  if expected != actual {
    return Err(Error::InvalidResponse(
      "The daemon returned Grok subagent configuration for a different session.".into(),
    ));
  }
  Ok(())
}
