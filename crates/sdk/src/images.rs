//! Native prompt attachments staged through the daemon.
use crate::{Client, Error, Message, Project, Session, Uuid};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::collections::BTreeSet;
use tokn_viewer_core::images::{
  IMAGE_CHUNK_BYTES, IMAGE_MIME_TYPES, ImageTarget, MAX_IMAGE_BYTES, MAX_IMAGES, MAX_TOTAL_IMAGE_BYTES,
  ReleaseImageUploadRequest, UploadImageChunkRequest, UploadImageChunkResponse,
};

/// One upload scoped to a daemon connection and an exact project or session.
#[derive(Clone)]
pub struct ImageUpload {
  client: Client,
  target: ImageTarget,
  upload_id: Uuid,
}

/// A validated image staged for one project launch or one existing session.
#[derive(Clone)]
pub struct StagedImage {
  target: ImageTarget,
  image_id: String,
  bytes: usize,
}

impl StagedImage {
  pub fn image_id(&self) -> &str {
    &self.image_id
  }
}

impl Client {
  /// Prepare an upload for this project's initial session prompts.
  pub fn project_image_upload(&self, project: &Project, upload_id: Uuid) -> Result<ImageUpload, Error> {
    if !project.available {
      return Err(Error::InvalidRequest(
        "This project is unavailable for image staging.".into(),
      ));
    }
    ImageUpload::new(
      self,
      ImageTarget::Project {
        project_id: project.project_id.clone(),
      },
      upload_id,
    )
  }
}

impl Session {
  /// Prepare an upload for this already identified session's follow-up prompts.
  pub async fn image_upload(&self, upload_id: Uuid) -> Result<ImageUpload, Error> {
    ImageUpload::new(
      &self.client,
      ImageTarget::Session {
        session_key: self.session_key().await?,
      },
      upload_id,
    )
  }

  /// Set the complete attachment list for a message bound to this session.
  /// Keep the resulting message and request ID together for delivery retries.
  pub async fn attach_images(&self, mut message: Message, images: &[StagedImage]) -> Result<Message, Error> {
    let target = ImageTarget::Session {
      session_key: self.session_key().await?,
    };
    message.image_ids = image_ids(&target, images)?;
    Ok(message)
  }
}

impl ImageUpload {
  fn new(client: &Client, target: ImageTarget, upload_id: Uuid) -> Result<Self, Error> {
    if upload_id.is_nil() {
      return Err(Error::InvalidRequest("Use a non-nil image upload ID.".into()));
    }
    Ok(Self {
      client: client.clone(),
      target,
      upload_id,
    })
  }

  /// Stage encoded raster bytes. Retry with the same handle, bytes, MIME type
  /// and name to recover an interrupted transfer on the same daemon.
  pub async fn stage(&self, bytes: &[u8], mime_type: &str, name: Option<&str>) -> Result<StagedImage, Error> {
    if bytes.is_empty() || bytes.len() > MAX_IMAGE_BYTES || !IMAGE_MIME_TYPES.contains(&mime_type) {
      return Err(Error::InvalidRequest("Unsupported image format or image size.".into()));
    }
    if name.is_some_and(|name| name.chars().count() > 255 || name.chars().any(char::is_control)) {
      return Err(Error::InvalidRequest("Invalid image display name.".into()));
    }

    let mut progress = UploadProgress::default();
    let upload_id = self.upload_id.to_string();
    for (index, chunk) in bytes.chunks(IMAGE_CHUNK_BYTES).enumerate() {
      let offset = index * IMAGE_CHUNK_BYTES;
      // The daemon may already have later bytes after a lost response. Send
      // every original chunk so it can reject any changed bytes on a retry.
      let response = self
        .client
        .request(
          "upload_image_chunk",
          UploadImageChunkRequest {
            target: self.target.clone(),
            upload_id: upload_id.clone(),
            offset,
            total_bytes: bytes.len(),
            mime_type: mime_type.into(),
            name: name.map(str::to_owned),
            data_base64: STANDARD.encode(chunk),
          },
        )
        .await?;
      progress.observe(&upload_id, offset + chunk.len(), bytes.len(), response)?;
    }
    Ok(StagedImage {
      target: self.target.clone(),
      image_id: progress
        .image_id
        .ok_or_else(|| Error::InvalidResponse("The daemon did not complete the image upload.".into()))?,
      bytes: bytes.len(),
    })
  }

  /// Discard an unused upload. Keep uploads that an uncertain prompt may
  /// still need until its input receipt has settled.
  pub async fn release(&self) -> Result<(), Error> {
    self
      .client
      .request(
        "release_image_upload",
        ReleaseImageUploadRequest {
          target: self.target.clone(),
          upload_id: self.upload_id.to_string(),
        },
      )
      .await
  }
}

