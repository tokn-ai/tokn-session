//! File previews are explicit reads of references in a recorded message.
//! The timeline carries opaque IDs and spans, never a client-selected path.
use super::*;
use crate::{
  images::{self, ImageVariant, SessionImage},
  model::MessageFileLink,
};
use serde::Deserialize;
use std::io::Read;

mod references;

const MAX_TEXT_BYTES: usize = 512 * 1024;
const OUTSIDE_PROJECT: &str = "Only files inside this session’s working directory can be previewed.";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LoadSessionFileRequest {
  pub session_key: String,
  pub event_key: String,
  pub file_id: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionFilePreview {
  Text {
    path: String,
    text: String,
    line: Option<u32>,
    end_line: Option<u32>,
  },
  Image {
    path: String,
    image: SessionImage,
  },
}

struct FileTarget {
  path: PathBuf,
  line: Option<u32>,
  end_line: Option<u32>,
}

pub(super) fn message_links(event: &AgentEvent) -> Vec<MessageFileLink> {
  references::in_message(event)
    .into_iter()
    .map(|(link, _)| link)
    .collect()
}

pub(super) fn tool_file_id(summary: Option<&ToolSummary>) -> Option<String> {
  references::in_tool(summary).map(|(id, _)| id)
}

impl ViewerService {
  pub fn load_session_file(&self, request: LoadSessionFileRequest) -> Result<SessionFilePreview, String> {
    // A grant to read a transcript does not grant access to the live worktree.
    if self.session_scope.is_some() {
      return Err("File previews are unavailable in shared sessions.".into());
    }
    let (_, loaded, index) = self.resource_event(&request.session_key, &request.event_key)?;
    let event = loaded
      .events
      .get_display(index)
      .ok_or("This message is no longer available.")?;
    let target = match event {
      AgentEvent::ToolCall(tool) => {
        let summary = match loaded.events.tool(index) {
          Some(operation) => operation.summary.as_ref(),
          None => tool.summary.as_ref(),
        };
        references::in_tool(summary)
          .filter(|(id, _)| *id == request.file_id)
          .map(|(_, target)| target)
      }
      _ => references::in_message(event)
        .into_iter()
        .find(|(link, _)| link.file_id == request.file_id)
        .map(|(_, target)| target),
    }
    .ok_or("The file reference is no longer available in this event.")?;
    let cwd = loaded
      .reference
      .cwd
      .as_deref()
      .filter(|cwd| crate::projects::valid_discovered_cwd(cwd))
      .ok_or("This session has no local working directory.")?;
    preview(Path::new(cwd), target)
  }
}

fn preview(cwd: &Path, target: FileTarget) -> Result<SessionFilePreview, String> {
  #[cfg(windows)]
  if !matches!(cwd.components().next(), Some(std::path::Component::Prefix(prefix))
    if matches!(prefix.kind(), std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_)))
  {
    return Err("The session needs a working directory on a local drive.".into());
  }
  let relative = if target.path.is_absolute() {
    target.path.strip_prefix(cwd).map_err(|_| OUTSIDE_PROJECT)?
  } else {
    &target.path
  };
  let relative = relative.strip_prefix(".").unwrap_or(relative);
  let root = cwd
    .canonicalize()
    .map_err(|_| "The session’s working directory is no longer available.")?;
  if root.parent().is_none() {
    return Err(OUTSIDE_PROJECT.into());
  }
  if relative
    .components()
    .any(|part| part.as_os_str().as_encoded_bytes().starts_with(b"."))
  {
    return Err("Hidden files and directories cannot be previewed.".into());
  }
  let file = crate::local_files::open_relative(&root, relative)?;
  let metadata = file.metadata().map_err(|_| "Could not inspect this file.")?;
  if !metadata.is_file() {
    return Err("Only regular files can be previewed.".into());
  }
  let path = relative.to_string_lossy().into_owned();
  let raster = relative.extension().and_then(|ext| ext.to_str()).is_some_and(|ext| {
    matches!(
      ext.to_ascii_lowercase().as_str(),
      "png" | "jpg" | "jpeg" | "webp" | "gif"
    )
  });
  let (limit, too_large) = if raster {
    (images::MAX_IMAGE_BYTES, "This image exceeds the 8 MiB preview limit.")
  } else {
    (MAX_TEXT_BYTES, "This file exceeds the 512 KiB text preview limit.")
  };
  if metadata.len() > limit as u64 {
    return Err(too_large.into());
  }
  let mut bytes = Vec::new();
  file
    .take(limit as u64 + 1)
    .read_to_end(&mut bytes)
    .map_err(|_| "Could not read this file.")?;
  if bytes.len() > limit {
    return Err(too_large.into());
  }
  if raster {
    return Ok(SessionFilePreview::Image {
      path,
      image: images::image_response(bytes, ImageVariant::Full)?,
    });
  }
  let text = String::from_utf8(bytes)
    .ok()
    .filter(|text| !text.contains('\0'))
    .ok_or("This binary file cannot be previewed. Choose UTF-8 text or a PNG, JPEG, WebP or GIF image.")?;
  Ok(SessionFilePreview::Text {
    path,
    text,
    line: target.line,
    end_line: target.end_line,
  })
}
