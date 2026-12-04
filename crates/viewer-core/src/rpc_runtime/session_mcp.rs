//! Private configuration applied on new attachment of one native Grok session.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use tokn_grok_protocol::subagents::{GrokSubagent, validate_session_subagents};
use tokn_interaction_core::{ErrorKind, InteractionError, McpServer, validate_mcp_servers};
use tokn_session_storage::{read_private_json, update_private_json};

const MAX_BYTES: u64 = 1024 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Config {
  version: u8,
  native_id: String,
  history_path: PathBuf,
  #[serde(default)]
  revision: u64,
  servers: Vec<McpServer>,
  #[serde(default, skip_serializing_if = "Subagents::is_default")]
  subagents: Subagents,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Subagents {
  revision: u64,
  definitions: Vec<GrokSubagent>,
}

impl Subagents {
  fn is_default(&self) -> bool {
    self.revision == 0 && self.definitions.is_empty()
  }

  fn names(&self) -> Vec<String> {
    self
      .definitions
      .iter()
      .map(|definition| definition.name().into())
      .collect()
  }
}

#[derive(Default)]
pub(super) struct AttachmentConfiguration {
  pub servers: Option<Vec<McpServer>>,
  pub subagents: Vec<GrokSubagent>,
}

pub(crate) fn directory(daemon_directory: &Path) -> PathBuf {
  daemon_directory.join("grok-session-mcp")
}

fn record_path(directory: &Path, native_id: &str) -> PathBuf {
  let digest = Sha256::digest(native_id.as_bytes());
  directory.join(format!("{digest:x}.json"))
}

impl Config {
  fn empty(native_id: &str, history_path: &Path) -> Self {
    Self {
      version: 1,
      native_id: native_id.into(),
      history_path: history_path.into(),
      revision: 0,
      servers: Vec::new(),
      subagents: Subagents::default(),
    }
  }

  fn has_mcp(&self) -> bool {
    self.revision != 0 || !self.servers.is_empty()
  }

  fn verify(&self, native_id: &str, history_path: &Path) -> Result<(), String> {
    if self.version != 1
      || self.native_id != native_id
      || self.history_path != history_path
      || (!self.has_mcp() && self.subagents.is_default())
    {
      return Err("The private configuration belongs to a different Grok session or format".into());
    }
    validate_mcp_servers(&self.servers).map_err(|error| error.message)?;
    validate_session_subagents(&self.subagents.definitions).map_err(|error| error.to_string())?;
    if !self
      .subagents
      .definitions
      .windows(2)
      .all(|pair| pair[0].name() < pair[1].name())
    {
      return Err("The saved Grok subagent configuration has invalid ordering".into());
    }
    Ok(())
  }
}

fn read(directory: &Path, native_id: &str, history_path: &Path) -> Result<Option<Config>, String> {
  let current = read_private_json::<Config>(&record_path(directory, native_id), MAX_BYTES)?;
  if let Some(config) = &current {
    config.verify(native_id, history_path)?;
  }
  Ok(current)
}

pub(super) fn save_initial(
  directory: &Path,
  native_id: &str,
  history_path: &Path,
  servers: Vec<McpServer>,
  mut subagents: Vec<GrokSubagent>,
) -> Result<(), String> {
  subagents.sort_by(|left, right| left.name().cmp(right.name()));
  update_private_json::<Config>(&record_path(directory, native_id), MAX_BYTES, |existing| {
    if let Some(current) = existing {
      current.verify(native_id, history_path)?;
      if current.revision != 0
        || current.servers != servers
        || current.subagents.revision != 0
        || current.subagents.definitions != subagents
      {
        return Err("The Grok session already has a different private launch configuration".into());
      }
      return Ok(current);
    }
    let config = Config {
      servers,
      subagents: Subagents {
        revision: 0,
        definitions: subagents,
      },
      ..Config::empty(native_id, history_path)
    };
    config.verify(native_id, history_path)?;
    Ok(config)
  })
  .map(|_| ())
}

pub(super) fn load(directory: &Path, native_id: &str, history_path: &Path) -> Result<AttachmentConfiguration, String> {
  let Some(config) = read(directory, native_id, history_path)? else {
    return Ok(AttachmentConfiguration::default());
  };
  Ok(AttachmentConfiguration {
    servers: config.has_mcp().then_some(config.servers),
    subagents: config.subagents.definitions,
  })
}

pub(crate) fn status(directory: &Path, native_id: &str, history_path: &Path) -> Result<(u64, usize), InteractionError> {
  let current = read(directory, native_id, history_path)
    .map_err(|_| InteractionError::unavailable("The private Grok MCP configuration is unavailable"))?;
  let Some(current) = current else {
    return Ok((0, 0));
  };
  Ok((current.revision, current.servers.len()))
}

/// Compare the exact saved override, including the distinction between an
/// unset override and an explicit clear.
pub(crate) fn compare(
  directory: &Path,
  native_id: &str,
  history_path: &Path,
  servers: &[McpServer],
) -> Result<(u64, bool), InteractionError> {
  validate_mcp_servers(servers)?;
  let current = read(directory, native_id, history_path)
    .map_err(|_| InteractionError::unavailable("The private Grok MCP configuration is unavailable"))?;
  let Some(current) = current else {
    return Ok((0, false));
  };
  Ok((current.revision, current.has_mcp() && current.servers == servers))
}

pub(crate) fn set(
  directory: &Path,
  native_id: &str,
  history_path: &Path,
  expected_revision: u64,
  servers: Vec<McpServer>,
) -> Result<(u64, usize), InteractionError> {
  validate_mcp_servers(&servers)?;
  let mut conflict = false;
  let saved = update_private_json::<Config>(&record_path(directory, native_id), MAX_BYTES, |existing| {
    let mut current = if let Some(current) = existing {
      current.verify(native_id, history_path)?;
      if current.has_mcp() && current.servers == servers {
        // Retry after an ambiguous response only observes this exact value.
        return Ok(current);
      }
      current
    } else {
      Config::empty(native_id, history_path)
    };
    if current.revision != expected_revision {
      conflict = true;
      return Err("Grok MCP settings revision changed".into());
    }
    current.revision = current
      .revision
      .checked_add(1)
      .ok_or("Grok MCP settings revision exhausted")?;
    current.servers = servers;
    Ok(current)
  });
  if conflict {
    return Err(InteractionError::new(
      ErrorKind::Conflict,
      "The saved Grok MCP configuration changed. Refresh before saving new settings.",
    ));
  }
  let config = saved.map_err(|_| {
    InteractionError::uncertain(
      "Could not confirm the saved Grok MCP settings. Recheck the configuration before retrying.",
    )
  })?;
  Ok((config.revision, config.servers.len()))
}

pub(crate) fn subagent_status(
  directory: &Path,
  native_id: &str,
  history_path: &Path,
) -> Result<(u64, Vec<String>), InteractionError> {
  let current = read_subagents(directory, native_id, history_path)?;
  Ok((current.revision, current.names()))
}

pub(crate) fn compare_subagents(
  directory: &Path,
  native_id: &str,
  history_path: &Path,
  mut definitions: Vec<GrokSubagent>,
) -> Result<(u64, bool), InteractionError> {
  validate_subagents(&mut definitions)?;
  let current = read_subagents(directory, native_id, history_path)?;
  Ok((current.revision, current.definitions == definitions))
}

fn read_subagents(directory: &Path, native_id: &str, history_path: &Path) -> Result<Subagents, InteractionError> {
  read(directory, native_id, history_path)
    .map(|current| current.map(|config| config.subagents).unwrap_or_default())
    .map_err(|_| InteractionError::unavailable("The private Grok subagent configuration is unavailable"))
}

fn validate_subagents(definitions: &mut [GrokSubagent]) -> Result<(), InteractionError> {
  validate_session_subagents(definitions).map_err(|error| InteractionError::invalid(error.to_string()))?;
  definitions.sort_by(|left, right| left.name().cmp(right.name()));
  Ok(())
}

pub(crate) fn set_subagents(
  directory: &Path,
  native_id: &str,
  history_path: &Path,
  expected_revision: u64,
  mut definitions: Vec<GrokSubagent>,
) -> Result<(u64, Vec<String>), InteractionError> {
  validate_subagents(&mut definitions)?;
  let mut conflict = false;
  let saved = update_private_json::<Config>(&record_path(directory, native_id), MAX_BYTES, |existing| {
    let mut current = if let Some(current) = existing {
      current.verify(native_id, history_path)?;
      current
    } else {
      Config::empty(native_id, history_path)
    };
    if current.subagents.revision != expected_revision {
      conflict = true;
      return Err("Grok subagent configuration revision changed".into());
    }
    current.subagents = Subagents {
      revision: expected_revision
        .checked_add(1)
        .ok_or("Grok subagent revision exhausted")?,
      definitions,
    };
    Ok(current)
  });
  if conflict {
    return Err(InteractionError::new(
      ErrorKind::Conflict,
      "The saved Grok subagent configuration changed. Refresh before saving new settings.",
    ));
  }
  let current = saved
    .map_err(|_| {
      InteractionError::uncertain(
        "Could not confirm the saved Grok subagent configuration. Compare it before retrying.",
      )
    })?
    .subagents;
  Ok((current.revision, current.names()))
}

#[cfg(test)]
mod tests {
  use super::*;
  use tokn_interaction_core::McpTransport;

  #[test]
  fn an_existing_grok_binding_is_exact_and_immutable() {
    let temporary = tempfile::tempdir().unwrap();
    let directory = temporary.path().join("tools");
    let history = temporary.path().join("project/session/updates.jsonl");
    let servers = vec![McpServer::stdio("workspace", "fixture-tools")];
    assert_eq!(load(&directory, "session-1", &history).unwrap().servers, None);
    save_initial(&directory, "session-1", &history, servers.clone(), Vec::new()).unwrap();
    save_initial(&directory, "session-1", &history, servers.clone(), Vec::new()).unwrap();
    assert!(
      save_initial(
        &directory,
        "session-1",
        &history,
        vec![McpServer::stdio("other", "fixture-tools")],
        Vec::new(),
      )
      .is_err()
    );
    assert!(load(&directory, "session-1", &history.with_file_name("another.jsonl")).is_err());
    assert_eq!(load(&directory, "session-2", &history).unwrap().servers, None);
    assert_eq!(load(&directory, "session-1", &history).unwrap().servers, Some(servers));
  }

  #[test]
  fn next_attachment_configuration_migrates_original_files_and_clears_durably() {
    let temporary = tempfile::tempdir().unwrap();
    let directory = temporary.path().join("tools");
    let history = temporary.path().join("project/session/updates.jsonl");
    let id = "session-1";
    let old = vec![McpServer::http("workspace", "https://localhost/initial")];
    assert_eq!(compare(&directory, id, &history, &old).unwrap(), (0, false));
    assert_eq!(compare(&directory, id, &history, &[]).unwrap(), (0, false));
    assert!(!directory.exists());
    let legacy = serde_json::json!({"version":1,"native_id":id,"history_path":history,"servers":old});
    update_private_json(
      &record_path(&directory, id),
      MAX_BYTES,
      |_: Option<serde_json::Value>| Ok(legacy),
    )
    .unwrap();
    assert_eq!(status(&directory, id, &history).unwrap(), (0, 1));
    assert_eq!(compare(&directory, id, &history, &old).unwrap(), (0, true));
    assert_eq!(
      compare(&directory, id, &history.with_file_name("other.jsonl"), &old)
        .unwrap_err()
        .kind,
      ErrorKind::Unavailable,
    );

    let new = vec![McpServer::http("workspace", "https://localhost/replacement")];
    assert_eq!(set(&directory, id, &history, 0, new.clone()).unwrap(), (1, 1));
    assert_eq!(compare(&directory, id, &history, &old).unwrap(), (1, false));
    assert_eq!(compare(&directory, id, &history, &new).unwrap(), (1, true));
    assert_eq!(set(&directory, id, &history, 0, new).unwrap(), (1, 1));
    assert_eq!(
      set(&directory, id, &history, 0, Vec::new()).unwrap_err().kind,
      ErrorKind::Conflict
    );
    assert_eq!(set(&directory, id, &history, 1, Vec::new()).unwrap(), (2, 0));
    assert_eq!(set(&directory, id, &history, 1, Vec::new()).unwrap(), (2, 0));
    assert_eq!(status(&directory, id, &history).unwrap(), (2, 0));
    assert_eq!(compare(&directory, id, &history, &[]).unwrap(), (2, true));
    assert_eq!(compare(&directory, id, &history, &old).unwrap(), (2, false));
    assert_eq!(load(&directory, id, &history).unwrap().servers, Some(Vec::new()));
    let saved = std::fs::read_to_string(record_path(&directory, id)).unwrap();
    assert!(!saved.contains("localhost"));
    assert!(save_initial(&directory, id, &history, old, Vec::new()).is_err());
  }

  #[test]
  fn mcp_comparison_checks_order_and_full_transport_without_rewriting_configuration() {
    let temporary = tempfile::tempdir().unwrap();
    let directory = temporary.path().join("private");
    let history = temporary.path().join("project/session/updates.jsonl");
    let id = "fixture-session";
    let http = McpServer {
      name: "remote".into(),
      transport: McpTransport::Http {
        url: "http://localhost/fixture".into(),
        headers: [("authorization".into(), "Bearer private-fixture".into())].into(),
      },
    };
    let stdio = McpServer {
      name: "local".into(),
      transport: McpTransport::Stdio {
        command: "fixture-tools".into(),
        args: vec!["--fixture".into()],
        env: [("FIXTURE_MODE".into(), "private-fixture".into())].into(),
      },
    };
    let saved = [http.clone(), stdio.clone()];
    set(&directory, id, &history, 0, saved.to_vec()).unwrap();
    let record = record_path(&directory, id);
    let bytes = std::fs::read(&record).unwrap();
    #[cfg(unix)]
    let previous_file = std::fs::File::open(&record).unwrap();

    assert_eq!(compare(&directory, id, &history, &saved).unwrap(), (1, true));
    assert_eq!(
      compare(&directory, id, &history, &[stdio.clone(), http.clone()]).unwrap(),
      (1, false)
    );
    let mut different_auth = http;
    let McpTransport::Http { headers, .. } = &mut different_auth.transport else {
      panic!("expected HTTP transport");
    };
    headers.insert("authorization".into(), "Bearer alternate-fixture".into());
    assert_eq!(
      compare(&directory, id, &history, &[different_auth, stdio.clone()]).unwrap(),
      (1, false)
    );
    let mut different_env = stdio;
    let McpTransport::Stdio { env, .. } = &mut different_env.transport else {
      panic!("expected stdio transport");
    };
    env.insert("FIXTURE_MODE".into(), "alternate-fixture".into());
    assert_eq!(
      compare(&directory, id, &history, &[saved[0].clone(), different_env]).unwrap(),
      (1, false)
    );
    assert_eq!(
      compare(&directory, id, &history, &[saved[0].clone(), saved[0].clone()])
        .unwrap_err()
        .kind,
      ErrorKind::InvalidRequest,
    );

    assert_eq!(std::fs::read(&record).unwrap(), bytes);
    #[cfg(unix)]
    {
      use std::os::unix::fs::MetadataExt;

      let previous = previous_file.metadata().unwrap();
      let observed = std::fs::metadata(&record).unwrap();
      assert_eq!((observed.dev(), observed.ino()), (previous.dev(), previous.ino()));
    }
  }

  #[test]
  fn a_saved_subagent_replacement_preserves_mcp_and_exact_session_identity() {
    let temporary = tempfile::tempdir().unwrap();
    let directory = temporary.path().join("private");
    let history = temporary.path().join("project/session/updates.jsonl");
    let id = "fixture-session";
    let servers = vec![McpServer::stdio("workspace", "fixture-tools")];
    let alpha = GrokSubagent::new("alpha", "Review", "Use the initial private instructions").unwrap();
    let beta = GrokSubagent::new("beta", "Check", "Review the fixture").unwrap();
    let original = vec![beta.clone(), alpha.clone()];
    save_initial(&directory, id, &history, servers.clone(), original.clone()).unwrap();
    assert_eq!(
      subagent_status(&directory, id, &history).unwrap(),
      (0, vec!["alpha".to_owned(), "beta".to_owned()])
    );
    assert_eq!(
      compare_subagents(&directory, id, &history, original).unwrap(),
      (0, true)
    );
    assert!(subagent_status(&directory, id, &history.with_file_name("other.jsonl")).is_err());
    assert_eq!(
      subagent_status(&directory, "another-session", &history).unwrap(),
      (0, Vec::<String>::new())
    );

    let mut updated = alpha;
    updated.prompt = "Use the revised instructions".into();
    assert_eq!(
      set_subagents(&directory, id, &history, 0, vec![updated.clone()]).unwrap(),
      (1, vec!["alpha".to_owned()])
    );
    assert_eq!(
      set_subagents(&directory, id, &history, 0, vec![updated.clone()])
        .unwrap_err()
        .kind,
      ErrorKind::Conflict,
    );
    assert_eq!(
      compare_subagents(&directory, id, &history, vec![beta]).unwrap(),
      (1, false)
    );
    let attach = load(&directory, id, &history).unwrap();
    assert_eq!(attach.servers, Some(servers.clone()));
    assert_eq!(attach.subagents, vec![updated]);
    assert_eq!(status(&directory, id, &history).unwrap(), (0, 1));

    assert_eq!(
      set_subagents(&directory, id, &history, 1, Vec::new()).unwrap(),
      (2, Vec::<String>::new())
    );
    assert_eq!(
      compare_subagents(&directory, id, &history, Vec::new()).unwrap(),
      (2, true)
    );
    let attach = load(&directory, id, &history).unwrap();
    assert_eq!(attach.servers, Some(servers));
    assert!(attach.subagents.is_empty());
    assert!(!history.parent().unwrap().exists());
  }

  #[test]
  fn subagent_only_configuration_does_not_set_an_empty_mcp_override() {
    let temporary = tempfile::tempdir().unwrap();
    let directory = temporary.path().join("private");
    let history = temporary.path().join("project/session/updates.jsonl");
    let id = "fixture-session";
    let definition = GrokSubagent::new("review", "Review", "Review the fixture").unwrap();
    let duplicate = vec![definition.clone(), definition.clone()];
    assert!(save_initial(&directory, id, &history, Vec::new(), duplicate).is_err());
    assert!(!record_path(&directory, id).exists());
    save_initial(&directory, id, &history, Vec::new(), vec![definition.clone()]).unwrap();
    let attach = load(&directory, id, &history).unwrap();
    assert_eq!(attach.servers, None);
    assert_eq!(compare(&directory, id, &history, &[]).unwrap(), (0, false));
    assert_eq!(attach.subagents, vec![definition.clone()]);
    assert_eq!(set(&directory, id, &history, 0, Vec::new()).unwrap(), (1, 0));
    let attach = load(&directory, id, &history).unwrap();
    assert_eq!(attach.servers, Some(Vec::new()));
    assert_eq!(compare(&directory, id, &history, &[]).unwrap(), (1, true));
    assert_eq!(attach.subagents, vec![definition]);
  }
}
