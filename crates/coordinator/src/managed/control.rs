use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokn_interaction_core::{
  DeliveryMode,
  admission::{SessionInputReceiptLookup, SubmitSessionInputRequest, input_fingerprint, validate_request},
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

pub(crate) fn follow_up_fingerprint(request_id: Uuid, text: &str, delivery: Option<Delivery>) -> Result<[u8; 32]> {
  let mut request = SubmitSessionInputRequest {
    request_id: request_id.to_string(),
    session_key: String::new(),
    text: text.into(),
    image_ids: Vec::new(),
    model_selection: None,
    delivery: delivery.map(|delivery| match delivery {
      Delivery::Prompt => DeliveryMode::Prompt,
      Delivery::Steer => DeliveryMode::Steer,
      Delivery::Queue => DeliveryMode::Queue,
    }),
  };
  validate_request(&mut request).map_err(anyhow::Error::msg)?;
  Ok(input_fingerprint(&request))
}

#[derive(Deserialize, Serialize)]
pub(crate) struct ControlResult {
  pub(crate) request_id: Uuid,
  pub(crate) status: ActionStatus,
  pub(crate) message: String,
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
    let result: ControlResult = self
      .request("lookup_session_input_receipt", serde_json::to_value(request)?)
      .await?;
    ensure!(
      result.request_id == request_id,
      "daemon replied for a different input receipt"
    );
    Ok(result)
  }

  pub(crate) async fn send(
    &self,
    receipt: &Receipt,
    request_id: Uuid,
    text: &str,
    delivery: Option<Delivery>,
  ) -> Result<ControlResult> {
    self
      .control(
        "submit_session_input",
        request_id,
        input_request(receipt, request_id, text, delivery)?,
      )
      .await
  }

  pub(crate) async fn input_receipt(
    &self,
    receipt: &Receipt,
    request_id: Uuid,
    text: &str,
    delivery: Option<Delivery>,
  ) -> Result<ControlResult> {
    let result: ControlResult = self
      .request(
        "get_session_input_receipt",
        input_request(receipt, request_id, text, delivery)?,
      )
      .await?;
    ensure!(
      result.request_id == request_id,
      "daemon replied for a different input receipt"
    );
    Ok(result)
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
    let result: ControlResult = self
      .request(
        "lookup_session_cancel_receipt",
        json!({"request_id": request_id, "session_key": session_key}),
      )
      .await?;
    ensure!(
      result.request_id == request_id,
      "daemon replied for a different Stop receipt"
    );
    Ok(result)
  }

  pub(crate) async fn submit_stop(&self, receipt: &Receipt, request_id: Uuid) -> Result<ControlResult> {
    if let Some(session_key) = receipt.session_key.as_deref() {
      return self
        .control(
          "cancel_session_turn",
          request_id,
          json!({"request_id": request_id, "session_key": session_key}),
        )
        .await;
    }

    let result = self
      .request::<Receipt>("stop_managed_session", json!({"request_id": receipt.request_id}))
      .await;
    let Ok(stopped) = result else {
      return Ok(unconfirmed(request_id));
    };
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

  async fn control(&self, command: &str, request_id: Uuid, payload: Value) -> Result<ControlResult> {
    let result = self
      .request::<ControlResult>(command, payload)
      .await
      .unwrap_or_else(|_| unconfirmed(request_id));
    ensure!(
      result.request_id == request_id,
      "daemon replied for a different human action"
    );
    Ok(result)
  }
}

fn input_request(receipt: &Receipt, request_id: Uuid, text: &str, delivery: Option<Delivery>) -> Result<Value> {
  let session_key = receipt
    .session_key
    .as_deref()
    .context("the daemon has no verified native session yet")?;
  Ok(json!({"request_id": request_id, "session_key": session_key, "text": text, "delivery": delivery}))
}

fn unconfirmed(request_id: Uuid) -> ControlResult {
  ControlResult {
    request_id,
    status: ActionStatus::Unknown,
    message: "The daemon did not confirm this action. Inspect the job before sending another action.".into(),
  }
}
