//! Revisioned private settings for a verified local ZCode root session.
use super::zcode_session_identity::Identity;
use serde::{Deserialize, Serialize};
use std::path::Path;
use tokn_interaction_core::{ErrorKind, InteractionError};
use tokn_session_storage::{PrivateJsonUpdateError, read_private_json, try_update_private_json, update_private_json};
use tokn_zcode_protocol::subagent_config::ZCodeSubagentConfiguration;

const DIRECTORY: &str = "zcode-session-subagents";
const MAX_BYTES: u64 = 1024 * 1024;
const VERSION: u8 = 1;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Saved {
  pub(crate) revision: u64,
  pub(crate) configuration: ZCodeSubagentConfiguration,
}

impl Default for Saved {
  fn default() -> Self {
    Self {
      revision: 0,
      configuration: ZCodeSubagentConfiguration::Inherit,
    }
  }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Record {
  version: u8,
  identity: Identity,
  saved: Saved,
}

impl Record {
  fn verify(&self, identity: &Identity) -> Result<(), String> {
    if self.version != VERSION || &self.identity != identity {
      return Err("Invalid saved ZCode subagent identity".into());
    }
    self.saved.configuration.validate()
  }
}

pub(crate) fn canonicalize(
  mut configuration: ZCodeSubagentConfiguration,
) -> Result<ZCodeSubagentConfiguration, InteractionError> {
  configuration.validate().map_err(InteractionError::invalid)?;
  if let ZCodeSubagentConfiguration::Managed { profiles, .. } = &mut configuration {
    profiles.sort_by(|left, right| left.name.cmp(&right.name));
  }
  Ok(configuration)
}

pub(crate) fn load(storage: &Path, identity: &Identity) -> Result<Saved, InteractionError> {
  let path = identity.record_path(storage, DIRECTORY)?;
  let record = read_private_json::<Record>(&path, MAX_BYTES).map_err(|_| unavailable())?;
  match record {
    Some(record) => {
      record.verify(identity).map_err(|_| unavailable())?;
      Ok(record.saved)
    }
    None => Ok(Saved::default()),
  }
}

/// Retain launch settings under the reserved native ID before native creation.
pub(super) fn save_initial(
  storage: &Path,
  identity: Identity,
  configuration: ZCodeSubagentConfiguration,
) -> Result<(), InteractionError> {
  let configuration = canonicalize(configuration)?;
  if configuration == ZCodeSubagentConfiguration::Inherit {
    return Err(InteractionError::invalid(
      "Initial ZCode subagent settings require an explicit override",
    ));
  }
  update_private_json::<Record>(&identity.record_path(storage, DIRECTORY)?, MAX_BYTES, |existing| {
    if let Some(record) = existing {
      record.verify(&identity)?;
      if record.saved.revision != 0 || record.saved.configuration != configuration {
        return Err("The saved ZCode subagent settings differ from the original launch".into());
      }
      return Ok(record);
    }
    Ok(Record {
      version: VERSION,
      identity,
      saved: Saved {
        revision: 0,
        configuration,
      },
    })
  })
  .map(|_| ())
  .map_err(|_| unavailable())
}

pub(crate) fn set(
  storage: &Path,
  identity: Identity,
  expected_revision: u64,
  configuration: ZCodeSubagentConfiguration,
) -> Result<Saved, InteractionError> {
  let configuration = canonicalize(configuration)?;
  let mut conflict = false;
  let result = try_update_private_json::<Record>(&identity.record_path(storage, DIRECTORY)?, MAX_BYTES, |existing| {
    let saved = match existing {
      Some(record) => {
        record.verify(&identity)?;
        record.saved
      }
      None => Saved::default(),
    };
    if saved.revision != expected_revision {
      conflict = true;
      return Err("The saved ZCode subagent revision changed".into());
    }
    let revision = if saved.configuration == configuration {
      saved.revision
    } else {
      saved
        .revision
        .checked_add(1)
        .ok_or("ZCode subagent revision exhausted")?
    };
    Ok(Record {
      version: VERSION,
      identity,
      saved: Saved {
        revision,
        configuration,
      },
    })
  });
  if conflict {
    return Err(InteractionError::new(
      ErrorKind::Conflict,
      "The saved ZCode subagent settings changed. Refresh them before saving.",
    ));
  }
  if matches!(&result, Err(PrivateJsonUpdateError::Busy)) {
    return Err(InteractionError::new(
      ErrorKind::Conflict,
      "Another write is saving these ZCode subagent settings. Refresh them before retrying.",
    ));
  }
  result.map(|record| record.saved).map_err(|_| {
    InteractionError::uncertain("Could not confirm the saved ZCode subagent settings. Compare them before retrying.")
  })
}

fn unavailable() -> InteractionError {
  InteractionError::unavailable("The private ZCode subagent settings are unavailable")
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::sync::Barrier;
  use tokn_zcode_protocol::subagent_config::ZCodeSubagentProfile;

  fn managed(names: &[&str]) -> ZCodeSubagentConfiguration {
    ZCodeSubagentConfiguration::Managed {
      profiles: names
        .iter()
        .map(|name| ZCodeSubagentProfile {
          name: (*name).into(),
          description: "Exercise the saved ZCode profile".into(),
          instructions: "Read the fixture.".into(),
          model: None,
          tools: None,
        })
        .collect(),
      stock_models: Default::default(),
    }
  }

  #[test]
  fn canonical_startup_and_revisioned_clear_are_scoped_to_exact_history() {
    let fixture = tempfile::tempdir().unwrap();
    let database = fixture.path().join("history.sqlite");
    std::fs::write(&database, []).unwrap();
    let identity = Identity::verified("sess_fixture", &database, fixture.path()).unwrap();
    let sibling = Identity::verified("sess_sibling", &database, fixture.path()).unwrap();
    let storage = fixture.path().join("private");
    assert_eq!(
      load(&storage, &identity).unwrap().configuration,
      ZCodeSubagentConfiguration::Inherit
    );
    assert!(!storage.exists());

    save_initial(&storage, identity.clone(), managed(&["review", "Explore"])).unwrap();
    save_initial(&storage, identity.clone(), managed(&["Explore", "review"])).unwrap();
    let first = load(&storage, &identity).unwrap();
    assert_eq!(first.revision, 0);
    assert_eq!(first.configuration, managed(&["Explore", "review"]));
    assert_eq!(
      load(&storage, &sibling).unwrap().configuration,
      ZCodeSubagentConfiguration::Inherit
    );

    let fallback = set(&storage, identity.clone(), 0, ZCodeSubagentConfiguration::BuiltInOnly).unwrap();
    let clear = set(
      &storage,
      identity.clone(),
      fallback.revision,
      ZCodeSubagentConfiguration::Inherit,
    )
    .unwrap();
    assert_eq!(clear.revision, 2);
    let same = set(
      &storage,
      identity.clone(),
      clear.revision,
      ZCodeSubagentConfiguration::Inherit,
    )
    .unwrap();
    assert_eq!(same.revision, clear.revision);
    assert!(save_initial(&storage, identity.clone(), managed(&["Explore", "review"])).is_err());

    let other = fixture.path().join("other");
    std::fs::create_dir(&other).unwrap();
    let moved = Identity::verified("sess_fixture", &database, &other).unwrap();
    assert!(load(&storage, &moved).is_err());
    assert_eq!(load(&storage, &identity).unwrap().revision, 2);
  }

  #[test]
  fn concurrent_saves_at_the_same_revision_cannot_both_commit() {
    let fixture = tempfile::tempdir().unwrap();
    let database = fixture.path().join("history.sqlite");
    std::fs::write(&database, []).unwrap();
    let identity = Identity::verified("sess_fixture", &database, fixture.path()).unwrap();
    let storage = fixture.path().join("private");
    let start = Barrier::new(2);
    let save = |configuration| {
      start.wait();
      set(&storage, identity.clone(), 0, configuration)
    };
    let (first, second) = std::thread::scope(|scope| {
      let first = scope.spawn(|| save(managed(&["review"])));
      let second = scope.spawn(|| save(ZCodeSubagentConfiguration::BuiltInOnly));
      (first.join().unwrap(), second.join().unwrap())
    });
    let winner = match (first, second) {
      (Ok(winner), Err(loser)) | (Err(loser), Ok(winner)) => {
        assert_eq!(loser.kind, ErrorKind::Conflict);
        winner
      }
      _ => panic!("one ZCode configuration update should win"),
    };
    let saved = load(&storage, &identity).unwrap();
    assert_eq!(winner.revision, 1);
    assert_eq!(winner.configuration, saved.configuration);
    assert_eq!(saved.revision, 1);
  }
}
