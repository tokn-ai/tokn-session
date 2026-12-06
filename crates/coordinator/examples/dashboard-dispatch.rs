//! Exercise the desktop dispatch API in the isolated Grok SSH fixture.

use std::{
  io::{self, Write},
  path::{Path, PathBuf},
  time::Duration,
};

use anyhow::{Context as _, Result, bail};
use clap::{Args, Parser, Subcommand};
use serde::Serialize;
use tokn_coordinator::workspace::{
  WorkspaceConnection, WorkspaceDispatchCheckout, WorkspaceDispatchProvider, WorkspaceDispatchSelection, WorkspaceError,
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
  Watch {
    #[arg(long)]
    after: u64,
  },
  Preview(Selection),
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
  task: String,
  #[arg(long)]
  board_revision: u64,
  #[arg(long)]
  worktree: Option<PathBuf>,
  #[arg(long)]
  base: Option<String>,
  #[arg(long)]
  remote: Option<String>,
  #[arg(long)]
  prepared_revision: Option<u64>,
}

#[derive(Args)]
struct Request {
  task: String,
  #[arg(long)]
  request_id: Uuid,
}

impl Selection {
  fn dispatch(self) -> Result<WorkspaceDispatchSelection> {
    let checkout = match (self.worktree, self.base, self.remote, self.prepared_revision) {
      (Some(path), Some(base), remote, None) => WorkspaceDispatchCheckout::Local { path, base, remote },
      (None, None, None, Some(revision)) => WorkspaceDispatchCheckout::Prepared { revision },
      _ => bail!("Select a local checkout and base or one prepared revision"),
    };
    Ok(WorkspaceDispatchSelection {
      task: self.task,
      provider: WorkspaceDispatchProvider::Grok,
      board_revision: self.board_revision,
      checkout,
    })
  }
}

#[tokio::main]
async fn main() -> Result<()> {
  let fixture = Fixture::parse();
  let state_dir = Some(fixture.state_dir.as_path());
  let (connection, snapshot) = workspace_result(WorkspaceConnection::open(&fixture.profile_dir, fixture.port).await)?;
  match fixture.command {
    Command::Snapshot => emit(snapshot),
    Command::Watch { after } => emit(workspace_result(connection.watch(after).await)?),
    Command::Preview(selection) => emit(workspace_result(
      connection.preview_dispatch(selection.dispatch()?, state_dir).await,
    )?),
    Command::Launch {
      selection,
      confirm_file,
    } => {
      let preview = workspace_result(connection.preview_dispatch(selection.dispatch()?, state_dir).await)?;
      emit(&preview)?;
      wait_for_confirmation(&confirm_file).await?;
      confirm(&connection, &preview.task, preview.request_id, state_dir).await
    }
    Command::Status(request) => emit(workspace_result(
      connection
        .dispatch_status(&request.task, request.request_id, state_dir)
        .await,
    )?),
    Command::Replay(request) => confirm(&connection, &request.task, request.request_id, state_dir).await,
  }
}

async fn confirm(
  connection: &WorkspaceConnection,
  task: &str,
  request_id: Uuid,
  state_dir: Option<&Path>,
) -> Result<()> {
  emit(workspace_result(
    connection
      .confirm_dispatch(
        task,
        request_id,
        state_dir,
        Path::new("/fixture/out/tokn-session"),
        Path::new("/fixture/out/tokn-coordinator"),
      )
      .await,
  )?)
}

// The shell drives mutations and interruption while this same connection holds its preview.
async fn wait_for_confirmation(file: &Path) -> Result<()> {
  tokio::time::timeout(Duration::from_secs(90), async {
    while !file.try_exists()? {
      tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok::<(), io::Error>(())
  })
  .await
  .context("The fixture did not release the confirmation")??;
  Ok(())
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
