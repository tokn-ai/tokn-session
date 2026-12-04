use crate::{Error, InteractionError, Session, Uuid};
use tokn_viewer_core::{
  service::{CancelSessionSubagentRequest, SessionSubagents},
  session_supervisor::SessionControlRequest,
};

pub use tokn_interaction_core::Subagent;

/// The active children observed for one native parent on one runtime instance.
#[derive(Clone, Debug)]
pub struct Subagents {
  children: Vec<Subagent>,
  session_key: String,
  instance_id: String,
}

impl Subagents {
  pub fn active(&self) -> &[Subagent] {
    &self.children
  }
}

impl Session {
  /// List active native children of this session. This does not resume a stopped runtime.
  pub async fn subagents(&self) -> Result<Subagents, Error> {
    let session_key = self.session_key().await?;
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
    Ok(Subagents {
      children: observed.subagents,
      session_key,
      instance_id: observed.instance_id,
    })
  }

  /// Cancel one child observed on this exact parent and runtime instance.
  pub async fn cancel_subagent(&self, observed: &Subagents, subagent_id: &str, request_id: Uuid) -> Result<(), Error> {
    let session_key = self.session_key().await?;
    if session_key != observed.session_key {
      return Err(Error::InvalidRequest(
        "The subagent list belongs to another session".into(),
      ));
    }
    let child = observed
      .children
      .iter()
      .find(|child| child.id == subagent_id)
      .ok_or_else(|| Error::InvalidRequest("The requested subagent is absent from the observed list".into()))?;
    let result: Result<(), InteractionError> = self
      .client
      .request(
        "cancel_session_subagent",
        CancelSessionSubagentRequest {
          session_key,
          instance_id: observed.instance_id.clone(),
          request_id,
          subagent_id: child.id.clone(),
          child_session_id: child.session_id.clone(),
        },
      )
      .await?;
    Ok(result?)
  }
}
