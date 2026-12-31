//! Native connections to the viewer command and event API.
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(not(unix))]
use tokio_util::sync::CancellationToken;

#[cfg(unix)]
mod askpass;
#[cfg(any(unix, windows))]
mod http;
#[cfg(any(windows, all(unix, test)))]
mod wsl;
#[cfg(windows)]
pub use wsl::{WslViewer, distributions};
#[cfg(unix)]
mod release;
#[cfg(unix)]
mod remote;
#[cfg(unix)]
mod ssh;

#[cfg(unix)]
pub use askpass::run_ssh_askpass_if_requested;
#[cfg(unix)]
pub use ssh::SshViewer;

#[cfg(not(unix))]
pub fn run_ssh_askpass_if_requested() {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SshPromptKind {
  Input,
  Confirm,
  Notice,
}

pub struct SshPrompt {
  pub kind: SshPromptKind,
  pub text: String,
}

// OpenSSH takes at most 1023 bytes from the askpass helper and treats CR,
// LF and NUL as terminators. Refuse answers it would silently truncate.
pub fn validate_ssh_prompt_answer(kind: SshPromptKind, answer: &str) -> Result<(), String> {
  match kind {
    SshPromptKind::Input if answer.len() <= 1023 && !answer.contains(['\r', '\n', '\0']) => Ok(()),
    SshPromptKind::Input => Err("Enter an SSH response of at most 1023 bytes on one line".into()),
    SshPromptKind::Confirm if matches!(answer, "yes" | "no") => Ok(()),
    SshPromptKind::Notice if answer.is_empty() => Ok(()),
    _ => Err("Invalid response to the SSH prompt".into()),
  }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct ViewerEvent {
  pub event: String,
  pub payload: Value,
}

/// Accept one displayable WSL distribution name. Connecting also requires
/// an exact match in the list returned by the system WSL executable.
pub fn validate_distribution(name: &str) -> Result<(), String> {
  if name.is_empty()
    || name.encode_utf16().count() > 255
    || name.trim() != name
    || name.starts_with('-')
    || name.contains(['/', '\\', '"', ':'])
    || name.chars().any(char::is_control)
  {
    return Err("Invalid WSL distribution name".into());
  }
  Ok(())
}

#[cfg(any(unix, windows))]
fn read_endpoint(bytes: &[u8]) -> Result<tokn_session_storage::viewer_host::ViewerHostEndpoint, String> {
  let endpoint: tokn_session_storage::viewer_host::ViewerHostEndpoint =
    serde_json::from_slice(bytes).map_err(|_| "The remote Tokn bootstrap returned an invalid endpoint")?;
  endpoint
    .validate()
    .map_err(|_| "The remote Tokn bootstrap returned an unsupported endpoint")?;
  Ok(endpoint)
}

/// Restrict a destination to one SSH alias or a user-qualified alias.
pub fn validate_alias(alias: &str) -> Result<(), String> {
  fn valid_part(part: &str) -> bool {
    let mut bytes = part.bytes();
    bytes
      .next()
      .is_some_and(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
      && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
  }

  if alias.len() <= 255 && alias.split('@').all(valid_part) && alias.matches('@').count() <= 1 {
    Ok(())
  } else {
    Err("Enter an SSH alias such as build-server or user@build-server".into())
  }
}

// A Unix-domain local forward depends on the client platform. Reject
// unsupported clients explicitly so a token is never sent through a public port.
#[cfg(not(unix))]
#[derive(Clone)]
pub struct SshViewer {
  uninhabited: std::convert::Infallible,
}

#[cfg(not(unix))]
impl SshViewer {
  pub async fn connect(alias: &str) -> Result<Self, String> {
    validate_alias(alias)?;
    Err("SSH connections require a native client with Unix socket forwarding".into())
  }

  pub async fn connect_terminal(alias: &str) -> Result<Self, String> {
    Self::connect(alias).await
  }

  pub async fn connect_with_prompt<F, R>(alias: &str, _prompt: F) -> Result<Self, String>
  where
    F: Fn(SshPrompt) -> R + Send + Sync,
    R: Future<Output = Result<String, String>> + Send,
  {
    Self::connect(alias).await
  }

  pub fn alias(&self) -> &str {
    match self.uninhabited {}
  }

  pub fn instance_id(&self) -> &str {
    match self.uninhabited {}
  }

  pub async fn request(&self, _command: &str, _payload: Value) -> Result<Value, String> {
    match self.uninhabited {}
  }

  pub async fn subscribe(
    &self,
    _subscription_prefix: &str,
    _handler: impl FnMut(ViewerEvent) -> Result<(), String> + Send,
    _cancel: CancellationToken,
  ) -> Result<(), String> {
    match self.uninhabited {}
  }

  pub fn close(&self) {
    match self.uninhabited {}
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn validates_ssh_aliases_without_accepting_arguments_or_shell_syntax() {
    for alias in ["build", "build.example.test", "_alias", "remote_user@build-server"] {
      assert!(validate_alias(alias).is_ok(), "{alias}");
    }
    for alias in [
      "",
      "-F",
      "user@-L",
      "user@@build",
      "ssh://build",
      "host raw",
      "x\ny",
      "x;y",
      "x/y",
      "host:123",
    ] {
      assert!(validate_alias(alias).is_err(), "{alias}");
    }
    assert!(validate_alias(&"a".repeat(256)).is_err());
  }
}
