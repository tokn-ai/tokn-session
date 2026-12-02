use std::borrow::Cow;
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tokn_session_tools::{ToolId, ToolLease, ToolStore, bundled_tool_dir, launch_path};

use crate::Source;

pub struct CreateSessionRequest {
  pub source: Source,
  pub executor: Option<String>,
  pub cwd: Option<PathBuf>,
  pub prompt: String,
}

pub struct AppendSessionRequest {
  pub source: Source,
  pub executor: Option<String>,
  pub cwd: Option<PathBuf>,
  pub action: AppendAction,
}

pub enum AppendAction {
  Continue { prompt: String },
  Session { session_id: String, prompt: String },
}

struct PrintSessionRequest {
  source: Source,
  executor: Option<String>,
  cwd: Option<PathBuf>,
  action: PrintAction,
}

enum PrintAction {
  Create { prompt: String },
  Continue { prompt: String },
  Session { session_id: String, prompt: String },
}

#[derive(Debug, PartialEq, Eq)]
enum ExecutorInput {
  Inherit,
  Prompt,
  CreateDash,
}

impl ExecutorInput {
  fn prompt(self, action: &PrintAction) -> Result<Option<Cow<'_, str>>, String> {
    match self {
      Self::Inherit => Ok(None),
      Self::Prompt => Ok(Some(Cow::Borrowed(action_prompt(action)))),
      Self::CreateDash => {
        let mut stdin = std::io::stdin().lock();
        if stdin.is_terminal() {
          return Ok(Some(Cow::Borrowed("-")));
        }
        let mut bytes = Vec::new();
        stdin
          .read_to_end(&mut bytes)
          .map_err(|err| format!("failed to read Codex prompt context from stdin: {err}"))?;
        let context = decode_codex_stdin_context(&bytes)?;
        if context.trim().is_empty() {
          return Ok(Some(Cow::Borrowed("-")));
        }
        let newline = if context.ends_with('\n') { "" } else { "\n" };
        Ok(Some(Cow::Owned(format!("-\n\n<stdin>\n{context}{newline}</stdin>"))))
      }
    }
  }
}

// Match Codex's native encodings when Tokn has to assemble the dash prompt.
fn decode_codex_stdin_context(bytes: &[u8]) -> Result<Cow<'_, str>, String> {
  let invalid = || "Codex stdin context must be valid UTF-8 or UTF-16 with a byte-order mark".to_owned();
  let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
  if bytes.starts_with(&[0xff, 0xfe, 0, 0]) || bytes.starts_with(&[0, 0, 0xfe, 0xff]) {
    return Err(invalid());
  }
  let decode_unit = if bytes.starts_with(&[0xff, 0xfe]) {
    u16::from_le_bytes
  } else if bytes.starts_with(&[0xfe, 0xff]) {
    u16::from_be_bytes
  } else {
    return std::str::from_utf8(bytes).map(Cow::Borrowed).map_err(|_| invalid());
  };
  let (units, remainder) = bytes[2..].as_chunks();
  if !remainder.is_empty() {
    return Err(invalid());
  }
  char::decode_utf16(units.iter().copied().map(decode_unit))
    .collect::<Result<String, _>>()
    .map(Cow::Owned)
    .map_err(|_| invalid())
}

impl From<AppendAction> for PrintAction {
  fn from(action: AppendAction) -> Self {
    match action {
      AppendAction::Continue { prompt } => Self::Continue { prompt },
      AppendAction::Session { session_id, prompt } => Self::Session { session_id, prompt },
    }
  }
}

pub(crate) fn create_session(request: CreateSessionRequest) -> Result<(), String> {
  run_print_session(PrintSessionRequest {
    source: request.source,
    executor: request.executor,
    cwd: request.cwd,
    action: PrintAction::Create { prompt: request.prompt },
  })
}

pub(crate) fn append_session(request: AppendSessionRequest) -> Result<(), String> {
  run_print_session(PrintSessionRequest {
    source: request.source,
    executor: request.executor,
    cwd: request.cwd,
    action: request.action.into(),
  })
}

