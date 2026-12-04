use std::{
  fs,
  io::ErrorKind,
  path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::registration;
use super::{
  LOCAL_REFS, Registration, WorktreeTarget, checkout_location, git, git_directory, git_line, git_success, github_slug,
  observe_checkout, resolve_base, validate_remote_name,
};

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Target {
  pub(crate) source: PathBuf,
  pub(crate) git_common_dir: PathBuf,
  pub(crate) destination: PathBuf,
  pub(crate) branch: String,
  pub(crate) base_ref: String,
  pub(crate) base_head: String,
  pub(crate) remote: Option<String>,
  pub(crate) repository: Option<String>,
  remote_fingerprint: Option<String>,
}

pub(crate) fn preview(
  source: &Path,
  destination: &Path,
  base: &str,
  branch: &str,
  remote: Option<&str>,
) -> Result<Target> {
  let (source, git_common_dir) = checkout_location(source)?;
  let destination = resolve_destination(destination)?;
  ensure!(
    !destination.starts_with(&git_common_dir),
    "Choose a worktree destination outside the Git data directory"
  );
  verify_absent(&source, &destination, branch)?;
  let (base_ref, base_head) = resolve_base(&source, base)?;
  let remote = match remote {
    Some(remote) => Some(remote),
    None => default_remote(&source)?,
  };
  let (repository, remote_fingerprint) = match remote {
    Some(remote) => {
      let (repository, fingerprint) = resolve_remote(&source, remote)?;
      (repository, Some(fingerprint))
    }
    None => (None, None),
  };
  Ok(Target {
    source,
    git_common_dir,
    destination,
    branch: branch.to_owned(),
    base_ref,
    base_head,
    remote: remote.map(str::to_owned),
    repository,
    remote_fingerprint,
  })
}

impl Target {
  pub(crate) fn verify_remote(&self, worktree: &Path) -> Result<()> {
    let Some(remote) = self.remote.as_deref() else {
      ensure!(
        default_remote(worktree)?.is_none(),
        "The default Git remote changed since worktree preparation"
      );
      return Ok(());
    };
    let (repository, fingerprint) = resolve_remote(worktree, remote)?;
    ensure!(
      repository == self.repository && Some(fingerprint) == self.remote_fingerprint,
      "The selected Git remote changed since worktree preparation"
    );
    if let Some(repository) = &self.repository {
      super::publication::discover(worktree, remote, repository)?;
    }
    Ok(())
  }

  pub(crate) fn create(&self, request_id: Uuid) -> Result<()> {
    let reason = lock_reason(request_id)?;
    ensure!(
      &preview(
        &self.source,
        &self.destination,
        &self.base_ref,
        &self.branch,
        self.remote.as_deref(),
      )? == self,
      "The source repository, base, remote, or destination changed since preview"
    );

    // Git accepts an existing empty directory. Make that directory ourselves
    // to acquire the path even against confirmations using different state roots.
    fs::create_dir(&self.destination).context("Could not reserve the approved worktree destination")?;
    #[cfg(unix)]
    let reservation = fs::File::open(&self.destination).ok();
    let destination = self
      .destination
      .to_str()
      .context("The worktree destination must be UTF-8")?;
    let creation = git_success(
      &self.source,
      &[
        "worktree",
        "add",
        "--no-track",
        "--lock",
        "--reason",
        &reason,
        "-b",
        &self.branch,
        "--",
        destination,
        &self.base_head,
      ],
    );
    #[cfg(unix)]
    if let Err(error) = &creation
      && let Some(reservation) = reservation
    {
      self
        .clear_empty_reservation(&reservation)
        .with_context(|| format!("Git creation failed and the reserved destination needs inspection. {error:#}"))?;
    }
    creation.context("Git did not confirm creation; retry the same request")?;
    Ok(())
  }

  #[cfg(unix)]
  fn clear_empty_reservation(&self, reservation: &fs::File) -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    let owned = reservation.metadata()?;
    if !owned.is_dir() || registration::find(&self.source, &self.destination)?.is_some() {
      return Ok(());
    }
    let current = match self.destination.symlink_metadata() {
      Ok(metadata) => metadata,
      Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
      Err(error) => return Err(error.into()),
    };
    if !current.is_dir() || (current.dev(), current.ino()) != (owned.dev(), owned.ino()) {
      return Ok(());
    }
    // An external writer may have populated the directory during Git's
    // attempt. Never remove anything inside the reserved directory.
    match fs::remove_dir(&self.destination) {
      Ok(()) => Ok(()),
      Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::DirectoryNotEmpty) => Ok(()),
      Err(error) => Err(error.into()),
    }
  }

  pub(crate) fn recover_locked(&self, request_id: Uuid) -> Result<Option<WorktreeTarget>> {
    let reason = lock_reason(request_id)?;
    let Some(entry) = destination_entry(&self.destination)? else {
      ensure!(
        checkout_location(&self.source)? == (self.source.clone(), self.git_common_dir.clone()),
        "The source repository changed since preview"
      );
      // The path can be missing while a prior Git attempt left a branch or
      // registration behind. Treat that as ambiguous and preserve it.
      verify_absent(&self.source, &self.destination, &self.branch)?;
      return Ok(None);
    };
    ensure!(
      entry.is_dir() && self.destination.canonicalize()? == self.destination,
      "The worktree destination is occupied by an unrelated path"
    );
    let (worktree, git_common_dir) = checkout_location(&self.destination)
      .context("The destination is not a verified Git worktree; inspect it before retrying")?;
    ensure!(
      worktree == self.destination && git_common_dir == self.git_common_dir,
      "The saved worktree destination resolves to a different repository"
    );
    // A teammate may advance or remove the base ref after Git creates the
    // branch. Recovery records the exact approved commit independently.
    let checkout = observe_checkout(worktree, git_common_dir, &self.base_ref, &self.base_head)?;
    ensure!(
      checkout.branch.as_deref() == Some(self.branch.as_str()) && checkout.head == self.base_head && !checkout.dirty,
      "The saved worktree does not match the approved repository, branch, or commit"
    );
    let entry =
      registration::find(&self.destination, &self.destination)?.context("Git did not register the saved worktree")?;
    let linked = git_directory(&self.destination, "--absolute-git-dir")? != self.git_common_dir;
    ensure!(
      linked
        && !entry.prunable
        && entry.lock_reason.as_deref() == Some(reason.as_bytes())
        && entry.classify(&checkout, false)? == Registration::Locked,
      "Git did not register this checkout for the same provisioning request"
    );
    Ok(Some(checkout))
  }

  pub(crate) fn release(&self, request_id: Uuid) -> Result<()> {
    let reason = lock_reason(request_id)?;
    if !destination_entry(&self.destination)?.is_some_and(|entry| entry.is_dir())
      || self.destination.canonicalize()? != self.destination
      || git_directory(&self.destination, "--show-toplevel").ok().as_ref() != Some(&self.destination)
      || git_directory(&self.destination, "--git-common-dir").ok().as_ref() != Some(&self.git_common_dir)
    {
      return Ok(());
    }
    let entry = registration::find(&self.destination, &self.destination)?;
    if entry.is_some_and(|entry| entry.lock_reason.as_deref() == Some(reason.as_bytes())) {
      let destination = self
        .destination
        .to_str()
        .context("The worktree destination must be UTF-8")?;
      git_success(&self.destination, &["worktree", "unlock", "--", destination])?;
    }
    Ok(())
  }
}

