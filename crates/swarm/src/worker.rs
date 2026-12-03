use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::{
  io::{BufRead, BufReader, Read},
  path::{Path, PathBuf},
  process::{Command, Stdio},
};

// The ACP transport permits 16 MiB native frames. Allow extra room for the CLI envelope.
const MAX_RECORD_BYTES: usize = 17 * 1024 * 1024;
const MAX_REPLY_BYTES: usize = 1024 * 1024;

pub(crate) struct Worker {
  pub(crate) tokn_session: PathBuf,
  pub(crate) grok_executor: Option<String>,
}

impl Worker {
  pub(crate) fn turn(
    &self,
    directory: &Path,
    previous_session: Option<&str>,
    prompt: &str,
    on_session: impl FnMut(&str) -> Result<()>,
  ) -> Result<String> {
    let mut command = Command::new(&self.tokn_session);
    command
      .arg(if previous_session.is_some() { "append" } else { "create" })
      .args(["--source", "grok", "--cwd"])
      .arg(directory);
    if let Some(session_id) = previous_session {
      command.args(["--session", session_id]);
    }
    if let Some(executor) = self.grok_executor.as_deref() {
      command.args(["--executor", executor]);
    }
    let mut child = command
      .args(["--", prompt])
      .stdin(Stdio::null())
      .stdout(Stdio::piped())
      .stderr(Stdio::inherit())
      .spawn()
      .context("could not launch tokn-session")?;
    let stdout = child.stdout.take().expect("piped tokn-session stdout");
    let transcript = match read_turn(BufReader::new(stdout), previous_session, on_session) {
      Ok(transcript) => transcript,
      Err(error) => {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
      }
    };
    let status = child.wait().context("could not wait for tokn-session")?;
    ensure!(status.success(), "tokn-session exited with {status}");
    match transcript.outcome {
      Some(Ok(())) => {}
      Some(Err(reason)) => bail!("{reason}"),
      None => bail!("tokn-session exited without a Grok turn result"),
    }
    Ok(transcript.reply.trim().to_owned())
  }
}

#[derive(Default)]
struct Transcript {
  session_id: Option<String>,
  reply: String,
  outcome: Option<Result<(), &'static str>>,
}

fn read_turn(
  mut reader: impl BufRead,
  previous_session: Option<&str>,
  mut on_session: impl FnMut(&str) -> Result<()>,
) -> Result<Transcript> {
  let mut transcript = Transcript::default();
  let mut line = Vec::new();
  loop {
    line.clear();
    let read = reader
      .by_ref()
      .take((MAX_RECORD_BYTES + 1) as u64)
      .read_until(b'\n', &mut line)
      .context("could not read tokn-session output")?;
    if read == 0 {
      return Ok(transcript);
    }
    ensure!(
      read <= MAX_RECORD_BYTES,
      "tokn-session output record exceeds the size limit"
    );
    if line.iter().all(u8::is_ascii_whitespace) {
      continue;
    }
    let record: Value = serde_json::from_slice(&line).context("tokn-session emitted invalid JSON")?;
    ensure!(record.is_object(), "tokn-session emitted an invalid output record");
    ensure!(
      transcript.outcome.is_none(),
      "tokn-session emitted a record after its Grok turn result"
    );
    match record["type"].as_str() {
      Some("session_started") => {
        ensure!(
          transcript.session_id.is_none(),
          "tokn-session reported more than one Grok session"
        );
        let session_id = record["session_id"]
          .as_str()
          .filter(|id| {
            !id.trim().is_empty()
              && id.len() <= 255
              && !matches!(*id, "." | "..")
              && !id
                .chars()
                .any(|character| character.is_control() || matches!(character, '/' | '\\'))
          })
          .context("tokn-session emitted an invalid Grok session ID")?;
        ensure!(
          record["provider"] == "grok",
          "tokn-session reported an unexpected provider"
        );
        ensure!(
          previous_session.is_none_or(|previous| previous == session_id),
          "tokn-session resumed a different Grok session"
        );
        on_session(session_id).context("could not save the Grok session ID")?;
        transcript.session_id = Some(session_id.to_owned());
      }
      Some("result") => {
        ensure!(
          record["provider"] == "grok" && matches_session(&transcript, &record),
          "tokn-session reported a result for a different Grok session"
        );
        let outcome = match (record["state"].as_str(), record["stop_reason"].as_str()) {
          (Some("idle"), Some("end_turn")) => Ok(()),
          (Some("idle"), Some("max_tokens" | "max_turn_requests")) => Err("the Grok turn reached its generation limit"),
          (Some("idle"), Some("refusal")) => Err("Grok refused the turn"),
          (Some("idle"), Some("cancelled")) | (Some("stopped"), _) => Err("the Grok turn was stopped"),
          _ => bail!("tokn-session emitted an invalid Grok turn result"),
        };
        transcript.outcome = Some(outcome);
      }
      _ if matches_session(&transcript, &record) && record["kind"]["type"] == "native" => {
        let update = &record["kind"]["data"]["update"];
        if update["sessionUpdate"] == "agent_message_chunk" && update["content"]["type"] == "text" {
          let text = update["content"]["text"]
            .as_str()
            .context("tokn-session emitted an invalid Grok text chunk")?;
          ensure!(
            transcript.reply.len() + text.len() <= MAX_REPLY_BYTES,
            "Grok reply exceeds the size limit"
          );
          transcript.reply.push_str(text);
        }
      }
      _ => {}
    }
  }
}

