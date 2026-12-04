//! Project-scoped Grok Build subagent definitions.

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::Error;

const MAX_DEFINITION_BYTES: usize = 64 * 1024;
const MAX_SELECTOR_COUNT: usize = 128;
const MAX_SELECTOR_BYTES: usize = 256;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GrokPromptMode {
  #[default]
  Extend,
  Full,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GrokMcpInheritance {
  #[default]
  All,
  None,
  Named(Vec<String>),
  Except(Vec<String>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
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

/// A name-bound project subagent. Grok applies its own trust policy and
/// provider tool restrictions when it loads the definition.
#[derive(Clone)]
pub struct GrokSubagent {
  name: String,
  builtin_override: Option<GrokBuiltinSubagent>,
  pub description: String,
  pub prompt: String,
  pub prompt_mode: GrokPromptMode,
  /// `None` inherits the native toolset. When present, the list must contain
  /// at least one selector. Grok interprets selectors against its tools.
  pub allow_tools: Option<Vec<String>>,
  /// Provider tool selectors excluded from this agent's configured toolset.
  pub deny_tools: Vec<String>,
  pub mcp_inheritance: GrokMcpInheritance,
}

impl GrokSubagent {
  pub fn new(
    name: impl Into<String>,
    description: impl Into<String>,
    prompt: impl Into<String>,
  ) -> Result<Self, Error> {
    let name = name.into();
    if !valid_name(&name) {
      return Err(Error::InvalidRequest(
        "Use a portable Grok subagent name of up to 64 lowercase letters, digits and hyphens.".into(),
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
  pub fn render(&self) -> Result<GrokSubagentArtifact, Error> {
    if self.description.trim().is_empty() || self.prompt.trim().is_empty() {
      return Err(Error::InvalidRequest(
        "Provide a description and prompt for the Grok subagent.".into(),
      ));
    }
    if self.description.len().saturating_add(self.prompt.len()) > MAX_DEFINITION_BYTES {
      return Err(Error::InvalidRequest(
        "The Grok subagent definition exceeds 64 KiB.".into(),
      ));
    }
    if let Some(tools) = &self.allow_tools {
      if tools.is_empty() {
        return Err(Error::InvalidRequest(
          "Provide at least one tool selector for an explicit Grok allowlist.".into(),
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
    let json = serde_json::to_string_pretty(&frontmatter).map_err(|error| Error::InvalidRequest(error.to_string()))?;
    let yaml = yaml_flow(&json);
    let markdown = format!("---\n{yaml}\n---\n\n{}\n", self.prompt.trim());
    if markdown.len() > MAX_DEFINITION_BYTES {
      return Err(Error::InvalidRequest(
        "The Grok subagent definition exceeds 64 KiB.".into(),
      ));
    }
    Ok(GrokSubagentArtifact {
      relative_path: Path::new(".grok").join("agents").join(format!("{}.md", self.name)),
      markdown,
    })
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

fn validate_selectors(values: &[String]) -> Result<(), Error> {
  if values.len() > MAX_SELECTOR_COUNT
    || values.iter().any(|name| {
      name.is_empty() || name.trim() != name || name.len() > MAX_SELECTOR_BYTES || name.chars().any(char::is_control)
    })
  {
    return Err(Error::InvalidRequest(
      "Grok tool and MCP selectors must be nonempty, bounded names.".into(),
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
}
