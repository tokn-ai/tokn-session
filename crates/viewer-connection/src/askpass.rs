use crate::{SshPrompt, SshPromptKind, validate_ssh_prompt_answer};
use std::{
  io::{self, Read, Write},
  path::{Path, PathBuf},
  time::Duration,
};
use tokio::{
  io::{AsyncReadExt, AsyncWriteExt},
  net::{UnixListener, UnixStream},
  process::Command,
};
use zeroize::Zeroizing;

const SOCKET_ENV: &str = "TOKN_INTERNAL_SSH_ASKPASS_SOCKET";
const MAX_PROMPT_BYTES: usize = 4096;
const MAX_ANSWER_BYTES: usize = 1023;
const FRAME_TIMEOUT: Duration = Duration::from_secs(3);

pub(crate) struct Askpass {
  listener: UnixListener,
  path: PathBuf,
  executable: PathBuf,
}

impl Askpass {
  pub(crate) fn bind(path: PathBuf) -> Result<Self, String> {
    let executable = std::env::current_exe().map_err(|_| "Could not locate the Tokn SSH prompt helper")?;
    // The socket lives inside the master's exclusive temporary directory.
    let listener = UnixListener::bind(&path).map_err(|_| "Could not create the private SSH prompt socket")?;
    Ok(Self {
      listener,
      path,
      executable,
    })
  }

  pub(crate) fn configure(&self, command: &mut Command) {
    command
      .env("SSH_ASKPASS", &self.executable)
      .env("SSH_ASKPASS_REQUIRE", "force")
      .env_remove("SSH_ASKPASS_PROMPT")
      .env(SOCKET_ENV, &self.path);
  }

  pub(crate) async fn serve<F, R>(&self, prompt: F) -> Result<(), String>
  where
    F: Fn(SshPrompt) -> R + Send + Sync,
    R: Future<Output = Result<String, String>> + Send,
  {
    loop {
      let (mut stream, _) = self
        .listener
        .accept()
        .await
        .map_err(|_| "Could not accept an SSH prompt")?;
      let Ok(Ok(request)) = tokio::time::timeout(FRAME_TIMEOUT, read_prompt(&mut stream)).await else {
        continue;
      };
      let kind = request.kind;
      let mut end = [0];
      let answer = tokio::select! {
        // In particular, ssh terminates the helper once a hardware key is touched.
        _ = stream.read(&mut end) => continue,
        answer = prompt(request) => Zeroizing::new(answer?),
      };
      validate_ssh_prompt_answer(kind, &answer)?;
      let _ = tokio::time::timeout(FRAME_TIMEOUT, async {
        stream.write_u16(answer.len() as u16).await?;
        stream.write_all(answer.as_bytes()).await
      })
      .await;
    }
  }
}

async fn read_prompt(stream: &mut UnixStream) -> io::Result<SshPrompt> {
  let kind = match stream.read_u8().await? {
    0 => SshPromptKind::Input,
    1 => SshPromptKind::Confirm,
    2 => SshPromptKind::Notice,
    _ => return Err(io::ErrorKind::InvalidData.into()),
  };
  let len = usize::from(stream.read_u16().await?);
  if len == 0 || len > MAX_PROMPT_BYTES {
    return Err(io::ErrorKind::InvalidData.into());
  }
  let mut bytes = vec![0; len];
  stream.read_exact(&mut bytes).await?;
  let text = String::from_utf8(bytes).map_err(|_| io::ErrorKind::InvalidData)?;
  Ok(SshPrompt { kind, text })
}

/// Dispatch the executable's OpenSSH helper mode before starting the normal app.
/// OpenSSH passes the prompt as its only argument and reads the answer on stdout.
pub fn run_ssh_askpass_if_requested() {
  if let Some(path) = std::env::var_os(SOCKET_ENV) {
    let mut args = std::env::args_os().skip(1);
    let result = match (args.next(), args.next()) {
      (Some(prompt), None) => run_helper(Path::new(&path), &prompt.to_string_lossy()),
      _ => Err(io::ErrorKind::InvalidInput.into()),
    };
    // Diagnostics from this helper are deliberately silent. stdout is a pipe
    // that OpenSSH treats as a credential, never a place for an error message.
    std::process::exit(if result.is_ok() { 0 } else { 1 });
  }
}

fn run_helper(path: &Path, prompt: &str) -> io::Result<()> {
  let kind = match std::env::var("SSH_ASKPASS_PROMPT").as_deref() {
    Ok("confirm") => 1,
    Ok("none") => 2,
    _ => 0,
  };
  let mut stream = std::os::unix::net::UnixStream::connect(path)?;
  stream.set_write_timeout(Some(FRAME_TIMEOUT))?;
  let mut end = prompt.len().min(MAX_PROMPT_BYTES);
  while !prompt.is_char_boundary(end) {
    end -= 1;
  }
  let mut text: String = prompt[..end]
    .chars()
    .filter(|character| !character.is_control() || matches!(character, '\n' | '\t'))
    .collect();
  if text.trim().is_empty() {
    text = "Enter your SSH response".into();
  }
  stream.write_all(&[kind])?;
  stream.write_all(&(text.len() as u16).to_be_bytes())?;
  stream.write_all(text.as_bytes())?;

  let mut length = [0; 2];
  stream.read_exact(&mut length)?;
  let len = usize::from(u16::from_be_bytes(length));
  if len > MAX_ANSWER_BYTES {
    return Err(io::ErrorKind::InvalidData.into());
  }
  let mut answer = Zeroizing::new(vec![0; len]);
  stream.read_exact(&mut answer)?;
  let mut stdout = io::stdout().lock();
  stdout.write_all(&answer)?;
  stdout.flush()
}

#[cfg(test)]
mod tests {
  use super::*;

  #[tokio::test]
  async fn answers_sequential_prompts_on_the_private_socket() {
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let path = directory.path().join("ask");
    let broker = Askpass::bind(path.clone()).unwrap();
    let task = tokio::spawn(async move {
      broker
        .serve(|prompt| async move {
          assert_eq!(prompt.kind, SshPromptKind::Input);
          Ok(format!("answer to {}", prompt.text))
        })
        .await
    });
    for text in ["Password", "Verification code"] {
      let mut stream = UnixStream::connect(&path).await.unwrap();
      stream.write_u8(0).await.unwrap();
      stream.write_u16(text.len() as u16).await.unwrap();
      stream.write_all(text.as_bytes()).await.unwrap();
      let length = stream.read_u16().await.unwrap();
      let mut response = vec![0; usize::from(length)];
      stream.read_exact(&mut response).await.unwrap();
      assert_eq!(response, format!("answer to {text}").as_bytes());
    }
    task.abort();
  }
}
