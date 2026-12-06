//! Validated Grok Build Markdown subagent definitions.

use serde::{Deserialize, Serialize};
use std::{
  fmt, io,
  path::{Path, PathBuf},
};

pub const SESSION_SUBAGENT_PLUGIN_NAME: &str = "tokn-session";
const MAX_DEFINITIONS: usize = 32;
const MAX_DEFINITIONS_BYTES: usize = 256 * 1024;
// Leave room for the separately bounded MCP settings and indentation in the
// shared private configuration file.
const MAX_ENCODED_DEFINITIONS_BYTES: usize = 384 * 1024;
const MAX_DEFINITION_BYTES: usize = 64 * 1024;
const MAX_SELECTOR_COUNT: usize = 128;
const MAX_SELECTOR_BYTES: usize = 256;

/// A validation failure in a typed Grok subagent definition.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SubagentError(&'static str);

impl fmt::Display for SubagentError {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter.write_str(self.0)
  }
}

impl std::error::Error for SubagentError {}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GrokPromptMode {
  #[default]
  Extend,
  Full,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GrokMcpInheritance {
  #[default]
  All,
  None,
  Named(Vec<String>),
  Except(Vec<String>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GrokBuiltinSubagent {
  GeneralPurpose,
  Explore,
  Plan,
}

impl GrokBuiltinSubagent {
  pub fn name(self) -> &'static str {
    match self {
      Self::GeneralPurpose => "general-purpose",
      Self::Explore => "explore",
      Self::Plan => "plan",
    }
  }
}

/// A named Grok subagent definition. The project renderer can specialize a
/// built-in, and managed session packages use custom definitions under
/// their own namespace. Grok applies native trust and tool restrictions.
#[derive(Clone, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GrokSubagent {
  name: String,
  builtin_override: Option<GrokBuiltinSubagent>,
  pub description: String,
  pub prompt: String,
  #[serde(default)]
  pub prompt_mode: GrokPromptMode,
  /// `None` inherits the native toolset. When present, the list must contain
  /// at least one selector. Grok interprets selectors against its tools.
  pub allow_tools: Option<Vec<String>>,
  /// Provider tool selectors excluded from this agent's configured toolset.
  #[serde(default)]
  pub deny_tools: Vec<String>,
  #[serde(default)]
  pub mcp_inheritance: GrokMcpInheritance,
}

impl fmt::Debug for GrokSubagent {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    let name = if valid_name(&self.name) {
      &self.name
    } else {
      "<invalid name>"
    };
    formatter
      .debug_struct("GrokSubagent")
      .field("name", &name)
      .finish_non_exhaustive()
  }
}

impl GrokSubagent {
  pub fn new(
    name: impl Into<String>,
    description: impl Into<String>,
    prompt: impl Into<String>,
  ) -> Result<Self, SubagentError> {
    let name = name.into();
    if !valid_name(&name) {
      return Err(SubagentError(
        "Use a portable Grok subagent name of up to 64 lowercase letters, digits and hyphens.",
      ));
    }
    Ok(Self::definition(name, description.into(), prompt.into()))
  }

  /// Customize a built-in subagent in one project. Explore and Plan retain
  /// their native inspection tools and plan permission mode.
  /// Use `new` with the built-in name for an explicitly custom toolset.
  pub fn override_builtin(
    builtin: GrokBuiltinSubagent,
    description: impl Into<String>,
    prompt: impl Into<String>,
  ) -> Self {
    let mut definition = Self::definition(builtin.name().into(), description.into(), prompt.into());
    definition.builtin_override = Some(builtin);
    definition
  }

  fn definition(name: String, description: String, prompt: String) -> Self {
    Self {
      name,
      builtin_override: None,
      description,
      prompt,
      prompt_mode: GrokPromptMode::Extend,
      allow_tools: None,
      deny_tools: Vec::new(),
      mcp_inheritance: GrokMcpInheritance::All,
    }
  }

  pub fn name(&self) -> &str {
    &self.name
  }

