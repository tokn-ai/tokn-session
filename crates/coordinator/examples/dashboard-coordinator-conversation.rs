//! Exercise private coordinator conversations and interactions from a Dashboard task.

use std::{
  io::{self, Write},
  path::PathBuf,
};

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Parser, Subcommand};
use serde::Serialize;
use serde_json::{Value, json};
use tokn_coordinator::workspace::{WorkspaceConnection, WorkspaceError};
use uuid::Uuid;

#[derive(Parser)]
struct Fixture {
  #[arg(long)]
  profile_dir: PathBuf,
  #[arg(long)]
  state_dir: PathBuf,
  #[arg(long, default_value_t = 7668)]
  port: u16,
  #[command(subcommand)]
  command: Command,
}

#[derive(Subcommand)]
enum Command {
  Snapshot,
  Open(Selection),
  Answer(Selection),
}

#[derive(Args)]
struct Selection {
  task: String,
  coordinator_id: Uuid,
}

#[tokio::main]
async fn main() -> Result<()> {
  let fixture = Fixture::parse();
  let (connection, snapshot) = workspace_result(WorkspaceConnection::open(&fixture.profile_dir, fixture.port).await)?;
  let selection = match &fixture.command {
    Command::Snapshot => return emit(snapshot),
    Command::Open(selection) | Command::Answer(selection) => selection,
  };
  ensure!(
    snapshot.tasks.iter().any(|task| task.id == selection.task),
    "The selected task is missing"
  );
  let conversation = workspace_result(
    connection
      .coordinator_conversation(selection.coordinator_id, Some(&fixture.state_dir))
      .await,
  )?
  .context("The private coordinator has no indexed conversation yet")?;
  let session_key = &conversation.session.session_key;
  let daemon = tokn_session_daemon::discover()
    .await
    .map_err(anyhow::Error::msg)?
    .context("The local Viewer daemon is unavailable")?;
  let report = match &fixture.command {
    Command::Snapshot => unreachable!("Snapshot returned before opening a conversation"),
    Command::Open(_) => {
      let transcript = daemon
        .invoke(
          "load_event_page",
          json!({"request": {
            "session_key": session_key,
            "window_mode": "retained",
            "direction": "backward",
            "limit": 100,
          }}),
        )
        .await
        .map_err(anyhow::Error::msg)?;
      let native = daemon
        .invoke(
          "list_session_interactions",
          json!({"request": {"session_key": session_key}}),
        )
        .await
        .map_err(anyhow::Error::msg)?;
      json!({"task": selection.task, "conversation": conversation, "transcript": transcript, "native": native})
    }
    Command::Answer(_) => {
      let mut request = serde_json::from_reader::<_, Value>(io::stdin().lock())?;
      let fields = request.as_object_mut().context("Expected an interaction response")?;
      fields.remove("type");
      fields.insert("session_key".into(), json!(session_key));
      daemon
        .invoke("respond_session_interaction", json!({"request": request}))
        .await
        .map_err(anyhow::Error::msg)?
    }
  };
  emit(report)
}

fn workspace_result<T>(result: Result<T, WorkspaceError>) -> Result<T> {
  match result {
    Ok(value) => Ok(value),
    Err(error) => bail!("{}", serde_json::to_string(&error)?),
  }
}

fn emit(value: impl Serialize) -> Result<()> {
  let mut output = io::stdout().lock();
  serde_json::to_writer(&mut output, &value)?;
  writeln!(output)?;
  Ok(())
}