fn lock_reason(request_id: Uuid) -> Result<String> {
  ensure!(!request_id.is_nil(), "A worktree request ID cannot be nil");
  Ok(format!("tokn-swarm prepare {request_id}"))
}

fn resolve_destination(destination: &Path) -> Result<PathBuf> {
  let name = destination.file_name().context("Choose a new worktree directory")?;
  let parent = destination
    .parent()
    .filter(|parent| !parent.as_os_str().is_empty())
    .unwrap_or_else(|| Path::new("."))
    .canonicalize()
    .context("Choose an existing parent directory for the worktree")?;
  ensure!(parent.is_dir(), "The worktree parent must be a directory");
  let path = parent.join(name);
  ensure!(path.to_str().is_some(), "The worktree destination must be UTF-8");
  Ok(path)
}

fn destination_entry(destination: &Path) -> Result<Option<fs::FileType>> {
  match destination.symlink_metadata() {
    Ok(metadata) => Ok(Some(metadata.file_type())),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
    Err(error) => Err(error).context("Could not inspect the worktree destination"),
  }
}

fn verify_absent(source: &Path, destination: &Path, branch: &str) -> Result<()> {
  ensure!(
    destination_entry(destination)?.is_none() && registration::find(source, destination)?.is_none(),
    "The worktree destination already exists or is still registered"
  );
  ensure!(
    !branch.is_empty()
      && branch.len() <= 1024
      && !branch.starts_with('-')
      && !branch.starts_with("refs/")
      && !branch.bytes().any(|byte| byte.is_ascii_control()),
    "Specify a new local branch name"
  );
  let checked = git(source, &["check-ref-format", "--branch", branch])?;
  ensure!(
    checked.status.success() && git_line(checked.stdout)? == branch,
    "Specify a valid new local branch name"
  );
  let reference = format!("{LOCAL_REFS}{branch}");
  let mut args = vec!["for-each-ref", "--format=%(refname)", "--", reference.as_str()];
  args.extend(
    reference
      .match_indices('/')
      .skip(2)
      .map(|(offset, _)| &reference[..offset]),
  );
  let refs = git_success(source, &args)?;
  let conflicts = refs.split(|&byte| byte == b'\n').any(|value| {
    let value = value.strip_suffix(b"\r").unwrap_or(value);
    let selected = reference.as_bytes();
    selected == value
      || value.strip_prefix(selected).is_some_and(|tail| tail.starts_with(b"/"))
      || selected.strip_prefix(value).is_some_and(|tail| tail.starts_with(b"/"))
  });
  ensure!(
    !conflicts,
    "The selected branch already exists or conflicts with another ref"
  );
  Ok(())
}

