use super::*;
use crate::input::{InputBroker, InputTarget};
use crate::model::{InputDeliveryStatus, SubmitSessionInputRequest, SubmitSessionInputResponse};
use crate::session_supervisor::{
  CancelSessionTurnRequest, SessionControlRequest, SessionControlStatus, SessionTransport, SetSessionControlRequest,
  VerifiedSession,
};
use tokn_interaction_core::admission::input_fingerprint;

impl ViewerService {
  /// Catalog/header verification is kept at the host boundary. No full history
  /// parse, runtime startup, or native resume occurs during inspection.
  pub(super) fn verified_control_target(&self, key: &str) -> Result<VerifiedSession, String> {
    self.check_managed_workspace()?;
    let locator = decode_session_key(key)?;
    let canonical = encode_session_key(&locator)?;
    // A just-created Pi history is already verified by its durable owner, but
    // may precede the provider-wide catalog sentinel's first commit.
    let input = if (locator.provider == ViewerProvider::Pi && self.sessions.managed.input_status(&canonical).is_some())
      || self
        .sessions
        .creations
        .get()
        .and_then(|manager| manager.as_ref().ok())
        .is_some_and(|manager| {
          manager
            .list()
            .iter()
            .any(|receipt| receipt.session_key.as_deref() == Some(&canonical))
        }) {
      if !locator.source_path.is_absolute() {
        return Err("Managed session history must have an absolute path".into());
      }
      InputTarget {
        provider: locator.provider,
        session_id: locator.session_id,
        session_file: locator.source_path,
      }
    } else {
      self.resolve_input_target(key)?
    };
    let header = self
      .repository
      .session_header_exact(input.provider, &input.session_file, &input.session_id)
      .map_err(|_| "Session history is unavailable")?;
    if header.id != input.session_id {
      return Err("Session identity changed; refresh the conversation".into());
    }
    if input.provider == ViewerProvider::OpenCode {
      self.verify_opencode_control(&decode_session_key(&canonical)?)?;
    }
    if input.provider == ViewerProvider::Dsh
      && (header.parent_session_id.is_some() || header.agent_role.as_deref() == Some("subagent"))
    {
      return Err("Control DSH subagents through their parent session".into());
    }
    if input.provider == ViewerProvider::ZCode && !input::zcode_is_directly_controllable(&header) {
      return Err("Control ZCode subagents through their parent session".into());
    }
    if input.provider == ViewerProvider::Grok && !tokn_session_grok::is_root_session(&header) {
      return Err("Grok Build only supports direct control of independent sessions".into());
    }
    if input.provider == ViewerProvider::Codex && !input::codex_is_directly_controllable(&header) {
      return Err("Control Codex subagents through their parent thread".into());
    }
    let cwd = header
      .cwd
      .map(PathBuf::from)
      .filter(|path| path.is_absolute())
      // Some older histories have no working directory. Existing Desktop/Pi
      // controls can still work; RPC activation requires its verified folder.
      .unwrap_or_default();
    Ok(VerifiedSession {
      session_key: canonical,
      input,
      cwd,
    })
  }

  pub(super) async fn control_target(&self, key: String) -> Result<VerifiedSession, String> {
    let service = self.clone();
    tokio::task::spawn_blocking(move || service.verified_control_target(&key))
      .await
      .map_err(|_| "Could not verify session control target".to_string())?
  }

  pub async fn get_session_control(&self, request: SessionControlRequest) -> Result<SessionControlStatus, String> {
    let target = self.control_target(request.session_key).await?;
    self.control_status(&target).await
  }

