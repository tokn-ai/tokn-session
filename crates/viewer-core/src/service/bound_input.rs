//! Terminal control of an existing daemon binding. Only an unowned native
//! session can fall back to a command-scoped provider connection.
use super::*;
use crate::rpc_runtime::RpcSessionBinding;
use crate::session_supervisor::SessionTransport;
use serde::Deserialize;
use tokn_interaction_core::{
  Command, DeliveryMode, InputDisposition, MessageInput, Provider as RuntimeProvider, Reply,
  admission::MAX_INPUT_LENGTH,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoundInputRequest {
  provider: ViewerProvider,
  session_id: String,
  source_path: PathBuf,
  request_id: String,
  text: String,
  action: BoundAction,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum BoundAction {
  Steer,
  Edit { expected_message_id: String },
}

impl ViewerService {
  pub async fn submit_bound_input(&self, request: BoundInputRequest) -> Result<Option<String>, String> {
    if self.session_scope.is_some() {
      return Err("Runtime control is unavailable in a session share".into());
    }
    let (provider, command) = match (request.provider, request.action) {
      (ViewerProvider::Codex, BoundAction::Steer) => (
        RuntimeProvider::Codex,
        Command::Message {
          input: MessageInput {
            text: request.text,
            ..Default::default()
          },
          delivery: DeliveryMode::Steer,
        },
      ),
      (ViewerProvider::ZCode, BoundAction::Edit { expected_message_id }) => (
        RuntimeProvider::ZCode,
        Command::EditLastMessage {
          text: request.text,
          expected_message_id,
        },
      ),
      _ => return Err("This provider does not support the requested native control".into()),
    };
    if let Command::Message { input, .. } = &command
      && (input.text.trim().is_empty() || input.text.chars().count() > MAX_INPUT_LENGTH)
    {
      return Err(format!("Enter between 1 and {MAX_INPUT_LENGTH} characters"));
    }
    uuid::Uuid::parse_str(&request.request_id).map_err(|_| "Invalid native control request ID")?;
    let manager = &self.sessions.runtimes;
    let bindings = manager.native_bindings(provider, &request.session_id)?;
    if bindings.is_empty() {
      return Ok(None);
    }

    let locator = SessionLocator {
      version: 1,
      provider: request.provider,
      session_id: request.session_id,
      source_path: request.source_path,
    };
    let binding = tokio::task::spawn_blocking(move || match_history(bindings, &locator))
      .await
      .map_err(|_| "Could not verify the bound history")??;
    let target = self.control_target(binding.session_key.clone()).await?;
    let route = self.sessions.gate(&target).await;
    if self.sessions.transport(&target).await? != SessionTransport::Rpc {
      return Err("The session control route changed".into());
    }
    if !manager.binding_snapshot(&binding.session_key).is_some_and(|snapshot| {
      snapshot.descriptor.instance_id == binding.target.instance_id
        && snapshot.connected
        && !snapshot.recovery_required
        && !snapshot.reattach_required
    }) {
      return Err("The runtime needs recovery before it can accept input".into());
    }
    let manager = manager.clone();
    // Retain the route until native admission settles even if the CLI exits
    // while waiting. A second frontend can then switch or release it safely.
    let reply = tokio::spawn(async move {
      let _route = route;
      manager.execute_binding(&binding, request.request_id, command).await
    })
    .await
    .map_err(|_| "Native control was interrupted. Inspect the session before retrying.")?
    .map_err(|error| error.message)?;
    let message = match (provider, reply) {
      (RuntimeProvider::Codex, Reply::Admission(receipt)) if receipt.disposition == InputDisposition::Steered => {
        "Message accepted as steering for the active turn."
      }
      (RuntimeProvider::ZCode, Reply::Acknowledged) => {
        "ZCode accepted the edit. The daemon is supervising the replacement turn."
      }
      _ => return Err("Admission was not confirmed. Inspect the session before retrying.".into()),
    };
    Ok(Some(message.into()))
  }
}

/// Session keys carry the historical file path. A terminal can open that same
/// file through a symlink, but a copied history with the same ID is a different target.
fn match_history(bindings: Vec<RpcSessionBinding>, locator: &SessionLocator) -> Result<RpcSessionBinding, String> {
  let key = encode_session_key(locator)?;
  if let Some(binding) = bindings.iter().find(|binding| binding.session_key == key) {
    return Ok(binding.clone());
  }
  let path = locator
    .source_path
    .canonicalize()
    .map_err(|_| "Could not resolve the selected history file")?;
  bindings
    .into_iter()
    .find(|binding| {
      decode_session_key(&binding.session_key).is_ok_and(|saved| {
        saved.provider == locator.provider
          && saved.session_id == locator.session_id
          && saved
            .source_path
            .canonicalize()
            .is_ok_and(|candidate| candidate == path)
      })
    })
    .ok_or_else(|| "The daemon owns this session ID using a different history file".to_string())
}