fn resolve_remote(source: &Path, remote: &str) -> Result<(Option<String>, String)> {
  validate_remote_name(remote)?;
  let fetch = git(source, &["remote", "get-url", "--", remote])?;
  let push = git(source, &["remote", "get-url", "--push", "--all", "--", remote])?;
  ensure!(
    fetch.status.success() && push.status.success() && !fetch.stdout.is_empty() && !push.stdout.is_empty(),
    "The selected Git remote is unavailable"
  );
  let repository = github_slug(&git_line(fetch.stdout.clone())?).ok();
  let mut hasher = blake3::Hasher::new_derive_key("tokn swarm prepared worktree Git remote v1");
  hasher.update(&(fetch.stdout.len() as u64).to_le_bytes());
  hasher.update(&fetch.stdout);
  hasher.update(&push.stdout);
  Ok((repository, hasher.finalize().to_hex().to_string()))
}

fn default_remote(source: &Path) -> Result<Option<&'static str>> {
  let remotes = git(source, &["remote"])?;
  ensure!(remotes.status.success(), "Could not inspect the configured Git remotes");
  Ok(
    remotes
      .stdout
      .split(|&byte| byte == b'\n')
      .any(|line| line.strip_suffix(b"\r").unwrap_or(line) == b"origin")
      .then_some("origin"),
  )
}

#[cfg(test)]
mod tests {
  use super::*;

  const REMOTE: &str = "ssh://git@github.com/fixture-owner/swarm.git";

  struct Fixture {
    _directory: tempfile::TempDir,
    source: PathBuf,
    destination: PathBuf,
  }

