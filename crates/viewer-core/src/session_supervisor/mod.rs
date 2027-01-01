//! Host-owned session coordination. Provider drivers retain native semantics;
//! runtime processes and connections remain owned by the runtime manager.
mod resolution;
mod rpc;

#[cfg(test)]
use crate::input::InputTarget;
use crate::{
  images::ResolvedImage,
  input::{self, Admission, DeliveryError},
  managed_sessions::ManagedSessions,
  model::{SubmitSessionInputRequest, ViewerProvider},
  rpc_runtime::RpcRuntimeManager,
  session_ownership::SessionOwnership,
};
use std::sync::OnceLock;
use std::{path::PathBuf, sync::Arc};
use tokio::sync::OwnedMutexGuard;
use tokn_interaction_core::session_supervisor::SessionCoordinator;
use tokn_interaction_core::{DeliveryMode, InteractionService, Provider};

pub(crate) type CreationManagerSlot = OnceLock<Result<tokn_interaction_core::creation::CreationManager, String>>;

pub(crate) fn rpc_message_delivery(provider: Provider) -> DeliveryMode {
  match provider {
    Provider::ZCode => DeliveryMode::Guide,
    Provider::Qoder | Provider::Grok => DeliveryMode::Prompt,
    _ => DeliveryMode::StartOrSteer,
  }
}

pub(crate) use tokn_session_service::interaction::{
  CancelSessionTurnRequest, SessionControlRequest, SessionControlStatus, VerifiedSession,
};

/// One session entry point for all frontends. Pi's workflow driver is exclusive;
/// its private actor is not exposed alongside a competing generic adapter.
#[derive(Clone)]
pub(crate) struct SessionSupervisor {
  pub(crate) managed: ManagedSessions,
  pub(crate) runtimes: RpcRuntimeManager,
  pub(crate) creations: Arc<CreationManagerSlot>,
  pub(crate) creation_path: Option<PathBuf>,
  pub(crate) creation_routes: Result<tokn_interaction_core::creation::CreationRouteLedger, String>,
  coordinator: SessionCoordinator,
}

impl SessionSupervisor {
  #[cfg(test)]
  pub(crate) fn new(directory: Option<PathBuf>, interactions: InteractionService) -> Result<Self, String> {
    Self::new_with_codex_human_command_reviewer(directory, interactions, None)
  }

  pub(crate) fn new_with_codex_human_command_reviewer(
    directory: Option<PathBuf>,
    interactions: InteractionService,
    reviewer: Option<crate::CodexHumanCommandReviewer>,
  ) -> Result<Self, String> {
    let ownership = SessionOwnership::new(directory.as_ref().map(|path| path.join("session-leases")))?;
    let managed = ManagedSessions::new_with_session_ownership(
      directory.as_ref().map(|path| path.join("managed-sessions.json")),
      ownership.clone(),
    )
    .unwrap_or_else(ManagedSessions::disabled);
    let creations = Arc::new(OnceLock::new());
    let runtimes = RpcRuntimeManager::new_with_codex_human_command_reviewer(
      directory
        .as_ref()
        .map(|path| path.join(crate::rpc_profiles::PROFILE_FILE)),
      interactions,
      reviewer,
      Arc::downgrade(&creations),
    )
    .with_session_ownership(ownership)?;
    Ok(Self {
      managed,
      runtimes,
      creations,
      creation_path: directory.as_ref().map(|path| path.join("session-creations.json")),
      creation_routes: tokn_interaction_core::creation::CreationRouteLedger::new(
        directory.as_ref().map(|path| path.join("session-creation-routes.json")),
      ),
      coordinator: SessionCoordinator::default(),
    })
  }

  pub(crate) async fn creation_gate(&self, request_id: &str) -> OwnedMutexGuard<()> {
    self.coordinator.gate(&format!("creation:{request_id}")).await
  }

  pub(crate) async fn gate(&self, target: &VerifiedSession) -> OwnedMutexGuard<()> {
    self.coordinator.gate(&target.identity()).await
  }

  pub(crate) async fn input_status(&self, target: &VerifiedSession) -> Result<input::InputCapability, DeliveryError> {
    self.input_capability(target, true).await
  }

  pub(crate) async fn control_readiness(&self, target: &VerifiedSession) -> Result<(), DeliveryError> {
    // Background refreshes only need message readiness. Reading native model
    // settings here can itself emit state and trigger another refresh.
    self.input_capability(target, false).await.map(drop)
  }

  async fn input_capability(
    &self,
    target: &VerifiedSession,
    inspect_images: bool,
  ) -> Result<input::InputCapability, DeliveryError> {
    if let Some(status) = self.managed.checked_input_status(&target.session_key).await {
      return status.map(|status| input::InputCapability {
        message: status.message,
        images_available: status.images_available,
      });
    }
    match target.input.provider {
      ViewerProvider::Pi => input::pi::status(&target.input).await,
      _ => self.rpc_input_status(target, inspect_images).await,
    }
  }

  pub(crate) async fn submit(
    &self,
    target: VerifiedSession,
    request: SubmitSessionInputRequest,
    images: Vec<ResolvedImage>,
  ) -> Result<Admission, DeliveryError> {
    if target.input.provider != ViewerProvider::ZCode
      && request
        .model_selection
        .as_ref()
        .is_some_and(|selection| selection.model_input_mode.is_some())
    {
      return Err(DeliveryError::not_sent(
        "This session does not support per-input model selection",
      ));
    }
    if let Some(delivery) = request.delivery {
      let supported = match target.input.provider {
        ViewerProvider::ZCode => matches!(delivery, DeliveryMode::Guide | DeliveryMode::Queue),
        ViewerProvider::Qoder | ViewerProvider::Grok => delivery == DeliveryMode::Prompt,
        _ => false,
      };
      if !supported {
        return Err(DeliveryError::not_sent(
          "This session does not support the requested delivery mode",
        ));
      }
    }
    if self.managed.input_status(&target.session_key).is_some() {
      return self
        .managed
        .submit_owned_input_with_model(
          &target.session_key,
          &request.request_id,
          &request.text,
          images,
          request.model_selection,
        )
        .await;
    }
    if target.input.provider == ViewerProvider::Pi {
      // Independently running Pi bridges remain controlled by their native
      // owner; saved history alone never gives access to another process's IO.
      return input::deliver_pi(target.input, request, images).await;
    }
    self.submit_rpc(&target, request, images).await
  }

  pub(crate) async fn shutdown(&self) {
    if let Some(Ok(creations)) = self.creations.get() {
      creations.shutdown().await;
    }
    self.runtimes.shutdown().await;
    self.managed.shutdown().await;
  }
}

#[cfg(test)]
mod rpc_tests;
#[cfg(test)]
mod tests;
