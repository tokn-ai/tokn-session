//! Drive the Viewer coordinator start API in a disposable client container.

use std::{
  io::{self, Read, Write},
  path::{Path, PathBuf},
  time::Duration,
};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use serde::Serialize;
use tokn_coordinator::workspace::{
  WorkspaceConnection, WorkspaceCoordinatorProvider, WorkspaceCoordinatorStartRequest,
  WorkspaceCoordinatorStartSelection, WorkspaceError,
};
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
  Coordinator,
  Launch {
    #[command(flatten)]
    selection: Selection,
    #[arg(long)]
    confirm_file: PathBuf,
  },
  Status(Request),
  Replay(Request),
}

#[derive(Args)]
struct Selection {
  #[arg(long, value_parser = ["grok", "opencode"])]
  provider: String,
  #[arg(long)]
  checkout_path: PathBuf,
  #[arg(long)]
  base: String,
  #[arg(long)]
  remote: Option<String>,
  #[arg(long)]
  tools_enabled: bool,
  #[arg(long)]
  board_revision: u64,
}

impl From<Selection> for WorkspaceCoordinatorStartSelection {
  fn from(selection: Selection) -> Self {
    let provider = match selection.provider.as_str() {
      "grok" => WorkspaceCoordinatorProvider::Grok,
      "opencode" => WorkspaceCoordinatorProvider::OpenCode,
      _ => unreachable!("Clap validates the fixture provider"),
    };
    Self {
      provider,
      checkout_path: selection.checkout_path,
      base: selection.base,
      remote: selection.remote,
      tools_enabled: selection.tools_enabled,
      board_revision: selection.board_revision,
    }
  }
}

#[derive(Args)]
struct Request {
  #[arg(long)]
  request_id: Uuid,
}

#[tokio::main]
async fn main() -> Result<()> {
  let fixture = Fixture::parse();
  let state_dir = Some(fixture.state_dir.as_path());
  let (connection, snapshot) = workspace_result(WorkspaceConnection::open(&fixture.profile_dir, fixture.port).await)?;
  match fixture.command {
    Command::Snapshot => emit(snapshot),
    Command::Coordinator => emit(workspace_result(connection.private_coordinator(state_dir).await)?),
    Command::Launch {
      selection,
      confirm_file,
    } => {
      let preview = workspace_result(connection.preview_coordinator_start(selection.into(), state_dir).await)?;
      emit(&preview)?;
      tokio::time::timeout(Duration::from_secs(90), async {
        while !confirm_file.try_exists()? {
          tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok::<(), io::Error>(())
      })
      .await
      .context("The fixture did not release the confirmation")??;
      confirm(&connection, preview.request_id, state_dir).await
    }
    Command::Status(request) => emit(workspace_result(
      connection.coordinator_start_status(request.request_id, state_dir).await,
    )?),
    Command::Replay(request) => confirm(&connection, request.request_id, state_dir).await,
  }
}

async fn confirm(connection: &WorkspaceConnection, request_id: Uuid, state_dir: Option<&Path>) -> Result<()> {
  let mut first_message = String::new();
  io::stdin().read_to_string(&mut first_message)?;
  emit(workspace_result(
    connection
      .confirm_coordinator_start(
        WorkspaceCoordinatorStartRequest {
          request_id,
          first_message,
        },
        state_dir,
        Path::new("/fixture/out/tokn-session"),
        Path::new("/fixture/out/tokn-coordinator"),
      )
      .await,
  )?)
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
  output.flush()?;
  Ok(())
}
