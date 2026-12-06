use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};
use clap::Parser;
use uuid::Uuid;

use crate::project::cli::{self, Profile};
use crate::project::publisher::WorkspaceObserver;
use crate::project::transport::Client;

use super::conversation_path;
use super::tool_broker::{BrokerContext, serve};

const WORKSPACE_COORDINATOR_ARG: &str = "--swarm-coordinator-tool-service";

pub(in crate::project) struct WorkspaceBroker<'a> {
  pub(in crate::project) executable: &'a Path,
  pub(in crate::project) profile: &'a Path,
  pub(in crate::project) pin: blake3::Hash,
}

impl WorkspaceBroker<'_> {
  pub(super) fn command(&self, context: &BrokerContext<'_>, coordinator_id: Uuid) -> Command {
    let mut command = Command::new(self.executable);
    command
      .arg(WORKSPACE_COORDINATOR_ARG)
      .arg(self.profile)
      .arg(context.project_port.to_string())
      .arg(context.state_root)
      .arg(self.pin.to_hex().as_str())
      .arg(context.tokn_session)
      .arg(coordinator_id.to_string());
    command
  }
}

#[derive(Parser)]
#[command(no_binary_name = true, disable_help_flag = true)]
struct ChildArgs {
  profile: PathBuf,
  port: u16,
  state_root: PathBuf,
  profile_pin: String,
  daemon_executable: PathBuf,
  coordinator_id: Uuid,
}

/// Service the bundled executable's detached coordinator tool broker before opening a UI or CLI.
pub fn run_workspace_coordinator_if_requested() -> Option<Result<()>> {
  let mut args = std::env::args_os().skip(1);
  if args.next().as_deref() != Some(OsStr::new(WORKSPACE_COORDINATOR_ARG)) {
    return None;
  }
  Some((|| {
    let args = ChildArgs::try_parse_from(args).map_err(|_| anyhow::anyhow!("Invalid project coordinator arguments"))?;
    tokio::runtime::Builder::new_current_thread()
      .enable_all()
      .build()?
      .block_on(run_child(args))
  })())
}

async fn run_child(args: ChildArgs) -> Result<()> {
  ensure!(
    args.profile.is_absolute()
      && args.state_root.is_absolute()
      && args.daemon_executable.is_absolute()
      && !args.coordinator_id.is_nil()
      && args.port != 0,
    "Invalid project coordinator scope"
  );
  let state_root = cli::private_path(&args.state_root)?;
  ensure!(
    state_root == args.state_root,
    "The original local state directory moved"
  );
  let Profile {
    credential,
    certificate_der,
  } = load_original_profile(&args.profile, blake3::Hash::from_hex(&args.profile_pin)?)?;
  let client = Client::new(args.port, &certificate_der)?;
  let project = cli::snapshot(&client, &credential).await?;
  ensure!(
    project.project_id == credential.project_id
      && project.members.iter().any(|member| member.id == credential.member_id),
    "The project host did not confirm the original teammate profile"
  );
  let conversation = conversation_path(&state_root, &credential)?;
  let profile_dir = profile_dir(&args.profile)?.to_path_buf();
  let observer = WorkspaceObserver::new(args.profile, args.port, &credential, &certificate_der);
  serve(
    conversation,
    args.coordinator_id,
    client,
    credential,
    profile_dir,
    state_root,
    args.daemon_executable,
    args.port,
    Some(observer),
  )
  .await
}

pub(in crate::project) fn load_original_profile(path: &Path, expected: blake3::Hash) -> Result<Profile> {
  ensure!(
    cli::profile_path(Some(profile_dir(path)?))? == path,
    "The original project profile directory moved"
  );
  let profile = cli::load(path)?;
  ensure!(
    profile.coordinator_pin() == expected,
    "The original project profile or its certificate changed"
  );
  Ok(profile)
}

fn profile_dir(path: &Path) -> Result<&Path> {
  path
    .parent()
    .and_then(Path::parent)
    .context("Missing project profile directory")
}
