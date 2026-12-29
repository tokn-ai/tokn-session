//! Native live-session input shared by desktop and HTTP clients.

pub(crate) mod codex;
pub(crate) mod pi;

use crate::images::ResolvedImage;
use crate::model::{SubmitSessionInputRequest, ViewerProvider};

pub(crate) use tokn_interaction_core::admission::validate_request;
pub(crate) use tokn_interaction_core::managed_sessions::MAX_INPUT_LENGTH;

pub(crate) const UNVERIFIED_TOOL_VISIBILITY: &str = "This ZCode runtime has no verified per-input tool visibility.";

pub(crate) use tokn_interaction_core::admission::InputBroker;
pub(crate) use tokn_session_service::interaction::InputTarget;

pub(crate) use tokn_interaction_core::managed_sessions::{Admission, DeliveryError};

#[derive(Clone, Debug)]
pub(crate) struct InputCapability {
  pub message: String,
  pub images_available: bool,
}

pub(crate) async fn status(target: &InputTarget) -> Result<InputCapability, DeliveryError> {
  match target.provider {
    ViewerProvider::Codex => codex::status(target).await.map(|message| InputCapability {
      message,
      images_available: true,
    }),
    ViewerProvider::Pi => pi::status(target).await,
    _ => Err(DeliveryError::not_sent(
      "Message input is not available for this provider yet.",
    )),
  }
}

pub(crate) async fn deliver(
  target: InputTarget,
  request: SubmitSessionInputRequest,
  images: Vec<ResolvedImage>,
) -> Result<Admission, DeliveryError> {
  if request.image_ids.len() != images.len()
    || request
      .image_ids
      .iter()
      .zip(&images)
      .any(|(id, image)| id != &image.image_id)
  {
    return Err(DeliveryError::not_sent(
      "Image attachments did not match the message request",
    ));
  }
  match target.provider {
    ViewerProvider::Codex => {
      if request.model_selection.is_some() {
        return Err(DeliveryError::not_sent(
          "Codex model selection is unavailable without a verified Desktop catalog",
        ));
      }
      codex::submit_images(&target, &request.request_id, &request.text, &images).await
    }
    ViewerProvider::Pi => pi::submit_model_images(&target, &request, &images).await,
    _ => Err(DeliveryError::not_sent(
      "Message input is not available for this provider yet.",
    )),
  }
}

#[cfg(test)]
mod tests;
