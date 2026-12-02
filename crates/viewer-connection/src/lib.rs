//! Native connections to the viewer command and event API.
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(not(unix))]
use tokio_util::sync::CancellationToken;

#[cfg(unix)]
mod http;
#[cfg(unix)]
mod ssh;

#[cfg(unix)]
pub use ssh::SshViewer;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct ViewerEvent {
  pub event: String,
  pub payload: Value,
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
