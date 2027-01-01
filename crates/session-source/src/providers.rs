use std::path::PathBuf;

use crate::catalog::SessionCatalog;
use tokn_session_core::Provider;
use tokn_session_dsh::DshSessionSource;
use tokn_session_grok::GrokSessionSource;
use tokn_session_opencode::OpenCodeSessionSource;
use tokn_session_qoder::QoderSessionSource;
use tokn_session_workbuddy::WorkBuddySessionSource;

#[derive(Clone, Debug)]
pub struct ProviderRoot {
  pub provider: Provider,
  pub path: PathBuf,
}

impl ProviderRoot {
  pub fn new(provider: Provider, path: PathBuf) -> Self {
    Self { provider, path }
  }
}

/// Provider roots and read policy for a history server.
#[derive(Clone, Debug)]
pub struct SourceConfig {
  pub roots: Vec<ProviderRoot>,
  pub poll_interval: std::time::Duration,
  pub include_native: bool,
}

impl SourceConfig {
  pub fn new(roots: Vec<ProviderRoot>) -> Self {
    Self {
      roots,
      poll_interval: std::time::Duration::from_secs(30),
      include_native: false,
    }
  }
}

pub const PROVIDERS: [Provider; 8] = Provider::ALL;

pub fn database(provider: Provider, path: Option<PathBuf>) -> OpenCodeSessionSource {
  match provider {
    Provider::OpenCode => OpenCodeSessionSource::new(path),
    Provider::ZCode => OpenCodeSessionSource::for_zcode(path),
    _ => unreachable!("provider does not use an OpenCode-compatible database"),
  }
}

/// Resolve provider-owned storage configuration for the session reader.
pub fn provider_roots(provider: Provider, path: Option<PathBuf>) -> Result<Vec<ProviderRoot>, String> {
  let paths = match provider {
    Provider::Codex | Provider::Pi => SessionCatalog::file_session_roots(provider, path)?,
    Provider::OpenCode | Provider::ZCode => vec![database(provider, path).database_path()?],
    Provider::WorkBuddy => vec![WorkBuddySessionSource::new(path).config_dir()?],
    Provider::Dsh => vec![DshSessionSource::new(path).session_root()?],
    Provider::Qoder => vec![QoderSessionSource::new(path).session_root()?],
    Provider::Grok => GrokSessionSource::new(path).session_roots()?,
  };
  Ok(
    paths
      .into_iter()
      .map(|path| ProviderRoot::new(provider, path))
      .collect(),
  )
}
