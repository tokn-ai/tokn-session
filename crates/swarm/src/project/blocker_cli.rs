use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use uuid::Uuid;

use crate::board::validate_slug;
use crate::{print_json, print_line, terminal_text};

use super::blockers::Blocker;
use super::transport::Client;
use super::{Command, Credential, Reply};

#[derive(Subcommand)]
pub(super) enum BlockerCommand {
  /// Report a blocker on a shared task.
  Report {
    task: String,
    /// Use the same ID and note to retry this report.
    #[arg(long)]
    id: Uuid,
    #[arg(long)]
    note: String,
  },
  /// Resolve an existing blocker with a shared note.
  Resolve {
    id: Uuid,
    #[arg(long)]
    note: String,
  },
}

pub(super) async fn run(command: BlockerCommand, client: &Client, credential: &Credential, json: bool) -> Result<()> {
  let (id, command) = match command {
    BlockerCommand::Report { task, id, note } => {
      validate_slug(&task).context("Invalid blocker task ID")?;
      (id, Command::ReportBlocker { task, id, note })
    }
    BlockerCommand::Resolve { id, note } => (id, Command::ResolveBlocker { id, note }),
  };
  let Reply::Blocker(blocker) = client.command(Some(credential), command).await? else {
    bail!("Unexpected blocker response from the Swarm project host");
  };
  ensure!(blocker.id == id, "The project host returned a different blocker");
  if json { print_json(&blocker) } else { display(&blocker) }
}

pub(super) fn display(blocker: &Blocker) -> Result<()> {
  let status = if blocker.resolution.is_some() {
    "Resolved"
  } else {
    "Active"
  };
  print_line(format_args!(
    "Blocker {}  task {}  {status}  reported by {}",
    blocker.id,
    terminal_text(&blocker.task),
    terminal_text(&blocker.reporter),
  ))?;
  print_line(format_args!("  {}", terminal_text(&blocker.note)))?;
  if let Some(resolution) = &blocker.resolution {
    print_line(format_args!("  Resolved by {}", terminal_text(&resolution.resolver)))?;
    print_line(format_args!("  {}", terminal_text(&resolution.note)))?;
  }
  Ok(())
}