  /// Render one relative project path and its exact Markdown contents.
  /// Review the artifact before applying it to the intended Git checkout.
  pub fn render(&self) -> Result<GrokSubagentArtifact, SubagentError> {
    if !valid_name(&self.name) {
      return Err(SubagentError(
        "Use a portable Grok subagent name of up to 64 lowercase letters, digits and hyphens.",
      ));
    }
    if self.builtin_override.is_some_and(|builtin| builtin.name() != self.name) {
      return Err(SubagentError(
        "The Grok subagent name must match its built-in definition.",
      ));
    }
    if self.description.trim().is_empty() || self.prompt.trim().is_empty() {
      return Err(SubagentError("Provide a description and prompt for the Grok subagent."));
    }
    if self.description.len().saturating_add(self.prompt.len()) > MAX_DEFINITION_BYTES {
      return Err(SubagentError("The Grok subagent definition exceeds 64 KiB."));
    }
    if let Some(tools) = &self.allow_tools {
      if tools.is_empty() {
        return Err(SubagentError(
          "Provide at least one tool selector for an explicit Grok allowlist.",
        ));
      }
      validate_selectors(tools)?;
    }
    validate_selectors(&self.deny_tools)?;
    if let GrokMcpInheritance::Named(servers) | GrokMcpInheritance::Except(servers) = &self.mcp_inheritance {
      validate_selectors(servers)?;
    }

    let frontmatter = Frontmatter {
      name: &self.name,
      description: &self.description,
      prompt_mode: self.prompt_mode,
      tools: self.allow_tools.as_deref(),
      disallowed_tools: &self.deny_tools,
      mcp_inheritance: &self.mcp_inheritance,
      builtin_baseline: self.builtin_override.and_then(builtin_baseline),
    };
    // Grok's YAML parser accepts JSON flow syntax. Escape every Unicode
    // line-break character YAML could otherwise interpret inside a string.
    let json = serde_json::to_string_pretty(&frontmatter)
      .map_err(|_| SubagentError("Could not encode the Grok subagent definition."))?;
    let yaml = yaml_flow(&json);
    let markdown = format!("---\n{yaml}\n---\n\n{}\n", self.prompt.trim());
    if markdown.len() > MAX_DEFINITION_BYTES {
      return Err(SubagentError("The Grok subagent definition exceeds 64 KiB."));
    }
    Ok(GrokSubagentArtifact {
      relative_path: Path::new(".grok").join("agents").join(format!("{}.md", self.name)),
      markdown,
    })
  }
}

/// Validate one complete managed session package. Native names are unique
/// within the package and rendered in stable order.
pub fn validate_session_subagents(definitions: &[GrokSubagent]) -> Result<(), SubagentError> {
  render_session_subagents(definitions).map(|_| ())
}

/// Render the definitions for a single session package, ordered by name.
pub fn render_session_subagents(definitions: &[GrokSubagent]) -> Result<Vec<GrokSubagentArtifact>, SubagentError> {
  if definitions.len() > MAX_DEFINITIONS {
    return Err(SubagentError("Provide at most 32 Grok subagent definitions."));
  }
  if definitions
    .iter()
    .any(|definition| definition.builtin_override.is_some())
  {
    return Err(SubagentError(
      "Managed Grok session packages require custom subagents. Built-in overrides require a project artifact.",
    ));
  }
  serde_json::to_writer(EncodedSize::default(), definitions)
    .map_err(|_| SubagentError("The Grok session subagent definitions exceed 384 KiB when encoded."))?;
  let mut definitions: Vec<_> = definitions.iter().collect();
  definitions.sort_unstable_by(|left, right| left.name().cmp(right.name()));
  if definitions.windows(2).any(|pair| pair[0].name() == pair[1].name()) {
    return Err(SubagentError(
      "Grok subagent names must be unique within a session package.",
    ));
  }
  let mut total_bytes = 0;
  definitions
    .into_iter()
    .map(|definition| {
      let artifact = definition.render()?;
      total_bytes += artifact.markdown().len();
      if total_bytes > MAX_DEFINITIONS_BYTES {
        return Err(SubagentError("The Grok session subagent package exceeds 256 KiB."));
      }
      Ok(artifact)
    })
    .collect()
}

