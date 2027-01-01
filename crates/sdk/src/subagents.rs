use crate::{Error, InteractionError, Session, Uuid};
use serde::{Deserialize, Serialize};
use tokn_session_service::interaction::SessionControlRequest;
use tokn_viewer_core::service::{CancelSessionSubagentRequest, SessionSubagents};

pub use tokn_interaction_core::{CodexChildStatus, MutationReceiptStatus, Subagent};
pub use tokn_viewer_core::service::{SessionControlAvailability, SessionControlRuntime, SessionSubagentCapabilities};

/// The active children observed for one native parent on one runtime instance.
#[derive(Clone, Debug)]
pub struct Subagents {
  children: Vec<Subagent>,
  session_key: String,
  runtime_id: String,
  instance_id: String,
  can_cancel: bool,
  requires_execution_id: bool,
}

impl Subagents {
  pub fn active(&self) -> &[Subagent] {
    &self.children
  }

  /// Whether the observed runtime offers subagent cancellation.
  /// Preparing a cancellation still checks the selected child's observation.
  pub fn can_cancel(&self) -> bool {
    self.can_cancel
  }

  /// Prepare a cancellation and its receipt identity from this observation.
  /// On ZCode the handle retains the exact observed child execution.
  pub fn cancellation(&self, subagent_id: &str, request_id: Uuid) -> Result<SubagentCancellation, Error> {
    if !self.can_cancel {
      return Err(InteractionError::unsupported("This runtime does not support cancelling a child session").into());
    }
    if request_id.is_nil() {
      return Err(Error::InvalidRequest("Use a nonzero request ID".into()));
    }
    let child = self
      .children
      .iter()
      .find(|child| child.id == subagent_id)
      .ok_or_else(|| Error::InvalidRequest("The requested subagent is absent from the observed list".into()))?;
    if self.requires_execution_id && child.execution_id.is_none() {
      return Err(
        InteractionError::unavailable("Refresh the roster to observe this child's execution before cancelling").into(),
      );
    }
    Ok(SubagentCancellation {
      request: CancelSessionSubagentRequest {
        session_key: self.session_key.clone(),
        runtime_id: self.runtime_id.clone(),
        instance_id: self.instance_id.clone(),
        request_id,
        subagent_id: child.id.clone(),
        child_session_id: child.session_id.clone(),
        execution_id: child.execution_id.clone(),
      },
    })
  }
}

/// An exact observed cancellation. Persist it privately to recover the receipt.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(transparent)]
pub struct SubagentCancellation {
  request: CancelSessionSubagentRequest,
}

impl SubagentCancellation {
  pub fn parent_session_key(&self) -> &str {
    &self.request.session_key
  }

  pub fn request_id(&self) -> Uuid {
    self.request.request_id
  }
}

impl Session {
  /// Discover subagent controls for the published session without contacting
  /// its provider or attaching to a runtime.
  pub async fn subagent_capabilities(&self) -> Result<SessionSubagentCapabilities, Error> {
    let session_key = self.published_session_key().await?;
    let result: Result<SessionSubagentCapabilities, InteractionError> = self
      .client
      .request(
        "session_subagent_capabilities",
        SessionControlRequest {
          session_key: session_key.clone(),
        },
      )
      .await?;
    check_capabilities(&session_key, result?)
  }

  /// List active native children using the session's current live binding.
  pub async fn subagents(&self) -> Result<Subagents, Error> {
    let session_key = self.published_session_key().await?;
    let result: Result<SessionSubagents, InteractionError> = self
      .client
      .request(
        "list_session_subagents",
        SessionControlRequest {
          session_key: session_key.clone(),
        },
      )
      .await?;
    let observed = result?;
    if observed.session_key != session_key || observed.runtime_id.is_empty() || observed.instance_id.is_empty() {
      return Err(Error::InvalidResponse(
        "The daemon returned a child roster for a different or unverified parent session".into(),
      ));
    }
    Ok(Subagents {
      children: observed.subagents,
      session_key,
      runtime_id: observed.runtime_id,
      instance_id: observed.instance_id,
      can_cancel: observed.can_cancel,
      requires_execution_id: observed.requires_execution_id,
    })
  }

  /// Request cancellation of one child on this exact parent and runtime.
  /// ZCode requires the execution observed in this roster.
  /// OpenCode acknowledges dispatch to the child's current execution.
  pub async fn cancel_subagent(&self, observed: &Subagents, subagent_id: &str, request_id: Uuid) -> Result<(), Error> {
    self
      .submit_subagent_cancellation(&observed.cancellation(subagent_id, request_id)?)
      .await
  }

  /// Submit the prepared cancellation. Reusing the same handle targets the
  /// same daemon admission while the original runtime binding is available.
  pub async fn submit_subagent_cancellation(&self, cancellation: &SubagentCancellation) -> Result<(), Error> {
    self.check_cancellation_parent(cancellation).await?;
    let result: Result<(), InteractionError> = self
      .client
      .request("cancel_session_subagent", &cancellation.request)
      .await?;
    Ok(result?)
  }

  /// Read this daemon's exact receipt, including after the runtime retires.
  /// Acknowledgment describes the native reply; inspect the roster for activity.
  pub async fn subagent_cancellation_receipt(
    &self,
    cancellation: &SubagentCancellation,
  ) -> Result<MutationReceiptStatus, Error> {
    self.check_cancellation_parent(cancellation).await?;
    let result: Result<MutationReceiptStatus, InteractionError> = self
      .client
      .request("get_subagent_cancellation_receipt", &cancellation.request)
      .await?;
    Ok(result?)
  }

