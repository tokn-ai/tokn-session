//! Policy for binding Grok sessions and interpreting their permission choices.
use super::*;

pub(super) fn per_use_option(option: &acp::PermissionOption) -> bool {
  // Grok prepends this AllowOnce-kind option for its own UIs. Never present its
  // broader wording as a per-use choice, even though plain ACP clients grant once.
  option.kind == "allow_once" && option.option_id != grok_acp::ENABLE_ALWAYS_APPROVE_OPTION
}

pub(super) fn verify_directory(
  metadata: grok_acp::ResponseMetadata<'_>,
  expected: &std::path::Path,
) -> Result<(), InteractionError> {
  if let Some(directory) = metadata.current_working_directory {
    let actual = directory.as_str().and_then(|path| std::fs::canonicalize(path).ok());
    if actual.as_deref() != Some(expected) {
      return Err(InteractionError::unavailable(
        "Grok reported a different managed project directory",
      ));
    }
  }
  Ok(())
}

pub(super) fn agent_info(metadata: grok_acp::ResponseMetadata<'_>) -> Option<acp::AgentInfo> {
  let version = metadata.agent_version?;
  if version.is_empty() || version.len() > 256 {
    return None;
  }
  Some(acp::AgentInfo {
    name: "grok".into(),
    title: Some("Grok Build".into()),
    version: version.into(),
  })
}

pub(super) fn verify_session(
  metadata: grok_acp::ResponseMetadata<'_>,
  id: &str,
  directory: &std::path::Path,
) -> Result<(), InteractionError> {
  verify_directory(metadata, directory)
    .map_err(|_| InteractionError::uncertain("Grok bound a different project directory"))?;
  if metadata.session_id.is_some_and(|actual| actual.as_str() != Some(id)) {
    return Err(InteractionError::uncertain("Grok bound a different session identity"));
  }
  if let Some(detail) = metadata.session_detail {
    let cwd = detail.cwd.and_then(|path| std::fs::canonicalize(path).ok());
    if detail.session_id != Some(id) || detail.kind != Some("build") || cwd.as_deref() != Some(directory) {
      return Err(InteractionError::uncertain(
        "Grok did not confirm the requested build session and project",
      ));
    }
  }
  Ok(())
}
