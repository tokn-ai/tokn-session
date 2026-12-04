use crate::{Error, InteractionError, Session, Uuid};
use serde::{Deserialize, Serialize};
use tokn_viewer_core::{
  service::{CancelSessionSubagentRequest, SessionSubagents},
  session_supervisor::SessionControlRequest,
};

pub use tokn_interaction_core::{CodexChildStatus, MutationReceiptStatus, Subagent};

/// The active children observed for one native parent on one runtime instance.
#[derive(Clone, Debug)]
pub struct Subagents {
  children: Vec<Subagent>,
  session_key: String,
  runtime_id: String,
  instance_id: String,
  can_cancel: bool,
}

impl Subagents {
  pub fn active(&self) -> &[Subagent] {
    &self.children
  }

  /// Whether the observed runtime supports cancelling the selected child session.
  pub fn can_cancel(&self) -> bool {
    self.can_cancel
  }

  /// Prepare a cancellation and its receipt identity from this observation.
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
    Ok(SubagentCancellation {
      request: CancelSessionSubagentRequest {
        session_key: self.session_key.clone(),
        runtime_id: self.runtime_id.clone(),
        instance_id: self.instance_id.clone(),
        request_id,
        subagent_id: child.id.clone(),
        child_session_id: child.session_id.clone(),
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
    })
  }

  /// Request cancellation of one child on this exact parent and runtime.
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