fn matches_session(transcript: &Transcript, record: &Value) -> bool {
  transcript
    .session_id
    .as_deref()
    .is_some_and(|session_id| record["session_id"].as_str() == Some(session_id))
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;
  use std::io::Cursor;

  const START: &str = r#"{"type":"session_started","provider":"grok","session_id":"session-1"}"#;
  const FINISH: &str =
    r#"{"type":"result","provider":"grok","session_id":"session-1","state":"idle","stop_reason":"end_turn"}"#;

  fn chunk(session_id: &str, kind: &str, text: &str) -> Value {
    json!({
      "session_id": session_id,
      "kind": {"type": "native", "data": {"update": {
        "sessionUpdate": kind,
        "content": {"type": "text", "text": text},
      }}},
    })
  }

  #[test]
  fn only_assistant_text_from_the_confirmed_session_is_collected() -> Result<()> {
    let prompt = chunk("session-1", "agent_message_chunk", "hello ");
    let unrelated = chunk("another", "agent_message_chunk", "wrong session");
    let thought = chunk("session-1", "agent_thought_chunk", "private reasoning");
    let tail = chunk("session-1", "agent_message_chunk", "world");
    let output = format!("{START}\n{prompt}\n{unrelated}\n{thought}\n{tail}\n{FINISH}\n");
    let mut saved = Vec::new();
    let transcript = read_turn(Cursor::new(output), Some("session-1"), |session| {
      saved.push(session.to_owned());
      Ok(())
    })?;
    assert_eq!(saved, ["session-1"]);
    assert_eq!(transcript.reply, "hello world");
    assert_eq!(transcript.outcome, Some(Ok(())));
    Ok(())
  }

  #[test]
  fn identity_is_saved_even_when_the_turn_result_is_invalid() {
    for footer in [
      FINISH.replace("session-1", "another"),
      format!("{FINISH}\n{FINISH}"),
      "{ malformed json".into(),
    ] {
      let mut saved = Vec::new();
      let output = format!("{START}\n{footer}\n");
      let result = read_turn(Cursor::new(output), None, |session| {
        saved.push(session.to_owned());
        Ok(())
      });
      assert!(result.is_err());
      assert_eq!(saved, ["session-1"]);
    }
  }

  #[test]
  fn an_unexpected_session_is_never_saved() {
    let result = read_turn(Cursor::new(START), Some("another"), |_| panic!("unexpected session"));
    assert!(result.is_err());
  }

  #[test]
  fn a_generation_limit_preserves_the_identity_and_fails_the_turn() -> Result<()> {
    let footer = FINISH.replace("end_turn", "max_tokens");
    let mut saved = Vec::new();
    let transcript = read_turn(Cursor::new(format!("{START}\n{footer}\n")), None, |session| {
      saved.push(session.to_owned());
      Ok(())
    })?;
    assert_eq!(saved, ["session-1"]);
    assert_eq!(
      transcript.outcome,
      Some(Err("the Grok turn reached its generation limit"))
    );
    Ok(())
  }
}