fn run_print_session(request: PrintSessionRequest) -> Result<(), String> {
  if request.source == Source::Qoder {
    return qoder::run(request);
  }
  if request.source == Source::Grok {
    return grok::run(request);
  }
  if matches!(request.source, Source::Dsh | Source::WorkBuddy) {
    return Err(format!(
      "{} currently supports historical list/show/resume only; create/append are not implemented",
      request.source.as_str()
    ));
  }
  let executor = request.executor.or_else(|| executor_from_env(request.source));
  let tool: ToolId = request.source.as_str().parse()?;
  let store = ToolStore::for_host()?;
  let (mut command, input) = executor_command(request.source, executor.as_deref(), &request.action, tool, &store)?;
  let _lease = executor_lease(&store, tool, Path::new(command.get_program()), request.cwd.as_deref())?;
  if let Some(cwd) = request.cwd {
    command.current_dir(cwd);
  }

  let stdin_prompt = input.prompt(&request.action)?;
  let program = command.get_program().to_string_lossy().into_owned();
  let mut child = command
    .stdin(if stdin_prompt.is_some() {
      Stdio::piped()
    } else {
      Stdio::inherit()
    })
    .stdout(Stdio::inherit())
    .stderr(Stdio::inherit())
    .spawn()
    .map_err(|err| format!("failed to run executor `{program}`: {err}"))?;

  let prompt_result = stdin_prompt.map_or(Ok(()), |prompt| {
    child
      .stdin
      .take()
      .ok_or_else(|| "Codex executor stdin is unavailable".to_owned())?
      .write_all(prompt.as_bytes())
      .map_err(|err| format!("failed to send the prompt to the Codex executor: {err}"))
  });
  let status = child
    .wait()
    .map_err(|err| format!("failed to wait for executor `{program}`: {err}"))?;
  if status.success() {
    return prompt_result;
  }

  Err(format!(
    "executor `{program}` exited with {}",
    status
      .code()
      .map(|code| code.to_string())
      .unwrap_or_else(|| "signal".to_string())
  ))
}

/// An explicit executor may be a PATH shim pointing at a Tokn installation.
/// Resolve its location for ownership, keeping the invoked spelling for spawn.
fn executor_lease(
  store: &ToolStore,
  tool: ToolId,
  program: &Path,
  cwd: Option<&Path>,
) -> Result<Option<ToolLease>, String> {
  let path = if program.is_absolute() {
    program.to_owned()
  } else if program.components().count() == 1 {
    let Some(path) = tokn_session_storage::find_executable(program, std::env::var_os("PATH").as_deref()) else {
      return Ok(None);
    };
    path
  } else {
    std::env::current_dir()
      .map_err(|error| error.to_string())?
      .join(cwd.unwrap_or(Path::new(".")))
      .join(program)
  };
  store.acquire(tool, &path)
}

fn print_args(source: Source, action: &PrintAction) -> Result<(Vec<String>, ExecutorInput), String> {
  let args = match source {
    Source::Dsh => return Err("dsh create/append are not implemented".into()),
    Source::Pi => pi_print_args(action),
    Source::Codex => return codex_print_args(action),
    Source::OpenCode => opencode_print_args(action),
    Source::WorkBuddy => return Err("workbuddy create/append are not implemented".into()),
    Source::ZCode => zcode_print_args(action)?,
    Source::Qoder => return Err("qoder create/append use ACP rather than print arguments".into()),
    Source::Grok => return Err("grok create/append use ACP rather than print arguments".into()),
  };
  Ok((args, ExecutorInput::Inherit))
}

fn opencode_print_args(action: &PrintAction) -> Vec<String> {
  let mut args = vec!["run".to_string(), "--format".to_string(), "json".to_string()];
  match action {
    PrintAction::Create { prompt } => args.push(prompt.clone()),
    PrintAction::Continue { prompt } => {
      args.push("--continue".to_string());
      args.push(prompt.clone());
    }
    PrintAction::Session { session_id, prompt } => {
      args.push("--session".to_string());
      args.push(session_id.clone());
      args.push(prompt.clone());
    }
  }
  args
}

fn zcode_print_args(action: &PrintAction) -> Result<Vec<String>, String> {
  let mut args = vec!["--output-format".to_string(), "stream-json".to_string()];
  match action {
    PrintAction::Create { .. } => {}
    PrintAction::Continue { .. } => args.push("--continue".to_string()),
    PrintAction::Session { session_id, .. } => {
      if session_id.trim().is_empty() {
        return Err("zcode requires a nonempty session ID to resume".to_string());
      }
      args.push(format!("--resume={session_id}"));
    }
  }
  args.push(format!("--prompt={}", action_prompt(action)));
  Ok(args)
}

