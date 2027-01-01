//! Shared location for the Hub database, connector identity and viewer profiles.
//! Resolving a path must not create any state, even for a fresh user.
use std::path::PathBuf;
use tokn_session_storage::SessionPaths;

pub fn default_state_dir() -> Result<PathBuf, String> {
  Ok(SessionPaths::discover()?.hub_dir())
}