#[derive(Default)]
struct EncodedSize(usize);

impl io::Write for EncodedSize {
  fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
    self.0 += bytes.len();
    if self.0 > MAX_ENCODED_DEFINITIONS_BYTES {
      return Err(io::Error::other(
        "Grok session definitions exceed their encoded size limit",
      ));
    }
    Ok(bytes.len())
  }

  fn flush(&mut self) -> io::Result<()> {
    Ok(())
  }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Frontmatter<'a> {
  name: &'a str,
  description: &'a str,
  prompt_mode: GrokPromptMode,
  #[serde(skip_serializing_if = "Option::is_none")]
  tools: Option<&'a [String]>,
  #[serde(skip_serializing_if = "<[String]>::is_empty")]
  disallowed_tools: &'a [String],
  mcp_inheritance: &'a GrokMcpInheritance,
  #[serde(flatten)]
  builtin_baseline: Option<BuiltinBaseline>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BuiltinBaseline {
  tool_config: BuiltinToolConfig,
  permission_mode: &'static str,
  inherit_skills: bool,
}

#[derive(Serialize)]
struct BuiltinToolConfig {
  tools: &'static [BuiltinTool],
}

#[derive(Serialize)]
struct BuiltinTool {
  id: &'static str,
  kind: &'static str,
}

const READ_FILE: BuiltinTool = BuiltinTool {
  id: "GrokBuild:read_file",
  kind: "read",
};
const LIST_DIR: BuiltinTool = BuiltinTool {
  id: "GrokBuild:list_dir",
  kind: "list",
};
const GREP: BuiltinTool = BuiltinTool {
  id: "GrokBuild:grep",
  kind: "search",
};
const TODO_WRITE: BuiltinTool = BuiltinTool {
  id: "GrokBuild:todo_write",
  kind: "plan",
};

fn builtin_baseline(builtin: GrokBuiltinSubagent) -> Option<BuiltinBaseline> {
  // Project definitions shadow the entire built-in. Match Grok Build's
  // base inspection toolsets from xai-grok-agent, allowing Grok to add
  // the same session-dependent tools it adds to the native builtins.
  let tools: &'static [BuiltinTool] = match builtin {
    GrokBuiltinSubagent::Explore => &[READ_FILE, LIST_DIR, GREP],
    GrokBuiltinSubagent::Plan => &[READ_FILE, LIST_DIR, GREP, TODO_WRITE],
    GrokBuiltinSubagent::GeneralPurpose => return None,
  };
  Some(BuiltinBaseline {
    tool_config: BuiltinToolConfig { tools },
    permission_mode: "plan",
    inherit_skills: false,
  })
}

fn yaml_flow(json: &str) -> String {
  use std::fmt::Write;

  let mut yaml = String::with_capacity(json.len());
  for value in json.chars() {
    match value {
      '\u{7F}'..='\u{9F}' | '\u{2028}' | '\u{2029}' | '\u{FFFE}' | '\u{FFFF}' => {
        write!(yaml, "\\u{:04X}", u32::from(value)).expect("writing to a String cannot fail");
      }
      _ => yaml.push(value),
    }
  }
  yaml
}

fn valid_name(name: &str) -> bool {
  let bytes = name.as_bytes();
  bytes.len() <= 64
    && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
    && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
    && bytes.iter().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
    // Project artifacts also travel through Windows checkouts, where these
    // names remain reserved even with a Markdown extension.
    && !matches!(name, "con" | "prn" | "aux" | "nul")
    && !matches!(bytes, [b'c', b'o', b'm', b'1'..=b'9'] | [b'l', b'p', b't', b'1'..=b'9'])
}

fn validate_selectors(values: &[String]) -> Result<(), SubagentError> {
  if values.len() > MAX_SELECTOR_COUNT
    || values.iter().any(|name| {
      name.is_empty() || name.trim() != name || name.len() > MAX_SELECTOR_BYTES || name.chars().any(char::is_control)
    })
  {
    return Err(SubagentError(
      "Grok tool and MCP selectors must be nonempty, bounded names.",
    ));
  }
  Ok(())
}

