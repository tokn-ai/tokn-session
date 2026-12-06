use super::{GrokBuiltinSubagent, GrokSubagent, NativeDefinition};
use crate::{Client, Error, InteractionError, Project, Uuid};
use tokn_viewer_core::grok_project_override::{
  CompareGrokProjectSubagentRequest, GrokProjectSubagentRequest, SetGrokProjectSubagentRequest,
};

pub use tokn_viewer_core::grok_project_override::{
  GrokProjectSubagentConfiguration, GrokProjectSubagentConfigurationMatch, GrokProjectSubagentState,
};

impl Client {
  /// Inspect the named built-in override in a registered project's launch folder.
  /// The result describes ownership and its revision without reading out prompts.
  pub async fn grok_project_subagent_configuration(
    &self,
    project: &Project,
    builtin: GrokBuiltinSubagent,
  ) -> Result<GrokProjectSubagentConfiguration, Error> {
    let result: Result<GrokProjectSubagentConfiguration, InteractionError> = self
      .request(
        "grok_project_subagent_configuration",
        GrokProjectSubagentRequest {
          project_id: project.project_id.clone(),
          builtin,
        },
      )
      .await?;
    checked_configuration(&project.project_id, builtin, result?)
  }

  /// Compare the generated definition to the project's active managed override.
  /// Pass `None` to check for a cleared or unclaimed override. Use the observed
  /// revision and state to reconcile a write after an interrupted response.
  pub async fn compare_grok_project_subagent_configuration(
    &self,
    project: &Project,
    builtin: GrokBuiltinSubagent,
    definition: Option<&GrokSubagent>,
  ) -> Result<GrokProjectSubagentConfigurationMatch, Error> {
    let definition = definition
      .map(|definition| checked_definition(builtin, definition))
      .transpose()?;
    let result: Result<GrokProjectSubagentConfigurationMatch, InteractionError> = self
      .request(
        "compare_grok_project_subagent_configuration",
        CompareGrokProjectSubagentRequest {
          project_id: project.project_id.clone(),
          builtin,
          definition,
        },
      )
      .await?;
    let comparison = result?;
    Ok(GrokProjectSubagentConfigurationMatch {
      configuration: checked_configuration(&project.project_id, builtin, comparison.configuration)?,
      matches_current: comparison.matches_current,
    })
  }

  /// Install or revise a project-wide override for the built-in's native name.
  /// Use the exact observed configuration and retain the request ID for retries.
  /// The first install requires a free destination in `.grok/agents`.
  pub async fn set_grok_project_subagent_configuration(
    &self,
    expected: &GrokProjectSubagentConfiguration,
    request_id: Uuid,
    definition: &GrokSubagent,
  ) -> Result<GrokProjectSubagentConfiguration, Error> {
    let definition = checked_definition(expected.builtin, definition)?;
    self
      .write_grok_project_subagent_configuration(expected, request_id, Some(definition))
      .await
  }

  /// Deactivate the managed project override. The daemon keeps its project
  /// marker and earlier managed versions, and Grok resumes its normal lookup.
  pub async fn clear_grok_project_subagent_configuration(
    &self,
    expected: &GrokProjectSubagentConfiguration,
    request_id: Uuid,
  ) -> Result<GrokProjectSubagentConfiguration, Error> {
    self
      .write_grok_project_subagent_configuration(expected, request_id, None)
      .await
  }

  async fn write_grok_project_subagent_configuration(
    &self,
    expected: &GrokProjectSubagentConfiguration,
    request_id: Uuid,
    definition: Option<NativeDefinition>,
  ) -> Result<GrokProjectSubagentConfiguration, Error> {
    let result: Result<GrokProjectSubagentConfiguration, InteractionError> = self
      .request(
        "set_grok_project_subagent_configuration",
        SetGrokProjectSubagentRequest {
          project_id: expected.project_id.clone(),
          builtin: expected.builtin,
          expected_project_instance: expected.project_instance.clone(),
          expected_revision: expected.revision,
          request_id,
          definition,
        },
      )
      .await?;
    let saved = checked_configuration(&expected.project_id, expected.builtin, result?)?;
    if saved.project_instance != expected.project_instance
      || (saved.revision != expected.revision && expected.revision.checked_add(1) != Some(saved.revision))
    {
      return Err(Error::InvalidResponse(
        "The daemon returned a different Grok override instance or revision.".into(),
      ));
    }
    Ok(saved)
  }
}

fn checked_definition(builtin: GrokBuiltinSubagent, definition: &GrokSubagent) -> Result<NativeDefinition, Error> {
  if definition.name() != builtin.name() {
    return Err(Error::InvalidRequest(
      "The definition name must match the selected Grok built-in.".into(),
    ));
  }
  let native = definition.clone().into_native()?;
  native.render()?;
  Ok(native)
}

fn checked_configuration(
  project_id: &str,
  builtin: GrokBuiltinSubagent,
  configuration: GrokProjectSubagentConfiguration,
) -> Result<GrokProjectSubagentConfiguration, Error> {
  if configuration.project_id != project_id
    || configuration.builtin != builtin
    || configuration.relative_path != format!(".grok/agents/{}.md", builtin.name())
    || configuration.project_instance.len() != 64
    || !configuration
      .project_instance
      .bytes()
      .all(|byte| byte.is_ascii_hexdigit())
  {
    return Err(Error::InvalidResponse(
      "The daemon returned configuration for a different Grok project override.".into(),
    ));
  }
  Ok(configuration)
}
