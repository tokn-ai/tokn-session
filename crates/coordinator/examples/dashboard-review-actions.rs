//! Exercise the Viewer's pinned review actions with isolated client profiles.

use std::{
  io::{self, Write},
  path::PathBuf,
};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::Serialize;
use serde_json::Value;
use tokn_coordinator::workspace::{WorkspaceConnection, WorkspaceError, WorkspaceReviewActionKind, WorkspaceReviewPin};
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
  Run(Selection),
  Status,
  Latest,
  Replay,
}

#[derive(Args)]
struct Selection {
  #[arg(long)]
  job: Uuid,
  #[arg(long)]
  epoch: u64,
  #[arg(long)]
  base_sha: String,
  #[arg(long)]
  head_sha: String,
  #[arg(long, value_enum)]
  action: Action,
}

#[derive(Clone, Copy, ValueEnum)]
enum Action {
  Approve,
  SquashMerge,
}

impl From<Action> for WorkspaceReviewActionKind {
  fn from(action: Action) -> Self {
    match action {
      Action::Approve => Self::Approve,
      Action::SquashMerge => Self::SquashMerge,
    }
  }
}

#[tokio::main]
async fn main() -> Result<()> {
  let fixture = Fixture::parse();
  let (connection, snapshot) = workspace_result(WorkspaceConnection::open(&fixture.profile_dir, fixture.port).await)?;
  let state_dir = Some(fixture.state_dir.as_path());
  match fixture.command {
    Command::Run(selection) => {
      let link = snapshot
        .reviews
        .into_iter()
        .find(|review| review.job == selection.job)
        .context("The selected task has no linked pull request")?
        .link;
      let pin = WorkspaceReviewPin {
        epoch: selection.epoch,
        base_sha: selection.base_sha,
        head_sha: selection.head_sha,
      };
      let preview = workspace_result(
        connection
          .preview_review_action(selection.job, pin, selection.action.into(), link, state_dir)
          .await,
      )?;
      emit(&preview)?;
      emit(workspace_result(
        connection.confirm_review_action(preview.request, state_dir).await,
      )?)
    }
    Command::Status | Command::Latest => {
      let mut request = private_request(serde_json::from_reader(io::stdin().lock())?)?;
      if matches!(fixture.command, Command::Latest) {
        request
          .as_object_mut()
          .context("Expected a review action request")?
          .remove("request_id");
      }
      emit(workspace_result(
        connection
          .review_action_status(serde_json::from_value(request)?, state_dir)
          .await,
      )?)
    }
    Command::Replay => {
      let request = private_request(serde_json::from_reader(io::stdin().lock())?)?;
      emit(workspace_result(
        connection
          .confirm_review_action(serde_json::from_value(request)?, state_dir)
          .await,
      )?)
    }
  }
}

fn private_request(mut preview: Value) -> Result<Value> {
  preview
    .as_object_mut()
    .context("Expected a review action preview")?
    .remove("github_account");
  Ok(preview)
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
