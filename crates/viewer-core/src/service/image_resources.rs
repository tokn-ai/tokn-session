use super::*;
use crate::images::{
  self, ImageAvailability, ImageTarget, LoadSessionImageRequest, MessageImageSummary, ReleaseImageUploadRequest,
  SessionImage, UploadImageChunkRequest, UploadImageChunkResponse,
};
use tokn_session_core::{RecordedImage, RecordedImageSource};

impl ViewerService {
  /// Image bytes are an explicit resource read, never part of delivery levels.
  pub fn load_session_image(&self, request: LoadSessionImageRequest) -> Result<SessionImage, String> {
    self.validate_session_key(&request.session_key)?;
    let locator = decode_session_key(&request.session_key)?;
    let loaded = self.load_for_item(&locator, &request.event_key)?;
    let identity = self.window_identity(&locator, &loaded, request.event_key.starts_with("window.v1."))?;
    let local = identity.local_key(&request.event_key)?;
    let index = decode_event_key(&local)?;
    let event = loaded
      .events
      .get_display(index)
      .ok_or("Image event is no longer available")?;
    if event.is_hidden() {
      return Err("Image event is unavailable".into());
    }
    let markdown_images = markdown_images(event);
    let mut matching = recorded_images(event)
      .iter()
      .chain(markdown_images.iter().map(|(image, _)| image))
      .filter(|image| display_image_id(&image.image_id) == request.image_id);
    let image = matching.next().ok_or("Image is no longer available in this event")?;
    if matching.next().is_some() {
      return Err("Image identity is ambiguous".into());
    }
    let bytes = match &image.source {
      RecordedImageSource::Unavailable {
        reference: Some(reference),
      } if locator.provider == ViewerProvider::ZCode
        && image_owner(event) == Some((Provider::ZCode, locator.session_id.as_str())) =>
      {
        images::zcode::read_artifact(&locator.source_path, &locator.session_id, reference)?
      }
      RecordedImageSource::Unavailable {
        reference: Some(reference),
      } if locator.provider == ViewerProvider::OpenCode
        && image_owner(event) == Some((Provider::OpenCode, locator.session_id.as_str())) =>
      {
        let message_id = match event {
          AgentEvent::Message(message) => message.message_id.as_deref(),
          AgentEvent::ToolCall(tool) => tool.message_id.as_deref(),
          _ => None,
        }
        .ok_or("Image has no native message owner")?;
        tokn_session_opencode::OpenCodeSessionSource::new(Some(locator.source_path.clone()))
          .read_blob_exact(&locator.session_id, message_id, reference, images::MAX_IMAGE_BYTES)?
          .ok_or("Recorded image blob is unavailable")?
          .data
      }
      _ => images::read_source(image)?,
    };
    images::image_response(bytes, request.variant)
  }

  pub async fn upload_image_chunk(&self, request: UploadImageChunkRequest) -> Result<UploadImageChunkResponse, String> {
    if self.session_scope.is_some() {
      return Err("Session shares cannot upload images".into());
    }
    match &request.target {
      ImageTarget::Session { session_key } => {
        if request.offset == 0 {
          let status = self
            .get_session_input_status(crate::model::SessionInputStatusRequest {
              session_key: session_key.clone(),
            })
            .await?;
          if !status.available || !status.images_stageable {
            return Err("Image staging is unavailable for this session".into());
          }
        } else {
          // Capability discovery can involve native IPC. Check it once at
          // upload start and again at delivery, not once per network chunk.
          let service = self.clone();
          let key = session_key.clone();
          tokio::task::spawn_blocking(move || service.validate_session_key(&key))
            .await
            .map_err(|_| "Could not validate the image session")??;
        }
      }
      ImageTarget::Project { project_id } => {
        let service = self.clone();
        let project_id = project_id.clone();
        tokio::task::spawn_blocking(move || service.validated_project(&project_id))
          .await
          .map_err(|_| "Could not validate the image's project")??;
      }
    }
    let store = self.images.clone();
    tokio::task::spawn_blocking(move || store.upload(request))
      .await
      .map_err(|_| "Image upload task failed")?
  }

  pub fn release_image_upload(&self, request: ReleaseImageUploadRequest) -> Result<(), String> {
    if self.session_scope.is_some() {
      return Err("Session shares cannot release image uploads".into());
    }
    // Tokens remain bound to their original target even when the source or
    // process disappeared; disposal must not require a healthy live agent.
    self.images.release(request)
  }
}

pub(super) fn event_images(event: &AgentEvent) -> Vec<MessageImageSummary> {
  if event.is_hidden() {
    return Vec::new();
  }
  let owner = image_owner(event);
  let mut summaries: Vec<_> = recorded_images(event)
    .iter()
    .take(64)
    .map(|image| image_summary(image, owner))
    .collect();
  if summaries.len() < 64 {
    let remaining = 64 - summaries.len();
    summaries.extend(
      markdown_images(event)
        .into_iter()
        .take(remaining)
        .map(|(image, range)| {
          let mut summary = image_summary(&image, None);
          summary.markdown_range = Some(range);
          summary
        }),
    );
  }
  summaries
}

pub(super) fn summary_images(event: &AgentEvent) -> Option<Vec<MessageImageSummary>> {
  // Empty coverage is authoritative too: a message edit can remove its last
  // Markdown image, and retained clients must not revive the old resource.
  (!event.is_hidden() && matches!(event, AgentEvent::Message(_) | AgentEvent::ToolCall(_))).then(|| event_images(event))
}

