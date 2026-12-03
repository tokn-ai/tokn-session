use std::{io::ErrorKind, path::Path};

use anyhow::{Context, Result, ensure};

use super::{LOCAL_REFS, WorktreeTarget, git_directory, git_success, validate_commit};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Registration {
  Primary,
  Linked,
  Locked,
  Prunable,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CleanupObstruction {
  Files,
  GitOperation,
  Submodule,
}

#[derive(Default)]
pub(super) struct Entry {
  head: Option<String>,
  branch: Option<String>,
  detached: bool,
  bare: bool,
  pub(super) lock_reason: Option<Vec<u8>>,
  pub(super) prunable: bool,
}

pub(crate) fn registration(target: &WorktreeTarget) -> Result<Registration> {
  let primary = git_directory(&target.worktree, "--absolute-git-dir")? == target.git_common_dir;
  find(&target.worktree, &target.worktree)?
    .context("Git did not register the selected worktree")?
    .classify(target, primary)
}

pub(super) fn find(directory: &Path, selected: &Path) -> Result<Option<Entry>> {
  let output = git_success(directory, &["worktree", "list", "--porcelain", "-z"])?;
  parse(&output, selected)
}

fn parse(output: &[u8], selected: &Path) -> Result<Option<Entry>> {
  ensure!(
    output.len() <= 4 * 1024 * 1024 && output.ends_with(b"\0\0"),
    "Invalid Git worktree status output"
  );
  let mut fields = output.split(|byte| *byte == 0);
  let mut registration = None;
  while let Some(field) = fields.next().filter(|field| !field.is_empty()) {
    let path = field
      .strip_prefix(b"worktree ")
      .context("Invalid Git worktree record")?;
    let attributes: Vec<_> = fields.by_ref().take_while(|field| !field.is_empty()).collect();
    let Ok(path) = std::str::from_utf8(path) else { continue };
    let path = Path::new(path);
    if !matches_destination(path, selected) {
      continue;
    }
    ensure!(registration.is_none(), "Git listed the selected worktree twice");
    let mut entry = Entry::default();
    for attribute in attributes {
      if let Some(value) = attribute.strip_prefix(b"HEAD ") {
        let head = std::str::from_utf8(value)?;
        validate_commit(head)?;
        ensure!(
          entry.head.replace(head.to_owned()).is_none(),
          "Duplicate Git worktree HEAD"
        );
      } else if let Some(value) = attribute.strip_prefix(b"branch ") {
        let name = std::str::from_utf8(value)?
          .strip_prefix(LOCAL_REFS)
          .context("Invalid Git worktree branch")?;
        ensure!(
          entry.branch.replace(name.to_owned()).is_none(),
          "Duplicate Git worktree branch"
        );
      } else if attribute == b"detached" {
        ensure!(!entry.detached, "Duplicate Git worktree detach marker");
        entry.detached = true;
      } else if attribute == b"bare" {
        entry.bare = true;
      } else if let Some(reason) = lock_reason(attribute) {
        ensure!(
          entry.lock_reason.replace(reason.to_vec()).is_none(),
          "Duplicate Git worktree lock marker"
        );
      } else if attribute == b"prunable" || attribute.starts_with(b"prunable ") {
        entry.prunable = true;
      }
    }
    registration = Some(entry);
  }
  Ok(registration)
}

fn matches_destination(path: &Path, selected: &Path) -> bool {
  if path == selected {
    return true;
  }
  match path.canonicalize() {
    Ok(path) => path == selected,
    // A still-registered but removed worktree may have been added through a
    // different path to the same parent directory.
    Err(error) if error.kind() == ErrorKind::NotFound => path
      .parent()
      .zip(path.file_name())
      .and_then(|(parent, name)| parent.canonicalize().ok().map(|parent| parent.join(name)))
      .is_some_and(|path| path == selected),
    Err(_) => false,
  }
}

fn lock_reason(attribute: &[u8]) -> Option<&[u8]> {
  if attribute == b"locked" {
    return Some(b"");
  }
  attribute.strip_prefix(b"locked ")
}

impl Entry {
  pub(super) fn classify(&self, target: &WorktreeTarget, primary: bool) -> Result<Registration> {
    ensure!(!self.bare, "The selected worktree is bare");
    let head = self.head.as_deref().context("Git worktree HEAD is unavailable")?;
    let branch = self.branch.as_deref();
    ensure!(
      head == target.head && branch == target.branch.as_deref() && self.detached == branch.is_none(),
      "The selected worktree changed during registration inspection"
    );
    Ok(if primary {
      Registration::Primary
    } else if self.lock_reason.is_some() {
      Registration::Locked
    } else if self.prunable {
      Registration::Prunable
    } else {
      Registration::Linked
    })
  }
}

pub(crate) fn cleanup_obstruction(target: &WorktreeTarget) -> Result<Option<CleanupObstruction>> {
  let git_dir = git_directory(&target.worktree, "--absolute-git-dir")?;
  for marker in [
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "REBASE_HEAD",
    "rebase-merge",
    "rebase-apply",
    "sequencer",
    "BISECT_START",
  ] {
    match git_dir.join(marker).symlink_metadata() {
      Ok(_) => return Ok(Some(CleanupObstruction::GitOperation)),
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
      Err(error) => return Err(error.into()),
    }
  }
  let files = git_success(
    &target.worktree,
    &[
      "status",
      "--porcelain=v1",
      "-z",
      "--ignored=matching",
      "--untracked-files=normal",
      "--ignore-submodules=none",
    ],
  )?;
  if !files.is_empty() {
    return Ok(Some(CleanupObstruction::Files));
  }
  let index = git_success(&target.worktree, &["ls-files", "--stage", "-z", "--"])?;
  if index
    .split(|byte| *byte == 0)
    .any(|field| field.starts_with(b"160000 "))
  {
    return Ok(Some(CleanupObstruction::Submodule));
  }
  Ok(None)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn registration_binds_the_exact_git_path_head_and_branch() -> Result<()> {
    let root = tempfile::tempdir()?.path().canonicalize()?;
    let target = WorktreeTarget {
      worktree: root.join("selected\nworktree"),
      git_common_dir: root.join("main/.git"),
      branch: Some("topic".into()),
      head: "a".repeat(40),
      base_ref: "refs/heads/dev".into(),
      base_head: "b".repeat(40),
      dirty: false,
    };
    let record = |attributes: &str| {
      format!(
        "worktree {}\0HEAD {}\0branch refs/heads/topic\0{attributes}\0",
        target.worktree.display(),
        target.head
      )
    };
    let classify = |output: &str, primary| {
      parse(output.as_bytes(), &target.worktree)?
        .context("Missing registration")?
        .classify(&target, primary)
    };
    assert_eq!(classify(&record(""), false)?, Registration::Linked);
    assert_eq!(classify(&record(""), true)?, Registration::Primary);
    assert_eq!(
      classify(&record("locked quiescent\nvolume\0"), false)?,
      Registration::Locked
    );
    assert_eq!(
      parse(record("locked exact marker\0").as_bytes(), &target.worktree)?
        .context("Missing registration")?
        .lock_reason
        .as_deref(),
      Some(b"exact marker".as_slice())
    );
    assert_eq!(classify(&record("prunable stale\0"), false)?, Registration::Prunable);
    assert!(classify(&record("").replace("refs/heads/topic", "refs/heads/other"), false).is_err());
    assert!(classify(&record("").replace(&target.head, &target.base_head), false).is_err());
    assert!(parse(record("").repeat(2).as_bytes(), &target.worktree).is_err());
    Ok(())
  }

  #[test]
  fn ignored_files_and_in_progress_operations_block_cleanup() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    git_success(&root, &["init", "--initial-branch=dev"])?;
    std::fs::write(root.join(".gitignore"), "fixture-cache\n")?;
    git_success(&root, &["add", ".gitignore"])?;
    git_success(
      &root,
      &[
        "-c",
        "user.name=Swarm Fixture",
        "-c",
        "user.email=swarm@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-m",
        "seed fixture",
      ],
    )?;
    let target = super::super::inspect(&root, "dev")?;
    assert_eq!(registration(&target)?, Registration::Primary);
    assert_eq!(cleanup_obstruction(&target)?, None);
    std::fs::write(root.join("fixture-cache"), "private output")?;
    assert!(!super::super::inspect(&root, "dev")?.dirty);
    assert_eq!(cleanup_obstruction(&target)?, Some(CleanupObstruction::Files));
    std::fs::write(target.git_common_dir.join("CHERRY_PICK_HEAD"), &target.head)?;
    assert_eq!(cleanup_obstruction(&target)?, Some(CleanupObstruction::GitOperation));
    Ok(())
  }
}
