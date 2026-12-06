use serde::{Deserialize, Serialize};
use tokn_interaction_core::admission::{SessionInputReceiptLookup, input_fingerprint, validate_request};

use crate::{Error, InputReceipt, Message, Session, Uuid, session::checked_input};

/// Identity of one prepared input, containing only its session key, request
/// ID, and payload fingerprint. Retain it in private application state. The
/// fingerprint can confirm a guessed input and does not provide confidentiality.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InputReceiptLookup {
  session_key: String,
  request_id: Uuid,
  fingerprint: [u8; 32],
}

impl InputReceiptLookup {
  pub fn session_key(&self) -> &str {
    &self.session_key
  }

  pub fn request_id(&self) -> Uuid {
    self.request_id
  }

  fn prepare(session_key: String, message: &Message) -> Result<Self, Error> {
    let mut request = message.wire_request(session_key);
    validate_request(&mut request).map_err(Error::InvalidRequest)?;
    let fingerprint = input_fingerprint(&request);
    Ok(Self {
      session_key: request.session_key,
      request_id: message.request_id,
      fingerprint,
    })
  }

  fn request_for(&self, session_key: &str) -> Result<SessionInputReceiptLookup, Error> {
    if self.session_key != session_key {
      return Err(Error::InvalidRequest(
        "This input receipt belongs to a different session.".into(),
      ));
    }
    Ok(SessionInputReceiptLookup {
      session_key: self.session_key.clone(),
      request_id: self.request_id.to_string(),
      fingerprint: self.fingerprint,
    })
  }
}

impl Session {
  /// Prepare a receipt lookup for this exact message before sending it. Call
  /// this again if the text, model, delivery, hidden tools, or attachments change.
  pub async fn prepare_input_receipt(&self, message: &Message) -> Result<InputReceiptLookup, Error> {
    let session_key = self.session_key().await?;
    let lookup: InputReceiptLookup = self
      .client
      .request(
        "prepare_session_input_receipt",
        message.wire_request(session_key.clone()),
      )
      .await?;
    if lookup.session_key != session_key || lookup.request_id != message.request_id {
      return Err(Error::InvalidResponse(
        "The Viewer API prepared a receipt for different input.".into(),
      ));
    }
    Ok(lookup)
  }

  /// Inspect the receipt for this exact message without submitting anything.
  /// An unknown receipt indicates the daemon cannot settle its delivery.
  pub async fn input_receipt(&self, message: &Message) -> Result<InputReceipt, Error> {
    let session_key = self.published_session_key().await?;
    let lookup = InputReceiptLookup::prepare(session_key.clone(), message)?;
    self.lookup_prepared_receipt(&session_key, &lookup).await
  }

  /// Read the receipt without providing the original message or resending it.
  /// Missing or conflicting receipt evidence is returned as an unknown status.
  pub async fn lookup_input_receipt(&self, lookup: &InputReceiptLookup) -> Result<InputReceipt, Error> {
    self
      .lookup_prepared_receipt(&self.published_session_key().await?, lookup)
      .await
  }

  async fn lookup_prepared_receipt(
    &self,
    session_key: &str,
    lookup: &InputReceiptLookup,
  ) -> Result<InputReceipt, Error> {
    let request = lookup.request_for(session_key)?;
    let receipt = self.client.request("lookup_session_input_receipt", request).await?;
    checked_input(lookup.request_id, receipt)
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::DeliveryMode;

  #[test]
  fn persisted_lookup_excludes_message_content_and_is_bound_to_its_session() {
    let request_id = Uuid::new_v4();
    let mut message = Message::new(request_id, "private prompt").with_delivery(DeliveryMode::Queue);
    message.image_ids = vec![Uuid::new_v4().to_string()];
    let lookup = InputReceiptLookup::prepare("session-a".into(), &message).unwrap();
    let encoded = serde_json::to_string(&lookup).unwrap();
    assert!(!encoded.contains(&message.text));
    assert!(!encoded.contains(message.image_ids[0].as_str()));
    let restored: InputReceiptLookup = serde_json::from_str(&encoded).unwrap();
    assert_eq!(restored.request_id(), request_id);
    assert_eq!(restored.session_key(), "session-a");
    assert_eq!(
      restored.request_for("session-a").unwrap().fingerprint,
      input_fingerprint(&message.wire_request("session-a".into())),
    );
    assert!(matches!(
      restored.request_for("session-b"),
      Err(Error::InvalidRequest(_))
    ));
  }

  #[test]
  fn malformed_inputs_cannot_produce_lookup_handles() {
    let mut message = Message::new(Uuid::new_v4(), " ");
    assert!(matches!(
      InputReceiptLookup::prepare("session".into(), &message),
      Err(Error::InvalidRequest(_))
    ));
    message.image_ids.push("not-an-upload-id".into());
    assert!(matches!(
      InputReceiptLookup::prepare("session".into(), &message),
      Err(Error::InvalidRequest(_))
    ));
  }

  #[test]
  fn saved_messages_bind_receipts_to_the_exact_hidden_tools() {
    let plain = Message::new(Uuid::new_v4(), "summarize").with_delivery(DeliveryMode::Queue);
    let saved = serde_json::to_value(&plain).unwrap();
    assert!(saved.get("hidden_tools").is_none());
    let plain: Message = serde_json::from_value(saved).unwrap();
    let hidden = plain.clone().with_hidden_tools(["WebFetch"]).unwrap();
    let saved = serde_json::to_value(&hidden).unwrap();
    assert_eq!(saved["hidden_tools"], serde_json::json!(["WebFetch"]));
    let restored: Message = serde_json::from_value(saved).unwrap();

    let lookup = InputReceiptLookup::prepare("session".into(), &hidden).unwrap();
    let restored_lookup = InputReceiptLookup::prepare("session".into(), &restored).unwrap();
    let plain_lookup = InputReceiptLookup::prepare("session".into(), &plain).unwrap();
    assert_eq!(lookup.fingerprint, restored_lookup.fingerprint);
    assert_ne!(lookup.fingerprint, plain_lookup.fingerprint);
    assert!(!serde_json::to_string(&lookup).unwrap().contains("WebFetch"));
    assert!(InputReceiptLookup::prepare("session".into(), &hidden.with_delivery(DeliveryMode::Guide)).is_err());
  }
}