fn markdown_images(event: &AgentEvent) -> Vec<(RecordedImage, images::MarkdownImageRange)> {
  match event {
    AgentEvent::Message(message) if !event.is_hidden() && matches!(message.role, Role::User | Role::Assistant) => {
      images::markdown::message_images(&message.text)
    }
    _ => Vec::new(),
  }
}

fn recorded_images(event: &AgentEvent) -> &[RecordedImage] {
  match event {
    AgentEvent::Message(message) => &message.images,
    AgentEvent::ToolCall(tool) => &tool.images,
    _ => &[],
  }
}

fn image_owner(event: &AgentEvent) -> Option<(Provider, &str)> {
  match event {
    AgentEvent::Message(message) => message.session_id.as_deref().map(|id| (message.provider, id)),
    AgentEvent::ToolCall(tool) => tool.session_id.as_deref().map(|id| (tool.provider, id)),
    _ => None,
  }
}

pub(super) fn operation_images(operation: &ToolOperation) -> Vec<MessageImageSummary> {
  operation
    .images
    .iter()
    .take(64)
    .map(|image| {
      let mut summary = image_summary(
        &image.image,
        operation.session_id.as_deref().map(|id| (operation.provider, id)),
      );
      summary.source_event_key = Some(encode_event_key(image.source_event_index));
      summary
    })
    .collect()
}

pub(super) fn event_image_revision(event: &AgentEvent) -> Option<String> {
  (!event.is_hidden() && !recorded_images(event).is_empty())
    .then(|| image_revision(recorded_images(event)))
    .flatten()
}

pub(super) fn operation_image_revision(operation: &ToolOperation) -> Option<String> {
  if operation.images.is_empty() {
    return None;
  }
  // Source keys already identify the owning records. Excluding window-local
  // positions here preserves the resource revision when older history prepends.
  image_revision(&operation.images.iter().map(|entry| &entry.image).collect::<Vec<_>>())
}

pub(super) fn display_tool_output<'a>(
  output: &Value,
  tool_name: Option<&str>,
  images: impl IntoIterator<Item = &'a RecordedImage>,
) -> Value {
  let mut output = output.clone();
  if tool_name == Some("image_generation") {
    let images = images.into_iter().collect::<Vec<_>>();
    let is_image_data = |value: &Value| {
      value.as_str().is_some_and(|text| {
        images.iter().any(|image| match &image.source {
          RecordedImageSource::Base64 { data } => text == data,
          RecordedImageSource::DataUrl { url } => text == url,
          _ => false,
        })
      })
    };
    if is_image_data(&output) {
      return Value::Null;
    }
    if let Value::Object(object) = &mut output {
      if object.get("result").is_some_and(is_image_data) {
        object.remove("result");
        // The card already owns operation status; image-only results need no
        // duplicate JSON box. Other text/error fields remain visible.
        object.remove("status");
      }
      object.remove("saved_path");
      object.remove("savedPath");
    }
  }
  images::sanitize_display_value(&mut output);
  output
}

struct ImageDigest<'a>(&'a mut Sha256);

impl std::io::Write for ImageDigest<'_> {
  fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
    self.0.update(bytes);
    Ok(bytes.len())
  }
  fn flush(&mut self) -> std::io::Result<()> {
    Ok(())
  }
}

fn image_revision(images: &(impl Serialize + ?Sized)) -> Option<String> {
  let mut digest = Sha256::new();
  // Stream into the digest rather than allocating another base64-sized buffer
  // for every semantic/detail projection of an output image.
  serde_json::to_writer(ImageDigest(&mut digest), images).ok()?;
  Some(format!("{:x}", digest.finalize()))
}

fn image_summary(image: &RecordedImage, owner: Option<(Provider, &str)>) -> MessageImageSummary {
  MessageImageSummary {
    image_id: display_image_id(&image.image_id),
    source_event_key: None,
    markdown_range: None,
    mime_type: image
      .mime_type
      .as_ref()
      .filter(|mime| images::IMAGE_MIME_TYPES.contains(&mime.as_str()))
      .cloned(),
    name: image.name.as_ref().map(|name| {
      name
        .chars()
        .filter(|character| !character.is_control())
        .take(255)
        .collect()
    }),
    availability: match &image.source {
      RecordedImageSource::Unavailable {
        reference: Some(reference),
      } if owner.is_some_and(|(provider, session)| {
        provider == Provider::ZCode && images::zcode::matches_reference(reference, session)
      }) =>
      {
        ImageAvailability::Available
      }
      RecordedImageSource::Unavailable {
        reference: Some(reference),
      } if owner.is_some_and(|(provider, _)| provider == Provider::OpenCode)
        && tokn_session_opencode::media_reference_hash(reference).is_some() =>
      {
        ImageAvailability::Available
      }
      RecordedImageSource::Unavailable { .. } => ImageAvailability::Unavailable,
      _ => ImageAvailability::Available,
    },
  }
}

fn display_image_id(id: &str) -> String {
  if id.len() <= 256 && !id.chars().any(char::is_control) {
    id.to_owned()
  } else {
    format!("image.sha256.{:x}", Sha256::digest(id.as_bytes()))
  }
}

pub(super) fn message_revision(message: &tokn_session_core::MessageEvent) -> String {
  if message.images.is_empty() {
    return message_content_revision(&message.text);
  }
  let mut digest = Sha256::new();
  digest.update(message.text.as_bytes());
  digest.update([0]);
  // The identity includes source content without publishing it. A changed
  // attachment at a reused legacy event position invalidates frontend blobs.
  let _ = serde_json::to_writer(ImageDigest(&mut digest), &message.images);
  format!("{:x}", digest.finalize())
}

#[cfg(test)]
mod tests;
