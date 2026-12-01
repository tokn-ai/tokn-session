//! Verified Grok metadata and policy extensions. Shared ACP types stay standard.
use super::*;

pub(super) fn session_params(directory: &std::path::Path) -> Value {
  // Grok's new/resume setup otherwise inherits configured always-approve/auto modes.
  json!({"cwd":directory,"mcpServers":[],"_meta":{"yoloMode":false,"autoMode":false}})
}

pub(super) fn per_use_option(option: &acp::PermissionOption) -> bool {
  // Grok prepends this AllowOnce-kind option for its own UIs. Never present its
  // broader wording as a per-use choice, even though plain ACP clients grant once.
  option.kind == "allow_once" && option.option_id != "enable-always-approve"
}

pub(super) fn verify_directory(value: &Value, expected: &std::path::Path) -> Result<(), InteractionError> {
  if let Some(directory) = value.pointer("/_meta/currentWorkingDirectory") {
    let actual = directory.as_str().and_then(|path| std::fs::canonicalize(path).ok());
    if actual.as_deref() != Some(expected) {
      return Err(InteractionError::unavailable(
        "Grok reported a different managed project directory",
      ));
    }
  }
  Ok(())
}

pub(super) fn agent_info(value: &Value) -> Option<acp::AgentInfo> {
  let version = value.pointer("/_meta/agentVersion")?.as_str()?;
  if version.is_empty() || version.len() > 256 {
    return None;
  }
  Some(acp::AgentInfo {
    name: "grok".into(),
    title: Some("Grok Build".into()),
    version: version.into(),
  })
}

pub(super) fn verify_session(value: &Value, id: &str, directory: &std::path::Path) -> Result<(), InteractionError> {
  verify_directory(value, directory)
    .map_err(|_| InteractionError::uncertain("Grok bound a different project directory"))?;
  if value
    .pointer("/_meta/sessionId")
    .is_some_and(|actual| actual.as_str() != Some(id))
  {
    return Err(InteractionError::uncertain("Grok bound a different session identity"));
  }
  if let Some(detail) = value.pointer("/_meta/x.ai~1sessionDetail") {
    let cwd = detail["cwd"].as_str().and_then(|path| std::fs::canonicalize(path).ok());
    if detail["sessionId"].as_str() != Some(id) || detail["kind"] != "build" || cwd.as_deref() != Some(directory) {
      return Err(InteractionError::uncertain(
        "Grok did not confirm the requested build session and project",
      ));
    }
  }
  Ok(())
}
