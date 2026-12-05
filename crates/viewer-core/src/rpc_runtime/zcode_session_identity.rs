//! Canonical local identity shared by private ZCode session settings.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use tokn_interaction_core::{ErrorKind, InteractionError};

#[derive(Clone, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Identity {
  native_id: String,
  database: PathBuf,
  directory: PathBuf,
}

impl Identity {
  pub(crate) fn verified(native_id: &str, database: &Path, directory: &Path) -> Result<Self, InteractionError> {
    if native_id.is_empty()
      || native_id.len() > 1024
      || native_id.chars().any(char::is_control)
      || !database.is_absolute()
      || !directory.is_absolute()
    {
      return Err(unavailable());
    }
    let database = database.canonicalize().map_err(|_| unavailable())?;
    let directory = directory.canonicalize().map_err(|_| unavailable())?;
    if database.to_str().is_none() || !database.is_file() || directory.to_str().is_none() || !directory.is_dir() {
      return Err(unavailable());
    }
    Ok(Self {
      native_id: native_id.into(),
      database,
      directory,
    })
  }

  pub(crate) fn verify_database(&self, expected: &Path) -> Result<(), InteractionError> {
    if !expected.canonicalize().is_ok_and(|expected| expected == self.database) {
      return Err(InteractionError::new(
        ErrorKind::StaleTarget,
        "The selected ZCode session uses a different history database",
      ));
    }
    Ok(())
  }

  pub(super) fn verify_directory(&self, expected: &Path) -> Result<(), InteractionError> {
    if !expected.canonicalize().is_ok_and(|expected| expected == self.directory) {
      return Err(InteractionError::new(
        ErrorKind::StaleTarget,
        "The ZCode runtime uses a different working directory",
      ));
    }
    Ok(())
  }

  pub(super) fn record_path(&self, storage: &Path, collection: &str) -> Result<PathBuf, InteractionError> {
    // Keep the working directory in the verified record, so moving a native
    // session to a different folder cannot silently drop its previous override.
    let identity = serde_json::to_vec(&(&self.native_id, &self.database)).map_err(|_| unavailable())?;
    let digest = Sha256::digest(identity);
    Ok(storage.join(collection).join(format!("{digest:x}.json")))
  }
}

fn unavailable() -> InteractionError {
  InteractionError::unavailable("Could not verify the local ZCode session history and workspace")
}