#[derive(Default)]
struct UploadProgress {
  received_bytes: usize,
  image_id: Option<String>,
}

impl UploadProgress {
  fn observe(
    &mut self,
    upload_id: &str,
    chunk_end: usize,
    total_bytes: usize,
    response: UploadImageChunkResponse,
  ) -> Result<(), Error> {
    let valid_id = |id: &str| Uuid::parse_str(id).is_ok_and(|uuid| !uuid.is_nil() && uuid.to_string() == id);
    if response.upload_id != upload_id
      || response.received_bytes < chunk_end.max(self.received_bytes)
      || response.received_bytes > total_bytes
      || response.image_id.is_some() != (response.received_bytes == total_bytes)
      || response.image_id.as_deref().is_some_and(|id| !valid_id(id))
      || self
        .image_id
        .as_ref()
        .is_some_and(|id| response.image_id.as_ref() != Some(id))
    {
      return Err(Error::InvalidResponse(
        "The daemon returned unrelated or inconsistent image upload progress.".into(),
      ));
    }
    self.received_bytes = response.received_bytes;
    self.image_id = response.image_id;
    Ok(())
  }
}

pub(crate) fn image_ids(target: &ImageTarget, images: &[StagedImage]) -> Result<Vec<String>, Error> {
  if images.len() > MAX_IMAGES {
    return Err(Error::InvalidRequest(format!("Attach at most {MAX_IMAGES} images.")));
  }
  let mut ids = BTreeSet::new();
  let mut bytes = 0usize;
  for image in images {
    if &image.target != target {
      return Err(Error::InvalidRequest(
        "An image was staged for a different project or session.".into(),
      ));
    }
    if !ids.insert(&image.image_id) {
      return Err(Error::InvalidRequest("Attach each image only once.".into()));
    }
    bytes = bytes.saturating_add(image.bytes);
  }
  if bytes > MAX_TOTAL_IMAGE_BYTES {
    return Err(Error::InvalidRequest(
      "Attached images exceed their total size limit.".into(),
    ));
  }
  Ok(images.iter().map(|image| image.image_id.clone()).collect())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn staged_images_keep_the_exact_destination_and_order() {
    let target = ImageTarget::Project {
      project_id: "project".into(),
    };
    let make = |bytes| StagedImage {
      target: target.clone(),
      image_id: Uuid::new_v4().to_string(),
      bytes,
    };
    let first = make(1);
    let second = make(1);
    assert_eq!(
      image_ids(&target, &[second.clone(), first.clone()]).unwrap(),
      [second.image_id.clone(), first.image_id.clone()]
    );
    assert!(image_ids(&target, &[first.clone(), first.clone()]).is_err());
    assert!(
      image_ids(
        &ImageTarget::Project {
          project_id: "another".into()
        },
        std::slice::from_ref(&first)
      )
      .is_err()
    );
    assert!(
      image_ids(
        &ImageTarget::Session {
          session_key: "project".into()
        },
        &[first, second]
      )
      .is_err()
    );
    assert!(
      image_ids(
        &target,
        &[
          make(MAX_IMAGE_BYTES),
          make(MAX_IMAGE_BYTES),
          make(MAX_IMAGE_BYTES),
          make(1)
        ]
      )
      .is_err()
    );
  }

  #[test]
  fn exact_chunk_retry_must_keep_the_same_upload_and_image_identity() {
    let mut progress = UploadProgress::default();
    let upload_id = Uuid::new_v4().to_string();
    let image_id = Uuid::new_v4().to_string();
    let response = |id: &str, image: Option<&str>, bytes| UploadImageChunkResponse {
      upload_id: id.into(),
      image_id: image.map(str::to_owned),
      received_bytes: bytes,
    };
    let other = Uuid::new_v4().to_string();
    assert!(progress.observe(&upload_id, 2, 4, response(&other, None, 2)).is_err());
    assert!(
      progress
        .observe(&upload_id, 2, 4, response(&upload_id, None, 1))
        .is_err()
    );
    assert!(
      progress
        .observe(&upload_id, 4, 4, response(&upload_id, None, 4))
        .is_err()
    );
    progress
      .observe(&upload_id, 2, 4, response(&upload_id, Some(&image_id), 4))
      .unwrap();
    assert!(
      progress
        .observe(&upload_id, 4, 4, response(&upload_id, Some(&other), 4))
        .is_err()
    );
    progress
      .observe(&upload_id, 4, 4, response(&upload_id, Some(&image_id), 4))
      .unwrap();
    assert_eq!(progress.image_id.as_deref(), Some(image_id.as_str()));
  }
}
