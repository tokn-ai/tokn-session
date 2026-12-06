//! Exercise the desktop workspace API in the isolated Grok SSH fixture.

use std::{io, path::PathBuf};

use anyhow::Result;
use clap::{Args, Parser, Subcommand};
use serde::Serialize;
use tokn_coordinator::workspace::{WorkspaceConnection, WorkspaceError, WorkspaceReviewPin};
use uuid::Uuid;

#[derive(Parser)]
struct Fixture {
  #[arg(long)]
  profile_dir: PathBuf,
  #[arg(long)]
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
  Send {
    #[command(flatten)]
    selection: Selection,
    #[arg(long)]
    note: String,
    #[arg(long)]
    route_to_worker: bool,
  },
  Status(Selection),
}

#[derive(Args)]
struct Selection {
  #[arg(long)]
  job: Uuid,
  #[arg(long)]
  request_id: Uuid,
  #[arg(long)]
  epoch: u64,
  #[arg(long)]
  base_sha: String,
  #[arg(long)]
  head_sha: String,
}

impl Selection {
  fn pin(self) -> WorkspaceReviewPin {
    WorkspaceReviewPin {
      epoch: self.epoch,
      base_sha: self.base_sha,
      head_sha: self.head_sha,
    }
  }
}

#[tokio::main]
async fn main() -> Result<()> {
  let fixture = Fixture::parse();
  let (connection, snapshot) = workspace_result(WorkspaceConnection::open(&fixture.profile_dir, fixture.port).await)?;
  match fixture.command {
    Command::Snapshot => emit(snapshot),
    Command::Watch { after } => emit(workspace_result(connection.watch(after).await)?),
    Command::Send {
      selection,
      note,
      route_to_worker,
    } => emit(workspace_result(
      connection
        .send_review_feedback(
          selection.job,
          selection.request_id,
          selection.pin(),
          note,
          route_to_worker,
        )
        .await,
    )?),
    Command::Status(selection) => emit(workspace_result(
      connection
        .review_feedback_status(selection.job, selection.request_id, selection.pin())
        .await,
    )?),
  }
}

fn workspace_result<T>(result: Result<T, WorkspaceError>) -> Result<T> {
  match result {
    Ok(value) => Ok(value),
    Err(error) => anyhow::bail!("{}", serde_json::to_string(&error)?),
  }
}

fn emit(value: impl Serialize) -> Result<()> {
  use io::Write;
  let mut output = io::stdout().lock();
  serde_json::to_writer(&mut output, &value)?;
  writeln!(output)?;
  Ok(())
}