fn codex_print_args(action: &PrintAction) -> Result<(Vec<String>, ExecutorInput), String> {
  let prompt = action_prompt(action);
  if prompt.trim().is_empty() {
    return Err("Codex requires a nonempty prompt".into());
  }
  let mut args = vec!["exec".to_owned(), "--json".to_owned()];
  match action {
    PrintAction::Create { .. } => {
      if prompt == "-" {
        args.push("-".into());
        // Codex interprets a positional dash as its stdin sentinel even after --.
        return Ok((args, ExecutorInput::CreateDash));
      }
      // Let Codex combine the literal positional prompt and any caller stdin.
      args.extend(["--".into(), prompt.into()]);
      return Ok((args, ExecutorInput::Inherit));
    }
    PrintAction::Continue { .. } => args.extend(["resume".to_owned(), "--last".to_owned()]),
    PrintAction::Session { session_id, .. } => {
      if session_id.trim().is_empty() || session_id.starts_with('-') {
        return Err("Codex requires a nonempty session ID that does not start with '-'".into());
      }
      args.extend(["resume".to_owned(), session_id.clone()]);
    }
  }
  // The prompt goes to native stdin so its text cannot select a flag or subcommand.
  args.push("-".into());
  Ok((args, ExecutorInput::Prompt))
}

fn pi_print_args(action: &PrintAction) -> Vec<String> {
  let mut args = vec!["--mode".to_string(), "json".to_string()];
  match action {
    PrintAction::Create { prompt } => {
      args.push("--print".to_string());
      args.push(prompt.clone());
    }
    PrintAction::Continue { prompt } => {
      args.push("--continue".to_string());
      args.push(prompt.clone());
    }
    PrintAction::Session { session_id, prompt } => {
      args.push("--session".to_string());
      args.push(session_id.clone());
      args.push(prompt.clone());
    }
  }
  args
}

fn executor_from_env(source: Source) -> Option<String> {
  let source_key = format!("TOKN_SESSION_{}_EXECUTOR", source.as_str().to_ascii_uppercase());
  std::env::var(source_key)
    .ok()
    .filter(|value| !value.trim().is_empty())
    .or_else(|| std::env::var("TOKN_SESSION_EXECUTOR").ok())
    .filter(|value| !value.trim().is_empty())
}

fn executor_required_error(source: Source) -> String {
  format!(
    "{} is unavailable. Install the tool or configure --executor or TOKN_SESSION_{}_EXECUTOR.",
    source.as_str(),
    source.as_str().to_ascii_uppercase()
  )
}

fn executor_command(
  source: Source,
  executor: Option<&str>,
  action: &PrintAction,
  tool: ToolId,
  store: &ToolStore,
) -> Result<(Command, ExecutorInput), String> {
  if let Some(executor) = executor {
    let (mut parts, input) = print_argv(source, executor, action)?;
    let mut command = Command::new(parts.remove(0));
    command.args(parts);
    return Ok((command, input));
  }
  let executable =
    launch_path(tool, store, bundled_tool_dir().as_deref())?.ok_or_else(|| executor_required_error(source))?;
  let (args, input) = print_args(source, action)?;
  let mut command = Command::new(executable);
  command.args(args);
  Ok((command, input))
}

fn print_argv(source: Source, executor: &str, action: &PrintAction) -> Result<(Vec<String>, ExecutorInput), String> {
  let mut parts = split_command_line(executor)?;
  if parts.is_empty() {
    return Err("executor cannot be empty".to_string());
  }

  if parts.iter().any(|part| part == "{prompt}") {
    let prompt = action_prompt(action);
    for part in &mut parts {
      if part == "{prompt}" {
        *part = prompt.to_string();
      }
    }
    return Ok((parts, ExecutorInput::Inherit));
  }

  let (args, input) = print_args(source, action)?;
  parts.extend(args);
  Ok((parts, input))
}

fn action_prompt(action: &PrintAction) -> &str {
  match action {
    PrintAction::Create { prompt } => prompt,
    PrintAction::Continue { prompt } => prompt,
    PrintAction::Session { prompt, .. } => prompt,
  }
}

fn split_command_line(input: &str) -> Result<Vec<String>, String> {
  let mut args = Vec::new();
  let mut current = String::new();
  let mut chars = input.chars().peekable();
  let mut quote = None;

  while let Some(ch) = chars.next() {
    match (quote, ch) {
      (Some(q), ch) if ch == q => quote = None,
      (Some(_), '\\') => {
        if let Some(next) = chars.next() {
          current.push(next);
        } else {
          current.push('\\');
        }
      }
      (Some(_), ch) => current.push(ch),
      (None, '\'' | '"') => quote = Some(ch),
      (None, '\\') => {
        if let Some(next) = chars.next() {
          current.push(next);
        } else {
          current.push('\\');
        }
      }
      (None, ch) if ch.is_whitespace() => {
        if !current.is_empty() {
          args.push(std::mem::take(&mut current));
        }
      }
      (None, ch) => current.push(ch),
    }
  }

  if let Some(quote) = quote {
    return Err(format!("unterminated quote `{quote}` in create executor"));
  }

  if !current.is_empty() {
    args.push(current);
  }

  Ok(args)
}

