//! Provider-backed session reads, independent of presentation and transport.
pub mod activity;
pub mod discovery;
pub mod identity;
pub mod journal;
pub mod metadata;
pub mod reader;
pub mod timing;
pub mod watcher;
pub mod window;

use serde::{Deserialize, Serialize};
use tokn_session_core::{Provider, SessionHeader};
mod context;
mod feed;
pub mod file_version;
mod project;
pub mod providers;
mod record_index;
mod snapshot_tailer;
mod tailer;
mod transcript;
pub use context::{ProjectContext, SessionContext};
pub use feed::{DEFAULT_POLL_INTERVAL, DEFAULT_REPLAY_MESSAGES, FeedConfig, NewFileReplay, SourceFeed};
pub use providers::{PROVIDERS, provider_roots};
use tailer::FileState as JsonlReader;
pub use tailer::{ProviderRoot, RecordOperation, SessionTailer, SourceEvent, SourceRecord, TailUpdate};

pub fn default_config(native: bool) -> Result<FeedConfig, String> {
  let mut roots = Vec::new();
  for provider in PROVIDERS {
    roots.extend(provider_roots(provider, None)?);
  }
  let mut config = FeedConfig::new(roots);
  config.include_native = native;
  Ok(config)
}

pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
/// Bound record encoding before assembling a separately bounded wire frame.
pub const MAX_NORMALIZED_RECORD_BYTES: usize = MAX_FRAME_BYTES;
/// Catalog clients currently retain the entire decoded response.
pub const MAX_CATALOG_PAYLOAD_BYTES: usize = 128 * 1024 * 1024;
/// Clients retain the selected window, including live appends.
pub const MAX_RETAINED_WINDOW_BYTES: usize = 128 * 1024 * 1024;
/// Legacy readers that still materialize a complete source/selected range.
/// Streaming readers must bound records and work instead of source length.
pub const MAX_MATERIALIZED_SOURCE_BYTES: usize = 128 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct SourceEntry {
  pub key: String,
  pub provider: Provider,
  pub header: SessionHeader,
}

impl SourceEntry {
  pub fn locator(&self) -> identity::SessionLocator {
    identity::SessionLocator {
      version: 1,
      provider: self.provider,
      session_id: self.header.id.clone(),
      source_path: self.header.path.clone(),
    }
  }

  /// Resolve storage that belongs to a known session without enumerating
  /// other providers or opening unrelated configuration databases.
  pub fn root(&self) -> Result<std::path::PathBuf, String> {
    let path = &self.header.path;
    if matches!(self.provider, Provider::OpenCode | Provider::ZCode) {
      return Ok(path.clone());
    }
    let directory = path.parent().ok_or("Missing session directory")?;
    if self.provider == Provider::WorkBuddy
      && let Some(projects) = directory.parent()
      && projects.file_name().is_some_and(|name| name == "projects")
      && let Some(root) = projects.parent()
    {
      return Ok(root.to_path_buf());
    }
    Ok(directory.to_path_buf())
  }

  pub fn new(provider: Provider, header: SessionHeader) -> Result<Self, String> {
    let key = serde_json::to_string(&(provider, &header.path, &header.id)).map_err(|e| e.to_string())?;
    Ok(Self { key, provider, header })
  }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowSeek {
  Before(usize),
  At(usize),
}
