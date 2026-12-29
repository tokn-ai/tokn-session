//! Wire host policy and runtime drivers into the session service. This type
//! is private so an untrusted caller cannot manufacture a verified target.
use super::ViewerService;
use tokn_interaction_core::{
  Command, InteractionError, PendingInteraction, Provider, Reply, RuntimeSnapshot, admission::InputBroker,
  managed_sessions::DeliveryError, runtime::SessionBinding,
};
use tokn_session_service::interaction::{
  self, CallbackHost, ControlHost, ControlInspection, Dispatch, InputHost, InputPlan, LiveHost, SessionInputStatus,
  SessionTransport, SubmitSessionInputRequest, VerifiedSession,
};

pub(crate) struct SessionHost<'a>(pub(crate) &'a ViewerService);

impl interaction::SessionHost for SessionHost<'_> {
  fn authorize(&self) -> Result<(), String> {
    self.0.check_managed_workspace()
  }
  fn broker(&self) -> &InputBroker {
    &self.0.input_broker
  }
  async fn inspect(&self, key: String) -> Result<ControlInspection, String> {
    self.0.inspect_control(key).await
  }
}

impl InputHost for SessionHost<'_> {
  async fn input_capabilities(&self, target: VerifiedSession) -> Result<SessionInputStatus, String> {
    self.0.input_capabilities(target).await
  }
  async fn prepare_input(
    &self,
    target: VerifiedSession,
    request: &SubmitSessionInputRequest,
  ) -> Result<InputPlan, String> {
    self.0.prepare_input(target, request).await
  }
}

impl LiveHost for SessionHost<'_> {
  fn binding(&self, key: &str) -> Option<SessionBinding> {
    self.0.sessions.runtimes.binding(key)
  }
  async fn transport(&self, target: &VerifiedSession) -> Result<SessionTransport, String> {
    self.0.sessions.transport(target).await
  }
}

impl ControlHost for SessionHost<'_> {
  fn binding_snapshot(&self, key: &str) -> Option<RuntimeSnapshot> {
    self.0.sessions.runtimes.binding_snapshot(key)
  }
  fn managed_instance(&self, key: &str) -> Option<String> {
    self.0.sessions.managed.active_instance(key)
  }
  async fn select_transport(
    &self,
    target: &VerifiedSession,
    request: &interaction::SetSessionControlRequest,
  ) -> Result<(), String> {
    self.0.select_transport(target, request).await
  }
  async fn control_readiness(&self, target: &VerifiedSession) -> Result<(), DeliveryError> {
    self.0.sessions.control_readiness(target).await
  }
  fn live_output(&self, binding: &SessionBinding) -> Option<tokn_session_service::live_output::SessionLiveOutput> {
    self.0.sessions.runtimes.live_output(binding)
  }
  fn cancel(&self, target: VerifiedSession, route: interaction::CancelRoute, request_id: String) -> Dispatch {
    let sessions = self.0.sessions.clone();
    Box::pin(async move { sessions.cancel(&target, route, request_id).await })
  }
  fn native_bindings(&self, provider: Provider, id: &str) -> Result<Vec<SessionBinding>, String> {
    self.0.sessions.runtimes.native_bindings(provider, id)
  }
  async fn execute_bound(
    &self,
    target: VerifiedSession,
    binding: SessionBinding,
    request_id: String,
    command: Command,
  ) -> Result<Reply, String> {
    self.0.execute_bound(target, binding, request_id, command).await
  }
}

impl CallbackHost for SessionHost<'_> {
  async fn pending(
    &self,
    target: &VerifiedSession,
    binding: &SessionBinding,
  ) -> Result<Vec<PendingInteraction>, String> {
    self.0.sessions.pending_rpc(target, binding).await
  }
  async fn pending_children(&self, binding: &SessionBinding) -> Result<Reply, InteractionError> {
    self
      .0
      .sessions
      .runtimes
      .execute_binding(
        binding,
        uuid::Uuid::new_v4().to_string(),
        Command::PendingChildInteractions,
      )
      .await
  }
  fn answer(&self, target: VerifiedSession, binding: SessionBinding, request_id: String, command: Command) -> Dispatch {
    let sessions = self.0.sessions.clone();
    Box::pin(async move {
      sessions
        .respond_rpc_binding(&target, &binding, request_id, command)
        .await
    })
  }
}
