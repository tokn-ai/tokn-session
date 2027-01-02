use super::*;
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

/// Look only at real links and standalone inline code, never code blocks,
/// HTML, image alt text or the label inside another link.
pub(super) fn in_message(event: &AgentEvent) -> Vec<(MessageFileLink, FileTarget)> {
  let AgentEvent::Message(message) = event else {
    return Vec::new();
  };
  let text = &message.text;
  if event.is_hidden()
    || !matches!(message.role, Role::User | Role::Assistant)
    || text.len() > MAX_DETAIL_VALUE_BYTES
    || !text.contains([']', '`'])
  {
    return Vec::new();
  }
  let options =
    Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS | Options::ENABLE_FOOTNOTES;
  let mut links = Vec::new();
  let mut depth = 0;
  let mut previous_byte = 0;
  let mut previous_utf16 = 0;
  for (node, span) in Parser::new_ext(text, options).into_offset_iter() {
    let (destination, inline) = match node {
      Event::Start(Tag::Link { dest_url, .. }) if depth == 0 => {
        depth += 1;
        (dest_url, false)
      }
      Event::Start(Tag::Link { .. } | Tag::Image { .. }) => {
        depth += 1;
        continue;
      }
      Event::End(TagEnd::Link | TagEnd::Image) => {
        depth -= 1;
        continue;
      }
      Event::Code(code) if depth == 0 => (code, true),
      _ => continue,
    };
    let Some(target) = parse_target(&destination, inline) else {
      continue;
    };
    // Rust spans count UTF-8 bytes. React Markdown counts UTF-16 code units.
    let start = previous_utf16 + text[previous_byte..span.start].encode_utf16().count();
    let end = start + text[span.clone()].encode_utf16().count();
    previous_byte = span.end;
    previous_utf16 = end;
    let digest = Sha256::digest(destination.as_bytes());
    let file_id = format!("file.v1.{start}.{end}.{digest:x}");
    links.push((MessageFileLink { start, end, file_id }, target));
    if links.len() == 64 {
      break;
    }
  }
  links
}

fn positive(value: &str) -> Option<u32> {
  value.parse().ok().filter(|n| *n > 0)
}

/// Recognize the locations emitted by agents, editors and GitHub.
fn location(value: &str) -> Option<(&str, Option<u32>, Option<u32>)> {
  if let Some((path, anchor)) = value.split_once('#') {
    let anchor = anchor.strip_prefix('L')?;
    let (first, last) = anchor.split_once('-').unwrap_or((anchor, anchor));
    let line = positive(first)?;
    let end = positive(last.strip_prefix('L').unwrap_or(last))?;
    return (line <= end).then_some((path, Some(line), Some(end)));
  }
  if let Some((path, last)) = value.rsplit_once(':')
    && let Some(number) = positive(last)
  {
    // A trailing column is optional. The preview highlights the entire line.
    if let Some((path, first)) = path.rsplit_once(':')
      && let Some(line) = positive(first)
    {
      return Some((path, Some(line), Some(line)));
    }
    return Some((path, Some(number), Some(number)));
  }
  Some((value, None, None))
}

/// A structured read, write or edit is already a file reference. Its path is
/// literal, so URL escapes and Markdown location suffixes have no meaning.
pub(super) fn in_tool(summary: Option<&ToolSummary>) -> Option<(String, FileTarget)> {
  let path = match summary? {
    ToolSummary::FileRead { path } | ToolSummary::FileWrite { path, .. } | ToolSummary::FileEdit { path, .. } => {
      path.as_deref()?
    }
    _ => return None,
  };
  let target = FileTarget {
    path: local_path(path)?.to_owned(),
    line: None,
    end_line: None,
  };
  Some((format!("tool-file.v1.{:x}", Sha256::digest(path.as_bytes())), target))
}

fn parse_target(raw: &str, inline: bool) -> Option<FileTarget> {
  if raw.len() > 4096 || raw.contains('?') {
    return None;
  }
  let (value, line, end_line) = location(raw)?;
  // A bare scheme followed by a number is not a filename and line.
  if raw.contains(':') && !value.contains(['.', '/', '\\']) && !known_filename(value) {
    return None;
  }
  let path = if let Some(path) = value.strip_prefix("file://") {
    let local = path.strip_prefix("localhost").unwrap_or(path);
    if !local.starts_with('/') {
      return None;
    }
    tokn_session_core::decode_local_url_path(local)?
  } else if inline {
    value.to_owned()
  } else {
    tokn_session_core::decode_local_url_path(value)?
  };
  #[cfg(windows)]
  let path = path
    .strip_prefix('/')
    .filter(|s| s.as_bytes().get(1) == Some(&b':'))
    .unwrap_or(&path);
  let path = local_path(&path)?;
  if inline && !looks_like_file(path) {
    return None;
  }
  Some(FileTarget {
    path: path.to_owned(),
    line,
    end_line,
  })
}

fn local_path(spelling: &str) -> Option<&Path> {
  use std::path::{Component, Prefix};
  let path = Path::new(spelling);
  if spelling.len() > 4096
    || path.file_name().is_none()
    || spelling.starts_with("//")
    || spelling.starts_with("\\\\")
    || spelling.ends_with(['/', '\\'])
    || spelling.chars().any(char::is_control)
    || path.components().any(|part| match part {
      Component::ParentDir => true,
      Component::Normal(name) => name.to_string_lossy().contains([':', '\\']),
      Component::Prefix(prefix) => !matches!(prefix.kind(), Prefix::Disk(_)) || !path.is_absolute(),
      _ => false,
    })
  {
    return None;
  }
  Some(path)
}

fn known_filename(name: &str) -> bool {
  matches!(name, "Makefile" | "Dockerfile" | "README" | "LICENSE")
}

/// Be conservative about inline code. A command, version or field access
/// should not become a button. Explicit Markdown links need no extension.
fn looks_like_file(path: &Path) -> bool {
  const EXTENSIONS: &[&str] = &[
    "c", "cpp", "cs", "css", "csv", "gif", "go", "h", "hpp", "html", "java", "jpeg", "jpg", "js", "json", "jsonl",
    "jsx", "kt", "lock", "log", "md", "mdx", "mjs", "php", "png", "ps1", "py", "rb", "rs", "sh", "sql", "svelte",
    "svg", "swift", "toml", "ts", "tsx", "txt", "vue", "webp", "xml", "yaml", "yml",
  ];
  let spelling = path.to_string_lossy();
  if spelling.chars().any(char::is_whitespace)
    || spelling.contains(['<', '>', '|', '*', '(', ')', '=', '"', '\'', '{', '}', '$'])
  {
    return false;
  }
  if path.file_name().and_then(|s| s.to_str()).is_some_and(known_filename) {
    return true;
  }
  let Some(extension) = path.extension().and_then(|s| s.to_str()) else {
    return false;
  };
  extension.starts_with(|c: char| c.is_ascii_alphabetic())
    && (spelling.contains(['/', '\\']) || EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str()))
}
