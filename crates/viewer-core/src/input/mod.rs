//! Native live-session input shared by desktop and HTTP clients.

pub(crate) mod pi;

use crate::images::ResolvedImage;
use crate::model::{SubmitSessionInputRequest, ViewerProvider};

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

pub(crate) async fn deliver_pi(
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
  if target.provider != ViewerProvider::Pi {
    return Err(DeliveryError::not_sent("The bridge requires a verified Pi session"));
  }
  pi::submit_model_images(&target, &request, &images).await
}

#[cfg(test)]
mod tests;
