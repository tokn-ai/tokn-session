use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::Args;
use uuid::Uuid;

use crate::{print_json, print_line, target_text};

use super::Credential;
use super::cli::{local_state_dir, private_path};
use super::prepare::{self, Confirmation, Selection};
use super::transport::Client;

#[derive(Args)]
pub(super) struct PrepareArgs {
  /// Open project task assigned to this profile.
  task: String,
  /// Existing checkout in the local repository.
  #[arg(long = "from")]
  source: PathBuf,
  /// New path for the linked worktree.
  #[arg(long)]
  destination: PathBuf,
  /// Local or remote-tracking base ref.
  #[arg(long)]
  base: String,
  /// New branch for this worktree.
  #[arg(long)]
  branch: String,
  /// Repository remote to verify. Defaults to origin when configured.
  #[arg(long)]
  remote: Option<String>,
  /// Inspect the placement and base without creating the worktree.
  #[arg(long)]
  preview: bool,
  /// Board revision printed by the preview.
  #[arg(long = "at", required_unless_present = "preview", conflicts_with = "preview")]
  board_revision: Option<u64>,
  /// Request ID printed by the preview.
  #[arg(long, required_unless_present = "preview", conflicts_with = "preview")]
  request_id: Option<Uuid>,
  /// Target fingerprint printed by the preview.
  #[arg(
    long = "expect-target",
    required_unless_present = "preview",
    conflicts_with = "preview"
  )]
  target_fingerprint: Option<String>,
}

pub(super) async fn run(
  args: PrepareArgs,
  client: &Client,
  credential: &Credential,
  state_dir: Option<&Path>,
  json: bool,
) -> Result<()> {
  let selection = Selection {
    task: args.task,
    source: args.source,
    destination: args.destination,
    base: args.base,
    branch: args.branch,
    remote: args.remote,
  };
  if args.preview {
    let preview = prepare::preview(client, credential, selection).await?;
    if json {
      return print_json(&preview);
    }
    let target = &preview.target;
    print_line(format_args!("Task {}  assignee {}", preview.task, preview.assignee))?;
    print_line(format_args!("Source       {:?}", target.source))?;
    print_line(format_args!("Git data     {:?}", target.git_common_dir))?;
    print_line(format_args!("Destination  {:?}", target.destination))?;
    print_line(format_args!("Branch       {}", target.branch))?;
    print_line(format_args!("Base         {}  {}", target.base_ref, target.base_head))?;
    print_line(format_args!(
      "Remote       {}",
      target.remote.as_deref().unwrap_or("none")
    ))?;
    if let Some(repository) = &target.repository {
      print_line(format_args!("Repository   {repository}"))?;
    }
    return print_line(format_args!(
      "Repeat without --preview and add --at {} --request-id {} --expect-target {}",
      preview.board_revision, preview.request_id, preview.target_fingerprint
    ));
  }

  let confirmation = Confirmation {
    board_revision: args
      .board_revision
      .context("Preparation requires the preview's --at value")?,
    request_id: args
      .request_id
      .context("Preparation requires the preview's --request-id value")?,
    target_fingerprint: args
      .target_fingerprint
      .context("Preparation requires the preview's --expect-target value")?,
  };
  let state_root = private_path(&local_state_dir(state_dir)?)?;
  let receipt = prepare::confirm(client, credential, &state_root, selection, confirmation).await?;
  if json {
    return print_json(&receipt);
  }
  print_line(format_args!(
    "Prepared worktree for {}  request {}",
    receipt.task, receipt.request_id
  ))?;
  print_line(format_args!("{}", target_text(&receipt.target)))?;
  print_line(format_args!(
    "Remote      {}",
    receipt.remote.as_deref().unwrap_or("none")
  ))
}