  impl Fixture {
    fn new() -> Result<Self> {
      let scratch = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target");
      fs::create_dir_all(&scratch)?;
      let directory = tempfile::Builder::new()
        .prefix("swarm-worktree-test-")
        .tempdir_in(scratch)?;
      let root = directory.path().canonicalize()?;
      let source = root.join("main");
      fs::create_dir(&source)?;
      git_success(&source, &["init", "--initial-branch=dev"])?;
      git_success(&source, &["config", "core.hooksPath", "fixture-no-hooks"])?;
      git_success(&source, &["remote", "add", "origin", REMOTE])?;
      fs::write(source.join("fixture.txt"), "committed seed\n")?;
      git_success(&source, &["add", "fixture.txt"])?;
      let fixture = Self {
        _directory: directory,
        source,
        destination: root.join("branch checkout"),
      };
      fixture.commit("seed the fixture")?;
      Ok(fixture)
    }

    fn commit(&self, title: &str) -> Result<()> {
      git_success(
        &self.source,
        &[
          "-c",
          "user.name=Swarm Fixture",
          "-c",
          "user.email=swarm@example.invalid",
          "-c",
          "commit.gpgsign=false",
          "commit",
          "--allow-empty",
          "-m",
          title,
        ],
      )?;
      Ok(())
    }

    fn preview(&self, branch: &str) -> Result<Target> {
      preview(&self.source, &self.destination, "dev", branch, Some("origin"))
    }
  }

  #[test]
  fn owned_checkout_recovers_the_pinned_commit_and_releases_only_its_marker() -> Result<()> {
    let fixture = Fixture::new()?;
    let before = git_success(&fixture.source, &["worktree", "list", "--porcelain", "-z"])?;
    let target = fixture.preview("feature/exact")?;
    let id = Uuid::new_v4();
    let foreign = Uuid::new_v4();
    assert_eq!(
      git_success(&fixture.source, &["worktree", "list", "--porcelain", "-z"])?,
      before
    );
    assert_eq!(target.recover_locked(id)?, None);
    target.create(id)?;
    assert_eq!(
      fs::read_to_string(target.destination.join("fixture.txt"))?,
      "committed seed\n"
    );
    assert!(target.recover_locked(foreign).is_err());
    target.release(foreign)?;
    assert!(target.recover_locked(id)?.is_some());

    fs::write(target.destination.join("foreign.txt"), "user data")?;
    assert!(target.recover_locked(id).is_err());
    fs::remove_file(target.destination.join("foreign.txt"))?;
    fixture.commit("advance dev after Git added the worktree")?;
    let prepared = target.recover_locked(id)?.context("Missing prepared worktree")?;
    assert_eq!(prepared.branch.as_deref(), Some("feature/exact"));
    assert_eq!(prepared.head, target.base_head);
    assert_eq!(prepared.base_head, target.base_head);
    assert_ne!(
      super::super::inspect(&target.destination, "dev")?.base_head,
      prepared.base_head
    );
    git_success(&fixture.source, &["switch", "--detach"])?;
    git_success(&fixture.source, &["branch", "--delete", "dev"])?;
    assert_eq!(target.recover_locked(id)?.as_ref(), Some(&prepared));

    target.release(id)?;
    target.release(id)?;
    assert_eq!(super::super::registration(&prepared)?, Registration::Linked);
    assert!(target.recover_locked(id).is_err());
    Ok(())
  }

  #[test]
  fn stale_remote_or_base_and_occupied_locations_preserve_existing_state() -> Result<()> {
    let fixture = Fixture::new()?;
    assert!(
      preview(
        &fixture.source,
        &fixture.source.join(".git/invalid-destination"),
        "dev",
        "topic",
        None,
      )
      .is_err()
    );
    let raw = "https://sample:fake-credential@github.com/fixture-owner/swarm";
    git_success(&fixture.source, &["remote", "set-url", "origin", raw])?;
    let target = fixture.preview("topic")?;
    assert_eq!(target.repository, None);
    assert!(!serde_json::to_string(&target)?.contains("fake-credential"));
    git_success(&fixture.source, &["remote", "set-url", "--push", "origin", REMOTE])?;
    assert!(target.create(Uuid::new_v4()).is_err());
    git_success(&fixture.source, &["remote", "set-url", "origin", REMOTE])?;
    let target = fixture.preview("topic")?;
    assert_eq!(target.repository.as_deref(), Some("fixture-owner/swarm"));
    fixture.commit("advance dev after preview")?;
    assert!(target.create(Uuid::new_v4()).is_err());
    assert!(!fixture.destination.try_exists()?);

    let retired = fixture.preview("retired")?;
    git_success(&fixture.source, &["branch", "retired"])?;
    assert!(retired.recover_locked(Uuid::new_v4()).is_err());
    assert!(retired.create(Uuid::new_v4()).is_err());
    assert!(fixture.preview("retired/topic").is_err());
    assert!(!fixture.destination.try_exists()?);

    let target = fixture.preview("topic")?;
    fs::create_dir(&fixture.destination)?;
    fs::write(fixture.destination.join("keep.txt"), "keep")?;
    assert!(fixture.preview("topic").is_err());
    assert!(target.create(Uuid::new_v4()).is_err());
    assert!(target.recover_locked(Uuid::new_v4()).is_err());
    assert_eq!(fs::read_to_string(fixture.destination.join("keep.txt"))?, "keep");
    Ok(())
  }

