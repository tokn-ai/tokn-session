#![cfg(unix)]

use std::fs;
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn fake_codex(directory: &Path) -> PathBuf {
  let path = directory.join("Codex fixture executable");
  fs::write(
    &path,
    "#!/bin/sh\nprintf '%s\\n' \"$@\"\nprintf '%s\\n' '[prompt]'\ncat\n",
  )
  .unwrap();
  fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
  path
}

fn run_codex(
  executable: &Path,
  executor: Option<&str>,
  command: &str,
  target: &[&str],
  prompt: &str,
  stdin: Option<&[u8]>,
) -> Output {
  let mut cli = Command::new(env!("CARGO_BIN_EXE_tokn-session"));
  cli
    .args([command, "--source", "codex"])
    .env_remove("TOKN_SESSION_CODEX_EXECUTOR")
    .env_remove("TOKN_SESSION_EXECUTOR")
    .env("TOKN_SESSION_CODEX_EXECUTABLE", executable);
  if let Some(executor) = executor {
    cli.args(["--executor", executor]);
  }
  let mut child = cli
    .args(target)
    .args(["--", prompt])
    .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();
  if let Some(input) = stdin {
    child.stdin.take().unwrap().write_all(input).unwrap();
  }
  child.wait_with_output().unwrap()
}

#[test]
fn codex_create_keeps_piped_context_and_passes_special_prompts_literally() {
  let directory = tempfile::tempdir().unwrap();
  let executable = fake_codex(directory.path());
  for prompt in ["--help", "resume", "review"] {
    let output = run_codex(&executable, None, "create", &[], prompt, Some(b"caller context\n"));
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(
      output.stdout,
      format!("exec\n--json\n--\n{prompt}\n[prompt]\ncaller context\n").as_bytes()
    );
  }

  let output = run_codex(&executable, None, "create", &[], "-", None);
  assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
  assert_eq!(output.stdout, b"exec\n--json\n-\n[prompt]\n-");

  let input = [0xff, 0xfe]
    .into_iter()
    .chain("第二行\n".encode_utf16().flat_map(u16::to_le_bytes))
    .collect::<Vec<_>>();
  let output = run_codex(&executable, None, "create", &[], "-", Some(&input));
  assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
  assert_eq!(
    output.stdout,
    "exec\n--json\n-\n[prompt]\n-\n\n<stdin>\n第二行\n</stdin>".as_bytes()
  );
}

#[test]
fn codex_append_resolves_a_local_executable_and_delivers_the_literal_prompt() {
  let directory = tempfile::tempdir().unwrap();
  let executable = fake_codex(directory.path());
  for (target, prompt, arguments) in [
    (&["--continue"][..], "-", "exec\n--json\nresume\n--last\n-\n"),
    (
      &["--session", "fixture session"][..],
      "First line\n  第二行\n",
      "exec\n--json\nresume\nfixture session\n-\n",
    ),
  ] {
    let output = run_codex(&executable, None, "append", target, prompt, None);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(output.stdout, format!("{arguments}[prompt]\n{prompt}").as_bytes());
  }
}

#[test]
fn codex_launches_an_explicit_symlink_using_the_original_name() {
  let directory = tempfile::tempdir().unwrap();
  let dispatcher = directory.path().join("dispatcher");
  let launcher = directory.path().join("codex");
  fs::write(
    &dispatcher,
    "#!/bin/sh\n[ \"${0##*/}\" = codex ] || exit 1\nprintf '%s\\n' \"$@\"\n",
  )
  .unwrap();
  fs::set_permissions(&dispatcher, fs::Permissions::from_mode(0o700)).unwrap();
  symlink(&dispatcher, &launcher).unwrap();

  let output = run_codex(&launcher, None, "create", &[], "resume", None);
  assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
  assert_eq!(output.stdout, b"exec\n--json\n--\nresume\n");
}

#[test]
fn codex_executor_wrapper_preserves_precedence_and_prompt_placeholders() {
  let directory = tempfile::tempdir().unwrap();
  let executable = fake_codex(directory.path());
  let unavailable = directory.path().join("missing");
  let wrapper = format!("\"{}\" --wrapper", executable.display());
  let output = run_codex(
    &unavailable,
    Some(&wrapper),
    "create",
    &[],
    "resume",
    Some(b"caller stdin"),
  );
  assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
  assert_eq!(
    output.stdout,
    b"--wrapper\nexec\n--json\n--\nresume\n[prompt]\ncaller stdin"
  );

  let wrapper = format!("{wrapper} {{prompt}}");
  let output = run_codex(
    &unavailable,
    Some(&wrapper),
    "create",
    &[],
    "resume",
    Some(b"caller stdin"),
  );
  assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
  assert_eq!(output.stdout, b"--wrapper\nresume\n[prompt]\ncaller stdin");
}

#[test]
fn codex_rejects_a_flag_as_an_explicit_session_before_launching() {
  let directory = tempfile::tempdir().unwrap();
  let executable = fake_codex(directory.path());
  let output = run_codex(&executable, None, "append", &["--session", "--last"], "next", None);
  assert!(!output.status.success());
  assert!(output.stdout.is_empty());
  assert!(String::from_utf8_lossy(&output.stderr).contains("session ID that does not start with '-'"));
}
