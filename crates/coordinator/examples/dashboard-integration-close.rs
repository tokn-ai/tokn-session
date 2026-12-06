//! Exercise the Dashboard's exact integration closure with isolated project profiles.

use std::{
  io::{self, Write},
  path::PathBuf,
  time::Duration,
};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use serde::Serialize;
use tokn_coordinator::workspace::{
  WorkspaceConnection, WorkspaceError, WorkspaceIntegrationConfirmRequest, WorkspaceIntegrationPin,
  WorkspaceIntegrationSelection,
};
use uuid::Uuid;

#[derive(Parser)]
struct Fixture {
  #[arg(long)]
  profile_dir: PathBuf,
  #[arg(long, default_value_t = 7668)]
  port: u16,
  #[command(subcommand)]
  command: Command,
}

#[derive(Subcommand)]
enum Command {
  Snapshot,
  Run {
    #[command(flatten)]
    selection: Selection,
    #[arg(long)]
    confirm_file: Option<PathBuf>,
  },
  Status,
  Replay,
}

#[derive(Args)]
struct Selection {
  #[arg(long)]
  task: String,
  #[arg(long)]
  job: Uuid,
  #[arg(long)]
  board_revision: u64,
  #[arg(long)]
  epoch: u64,
  #[arg(long)]
  base_sha: String,
  #[arg(long)]
  head_sha: String,
  #[arg(long)]
  merge_commit: String,
}

#[tokio::main]
async fn main() -> Result<()> {
  let fixture = Fixture::parse();
  let (connection, snapshot) = workspace_result(WorkspaceConnection::open(&fixture.profile_dir, fixture.port).await)?;
  match fixture.command {
    Command::Snapshot => emit(snapshot),
    Command::Run {
      selection,
      confirm_file,
    } => {
      let link = snapshot
        .reviews
        .into_iter()
        .find(|review| review.job == selection.job)
        .context("The job has no linked pull request")?
        .link;
      let preview = workspace_result(
        connection
          .preview_integration_completion(WorkspaceIntegrationSelection {
            task: selection.task,
            board_revision: selection.board_revision,
            pin: WorkspaceIntegrationPin {
              job: selection.job,
              epoch: selection.epoch,
              base_sha: selection.base_sha,
              head_sha: selection.head_sha,
              merge_commit: selection.merge_commit,
            },
            link,
          })
          .await,
      )?;
      emit(&preview)?;
      if let Some(file) = confirm_file {
        tokio::time::timeout(Duration::from_secs(30), async {
          while !file.try_exists()? {
            tokio::time::sleep(Duration::from_millis(100)).await;
          }
          Ok::<_, io::Error>(())
        })
        .await
        .context("The fixture did not release the closure confirmation")??;
      }
      emit(workspace_result(
        connection.confirm_integration_completion(preview.request).await,
      )?)
    }
    Command::Status => {
      let request: WorkspaceIntegrationConfirmRequest = serde_json::from_reader(io::stdin().lock())?;
      emit(workspace_result(
        connection.integration_completion_status(request.selection).await,
      )?)
    }
    Command::Replay => {
      let request = serde_json::from_reader(io::stdin().lock())?;
      emit(workspace_result(
        connection.confirm_integration_completion(request).await,
      )?)
    }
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