  #[test]
  fn competing_confirmations_cannot_claim_one_checkout() -> Result<()> {
    let fixture = Fixture::new()?;
    let first = fixture.preview("first")?;
    let second = fixture.preview("second")?;
    let first_id = Uuid::new_v4();
    let second_id = Uuid::new_v4();
    let (first_won, second_won) = std::thread::scope(|scope| {
      let first_handle = scope.spawn(|| first.create(first_id));
      let second_handle = scope.spawn(|| second.create(second_id));
      (
        first_handle.join().expect("first confirmation panicked").is_ok(),
        second_handle.join().expect("second confirmation panicked").is_ok(),
      )
    });
    assert_ne!(first_won, second_won);
    let (winner, winner_id, loser, loser_id) = if first_won {
      (first, first_id, second, second_id)
    } else {
      (second, second_id, first, first_id)
    };
    assert!(loser.recover_locked(loser_id).is_err());
    loser.release(loser_id)?;
    assert!(winner.recover_locked(winner_id)?.is_some());
    winner.release(winner_id)?;
    Ok(())
  }

  #[test]
  fn an_omitted_remote_permits_an_offline_repository_and_pins_absence() -> Result<()> {
    let fixture = Fixture::new()?;
    git_success(&fixture.source, &["remote", "remove", "origin"])?;
    assert!(fixture.preview("offline").is_err());
    let local = || preview(&fixture.source, &fixture.destination, "dev", "offline", None);
    let target = local()?;
    assert_eq!(target.remote, None);
    assert_eq!(target.repository, None);
    git_success(&fixture.source, &["remote", "add", "origin", REMOTE])?;
    assert!(target.create(Uuid::new_v4()).is_err());
    assert_eq!(local()?.remote.as_deref(), Some("origin"));
    assert!(!fixture.destination.try_exists()?);
    git_success(&fixture.source, &["remote", "remove", "origin"])?;
    let request = Uuid::new_v4();
    target.create(request)?;
    assert!(target.recover_locked(request)?.is_some());
    target.release(request)?;
    Ok(())
  }

  #[cfg(unix)]
  #[test]
  fn an_observed_failure_before_registration_can_be_retried() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new()?;
    let target = fixture.preview("retry")?;
    let hooks = fixture.source.join("fixture-no-hooks");
    fs::create_dir(&hooks)?;
    let hook = hooks.join("reference-transaction");
    fs::write(
      &hook,
      "#!/bin/sh\nif [ \"$1\" = prepared ]; then\n  echo 'fixture rejects branch creation' >&2\n  exit 1\nfi\n",
    )?;
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o700))?;
    let request = Uuid::new_v4();
    let error = target
      .create(request)
      .expect_err("the fixture must reject branch creation");
    assert!(format!("{error:#}").contains("fixture rejects branch creation"));
    assert!(!fixture.destination.try_exists()?);
    assert_eq!(target.recover_locked(request)?, None);

    fs::remove_file(hook)?;
    target.create(request)?;
    assert!(target.recover_locked(request)?.is_some());
    target.release(request)?;
    Ok(())
  }
}