  async fn check_cancellation_parent(&self, cancellation: &SubagentCancellation) -> Result<(), Error> {
    if self.published_session_key().await? != cancellation.request.session_key {
      return Err(Error::InvalidRequest(
        "The subagent cancellation belongs to another session".into(),
      ));
    }
    Ok(())
  }
}

fn check_capabilities(
  session_key: &str,
  capabilities: SessionSubagentCapabilities,
) -> Result<SessionSubagentCapabilities, Error> {
  let live_available = [
    capabilities.list_children,
    capabilities.cancel_child,
    capabilities.child_interactions,
  ]
  .contains(&SessionControlAvailability::Available);
  if capabilities.session_key != session_key
    || capabilities
      .runtime
      .as_ref()
      .is_some_and(|runtime| runtime.runtime_id.is_empty() || runtime.instance_id.is_empty())
    || (live_available && capabilities.runtime.is_none())
  {
    return Err(Error::InvalidResponse(
      "The daemon returned subagent capabilities for a different session or without a verified binding.".into(),
    ));
  }
  Ok(capabilities)
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  #[test]
  fn capabilities_require_the_exact_session_and_a_live_runtime_pair() {
    let detached = || SessionSubagentCapabilities {
      session_key: "parent-key".into(),
      runtime: None,
      saved_configuration: SessionControlAvailability::Available,
      list_children: SessionControlAvailability::NeedsAttachment,
      cancel_child: SessionControlAvailability::NeedsAttachment,
      child_interactions: SessionControlAvailability::Unsupported,
    };
    assert!(check_capabilities("parent-key", detached()).is_ok());
    assert!(matches!(
      check_capabilities("other-parent", detached()),
      Err(Error::InvalidResponse(_))
    ));
    let live = |runtime| SessionSubagentCapabilities {
      runtime,
      list_children: SessionControlAvailability::Available,
      ..detached()
    };
    assert!(matches!(
      check_capabilities("parent-key", live(None)),
      Err(Error::InvalidResponse(_))
    ));
    let missing_instance = SessionControlRuntime {
      runtime_id: "native-runtime".into(),
      instance_id: String::new(),
    };
    assert!(matches!(
      check_capabilities("parent-key", live(Some(missing_instance))),
      Err(Error::InvalidResponse(_))
    ));
    let bound = SessionControlRuntime {
      runtime_id: "native-runtime".into(),
      instance_id: "runtime-instance".into(),
    };
    assert!(check_capabilities("parent-key", live(Some(bound))).is_ok());
  }

  fn roster(requires_execution_id: bool, execution_id: Option<&str>) -> Subagents {
    Subagents {
      children: vec![Subagent {
        id: "native-task".into(),
        session_id: "native-child".into(),
        kind: "worker".into(),
        description: "A child".into(),
        codex: None,
        execution_id: execution_id.map(str::to_owned),
      }],
      session_key: "parent-key".into(),
      runtime_id: "native-runtime".into(),
      instance_id: "runtime-instance".into(),
      can_cancel: true,
      requires_execution_id,
    }
  }

  fn legacy_request(request_id: Uuid) -> serde_json::Value {
    json!({
      "session_key": "parent-key",
      "runtime_id": "native-runtime",
      "instance_id": "runtime-instance",
      "request_id": request_id,
      "subagent_id": "native-task",
      "child_session_id": "native-child",
    })
  }

  #[test]
  fn cancellation_handle_keeps_the_observed_execution_after_child_resumes() {
    let request_id = Uuid::from_u128(1);
    let original = roster(true, Some("first-execution"))
      .cancellation("native-task", request_id)
      .unwrap();
    let saved = serde_json::to_value(original).unwrap();
    let resumed = roster(true, Some("resumed-execution"))
      .cancellation("native-task", request_id)
      .unwrap();
    let restored: SubagentCancellation = serde_json::from_value(saved.clone()).unwrap();

    let mut expected = legacy_request(request_id);
    expected["execution_id"] = json!("first-execution");
    assert_eq!(saved, expected);
    assert_eq!(serde_json::to_value(restored).unwrap(), expected);
    expected["execution_id"] = json!("resumed-execution");
    assert_eq!(serde_json::to_value(resumed).unwrap(), expected);
  }

  #[test]
  fn legacy_cancellations_keep_the_original_wire_shape() {
    let request_id = Uuid::from_u128(1);
    let legacy = legacy_request(request_id);
    let restored: SubagentCancellation = serde_json::from_value(legacy.clone()).unwrap();
    let fresh = roster(false, None).cancellation("native-task", request_id).unwrap();

    assert_eq!(serde_json::to_value(restored).unwrap(), legacy);
    assert_eq!(serde_json::to_value(fresh).unwrap(), legacy);
  }

  #[test]
  fn child_is_visible_when_the_required_execution_has_not_been_observed() {
    let observed = roster(true, None);
    assert!(observed.can_cancel());
    assert_eq!(observed.active()[0].id, "native-task");
    let error = observed.cancellation("native-task", Uuid::from_u128(1)).unwrap_err();
    assert!(matches!(error, Error::Interaction(error) if error.kind == crate::ErrorKind::Unavailable));
  }
}
