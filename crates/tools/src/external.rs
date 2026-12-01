//! Optional host declarations for tools outside the built-in catalog.
use super::{ExternalEndpoint, ToolCopy, ToolEntry, ToolGroup, ToolId, ToolInventory, ToolSource};
use crate::discovery::LaunchIdentity;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use tokn_session_storage::{find_executables, read_private_json};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Declarations {
  #[serde(default)]
  commands: Vec<ExternalCommand>,
  #[serde(default)]
  endpoints: Vec<Endpoint>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExternalCommand {
  id: String,
  name: String,
  command: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Endpoint {
  name: String,
  url: String,
}

pub(super) fn append(path: &Path, inventory: &mut ToolInventory) -> Result<(), String> {
  let Some(declarations) = read_private_json::<Declarations>(path, 64 * 1024)? else {
    return Ok(());
  };
  let search_path = std::env::var_os("PATH");
  let mut identities = HashMap::<String, HashSet<LaunchIdentity>>::new();
  for declaration in declarations.commands {
    if declaration.id.is_empty()
      || declaration.name.trim().is_empty()
      || !declaration
        .id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
      return Err("An external tool declaration needs a name and a valid tool ID".into());
    }
    let command = declaration.command;
    if !command.is_absolute() && (command.file_name().is_none() || command.file_name() != Some(command.as_os_str())) {
      return Err("An external command must be an absolute path or a command name".into());
    }
    let known = inventory.tools.iter().position(|entry| entry.id == declaration.id);
    let entry = match known {
      Some(index) => &mut inventory.tools[index],
      None => {
        inventory.tools.push(ToolEntry {
          group: declaration
            .id
            .parse::<ToolId>()
            .map_or(ToolGroup::Common, ToolId::group),
          id: declaration.id,
          name: declaration.name,
          installable: false,
          install_changes_default: false,
          issue: None,
          copies: Vec::new(),
        });
        inventory.tools.last_mut().unwrap()
      }
    };
    let tool = entry.id.parse::<ToolId>().ok();
    let identities = identities.entry(entry.id.clone()).or_insert_with(|| {
      entry
        .copies
        .iter()
        .map(|copy| LaunchIdentity::new(&copy.path))
        .collect()
    });
    for path in find_executables(&command, search_path.as_deref()) {
      let identity = LaunchIdentity::new(&path);
      if !identities.contains(&identity) {
        let version = tool.and_then(|id| crate::versions::read(id, &identity.target));
        identities.insert(identity);
        entry.copies.push(ToolCopy {
          path,
          source: ToolSource::External,
          version,
          generation: None,
          ready: true,
          selected: false,
        });
      }
    }
  }
  for endpoint in declarations.endpoints {
    let mut url = url::Url::parse(&endpoint.url).map_err(|_| "Invalid external MCP endpoint URL")?;
    if !matches!(url.scheme(), "https" | "http") || url.host().is_none() || endpoint.name.trim().is_empty() {
      return Err("An external MCP endpoint requires a name and an HTTP(S) URL".into());
    }
    url.set_username("").map_err(|_| "Invalid external MCP endpoint")?;
    url.set_password(None).map_err(|_| "Invalid external MCP endpoint")?;
    url.set_fragment(None);
    url.set_query(None);
    inventory.endpoints.push(ExternalEndpoint {
      name: endpoint.name,
      url: url.to_string(),
    });
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[cfg(unix)]
  #[test]
  fn declarations_identify_package_versions_and_deduplicate_equivalent_launchers() {
    use std::{
      fs,
      os::unix::fs::{PermissionsExt, symlink},
    };
    let dir = tempfile::tempdir().unwrap();
    let package = dir.path().join("package");
    fs::create_dir(&package).unwrap();
    let target = package.join("index.js");
    fs::write(&target, "fixture CLI, never run").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(
      package.join("package.json"),
      r#"{"name":"@deepseek-ai/dsh","version":"1.2.3","bin":{"dsh":"index.js"}}"#,
    )
    .unwrap();
    let commands: Vec<_> = ["first/dsh", "second/dsh", "third/custom-name"]
      .into_iter()
      .map(|relative| {
        let path = dir.path().join(relative);
        fs::create_dir(path.parent().unwrap()).unwrap();
        symlink(&target, &path).unwrap();
        serde_json::json!({"id":"dsh","name":"DSH","command":path})
      })
      .collect();
    let cfg = dir.path().join("external.json");
    tokn_session_storage::update_private_json(&cfg, 65536, |_: Option<serde_json::Value>| {
      Ok(serde_json::json!({"commands":commands}))
    })
    .unwrap();
    let mut inventory = ToolInventory::default();
    append(&cfg, &mut inventory).unwrap();
    assert_eq!(inventory.tools[0].group, ToolGroup::Agents);
    let copies = &inventory.tools[0].copies;
    assert_eq!(copies.len(), 2);
    assert_eq!(copies[0].path, dir.path().join("first/dsh"));
    assert_eq!(copies[1].path, dir.path().join("third/custom-name"));
    assert!(copies.iter().all(|copy| copy.version.as_deref() == Some("1.2.3")));
  }

  #[test]
  fn host_config_shows_external_commands_and_strips_endpoint_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("external.json");
    let executable = std::env::current_exe().unwrap();
    let record = serde_json::json!({
      "commands":[{"id":"example", "name":"Example MCP", "command":executable}],
      "endpoints":[{"name":"Example service","url":"https://user:password@example.invalid/mcp?key=secret#fragment"}]
    });
    tokn_session_storage::update_private_json(&cfg, 65536, |_: Option<serde_json::Value>| Ok(record)).unwrap();
    let mut inventory = ToolInventory::default();
    append(&cfg, &mut inventory).unwrap();
    assert_eq!(inventory.tools[0].group, ToolGroup::Common);
    assert!(!inventory.tools[0].installable);
    assert_eq!(inventory.tools[0].copies[0].source, ToolSource::External);
    assert_eq!(inventory.tools[0].copies[0].path, executable);
    assert_eq!(inventory.endpoints[0].url, "https://example.invalid/mcp");
  }
}
