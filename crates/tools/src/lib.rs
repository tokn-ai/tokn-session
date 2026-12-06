//! Passive host tool discovery and generation-scoped management of private installations.
pub mod discovery;
mod external;
mod fetch;
mod store;
mod versions;

use serde::{Deserialize, Serialize};
use std::{path::PathBuf, str::FromStr};
use tokn_session_storage::SessionPaths;

pub use discovery::{discover, launch_path};
pub use store::{InstalledTool, ToolLease, ToolStore};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolGroup {
  Tokn,
  Agents,
  Common,
}

impl ToolGroup {
  pub const ALL: [Self; 3] = [Self::Tokn, Self::Agents, Self::Common];

  pub const fn label(self) -> &'static str {
    match self {
      Self::Tokn => "Tokn",
      Self::Agents => "Agents",
      Self::Common => "Common tools",
    }
  }
}

// Keep group, wire ID, executable name and provider override together. A registered
// external utility can appear in the inventory without an installation recipe.
macro_rules! tool_catalog {
  ($( $variant:ident => ($group:ident, $id:literal, $label:literal, $command:literal, $override:expr) ),+ $(,)?) => {
    #[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Deserialize, Serialize)]
    pub enum ToolId {
      $(#[serde(rename = $id)] $variant),+
    }

    impl ToolId {
      pub const ALL: &'static [Self] = &[$(Self::$variant),+];
      pub const fn group(self) -> ToolGroup { match self { $(Self::$variant => ToolGroup::$group),+ } }
      pub const fn as_str(self) -> &'static str { match self { $(Self::$variant => $id),+ } }
      pub const fn name(self) -> &'static str { match self { $(Self::$variant => $label),+ } }
      pub const fn command(self) -> &'static str { match self { $(Self::$variant => $command),+ } }
      pub const fn override_key(self) -> Option<&'static str> { match self { $(Self::$variant => $override),+ } }
    }
  }
}

tool_catalog! {
  ToknSession => (Tokn, "tokn-session", "Tokn Session", "tokn-session", None),
  ToknRelay => (Tokn, "tokn-session-relay", "Tokn Session Relay", "tokn-session-relay", None),
  Codex => (Agents, "codex", "Codex", "codex", Some(tokn_codex_adapter::executable::EXECUTABLE_OVERRIDE)),
  OpenCode => (Agents, "opencode", "OpenCode", "opencode", Some("TOKN_SESSION_OPENCODE_EXECUTABLE")),
  Pi => (Agents, "pi", "Pi", "pi", Some("TOKN_SESSION_PI_EXECUTABLE")),
  Dsh => (Agents, "dsh", "DSH", "dsh", Some("TOKN_SESSION_DSH_EXECUTABLE")),
  ZCode => (Agents, "zcode", "ZCode", "zcode", Some("TOKN_SESSION_ZCODE_EXECUTABLE")),
  Grok => (Agents, "grok", "Grok Build", "grok", Some("TOKN_SESSION_GROK_EXECUTABLE")),
  Qoder => (Agents, "qoder", "Qoder", "qodercli", Some("TOKN_SESSION_QODER_EXECUTABLE")),
  Node => (Common, "node", "Node.js", "node", None),
  Npm => (Common, "npm", "npm", "npm", None),
  Git => (Common, "git", "Git", "git", None),
  Ripgrep => (Common, "ripgrep", "ripgrep", "rg", None),
}

impl FromStr for ToolId {
  type Err = String;
  fn from_str(id: &str) -> Result<Self, String> {
    Self::ALL
      .iter()
      .copied()
      .find(|tool| tool.as_str() == id)
      .ok_or_else(|| format!("Unknown catalog tool '{id}'"))
  }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolSource {
  Bundled,
  ToknInstalled,
  External,
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct ToolCopy {
  pub source: ToolSource,
  pub path: PathBuf,
  pub version: Option<String>,
  pub generation: Option<String>,
  pub ready: bool,
  pub selected: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolEntry {
  pub id: String,
  pub name: String,
  pub group: ToolGroup,
  pub installable: bool,
  /// Installing a Tokn copy would replace the current default for automatic launches.
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub install_changes_default: bool,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub issue: Option<String>,
  pub copies: Vec<ToolCopy>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalEndpoint {
  pub name: String,
  pub url: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ToolInventory {
  pub tools: Vec<ToolEntry>,
  pub endpoints: Vec<ExternalEndpoint>,
}

impl ToolStore {
  pub fn for_host() -> Result<Self, String> {
    Ok(Self::new(SessionPaths::discover()?.tools_dir()))
  }
}

/// Only classify resources shipped inside Tokn's package as bundled. Portable
/// and development builds without packaged resources have no bundled copies.
pub fn bundled_tool_dir() -> Option<PathBuf> {
  let executable = std::env::current_exe().ok()?;
  let directory = executable.parent()?;
  #[cfg(target_os = "macos")]
  {
    const APP: &str = "Tokn Sessions.app/Contents";
    let mut bundles = vec![PathBuf::from("/Applications").join(APP)];
    if let Some(home) = dirs::home_dir() {
      bundles.push(home.join("Applications").join(APP));
    }
    if directory.file_name().is_some_and(|name| name == "MacOS")
      && let Some(contents) = directory.parent()
    {
      bundles.insert(0, contents.to_owned());
    }
    bundles
      .into_iter()
      .filter(|contents| contents.join("MacOS/tokn-session-viewer").is_file())
      .map(|contents| contents.join("Resources/tools"))
      .find(|tools| tools.is_dir())
  }
  #[cfg(windows)]
  {
    // Tauri's default current-user NSIS installer uses LOCALAPPDATA/productName.
    let installed = dirs::data_local_dir().map(|base| base.join("Tokn Sessions"));
    std::iter::once(directory.to_owned())
      .chain(installed)
      .filter(|root| root.join("tokn-session-viewer.exe").is_file())
      .map(|root| root.join("tools"))
      .find(|tools| tools.is_dir())
  }
  #[cfg(all(not(target_os = "macos"), not(windows)))]
  {
    // Tauri installs Linux resources at lib/<productName> under the installation prefix.
    let relative = std::path::Path::new("lib/Tokn Sessions/tools");
    [
      directory.parent()?.join(relative),
      std::path::Path::new("/usr").join(relative),
    ]
    .into_iter()
    .find(|tools| tools.is_dir())
  }
}

pub fn host_inventory(configured: &[(ToolId, PathBuf)]) -> Result<ToolInventory, String> {
  let paths = SessionPaths::discover()?;
  let mut inventory = discover(
    &ToolStore::new(paths.tools_dir()),
    bundled_tool_dir().as_deref(),
    configured,
  );
  external::append(&paths.root().join("external-tools.json"), &mut inventory)?;
  Ok(inventory)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstallRequest {
  pub tool: ToolId,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstalledCopyRequest {
  pub tool: ToolId,
  pub source: ToolSource,
  pub generation: String,
}

impl InstalledCopyRequest {
  fn validate(&self) -> Result<(), String> {
    if self.source != ToolSource::ToknInstalled {
      return Err("Only copies installed by Tokn can be updated or removed".into());
    }
    Ok(())
  }
  pub async fn update(self, store: &ToolStore) -> Result<(), String> {
    self.validate()?;
    store.update(self.tool, &self.generation).await
  }
  pub fn remove(self, store: &ToolStore) -> Result<(), String> {
    self.validate()?;
    store.remove(self.tool, &self.generation)
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  #[tokio::test]
  async fn local_commands_reject_read_only_sources_and_arbitrary_path_targets() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("tools");
    let store = ToolStore::new(root.clone());
    for source in ["external", "bundled"] {
      let payload = json!({ "tool": "codex", "generation": "current", "source": source });
      let request: InstalledCopyRequest = serde_json::from_value(payload.clone()).unwrap();
      assert!(request.update(&store).await.unwrap_err().contains("installed by Tokn"));
      let request: InstalledCopyRequest = serde_json::from_value(payload).unwrap();
      assert!(request.remove(&store).unwrap_err().contains("installed by Tokn"));
    }
    assert!(
      serde_json::from_value::<InstalledCopyRequest>(json!({
        "tool":"codex","source":"tokn_installed","generation":"current","path":directory.path()
      }))
      .is_err()
    );
    assert!(
      serde_json::from_value::<InstallRequest>(json!({
        "tool":"../external"
      }))
      .is_err()
    );
    assert!(!root.exists());
  }
}
