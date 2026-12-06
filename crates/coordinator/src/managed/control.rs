use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokn_interaction_core::{
  DeliveryMode,
  admission::{
    SessionInputReceiptLookup, SubmitSessionInputRequest, input_fingerprint, legacy_input_fingerprint, validate_request,
  },
};
use tokn_session_sdk::{
  Error, InputReceipt, Message,
  viewer::{CancelSessionTurnRequest, ManagedSessionRequest},
};
use uuid::Uuid;

use super::{ActionStatus, Managed, Receipt, SessionStatus};

#[derive(Clone, Copy, clap::ValueEnum, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Delivery {
  Prompt,
  Steer,
  Queue,
}

impl From<Delivery> for DeliveryMode {
  fn from(delivery: Delivery) -> Self {
    match delivery {
      Delivery::Prompt => Self::Prompt,
      Delivery::Steer => Self::Steer,
      Delivery::Queue => Self::Queue,
    }
  }
}

pub(crate) struct FollowUpFingerprints {
  pub(crate) intent: [u8; 32],
  pub(crate) daemon: [u8; 32],
}

pub(crate) fn follow_up_fingerprints(
  request_id: Uuid,
  text: &str,
  delivery: Option<Delivery>,
) -> Result<FollowUpFingerprints> {
  let mut request = SubmitSessionInputRequest {
    request_id: request_id.to_string(),
    session_key: String::new(),
    text: text.into(),
    image_ids: Vec::new(),
    model_selection: None,
    delivery: delivery.map(Into::into),
    hidden_tools: Default::default(),
  };
  validate_request(&mut request).map_err(anyhow::Error::msg)?;
  Ok(FollowUpFingerprints {
    intent: legacy_input_fingerprint(&request),
    daemon: input_fingerprint(&request),
  })
}

#[derive(Deserialize, Serialize)]
pub(crate) struct ControlResult {
  pub(crate) request_id: Uuid,
  pub(crate) status: ActionStatus,
  pub(crate) message: String,
}

impl ControlResult {
  fn checked(request_id: Uuid, receipt: InputReceipt) -> Result<Self> {
    ensure!(
      Uuid::parse_str(&receipt.request_id).ok() == Some(request_id),
      "The daemon replied for a different human action"
    );
    Ok(Self {
      request_id,
      status: receipt.status,
      message: receipt.message,
    })
  }
}

impl Managed {
  pub(crate) async fn lookup_input_receipt(
    &self,
    receipt: &Receipt,
    request_id: Uuid,
    fingerprint: [u8; 32],
  ) -> Result<ControlResult> {
    let request = SessionInputReceiptLookup {
      session_key: receipt
        .session_key
        .clone()
        .context("the daemon has no verified native session yet")?,
      request_id: request_id.to_string(),
      fingerprint,
    };
    let result = self.0.viewer().lookup_session_input_receipt(request).await?;
    ControlResult::checked(request_id, result)
  }

  pub(crate) async fn send(
    &self,
    receipt: &Receipt,
    request_id: Uuid,
    text: &str,
    delivery: Option<Delivery>,
  ) -> Result<ControlResult> {
    let session_key = receipt
      .session_key
      .as_deref()
      .context("the daemon has no verified native session yet")?;
    let result = self
      .0
      .session_by_key(session_key)
      .send(&message(request_id, text, delivery))
      .await;
    confirmed_or_unknown(request_id, result)
  }

  pub(crate) async fn input_receipt(
    &self,
    receipt: &Receipt,
    request_id: Uuid,
    text: &str,
    delivery: Option<Delivery>,
  ) -> Result<ControlResult> {
    let session_key = receipt
      .session_key
      .as_deref()
      .context("the daemon has no verified native session yet")?;
    let result = self
      .0
      .session_by_key(session_key)
      .input_receipt(&message(request_id, text, delivery))
      .await?;
    ControlResult::checked(request_id, result)
  }

  pub(crate) async fn stop(&self, receipt: &Receipt, request_id: Uuid) -> Result<ControlResult> {
    self.validate_stop(receipt).await?;
    self.submit_stop(receipt, request_id).await
  }

  pub(crate) async fn validate_stop(&self, receipt: &Receipt) -> Result<()> {
    if receipt.session_key.is_some() {
      let live = self
        .live(receipt)
        .await?
        .context("the worker has no live control observation")?;
      ensure!(live.can_cancel, "the worker does not currently expose Stop");
    }
    Ok(())
  }

  pub(crate) async fn lookup_stop_receipt(&self, receipt: &Receipt, request_id: Uuid) -> Result<ControlResult> {
    let session_key = receipt
      .session_key
      .as_deref()
      .context("the daemon has no verified native session yet")?;
    let result = self
      .0
      .viewer()
      .lookup_session_cancel_receipt(CancelSessionTurnRequest {
        request_id: request_id.to_string(),
        session_key: session_key.into(),
      })
      .await?;
    ControlResult::checked(request_id, result)
  }

  pub(crate) async fn submit_stop(&self, receipt: &Receipt, request_id: Uuid) -> Result<ControlResult> {
    if let Some(session_key) = receipt.session_key.as_deref() {
      let result = self
        .0
        .viewer()
        .cancel_session_turn(CancelSessionTurnRequest {
          request_id: request_id.to_string(),
          session_key: session_key.into(),
        })
        .await;
      return confirmed_or_unknown(request_id, result);
    }

    let result = self
      .0
      .viewer()
      .stop_managed_session(ManagedSessionRequest {
        request_id: Some(receipt.request_id.to_string()),
        session_key: None,
      })
      .await;
    let Ok(stopped) = result else {
      return Ok(unconfirmed(request_id));
    };
    let stopped = Receipt::try_from(stopped)?;
    ensure!(
      stopped.request_id == receipt.request_id
        && stopped.provider == receipt.provider
        && stopped.project_id == receipt.project_id,
      "daemon replied for a different creation request"
    );
    let status = match stopped.status {
      SessionStatus::Stopped => ActionStatus::Accepted,
      SessionStatus::Starting | SessionStatus::Running | SessionStatus::Stopping => ActionStatus::Pending,
      SessionStatus::Idle | SessionStatus::Failed => ActionStatus::Unknown,
    };
    Ok(ControlResult {
      request_id,
      status,
      message: stopped
        .message
        .unwrap_or_else(|| format!("Managed creation is {:?}", stopped.status)),
    })
  }
}

fn message(request_id: Uuid, text: &str, delivery: Option<Delivery>) -> Message {
  let message = Message::new(request_id, text);
  match delivery {
    Some(delivery) => message.with_delivery(delivery.into()),
    None => message,
  }
}

fn confirmed_or_unknown(request_id: Uuid, result: Result<InputReceipt, Error>) -> Result<ControlResult> {
  match result {
    Ok(receipt) => ControlResult::checked(request_id, receipt),
    Err(error @ Error::InvalidResponse(_)) => Err(error.into()),
    Err(_) => Ok(unconfirmed(request_id)),
  }
}

fn unconfirmed(request_id: Uuid) -> ControlResult {
  ControlResult {
    request_id,
    status: ActionStatus::Unknown,
    message: "The daemon did not confirm this action. Inspect the job before sending another action.".into(),
  }
}
