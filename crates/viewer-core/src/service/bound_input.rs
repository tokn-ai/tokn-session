//! Execute only on the exact running host connection selected by session-service.
use super::*;
use crate::rpc_runtime::RpcSessionBinding;
use crate::session_supervisor::SessionTransport;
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
      manager.execute_binding(&binding, request_id, command).await
    })
    .await
    .map_err(|_| "Native control was interrupted. Inspect the session before retrying.")?
    .map_err(|error| error.message)?;
    Ok(reply)
  }
}
