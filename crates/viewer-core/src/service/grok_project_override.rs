use std::path::Path;

use tokn_grok_protocol::subagents::GrokBuiltinSubagent;
use tokn_interaction_core::InteractionError;

use super::ViewerService;
use crate::grok_project_override::{
  CompareGrokProjectSubagentRequest, GrokProjectSubagentConfiguration, GrokProjectSubagentConfigurationMatch,
  GrokProjectSubagentRequest, Override, SetGrokProjectSubagentRequest,
};

impl ViewerService {
  /// Inspect a native built-in's managed override without creating a marker or starting Grok.
  pub async fn grok_project_subagent_configuration(
    &self,
    request: GrokProjectSubagentRequest,
  ) -> Result<GrokProjectSubagentConfiguration, InteractionError> {
    self
      .access_grok_project_override(request.project_id, request.builtin, false, |state| state.inspect())
      .await
  }

  /// Install, replace or clear a native built-in's revision-fenced project override.
  pub async fn set_grok_project_subagent_configuration(
    &self,
    request: SetGrokProjectSubagentRequest,
  ) -> Result<GrokProjectSubagentConfiguration, InteractionError> {
    self
      .access_grok_project_override(request.project_id.clone(), request.builtin, true, |state| {
        state.set(request)
      })
      .await
  }

  /// Compare the intended native definition without returning the installed prompt.
  pub async fn compare_grok_project_subagent_configuration(
    &self,
    request: CompareGrokProjectSubagentRequest,
  ) -> Result<GrokProjectSubagentConfigurationMatch, InteractionError> {
    self
      .access_grok_project_override(request.project_id, request.builtin, false, move |state| {
        state.compare(request.definition.as_ref())
      })
      .await
  }

  async fn access_grok_project_override<T: Send + 'static>(
    &self,
    project_id: String,
    builtin: GrokBuiltinSubagent,
    mutation: bool,
    access: impl FnOnce(Override) -> Result<T, InteractionError> + Send + 'static,
  ) -> Result<T, InteractionError> {
    let directory = self
      .sessions
      .creation_path
      .as_deref()
      .and_then(Path::parent)
      .map(|parent| parent.join("grok-project-overrides"))
      .ok_or_else(|| InteractionError::unavailable("The private Grok project override directory is unavailable"))?;
    let service = self.clone();
    tokio::task::spawn_blocking(move || {
      let project = service
        .validated_project(&project_id)
        .map_err(InteractionError::unavailable)?;
      access(Override::open(
        &directory,
        project_id,
        Path::new(&project.folder_path),
        builtin,
      )?)
    })
    .await
    .map_err(|_| {
      if mutation {
        InteractionError::uncertain("The Grok project override update was interrupted. Inspect its revision.")
      } else {
        InteractionError::unavailable("Could not read the Grok project override")
      }
    })?
  }
}
