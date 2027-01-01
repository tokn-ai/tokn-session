//! Execute only on the exact running host connection selected by session-service.
use super::*;
use crate::rpc_runtime::RpcSessionBinding;
use tokn_interaction_core::{Command, Reply};
use tokn_session_service::interaction::{BoundInputRequest, VerifiedSession};

impl ViewerService {
  pub async fn submit_bound_input(&self, request: BoundInputRequest) -> Result<Option<String>, String> {
    self.session_service().submit_bound_input(request).await
  }

  pub(super) async fn execute_bound(
    &self,
    target: VerifiedSession,
    binding: RpcSessionBinding,
    request_id: String,
    command: Command,
  ) -> Result<Reply, String> {
    let manager = &self.sessions.runtimes;
    let guard = self.sessions.gate(&target).await;
    if !manager.binding_snapshot(&binding.session_key).is_some_and(|snapshot| {
      snapshot.descriptor.instance_id == binding.target.instance_id
        && snapshot.connected
        && !snapshot.recovery_required
        && !snapshot.reattach_required
    }) {
      return Err("The runtime needs recovery before it can accept input".into());
    }
    let manager = manager.clone();
    // Keep admission serialized until the native response, even if the CLI exits.
    let reply = tokio::spawn(async move {
      let _guard = guard;
      manager.execute_binding(&binding, request_id, command).await
    })
    .await
    .map_err(|_| "Native control was interrupted. Inspect the session before retrying.")?
    .map_err(|error| error.message)?;
    Ok(reply)
  }
}