  async fn control_status(&self, target: &VerifiedSession) -> Result<SessionControlStatus, String> {
    let transport = self.sessions.transport(target).await?;
    let binding = (transport == SessionTransport::Rpc)
      .then(|| self.sessions.runtimes.binding(&target.session_key))
      .flatten();
    let snapshot = binding.as_ref().and_then(|binding| {
      self
        .sessions
        .runtimes
        .binding_snapshot(&target.session_key)
        .filter(|snapshot| {
          snapshot.descriptor.instance_id == binding.target.instance_id
            && snapshot.connected
            && !snapshot.recovery_required
            && !snapshot.reattach_required
        })
    });
    let connected = snapshot.is_some();
    let rpc_can_cancel = connected
      && binding.as_ref().is_some_and(|binding| {
        binding
          .capabilities
          .supports(tokn_interaction_core::Operation::CancelTurn)
      });
    let is_running = snapshot
      .as_ref()
      .and_then(|snapshot| {
        snapshot
          .states
          .iter()
          .find(|state| state.session_id.as_deref() == Some(target.input.session_id.as_str()))
      })
      .and_then(|state| match state.status {
        tokn_interaction_core::ExecutionState::Running | tokn_interaction_core::ExecutionState::Stopping => Some(true),
        tokn_interaction_core::ExecutionState::Idle | tokn_interaction_core::ExecutionState::Stopped => Some(false),
        tokn_interaction_core::ExecutionState::Unknown => None,
      });
    let readiness = self.sessions.control_readiness(target).await;
    let live_output = (matches!(target.input.provider, ViewerProvider::Qoder | ViewerProvider::Grok)
      && is_running == Some(true))
    .then(|| {
      binding
        .as_ref()
        .and_then(|binding| self.sessions.runtimes.live_output(binding))
    })
    .flatten();
    Ok(SessionControlStatus {
      session_key: target.session_key.clone(),
      provider: target.input.provider,
      transport,
      can_select: target.input.provider == ViewerProvider::Codex,
      can_cancel: transport == SessionTransport::Rpc
        && (rpc_can_cancel || self.sessions.managed.input_status(&target.session_key).is_some()),
      is_running,
      live_output,
      available: readiness.is_ok(),
      message: if let Err(error) = readiness {
        error.message
      } else {
        match transport {
          SessionTransport::Desktop => "Codex Desktop receives messages for this session.".into(),
          SessionTransport::Rpc if connected => "Connected through agent RPC.".into(),
          SessionTransport::Rpc => "Send will connect and resume through agent RPC.".into(),
        }
      },
      runtime_id: binding.as_ref().map(|binding| binding.target.runtime_id.clone()),
      instance_id: binding.map(|binding| binding.target.instance_id),
    })
  }

  pub async fn set_session_control(&self, request: SetSessionControlRequest) -> Result<SessionControlStatus, String> {
    self.check_managed_workspace()?;
    let service = self.clone();
    // Switching releases an idle binding and saves one host preference. A
    // disconnected client must not interrupt that ownership transition.
    tokio::spawn(async move {
      let target = service.control_target(request.session_key.clone()).await?;
      if service.input_broker.has_unresolved(&target.input) {
        return Err("A submission is pending or its delivery is uncertain; keep its transport until reconciled".into());
      }
      // Desktop has no native idle proof through follower IPC. Refuse takeover
      // while recorded activity is running or another submission is unresolved.
      if service.sessions.transport(&target).await? == SessionTransport::Desktop {
        if service
          .session_index
          .session(&index_session_key(&decode_session_key(&target.session_key)?)?)
          .map_err(|error| error.to_string())?
          .is_some_and(|row| {
            Activity::from_marker(row.attention_marker.as_deref()).is_some_and(|activity| activity.running)
          })
        {
          return Err("Wait for Codex Desktop to finish this session before switching transport".into());
        }
      }
      service
        .sessions
        .set_transport(&target, &request, &service.input_broker)
        .await?;
      service.control_status(&target).await
    })
    .await
    .map_err(|_| "Session transport change was interrupted; refresh its state".to_string())?
  }

  pub async fn cancel_session_turn(
    &self,
    request: CancelSessionTurnRequest,
  ) -> Result<SubmitSessionInputResponse, String> {
    uuid::Uuid::parse_str(&request.request_id).map_err(|_| "Invalid cancellation request ID")?;
    let target = self.control_target(request.session_key).await?;
    let broker_target = InputTarget {
      provider: target.input.provider,
      session_id: target.input.session_id.clone(),
      session_file: target.input.session_file.clone(),
    };
    let message = cancellation_control(&request.request_id, &target.session_key);
    let sessions = self.sessions.clone();
    let request_id = request.request_id;
    Ok(
      self
        .input_broker
        .submit_control(&broker_target, message, async move {
          sessions.cancel(&target, request_id).await
        })
        .await,
    )
  }

