use std::{
  ffi::OsStr,
  path::{Path, PathBuf},
  process::Command,
};

use anyhow::{Context, Result, ensure};
use clap::Parser;
use uuid::Uuid;

use crate::project::Credential;
use crate::project::cli::{Profile, load, private_path};
use crate::project::local_job::{LocalJobReader, NotLocalRunner};
use crate::project::transport::Client;
use crate::project::watch_process::wait_for_lease;
use crate::runs::Runs;

use super::{publish, recovery};

const WORKSPACE_OBSERVER_ARG: &str = "--swarm-job-observer";

pub(in crate::project) struct WorkspaceObserver {
  profile: PathBuf,
  port: u16,
  profile_pin: blake3::Hash,
}

impl WorkspaceObserver {
  pub(in crate::project) fn new(profile: PathBuf, port: u16, credential: &Credential, certificate_der: &[u8]) -> Self {
    Self {
      profile,
      port,
      profile_pin: profile_pin(credential, certificate_der),
    }
  }

  pub(in crate::project) async fn start(
    &self,
    executable: &Path,
    state_dir: &Path,
    runs: &Runs,
    job: Uuid,
  ) -> Result<()> {
    ensure!(
      executable.is_absolute(),
      "The local Swarm observer needs an absolute executable path"
    );
    let _start = wait_for_lease(&runs.observer_start_path(job), recovery::START_WINDOW).await?;
    if recovery::observer_held(runs, job)? {
      return Ok(());
    }
    let mut command = Command::new(executable);
    command
      .arg(WORKSPACE_OBSERVER_ARG)
      .arg(&self.profile)
      .arg(self.port.to_string())
      .arg(state_dir)
      .arg(self.profile_pin.to_hex().as_str())
      .arg(job.to_string())
      .current_dir(state_dir);
    let launch = recovery::launch(runs, command, job).await;
    if launch.is_err() && recovery::observer_held(runs, job)? {
      // A standalone observer can take the lease between our probe and child startup.
      return Ok(());
    }
    launch
  }
}

#[derive(Parser)]
#[command(no_binary_name = true, disable_help_flag = true)]
struct ChildArgs {
  profile: PathBuf,
  port: u16,
  state_dir: PathBuf,
  profile_pin: String,
  job: Uuid,
}

/// Service the bundled executable's detached observer entry point before opening a UI or CLI.
pub fn run_workspace_observer_if_requested() -> Option<Result<()>> {
  let mut args = std::env::args_os().skip(1);
  if args.next().as_deref() != Some(OsStr::new(WORKSPACE_OBSERVER_ARG)) {
    return None;
  }
  Some((|| {
    let args = ChildArgs::try_parse_from(args).map_err(|_| anyhow::anyhow!("Invalid Swarm observer arguments"))?;
    tokio::runtime::Builder::new_current_thread()
      .enable_all()
      .build()?
      .block_on(run_child(args))
  })())
}

async fn run_child(args: ChildArgs) -> Result<()> {
  ensure!(
    args.profile.is_absolute() && args.state_dir.is_absolute() && !args.job.is_nil(),
    "Invalid Swarm observer scope"
  );
  let profile_directory = args.profile.parent().context("Missing Swarm profile directory")?;
  ensure!(
    private_path(profile_directory)? == profile_directory,
    "The original Swarm profile directory moved"
  );
  let state_dir = private_path(&args.state_dir)?;
  ensure!(state_dir == args.state_dir, "The original Swarm state directory moved");
  let Profile {
    credential,
    certificate_der,
  } = load_original_profile(&args.profile, blake3::Hash::from_hex(&args.profile_pin)?)?;
  let client = Client::new(args.port, &certificate_der)?;
  let runs = Runs::open_existing_project(
    &state_dir.join("project-workers"),
    credential.project_id,
    credential.member_id,
  )?
  .ok_or(NotLocalRunner)?;
  let (admission, _) = LocalJobReader::new(&client, &credential, &runs).load(args.job).await?;
  publish(&client, &credential, &runs, admission).await
}

fn profile_pin(credential: &Credential, certificate_der: &[u8]) -> blake3::Hash {
  let mut hasher = blake3::Hasher::new_derive_key("tokn swarm workspace observer profile v1");
  hasher.update(credential.digest().as_bytes());
  hasher.update(certificate_der);
  hasher.finalize()
}

fn load_original_profile(path: &Path, expected: blake3::Hash) -> Result<Profile> {
  let profile = load(path)?;
  ensure!(
    profile_pin(&profile.credential, &profile.certificate_der) == expected,
    "The original Swarm profile or its certificate changed"
  );
  Ok(profile)
}

#[cfg(test)]
mod tests {
  use tokn_session_storage::update_private_json;

  use super::*;

  #[test]
  fn observer_rejects_a_replaced_credential_or_certificate() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let file = directory.path().join("credential.json");
    let project = Uuid::new_v4();
    let member = Uuid::new_v4();
    let original = Profile {
      credential: Credential::generate(project, member),
      certificate_der: vec![1, 2],
    };
    let pin = profile_pin(&original.credential, &original.certificate_der);
    update_private_json(&file, 4096, |_| Ok(original)).map_err(anyhow::Error::msg)?;
    assert!(load_original_profile(&file, pin).is_ok());
    update_private_json(&file, 4096, |saved: Option<Profile>| {
      let mut saved = saved.ok_or("Missing saved profile")?;
      saved.certificate_der.push(3);
      Ok(saved)
    })
    .map_err(anyhow::Error::msg)?;
    assert!(load_original_profile(&file, pin).is_err());
    update_private_json(&file, 4096, |_| {
      Ok(Profile {
        credential: Credential::generate(project, member),
        certificate_der: vec![1, 2],
      })
    })
    .map_err(anyhow::Error::msg)?;
    assert!(load_original_profile(&file, pin).is_err());
    Ok(())
  }
}