/// A provider-native document preview. Rendering an artifact has no filesystem effects.
#[derive(Clone)]
pub struct GrokSubagentArtifact {
  relative_path: PathBuf,
  markdown: String,
}

impl GrokSubagentArtifact {
  pub fn relative_path(&self) -> &Path {
    &self.relative_path
  }

  pub fn markdown(&self) -> &str {
    &self.markdown
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::{Value, json};

  fn split_artifact(artifact: &GrokSubagentArtifact) -> (Value, &str) {
    let (frontmatter, body) = artifact
      .markdown()
      .strip_prefix("---\n")
      .unwrap()
      .split_once("\n---\n")
      .unwrap();
    (serde_json::from_str(frontmatter).unwrap(), body.trim())
  }

  #[test]
  fn builds_custom_and_builtin_project_artifacts() {
    let custom = GrokSubagent::new("review-2", "Explain a patch", "Focus on its visible behavior").unwrap();
    let rendered = custom.render().unwrap();
    assert_eq!(rendered.relative_path(), Path::new(".grok/agents/review-2.md"));
    let (header, prompt) = split_artifact(&rendered);
    assert_eq!(
      header,
      json!({
        "name": "review-2", "description": "Explain a patch", "promptMode": "extend", "mcpInheritance": "all"
      })
    );
    assert_eq!(prompt, "Focus on its visible behavior");

    for builtin in [
      GrokBuiltinSubagent::Explore,
      GrokBuiltinSubagent::Plan,
      GrokBuiltinSubagent::GeneralPurpose,
    ] {
      let definition = GrokSubagent::override_builtin(builtin, "Specialized", "Use project instructions");
      let artifact = definition.render().unwrap();
      assert_eq!(
        artifact.relative_path(),
        Path::new(".grok/agents").join(format!("{}.md", builtin.name()))
      );
      assert_eq!(split_artifact(&artifact).0["name"], builtin.name());
    }
  }

  #[test]
  fn preserves_builtin_inspection_baselines_and_custom_tool_selection() {
    for (builtin, tools) in [
      (
        GrokBuiltinSubagent::Explore,
        json!([
          {"id":"GrokBuild:read_file","kind":"read"},
          {"id":"GrokBuild:list_dir","kind":"list"},
          {"id":"GrokBuild:grep","kind":"search"},
        ]),
      ),
      (
        GrokBuiltinSubagent::Plan,
        json!([
          {"id":"GrokBuild:read_file","kind":"read"},
          {"id":"GrokBuild:list_dir","kind":"list"},
          {"id":"GrokBuild:grep","kind":"search"},
          {"id":"GrokBuild:todo_write","kind":"plan"},
        ]),
      ),
    ] {
      let mut definition = GrokSubagent::override_builtin(builtin, "Specialized", "Use project instructions");
      definition.allow_tools = Some(vec!["read_file".into()]);
      let artifact = definition.render().unwrap();
      let (header, _) = split_artifact(&artifact);
      assert_eq!(header["permissionMode"], "plan");
      assert_eq!(header["inheritSkills"], false);
      assert_eq!(header["toolConfig"]["tools"], tools);
      assert_eq!(header["tools"], json!(["read_file"]));

      let custom = GrokSubagent::new(builtin.name(), "Custom", "Use the app tools").unwrap();
      let artifact = custom.render().unwrap();
      let (header, _) = split_artifact(&artifact);
      assert!(header.get("toolConfig").is_none());
      assert!(header.get("permissionMode").is_none());
    }
  }

  #[test]
  fn preserves_native_controls_and_delimiter_like_text() {
    let mut agent = GrokSubagent::new("custom", "Description\n---\nsecond line\u{85}", "First\n---\nSecond").unwrap();
    agent.prompt_mode = GrokPromptMode::Full;
    agent.allow_tools = Some(vec!["Read".into(), "Agent(explore, plan)".into()]);
    agent.deny_tools = vec!["GrokBuild:web_fetch".into()];
    agent.mcp_inheritance = GrokMcpInheritance::Except(vec!["fixture".into()]);
    let rendered = agent.render().unwrap();
    let (header, body) = split_artifact(&rendered);
    assert_eq!(header["description"], agent.description);
    assert!(rendered.markdown().contains("\\u0085"));
    assert_eq!(header["promptMode"], "full");
    assert_eq!(header["tools"], json!(["Read", "Agent(explore, plan)"]));
    assert_eq!(header["disallowedTools"], json!(["GrokBuild:web_fetch"]));
    assert_eq!(header["mcpInheritance"], json!({"except":["fixture"]}));
    assert_eq!(body, agent.prompt);

    for (inheritance, native) in [
      (GrokMcpInheritance::None, json!("none")),
      (
        GrokMcpInheritance::Named(vec!["only-this".into()]),
        json!({"named":["only-this"]}),
      ),
    ] {
      agent.mcp_inheritance = inheritance;
      assert_eq!(split_artifact(&agent.render().unwrap()).0["mcpInheritance"], native);
    }
  }

  #[test]
  fn rejects_path_names_and_ambiguous_empty_allowlists() {
    for invalid in [
      "",
      "../escape",
      "sub/agent",
      "Con",
      "con",
      "com1",
      "-edge",
      "edge-",
      "a_b",
    ] {
      assert!(GrokSubagent::new(invalid, "description", "prompt").is_err());
    }
    let mut agent = GrokSubagent::new("custom", "description", "prompt").unwrap();
    agent.allow_tools = Some(Vec::new());
    assert!(agent.render().is_err());
    agent.allow_tools = Some(vec!["Read\nWrite".into()]);
    assert!(agent.render().is_err());
  }

  #[test]
  fn session_packages_accept_unique_custom_definitions_in_stable_order() {
    let explore = GrokSubagent::new("explore", "Description", "Read the code.").unwrap();
    let architect = GrokSubagent::new("architect", "Description", "Inspect the structure.").unwrap();
    let definitions = [explore.clone(), architect];
    let rendered = render_session_subagents(&definitions).unwrap();
    let names: Vec<_> = rendered
      .iter()
      .map(|artifact| artifact.relative_path().file_stem().unwrap())
      .collect();
    assert_eq!(names, ["architect", "explore"]);
    assert!(validate_session_subagents(&[explore.clone(), explore]).is_err());
    let project_override = GrokSubagent::override_builtin(GrokBuiltinSubagent::Explore, "Description", "Read.");
    assert!(project_override.render().is_ok());
    assert!(validate_session_subagents(&[project_override]).is_err());
  }

  #[test]
  fn session_packages_bound_encoded_data_even_when_rendering_trims_it() {
    let prompt = format!("{}Read the fixture.", " ".repeat(56 * 1024));
    let definitions: Vec<_> = (0..8)
      .map(|index| GrokSubagent::new(format!("agent-{index}"), "Inspect the fixture", &prompt).unwrap())
      .collect();
    assert!(
      definitions
        .iter()
        .all(|definition| definition.render().unwrap().markdown().len() < 512)
    );
    assert!(validate_session_subagents(&definitions[..6]).is_ok());
    assert_eq!(
      validate_session_subagents(&definitions).unwrap_err().to_string(),
      "The Grok session subagent definitions exceed 384 KiB when encoded."
    );
  }

  #[test]
  fn serialized_definitions_cannot_choose_a_path_or_untyped_native_options() {
    let definition = GrokSubagent::new("reviewer", "Private description", "Private prompt").unwrap();
    let debug = format!("{definition:?}");
    assert!(debug.contains("reviewer"));
    assert!(!debug.contains("Private"));
    let mut wire = serde_json::to_value(&definition).unwrap();
    wire["name"] = json!("../escape");
    let decoded = serde_json::from_value(wire.clone()).unwrap();
    assert!(validate_session_subagents(&[decoded]).is_err());
    wire["hooks"] = json!([]);
    assert!(serde_json::from_value::<GrokSubagent>(wire).is_err());
  }
}
