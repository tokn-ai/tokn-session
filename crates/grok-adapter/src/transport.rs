//! Provider launcher and error policy around the shared ACP transport.
use super::{Inner, InteractionError, LaunchOptions};
use serde_json::Value;
use std::path::Path;
use tokio::process::{ChildStdout, Command};
use tokn_grok_protocol::GrokWebPolicy;
use tokn_interaction_core::{
  AdapterFuture,
  acp_stdio::{AcpStdio, FrameHandler},
};

pub(super) struct Transport(AcpStdio);
impl std::ops::Deref for Transport {
  type Target = AcpStdio;
  fn deref(&self) -> &Self::Target {
    &self.0
  }
}
impl Transport {
  pub fn launch(
    options: &LaunchOptions,
    web_policy: GrokWebPolicy,
    plugin_directory: Option<&Path>,
    coordinator: bool,
  ) -> Result<(Self, ChildStdout), InteractionError> {
    let policy_args: &[&str] = match web_policy {
      GrokWebPolicy::Inherit => &[],
      GrokWebPolicy::DisableSearchAndFetch => &["--disable-web-search"],
    };
    let mut command = Command::new(&options.executable);
    command.args(&options.arguments);
    if coordinator {
      // Grok subagents can inherit their parent's MCP server identity. The SDK
      // reverse wire has no session ID to distinguish an inherited request.
      command.arg("--no-subagents");
    }
    command
      .arg("--no-auto-update")
      .args(policy_args)
      .args(["agent", "--no-leader"]);
    if let Some(directory) = plugin_directory {
      command.arg("--plugin-dir").arg(directory);
    }
    command
      .arg("stdio")
      .envs(&options.environment)
      .current_dir(&options.directory);
    if coordinator {
      command.env("GROK_SUBAGENTS", "0");
    }
    let (transport, stdout) = AcpStdio::launch(command, native_error)?;
    Ok((Self(transport), stdout))
  }
}
impl FrameHandler for Inner {
  fn handle_frame(&self, frame: Value) -> AdapterFuture<'_, Result<(), InteractionError>> {
    Box::pin(self.receive(frame))
  }
  fn disconnected(&self, reason: &str) {
    self.disconnect(reason);
  }
}

fn native_error(error: &Value, mutation: bool) -> InteractionError {
  use tokn_interaction_core::ErrorKind;
  match error["code"].as_i64() {
    Some(-32601) => InteractionError::unsupported("Grok ACP does not support this operation"),
    Some(-32602) => InteractionError::invalid("Grok rejected the request parameters or identity"),
    Some(-32000)
      if error["message"]
        .as_str()
        .is_some_and(|message| message.to_ascii_lowercase().contains("authentication required")) =>
    {
      InteractionError::new(
        ErrorKind::Rejected,
        "Grok requires authentication; sign in using Grok CLI first",
      )
    }
    _ if mutation => {
      InteractionError::uncertain("Grok returned an error without confirming whether the request took effect")
    }
    _ => InteractionError::unavailable("Grok ACP could not complete the request"),
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;
  #[test]
  fn native_error_mapping_only_treats_verified_auth_errors_as_definite_rejection() {
    use tokn_interaction_core::ErrorKind;
    assert_eq!(
      native_error(&json!({"code":-32000,"message":"Authentication required"}), true).kind,
      ErrorKind::Rejected
    );
    assert_eq!(
      native_error(&json!({"code":-32000,"message":"Unknown native failure"}), true).kind,
      ErrorKind::Uncertain
    );
  }
}
