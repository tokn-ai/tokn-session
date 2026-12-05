//! Provider-neutral message/control admission, receipts, and transition fencing.
use crate::managed_sessions::{Admission, DeliveryError, ModelInputDisposition};
pub use crate::managed_sessions::{MAX_INPUT_LENGTH, validate_image_ids};
use crate::{InteractionResponse, ReceiptAdmission, ReceiptError, ReceiptLedger};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
  collections::HashSet,
  future::Future,
  sync::{Arc, Mutex},
};

pub fn validate_request(request: &mut SubmitSessionInputRequest) -> Result<(), String> {
  uuid::Uuid::parse_str(&request.request_id).map_err(|_| "Invalid message request ID")?;
  crate::managed_sessions::validate_message(&request.text, !request.image_ids.is_empty())?;
  validate_image_ids(&request.image_ids)
}

#[derive(Clone, Debug, Deserialize)]
pub struct SubmitSessionInputRequest {
  pub session_key: String,
  pub request_id: String,
  pub text: String,
  #[serde(default)]
  pub image_ids: Vec<String>,
  #[serde(default)]
  pub model_selection: Option<crate::managed_sessions::MessageModelSelection>,
  #[serde(default)]
  pub delivery: Option<crate::DeliveryMode>,
}

/// A read-only lookup by the exact identity and fingerprint of a message.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionInputReceiptLookup {
  pub session_key: String,
  pub request_id: String,
  pub fingerprint: [u8; 32],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InputDeliveryStatus {
  Accepted,
  NotSent,
  Unknown,
  Pending,
}

#[derive(Clone, Debug, Serialize)]
pub struct SubmitSessionInputResponse {
  pub request_id: String,
  pub status: InputDeliveryStatus,
  pub message: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub model_result: Option<crate::managed_sessions::MessageModelResult>,
}

/// Preserve text-only fingerprints while binding image messages to their ordered
/// immutable upload identities. Clients can never substitute host paths.
pub fn message_fingerprint(text: &str, image_ids: &[String]) -> [u8; 32] {
  if image_ids.is_empty() {
    return Sha256::digest(text.as_bytes()).into();
  }
  Sha256::digest(serde_json::to_vec(&(text, image_ids)).expect("string message fingerprint")).into()
}

/// Compute the canonical input fingerprint used by message receipts.
pub fn input_fingerprint(request: &SubmitSessionInputRequest) -> [u8; 32] {
  let legacy: [u8; 32] = match &request.model_selection {
    None => message_fingerprint(&request.text, &request.image_ids),
    Some(selection) => {
      Sha256::digest(serde_json::to_vec(&(&request.text, &request.image_ids, selection)).expect("message fingerprint"))
        .into()
    }
  };
  match request.delivery {
    None => legacy,
    Some(delivery) => {
      Sha256::digest(serde_json::to_vec(&("input-delivery-v1", legacy, delivery)).expect("delivery fingerprint")).into()
    }
  }
}

fn control_fingerprint(message: [u8; 32]) -> [u8; 32] {
  Sha256::digest([b"session-control:".as_slice(), message.as_slice()].concat()).into()
}

