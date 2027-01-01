//! A command is admitted once. Its receipt is independent of publication,
//! refresh and whether the provider history remains readable.
use super::*;
use tokn_interaction_core::admission::{input_fingerprint, validate_request};
use tokn_session_source::identity::decode_session_key;

pub enum InputReply {
  Delivery,
  Reservation,
}

/// Preparing a dispatch may resolve resources and capture an exact binding.
/// Only the broker polls the future after it has reserved the request ID.
pub enum InputPlan {
  Send(Dispatch),
  NativeQueue(Dispatch),
  Rejected(String),
}

pub trait InputHost: SessionHost {
  fn input_capabilities(
    &self,
    target: VerifiedSession,
  ) -> impl Future<Output = Result<SessionInputStatus, String>> + Send;
  fn prepare_input(
    &self,
    target: VerifiedSession,
    request: &SubmitSessionInputRequest,
  ) -> impl Future<Output = Result<InputPlan, String>> + Send;
}

impl<H: SessionHost, P> SessionService<H, P> {
  pub async fn prepare_input_receipt(
    &self,
    mut request: SubmitSessionInputRequest,
  ) -> Result<SessionInputReceiptLookup, String> {
    validate_request(&mut request)?;
    self.control_target(request.session_key.clone()).await?;
    let fingerprint = input_fingerprint(&request);
    Ok(SessionInputReceiptLookup {
      session_key: request.session_key,
      request_id: request.request_id,
      fingerprint,
    })
  }

  pub async fn input_receipt(&self, request: SessionInputReceiptLookup) -> Result<SubmitSessionInputResponse, String> {
    self.authorize()?;
    if uuid::Uuid::parse_str(&request.request_id).is_ok()
      && let Ok(locator) = decode_session_key(&request.session_key)
      && let Some(receipt) = self
        .host
        .broker()
        .message_receipt_by_fingerprint(
          &InputTarget::from(locator).identity(),
          &request.request_id,
          &request.fingerprint,
        )
        .await?
    {
      return Ok(receipt);
    }
    Ok(SubmitSessionInputResponse {
      request_id: request.request_id,
      status: InputDeliveryStatus::Unknown,
      message: "The daemon has no retained receipt for this exact input".into(),
      model_result: None,
    })
  }
}

impl<H: InputHost, P> SessionService<H, P> {
  pub async fn input_status(&self, key: String) -> Result<SessionInputStatus, String> {
    match self.control_target(key).await {
      Ok(target) => self.host.input_capabilities(target).await,
      Err(message) => Ok(SessionInputStatus {
        message,
        max_length: tokn_interaction_core::admission::MAX_INPUT_LENGTH,
        ..Default::default()
      }),
    }
  }

  /// Submit the requested delivery mode, including queue or steering. A
  /// reservation lets callers handle callbacks while admission is in flight.
  pub async fn send(
    &self,
    mut request: SubmitSessionInputRequest,
    reply: InputReply,
  ) -> Result<SubmitSessionInputResponse, String> {
    if let Err(message) = validate_request(&mut request) {
      return Ok(not_sent(request.request_id, message));
    }
    self.authorize()?;
    let broker = self.host.broker();
    if let Ok(locator) = decode_session_key(&request.session_key)
      && let Some(receipt) = broker
        .message_receipt(&InputTarget::from(locator).identity(), &request)
        .await?
    {
      return Ok(receipt);
    }
    let target = match self.control_target(request.session_key.clone()).await {
      Ok(target) => target,
      Err(message) => return Ok(not_sent(request.request_id, message)),
    };
    // Verification can block on a catalog read while a concurrent request
    // settles. Recheck before resolving images or consulting a live route.
    let identity = target.input.identity();
    if let Some(receipt) = broker.message_receipt(&identity, &request).await? {
      return Ok(receipt);
    }
    let plan = self.host.prepare_input(target, &request).await?;
    Ok(match (reply, plan) {
      (_, InputPlan::Rejected(message)) => not_sent(request.request_id, message),
      (InputReply::Delivery, InputPlan::Send(delivery)) => broker.submit_custom(&identity, request, delivery).await,
      (InputReply::Reservation, InputPlan::Send(delivery)) => broker.begin_custom(&identity, request, delivery).await,
      (InputReply::Delivery, InputPlan::NativeQueue(delivery)) => {
        broker.submit_native_queue(&identity, request, delivery).await
      }
      (InputReply::Reservation, InputPlan::NativeQueue(delivery)) => {
        broker.begin_native_queue(&identity, request, delivery).await
      }
    })
  }
}
