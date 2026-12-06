//! Exercise desktop task intake with separate profiles and native fixture coordinators.

use std::{
  io::{self, Read, Write},
  path::{Path, PathBuf},
};

use anyhow::{Result, bail};
use clap::{Args, Parser, Subcommand};
use serde::Serialize;
use tokn_coordinator::workspace::{WorkspaceConnection, WorkspaceCoordinatorTaskRequest, WorkspaceError};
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
  Watch {
    #[arg(long)]
    after: u64,
  },
  Coordinator,
  Send {
    task: String,
    #[arg(long)]
    board_revision: u64,
    #[command(flatten)]
    request: Request,
  },
  Status(Request),
}

#[derive(Args)]
struct Request {
  #[arg(long)]
  coordinator_id: Uuid,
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
    Command::Watch { after } => emit(workspace_result(connection.watch(after).await)?),
    Command::Coordinator => emit(workspace_result(connection.private_coordinator(state_dir).await)?),
    Command::Send {
      task,
      board_revision,
      request,
    } => {
      let mut outcome = String::new();
      io::stdin().read_to_string(&mut outcome)?;
      emit(workspace_result(
        connection
          .send_coordinator_task(
            WorkspaceCoordinatorTaskRequest {
              coordinator_id: request.coordinator_id,
              task,
              board_revision,
              request_id: request.request_id,
              outcome,
            },
            state_dir,
            Path::new("/fixture/out/tokn-session"),
            Path::new("/fixture/out/tokn-coordinator"),
          )
          .await,
      )?)
    }
    Command::Status(request) => emit(workspace_result(
      connection
        .coordinator_task_status(request.coordinator_id, request.request_id, state_dir)
        .await,
    )?),
  }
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