/// Compute the retained receipt fingerprint of an exact typed interaction answer.
pub fn interaction_answer_fingerprint(
  runtime_id: &str,
  instance_id: &str,
  interaction_id: &str,
  response: &InteractionResponse,
) -> [u8; 32] {
  let payload =
    serde_json::to_vec(&(runtime_id, instance_id, interaction_id, response)).expect("serializable interaction answer");
  let text = format!("session-control:interaction:{:x}", Sha256::digest(payload));
  control_fingerprint(message_fingerprint(&text, &[]))
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ReceiptKind {
  Message,
  Control,
  Interaction,
}

impl ReceiptKind {
  fn scope(self, target: &str) -> String {
    let kind = match self {
      Self::Message => "message",
      Self::Control => "control",
      Self::Interaction => "interaction",
    };
    // Fingerprints are supplied by native lookup callers. Keep receipt kinds
    // separate even when a caller supplies a digest from another operation.
    format!("{kind}:{target}")
  }
}

const MAX_RECENT_REQUESTS: usize = 1024;

struct RequestState {
  receipts: ReceiptLedger<SubmitSessionInputResponse>,
  in_flight: HashSet<String>,
  pending_controls: std::collections::HashMap<String, usize>,
  uncertain_sessions: HashSet<String>,
  transitions: HashSet<String>,
}

impl Default for RequestState {
  fn default() -> Self {
    Self {
      receipts: ReceiptLedger::new(MAX_RECENT_REQUESTS),
      in_flight: HashSet::new(),
      pending_controls: std::collections::HashMap::new(),
      uncertain_sessions: HashSet::new(),
      transitions: HashSet::new(),
    }
  }
}

#[derive(Clone, Default)]
pub struct InputBroker(Arc<Mutex<RequestState>>);

/// Reserves the broker while a transport releases ownership and saves its new
/// route. Controls cannot enter after the switch has passed its idle check.
pub struct TransportTransition {
  broker: InputBroker,
  identity: String,
}

impl Drop for TransportTransition {
  fn drop(&mut self) {
    self
      .broker
      .0
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .transitions
      .remove(&self.identity);
  }
}

impl InputBroker {
  pub fn begin_transition(&self, target: &str) -> Result<TransportTransition, String> {
    let identity = target.to_owned();
    let mut state = self.0.lock().unwrap_or_else(|error| error.into_inner());
    if state.in_flight.contains(&identity)
      || state.pending_controls.contains_key(&identity)
      || state.uncertain_sessions.contains(&identity)
      || state.transitions.contains(&identity)
    {
      return Err(
        "A submission is pending or uncertain, or its transport is changing; reconcile it before switching".into(),
      );
    }
    state.transitions.insert(identity.clone());
    Ok(TransportTransition {
      broker: self.clone(),
      identity,
    })
  }

  pub fn has_unresolved(&self, target: &str) -> bool {
    let state = self.0.lock().unwrap_or_else(|error| error.into_inner());
    state.in_flight.contains(&target.to_owned())
      || state.pending_controls.contains_key(&target.to_owned())
      || state.uncertain_sessions.contains(&target.to_owned())
  }

  pub fn receipt(&self, target: &str, request: &SubmitSessionInputRequest) -> Option<SubmitSessionInputResponse> {
    self.lookup_receipt(
      target,
      &request.request_id,
      &input_fingerprint(request),
      ReceiptKind::Message,
    )
  }

  /// Read an exact retained message receipt without admitting a request or
  /// treating an ID/fingerprint conflict as a delivery result.
  pub fn retained_message_receipt(
    &self,
    target: &str,
    request: &SubmitSessionInputRequest,
  ) -> Option<SubmitSessionInputResponse> {
    self.retained_message_receipt_by_fingerprint(target, &request.request_id, &input_fingerprint(request))
  }

  /// Inspect an exact message receipt when the original input is unavailable.
  pub fn retained_message_receipt_by_fingerprint(
    &self,
    target: &str,
    request_id: &str,
    fingerprint: &[u8; 32],
  ) -> Option<SubmitSessionInputResponse> {
    self.retained_receipt(target, request_id, fingerprint, ReceiptKind::Message)
  }

  /// Inspect an exact interaction answer without submitting or validating a live response.
  pub fn retained_interaction_receipt_by_fingerprint(
    &self,
    target: &str,
    request_id: &str,
    fingerprint: &[u8; 32],
  ) -> Option<SubmitSessionInputResponse> {
    self.retained_receipt(target, request_id, fingerprint, ReceiptKind::Interaction)
  }

  /// Read an exact control receipt without admitting a request or reporting a conflict as an outcome.
  pub fn retained_control_receipt_by_fingerprint(
    &self,
    target: &str,
    request_id: &str,
    fingerprint: &[u8; 32],
  ) -> Option<SubmitSessionInputResponse> {
    self.retained_receipt(
      target,
      request_id,
      &control_fingerprint(*fingerprint),
      ReceiptKind::Control,
    )
  }

  pub fn control_receipt(
    &self,
    target: &str,
    request: &SubmitSessionInputRequest,
  ) -> Option<SubmitSessionInputResponse> {
    self.lookup_receipt(
      target,
      &request.request_id,
      &control_fingerprint(input_fingerprint(request)),
      ReceiptKind::Control,
    )
  }

  pub fn interaction_receipt(
    &self,
    target: &str,
    request_id: &str,
    fingerprint: &[u8; 32],
  ) -> Option<SubmitSessionInputResponse> {
    self.lookup_receipt(target, request_id, fingerprint, ReceiptKind::Interaction)
  }

  fn retained_receipt(
    &self,
    target: &str,
    request_id: &str,
    fingerprint: &[u8; 32],
    kind: ReceiptKind,
  ) -> Option<SubmitSessionInputResponse> {
    self
      .0
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .receipts
      .lookup(request_id, &kind.scope(target), fingerprint)
      .ok()
      .flatten()
  }

  fn lookup_receipt(
    &self,
    target: &str,
    request_id: &str,
    fingerprint: &[u8; 32],
    kind: ReceiptKind,
  ) -> Option<SubmitSessionInputResponse> {
    let state = self.0.lock().unwrap_or_else(|error| error.into_inner());
    match state.receipts.lookup(request_id, &kind.scope(target), fingerprint) {
      Ok(receipt) => receipt,
      Err(_) => Some(SubmitSessionInputResponse {
        model_result: None,
        request_id: request_id.to_owned(),
        status: InputDeliveryStatus::NotSent,
        message: "This request ID was already used for a different message.".into(),
      }),
    }
  }

  pub async fn submit_custom<F>(
    &self,
    target: &str,
    request: SubmitSessionInputRequest,
    delivery: F,
  ) -> SubmitSessionInputResponse
  where
    F: Future<Output = Result<Admission, DeliveryError>> + Send + 'static,
  {
    let fingerprint = input_fingerprint(&request);
    self
      .submit_with_kind(
        target.to_owned(),
        request.request_id,
        fingerprint,
        ReceiptKind::Message,
        delivery,
      )
      .await
  }

  /// Answers and cancellation can unblock a message whose native admission is
  /// pending. They share receipts/uncertainty, but never wait on message admission.
  pub async fn submit_control<F>(
    &self,
    target: &str,
    request: SubmitSessionInputRequest,
    delivery: F,
  ) -> SubmitSessionInputResponse
  where
    F: Future<Output = Result<Admission, DeliveryError>> + Send + 'static,
  {
    let fingerprint = control_fingerprint(input_fingerprint(&request));
    self
      .submit_with_kind(
        target.to_owned(),
        request.request_id,
        fingerprint,
        ReceiptKind::Control,
        delivery,
      )
      .await
  }

  pub async fn submit_interaction<F>(
    &self,
    target: &str,
    request_id: String,
    fingerprint: [u8; 32],
    delivery: F,
  ) -> SubmitSessionInputResponse
  where
    F: Future<Output = Result<Admission, DeliveryError>> + Send + 'static,
  {
    self
      .submit_with_kind(
        target.to_owned(),
        request_id,
        fingerprint,
        ReceiptKind::Interaction,
        delivery,
      )
      .await
  }

  pub async fn submit_with<F>(&self, request: SubmitSessionInputRequest, delivery: F) -> SubmitSessionInputResponse
  where
    F: Future<Output = Result<Admission, DeliveryError>> + Send + 'static,
  {
    let fingerprint = input_fingerprint(&request);
    self
      .submit_with_kind(
        request.session_key,
        request.request_id,
        fingerprint,
        ReceiptKind::Message,
        delivery,
      )
      .await
  }

  async fn submit_with_kind<F>(
    &self,
    target: String,
    request_id: String,
    fingerprint: [u8; 32],
    kind: ReceiptKind,
    delivery: F,
  ) -> SubmitSessionInputResponse
  where
    F: Future<Output = Result<Admission, DeliveryError>> + Send + 'static,
  {
    let control = kind != ReceiptKind::Message;
    let scope = kind.scope(&target);
    let response = |status, message: &str| SubmitSessionInputResponse {
      model_result: None,
      request_id: request_id.clone(),
      status,
      message: message.into(),
    };
    {
      let mut state = self.0.lock().unwrap_or_else(|error| error.into_inner());
      match state.receipts.lookup(&request_id, &scope, &fingerprint) {
        Ok(Some(previous)) => return previous,
        Err(_) => {
          return response(
            InputDeliveryStatus::NotSent,
            "This request ID was already used for a different message.",
          );
        }
        Ok(None) => {}
      }
      if state.transitions.contains(&target) {
        return response(
          InputDeliveryStatus::NotSent,
          "Session transport is changing; review its control route before sending",
        );
      }
      if !control && (state.in_flight.contains(&target) || state.pending_controls.contains_key(&target)) {
        return response(
          InputDeliveryStatus::NotSent,
          "A message is already pending for this session.",
        );
      }
      let pending = response(
        InputDeliveryStatus::Pending,
        "This message is still being sent. Check the conversation before sending again.",
      );
      match state.receipts.admit(request_id.clone(), scope, fingerprint, pending) {
        Ok(ReceiptAdmission::Replay(previous)) => return previous,
        Ok(ReceiptAdmission::New) => {
          if control {
            *state.pending_controls.entry(target.clone()).or_default() += 1;
          } else {
            state.in_flight.insert(target.clone());
          }
        }
        Err(error) => {
          return response(
            InputDeliveryStatus::NotSent,
            match error {
              ReceiptError::Conflict => "This request ID was already used for a different message.",
              ReceiptError::Full => "Too many messages are being sent. Try again shortly.",
            },
          );
        }
      }
    }

    let broker = self.clone();
    let outcome_request_id = request_id.clone();
    // Once delivery starts it must settle and record its result even if an
    // HTTP client disconnects or the selected conversation changes.
    let pending = tokio::spawn(async move {
      let outcome = tokio::spawn(delivery).await.unwrap_or_else(|_| {
        Err(DeliveryError::uncertain(
          "Delivery was interrupted. The message may have been sent.",
        ))
      });
      let (outcome, model_result) = match outcome {
        Ok(Admission::WithModel { disposition, result }) => (
          Ok(match disposition {
            ModelInputDisposition::Accepted => Admission::Accepted,
            ModelInputDisposition::Started => Admission::Started,
            ModelInputDisposition::Queued => Admission::Queued,
            ModelInputDisposition::Steered => Admission::Steered,
          }),
          Some(result),
        ),
        Err(mut error) => {
          let result = error.model_result.take();
          (Err(error), result)
        }
        other => (other, None),
      };
      let (status, message) = match outcome {
        Ok(Admission::Accepted) => (InputDeliveryStatus::Accepted, "Agent accepted the input.".into()),
        Ok(Admission::Started) => (
          InputDeliveryStatus::Accepted,
          "Message accepted. Started a turn.".into(),
        ),
        Ok(Admission::QueuedFollowUp) => (
          InputDeliveryStatus::Accepted,
          "Message queued after the current turn.".into(),
        ),
        Ok(Admission::Queued) => (InputDeliveryStatus::Accepted, "Message queued by the agent.".into()),
        Ok(Admission::Steered) => (
          InputDeliveryStatus::Accepted,
          "Message accepted as steering for the active turn.".into(),
        ),
        Ok(Admission::WithModel { .. }) => unreachable!("model admission was unwrapped"),
        Err(error) => (
          if error.may_have_been_sent {
            InputDeliveryStatus::Unknown
          } else {
            InputDeliveryStatus::NotSent
          },
          error.message,
        ),
      };
      let result = SubmitSessionInputResponse {
        model_result,
        request_id: outcome_request_id,
        status,
        message,
      };
      let mut state = broker.0.lock().unwrap_or_else(|error| error.into_inner());
      if control {
        if let Some(count) = state.pending_controls.get_mut(&target) {
          *count = count.saturating_sub(1);
          if *count == 0 {
            state.pending_controls.remove(&target);
          }
        }
      } else {
        state.in_flight.remove(&target);
      }
      if result.status == InputDeliveryStatus::Unknown {
        state.uncertain_sessions.insert(target);
        state.receipts.retain_outcome(&result.request_id, result.clone());
      } else {
        state.receipts.complete(&result.request_id, result.clone());
      }
      result
    });
    pending.await.unwrap_or_else(|_| {
      response(
        InputDeliveryStatus::Unknown,
        "Delivery was interrupted. Check the conversation before sending again.",
      )
    })
  }
}

#[cfg(test)]
mod tests;
