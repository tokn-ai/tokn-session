//! Provider-backed session reads, independent of presentation and transport.
pub mod acp;
pub mod catalog;
pub mod codex;
pub mod discovery;
pub mod encoding;
pub mod identity;
pub mod metadata;
pub mod native;
pub mod projection;
pub mod reader;
pub mod timing;
pub mod watcher;

use serde::{Deserialize, Serialize};
use tokn_session_core::{Provider, SessionHeader};
mod context;
pub mod file_version;
mod pi_cursor;
pub mod providers;
mod transcript;
pub use context::{ProjectContext, RecordOperation, SessionContext, SourceRecord};
pub use providers::{PROVIDERS, ProviderRoot, SourceConfig, provider_roots};

pub fn default_config(native: bool) -> Result<SourceConfig, String> {
  let mut roots = Vec::new();
  for provider in PROVIDERS {
    roots.extend(provider_roots(provider, None)?);
  }
  let mut config = SourceConfig::new(roots);
  config.include_native = native;
  Ok(config)
}

/// Bound record encoding before assembling a separately bounded wire frame.
pub const MAX_NORMALIZED_RECORD_BYTES: usize = 8 * 1024 * 1024;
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
