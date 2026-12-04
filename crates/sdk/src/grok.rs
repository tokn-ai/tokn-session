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

  /// Specify a replacement definition for this built-in name in one project.
  pub fn override_builtin(
    builtin: GrokBuiltinSubagent,
    description: impl Into<String>,
    prompt: impl Into<String>,
  ) -> Self {
    Self::definition(builtin.name().into(), description.into(), prompt.into())
  }

  fn definition(name: String, description: String, prompt: String) -> Self {
    Self {
      name,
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