  /// For the authenticated native daemon route only. Recovery uses the exact
  /// broker receipt without opening the target session or issuing a control.
  pub fn lookup_session_cancel_receipt(
    &self,
    request: CancelSessionTurnRequest,
  ) -> Result<SubmitSessionInputResponse, String> {
    self.check_managed_workspace()?;
    let fingerprint = uuid::Uuid::parse_str(&request.request_id)
      .is_ok()
      .then(|| input_fingerprint(&cancellation_control(&request.request_id, &request.session_key)));
    let mut receipt = self.retained_input_receipt(
      &request.session_key,
      request.request_id,
      fingerprint,
      InputBroker::retained_control_receipt_by_fingerprint,
    );
    receipt.message = match receipt.status {
      InputDeliveryStatus::Accepted => "The original cancellation was acknowledged.",
      InputDeliveryStatus::NotSent => "The original cancellation was not sent.",
      InputDeliveryStatus::Pending => "The original cancellation is pending.",
      InputDeliveryStatus::Unknown => "The daemon cannot confirm the original cancellation.",
    }
    .into();
    receipt.model_result = None;
    Ok(receipt)
  }
}

fn cancellation_control(request_id: &str, session_key: &str) -> SubmitSessionInputRequest {
  SubmitSessionInputRequest {
    request_id: request_id.into(),
    session_key: session_key.into(),
    text: "session-control:cancel-turn".into(),
    image_ids: Vec::new(),
    model_selection: None,
    delivery: None,
    hidden_tools: Default::default(),
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::input::{Admission, DeliveryError};
  use crate::model::SessionLocator;

  #[tokio::test]
  async fn cancellation_lookup_reads_only_the_exact_retained_control_without_opening_history() {
    let root = tempfile::tempdir().unwrap();
    let service = ViewerService::native_daemon(&root.path().join("index.sqlite"), None).unwrap();
    let locator = SessionLocator {
      version: 1,
      provider: ViewerProvider::Grok,
      session_id: "worker".into(),
      source_path: root.path().join("missing-history.jsonl"),
    };
    let lookup = CancelSessionTurnRequest {
      request_id: uuid::Uuid::new_v4().to_string(),
      session_key: encode_session_key(&locator).unwrap(),
    };
    let status = |request| service.lookup_session_cancel_receipt(request).unwrap().status;
    assert_eq!(status(lookup.clone()), InputDeliveryStatus::Unknown);
    let wrong_history = encode_session_key(&SessionLocator {
      source_path: root.path().join("different-history.jsonl"),
      ..locator.clone()
    })
    .unwrap();
    let target = InputTarget {
      provider: locator.provider,
      session_id: locator.session_id,
      session_file: locator.source_path,
    };
    let control = cancellation_control(&lookup.request_id, &lookup.session_key);
    service
      .input_broker
      .submit_control(&target, control.clone(), async { Ok(Admission::Accepted) })
      .await;
    let found = service.lookup_session_cancel_receipt(lookup.clone()).unwrap();
    assert_eq!(found.request_id, lookup.request_id);
    assert_eq!(found.status, InputDeliveryStatus::Accepted);
    assert_eq!(found.message, "The original cancellation was acknowledged.");
    assert_eq!(
      status(CancelSessionTurnRequest {
        session_key: wrong_history,
        ..lookup.clone()
      }),
      InputDeliveryStatus::Unknown
    );
    assert_eq!(
      service.get_session_input_receipt(control).await.unwrap().status,
      InputDeliveryStatus::Unknown
    );

    let other_request = || CancelSessionTurnRequest {
      request_id: uuid::Uuid::new_v4().to_string(),
      session_key: lookup.session_key.clone(),
    };
    let message = other_request();
    service
      .input_broker
      .submit_custom(
        &target,
        cancellation_control(&message.request_id, &message.session_key),
        async { Ok(Admission::Accepted) },
      )
      .await;
    assert_eq!(status(message), InputDeliveryStatus::Unknown);
    let other_control = other_request();
    service
      .input_broker
      .submit_control(
        &target,
        SubmitSessionInputRequest {
          text: "different operator response".into(),
          ..cancellation_control(&other_control.request_id, &other_control.session_key)
        },
        async { Ok(Admission::Accepted) },
      )
      .await;
    assert_eq!(status(other_control), InputDeliveryStatus::Unknown);

    let rejected = other_request();
    service
      .input_broker
      .submit_control(
        &target,
        cancellation_control(&rejected.request_id, &rejected.session_key),
        async { Err(DeliveryError::not_sent("synthetic private runtime error")) },
      )
      .await;
    let found = service.lookup_session_cancel_receipt(rejected).unwrap();
    assert_eq!(found.status, InputDeliveryStatus::NotSent);
    assert_eq!(found.message, "The original cancellation was not sent.");
    assert!(found.model_result.is_none());
    assert!(service.list_rpc_runtimes().await.unwrap().runtimes.is_empty());
  }
}