mod acp;
mod grok;
mod qoder;

#[cfg(test)]
mod tests {
  use super::{ExecutorInput, PrintAction, print_args, print_argv, split_command_line};
  use crate::Source;

  #[test]
  fn split_command_line_preserves_quoted_arguments() {
    let args = split_command_line(r#"tokn-gateway proxy opencode --npx -- run "{prompt}""#).unwrap();

    assert_eq!(
      args,
      vec!["tokn-gateway", "proxy", "opencode", "--npx", "--", "run", "{prompt}"]
    );
  }

  #[test]
  fn print_argv_appends_opencode_create_args_after_executor_launcher() {
    let (args, input) = print_argv(
      Source::OpenCode,
      "tokn-gateway proxy opencode --npx --",
      &PrintAction::Create {
        prompt: "create a todo app".to_string(),
      },
    )
    .unwrap();

    assert_eq!(input, ExecutorInput::Inherit);
    assert_eq!(
      args,
      vec![
        "tokn-gateway",
        "proxy",
        "opencode",
        "--npx",
        "--",
        "run",
        "--format",
        "json",
        "create a todo app"
      ]
    );
  }

  #[test]
  fn print_argv_appends_opencode_session_args_after_executor_launcher() {
    let (args, input) = print_argv(
      Source::OpenCode,
      "tokn-gateway proxy opencode --npx --",
      &PrintAction::Session {
        session_id: "ses_123".to_string(),
        prompt: "next turn".to_string(),
      },
    )
    .unwrap();

    assert_eq!(input, ExecutorInput::Inherit);
    assert_eq!(
      args,
      vec![
        "tokn-gateway",
        "proxy",
        "opencode",
        "--npx",
        "--",
        "run",
        "--format",
        "json",
        "--session",
        "ses_123",
        "next turn"
      ]
    );
  }

  #[test]
  fn print_argv_appends_opencode_continue_args_after_executor_launcher() {
    let (args, input) = print_argv(
      Source::OpenCode,
      "tokn-gateway proxy opencode --npx --",
      &PrintAction::Continue {
        prompt: "next turn".to_string(),
      },
    )
    .unwrap();

    assert_eq!(input, ExecutorInput::Inherit);
    assert_eq!(
      args,
      vec![
        "tokn-gateway",
        "proxy",
        "opencode",
        "--npx",
        "--",
        "run",
        "--format",
        "json",
        "--continue",
        "next turn"
      ]
    );
  }

  #[test]
  fn print_argv_uses_placeholder_as_advanced_full_command_override() {
    let (args, input) = print_argv(
      Source::OpenCode,
      "custom-agent --message {prompt}",
      &PrintAction::Create {
        prompt: "create a todo app".to_string(),
      },
    )
    .unwrap();

    assert_eq!(input, ExecutorInput::Inherit);
    assert_eq!(args, vec!["custom-agent", "--message", "create a todo app"]);
  }

  #[test]
  fn zcode_print_argv_creates_or_resumes_with_native_flags() {
    for (action, expected) in [
      (
        PrintAction::Create {
          prompt: "hello\nfrom ZCode".to_string(),
        },
        vec!["zcode", "--output-format", "stream-json", "--prompt=hello\nfrom ZCode"],
      ),
      (
        PrintAction::Continue {
          prompt: "--help".to_string(),
        },
        vec![
          "zcode",
          "--output-format",
          "stream-json",
          "--continue",
          "--prompt=--help",
        ],
      ),
      (
        PrintAction::Session {
          session_id: "sess_123".to_string(),
          prompt: "next turn".to_string(),
        },
        vec![
          "zcode",
          "--output-format",
          "stream-json",
          "--resume=sess_123",
          "--prompt=next turn",
        ],
      ),
    ] {
      let (args, input) = print_argv(Source::ZCode, "zcode", &action).unwrap();
      assert_eq!(args, expected);
      assert_eq!(input, ExecutorInput::Inherit);
    }
  }

  #[test]
  fn zcode_rejects_an_empty_explicit_resume_target() {
    let error = print_args(
      Source::ZCode,
      &PrintAction::Session {
        session_id: String::new(),
        prompt: "next turn".to_string(),
      },
    )
    .expect_err("an empty resume target would create a session");

    assert_eq!(error, "zcode requires a nonempty session ID to resume");
  }

  #[test]
  fn workbuddy_print_mode_is_explicitly_unsupported() {
    let error = print_args(
      Source::WorkBuddy,
      &PrintAction::Create {
        prompt: "create a todo app".to_string(),
      },
    )
    .expect_err("workbuddy is historical-only");

    assert_eq!(error, "workbuddy create/append are not implemented");
  }
}
