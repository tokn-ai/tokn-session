use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
  path::{Path, PathBuf},
  process::{Command, Output},
};

pub(crate) mod provision;
pub(crate) mod publication;
mod registration;
pub(crate) use registration::{Registration, cleanup_obstruction, registration};

const LOCAL_REFS: &str = "refs/heads/";
const REMOTE_REFS: &str = "refs/remotes/";

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorktreeTarget {
  pub(crate) worktree: PathBuf,
  pub(crate) git_common_dir: PathBuf,
  pub(crate) branch: Option<String>,
  pub(crate) head: String,
  pub(crate) base_ref: String,
  pub(crate) base_head: String,
  pub(crate) dirty: bool,
}

impl WorktreeTarget {
  pub(crate) fn same_anchors(&self, other: &Self) -> bool {
    self.worktree == other.worktree
      && self.git_common_dir == other.git_common_dir
      && self.branch == other.branch
      && self.head == other.head
      && self.base_ref == other.base_ref
      && self.base_head == other.base_head
  }

  pub(crate) fn matches_base(&self, base: &str) -> Result<bool> {
    Ok(base_candidates(base)?.contains(&self.base_ref))
  }
}

pub(crate) fn inspect(directory: &Path, base: &str) -> Result<WorktreeTarget> {
  let (worktree, git_common_dir) = checkout_location(directory)?;
  let baseline = resolve_base(&worktree, base)?;
  let target = observe_checkout(worktree, git_common_dir, &baseline.0, &baseline.1)?;
  ensure!(
    resolve_base(&target.worktree, base)? == baseline,
    "Git base changed during inspection; inspect it again"
  );
  Ok(target)
}

fn checkout_location(directory: &Path) -> Result<(PathBuf, PathBuf)> {
  let worktree = directory
    .canonicalize()
    .with_context(|| format!("Cannot resolve worktree {}", directory.display()))?;
  ensure!(worktree.is_dir(), "{} is not a directory", worktree.display());
  let top_level = git_directory(&worktree, "--show-toplevel").context("Expected a Git worktree")?;
  ensure!(
    top_level == worktree,
    "Select the Git worktree root at {}",
    top_level.display()
  );
  let git_common_dir =
    git_directory(&worktree, "--git-common-dir").context("Cannot resolve the Git common directory")?;
  Ok((worktree, git_common_dir))
}

fn observe_checkout(
  worktree: PathBuf,
  git_common_dir: PathBuf,
  base_ref: &str,
  base_head: &str,
) -> Result<WorktreeTarget> {
  let checkout = checkout_head(&worktree)?;
  let status = git_success(
    &worktree,
    &[
      "status",
      "--porcelain=v1",
      "-z",
      "--untracked-files=normal",
      "--ignore-submodules=none",
    ],
  )?;
  ensure!(
    checkout_head(&worktree)? == checkout,
    "Git worktree changed during inspection; inspect it again"
  );
  let (branch, head) = checkout;
  Ok(WorktreeTarget {
    worktree,
    git_common_dir,
    branch,
    head,
    base_ref: base_ref.to_owned(),
    base_head: base_head.to_owned(),
    dirty: !status.is_empty(),
  })
}

pub(crate) fn github_remote(target: &WorktreeTarget, remote: &str) -> Result<String> {
  validate_remote_name(remote)?;
  let url = git_line(git_success(&target.worktree, &["remote", "get-url", "--", remote])?)?;
  github_slug(&url)
}

fn validate_remote_name(remote: &str) -> Result<()> {
  ensure!(
    !remote.is_empty()
      && remote.len() <= 128
      && !remote.starts_with('-')
      && remote
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')),
    "Specify a named Git remote"
  );
  Ok(())
}

pub(crate) fn is_ancestor(target: &WorktreeTarget, ancestor: &str, descendant: &str) -> Result<bool> {
  validate_commit(ancestor)?;
  validate_commit(descendant)?;
  if commit_at(&target.worktree, ancestor)?.as_deref() != Some(ancestor) {
    return Ok(false);
  }
  let output = git(&target.worktree, &["merge-base", "--is-ancestor", ancestor, descendant])?;
  Ok(optional_output(output, "check whether the Git history contains the commit")?.is_some())
}

fn github_slug(url: &str) -> Result<String> {
  let slug = ["https://github.com/", "git@github.com:", "ssh://git@github.com/"]
    .iter()
    .find_map(|prefix| url.strip_prefix(prefix))
    .context("the selected remote must point to a GitHub repository")?;
  let slug = slug.strip_suffix(".git").unwrap_or(slug);
  crate::forge::validate_repository(slug)?;
  Ok(slug.to_owned())
}

fn git_directory(directory: &Path, flag: &str) -> Result<PathBuf> {
  let output = git_success(directory, &["rev-parse", "--path-format=absolute", flag])?;
  let path = PathBuf::from(git_line(output)?);
  ensure!(path.is_absolute(), "Git returned a non-absolute directory");
  let path = path.canonicalize()?;
  ensure!(path.is_dir() && path.to_str().is_some(), "Invalid Git directory");
  Ok(path)
}

fn checkout_head(directory: &Path) -> Result<(Option<String>, String)> {
  let reference = symbolic_ref(directory, "HEAD")?;
  if let Some(reference) = &reference {
    ensure!(
      git(directory, &["show-ref", "--verify", "--quiet", "--", reference])?
        .status
        .success(),
      "Worktree has no checked-out commit"
    );
  }
  let branch = reference
    .as_deref()
    .map(|name| name.strip_prefix(LOCAL_REFS).context("HEAD is not a local branch"))
    .transpose()?
    .map(str::to_owned);
  let head = commit_at(directory, "HEAD")?.context("Worktree has no checked-out commit")?;
  Ok((branch, head))
}

fn resolve_base(directory: &Path, base: &str) -> Result<(String, String)> {
  let candidates = base_candidates(base)?;
  ensure!(
    git(directory, &["check-ref-format", &candidates[0]])?.status.success(),
    "Base must be a valid branch or remote-tracking ref"
  );
  let mut args = vec![
    "for-each-ref",
    "--format=%(refname)%00%(objectname)%00%(objecttype)%00%(symref)",
    "--",
  ];
  args.extend(candidates.iter().map(String::as_str));
  select_base(base, &candidates, &git_success(directory, &args)?)
}

fn select_base(base: &str, candidates: &[String], records: &[u8]) -> Result<(String, String)> {
  let mut selected = None;
  for record in records.split(|&byte| byte == b'\n') {
    let record = record.strip_suffix(b"\r").unwrap_or(record);
    let mut fields = record.split(|&byte| byte == 0);
    let Some(reference) = fields
      .next()
      .and_then(|name| candidates.iter().find(|reference| reference.as_bytes() == name))
    else {
      continue;
    };
    ensure!(
      selected.is_none(),
      "Base {base} is ambiguous; use a full refs/heads/ or refs/remotes/ name"
    );
    let commit = fields
      .next()
      .and_then(|oid| std::str::from_utf8(oid).ok())
      .context("Git returned no base commit ID")?;
    ensure!(
      fields.next() == Some(b"commit"),
      "Base ref {reference} does not point to a commit"
    );
    ensure!(
      fields.next() == Some(b""),
      "Select the actual base branch instead of symbolic ref {reference}"
    );
    validate_commit(commit)?;
    selected = Some((reference.clone(), commit.into()));
  }
  selected.with_context(|| format!("Base {base} does not resolve to a local or remote-tracking commit"))
}

fn base_candidates(base: &str) -> Result<Vec<String>> {
  ensure!(
    !base.is_empty()
      && base.len() <= 1024
      && !base.starts_with('-')
      && !matches!(base, "HEAD" | "@")
      && !base.bytes().any(|byte| byte.is_ascii_control()),
    "Specify a branch or remote-tracking ref as the base"
  );
  if let Some(local) = base.strip_prefix(LOCAL_REFS) {
    ensure!(!local.is_empty(), "Specify a local base branch");
    return Ok(vec![base.into()]);
  }
  if let Some(remote) = base.strip_prefix(REMOTE_REFS) {
    ensure!(remote.contains('/'), "Specify a remote and its base branch");
    return Ok(vec![base.into()]);
  }
  ensure!(
    !base.starts_with("refs/"),
    "Base must be a local branch or remote-tracking ref"
  );
  let mut candidates = vec![format!("{LOCAL_REFS}{base}")];
  if base.contains('/') {
    candidates.push(format!("{REMOTE_REFS}{base}"));
  }
  Ok(candidates)
}

fn commit_at(directory: &Path, reference: &str) -> Result<Option<String>> {
  let revision = format!("{reference}^{{commit}}");
  let output = git(
    directory,
    &["rev-parse", "--verify", "--quiet", "--end-of-options", &revision],
  )?;
  let Some(bytes) = optional_output(output, "resolve commit")? else {
    return Ok(None);
  };
  let commit = git_line(bytes)?;
  validate_commit(&commit)?;
  Ok(Some(commit))
}

fn validate_commit(commit: &str) -> Result<()> {
  ensure!(
    matches!(commit.len(), 40 | 64) && commit.bytes().all(|byte| byte.is_ascii_hexdigit()),
    "Git returned an invalid commit ID"
  );
  Ok(())
}

fn symbolic_ref(directory: &Path, reference: &str) -> Result<Option<String>> {
  let output = git(directory, &["symbolic-ref", "--quiet", "--", reference])?;
  optional_output(output, "resolve symbolic ref")?
    .map(git_line)
    .transpose()
}

fn optional_output(output: Output, action: &str) -> Result<Option<Vec<u8>>> {
  if output.status.code() == Some(1) {
    return Ok(None);
  }
  checked_output(output, action).map(Some)
}

fn git_success(directory: &Path, args: &[&str]) -> Result<Vec<u8>> {
  checked_output(git(directory, args)?, args[0])
}

fn checked_output(output: Output, action: &str) -> Result<Vec<u8>> {
  ensure!(
    output.status.success(),
    "Git could not {action}: {}",
    String::from_utf8_lossy(&output.stderr).trim()
  );
  Ok(output.stdout)
}

fn git_line(mut bytes: Vec<u8>) -> Result<String> {
  if bytes.last() == Some(&b'\n') {
    bytes.pop();
    if cfg!(windows) && bytes.last() == Some(&b'\r') {
      bytes.pop();
    }
  }
  ensure!(!bytes.is_empty(), "Git returned no value");
  String::from_utf8(bytes).context("Git returned a value that is not UTF-8")
}

fn git(directory: &Path, args: &[&str]) -> Result<Output> {
  git_command(directory)
    .args(args)
    .output()
    .context("Could not run local Git")
}

fn git_command(directory: &Path) -> Command {
  let mut command = Command::new("git");
  command
    .current_dir(directory)
    .args([
      "--no-pager",
      "--no-optional-locks",
      "--no-replace-objects",
      "-c",
      "core.fsmonitor=false",
    ])
    .env("LC_ALL", "C")
    .env("GIT_NO_LAZY_FETCH", "1");
  // Inspect the selected worktree rather than a caller's overlay or index.
  for key in [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_CONFIG",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_PARAMETERS",
    "GIT_DIR",
    "GIT_GRAFT_FILE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_NAMESPACE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_WORK_TREE",
  ] {
    command.env_remove(key);
  }
  command
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn recognizes_github_remotes_without_forwarding_paths_or_credentials() -> Result<()> {
    assert_eq!(github_slug("https://github.com/team/work.git")?, "team/work");
    assert_eq!(github_slug("git@github.com:team/work.git")?, "team/work");
    assert_eq!(github_slug("ssh://git@github.com/team/work")?, "team/work");
    for invalid in [
      "https://user:token@github.com/team/work",
      "https://github.com.example.invalid/team/work",
      "https://github.com/team/work?code=private",
      "https://github.com/team/../work",
      "file:///team/work.git",
    ] {
      assert!(github_slug(invalid).is_err());
    }
    Ok(())
  }

  #[test]
  fn short_names_never_expand_to_tags_or_revision_expressions() {
    assert_eq!(base_candidates("dev").unwrap(), ["refs/heads/dev"]);
    assert_eq!(
      base_candidates("origin/dev").unwrap(),
      ["refs/heads/origin/dev", "refs/remotes/origin/dev"]
    );
    assert_eq!(
      base_candidates("refs/remotes/origin/dev").unwrap(),
      ["refs/remotes/origin/dev"]
    );
    for input in ["refs/tags/dev", "HEAD", "@", "--help"] {
      assert!(base_candidates(input).is_err(), "{input}");
    }
    for input in ["dev~1", "dev^", "dev:README.md", "dev..other", "dev@{upstream}"] {
      let error = resolve_base(Path::new("."), input).unwrap_err();
      assert_eq!(
        error.to_string(),
        "Base must be a valid branch or remote-tracking ref",
        "{input}"
      );
    }
  }

  #[test]
  fn base_selection_pins_an_exact_commit_and_ignores_nested_refs() {
    const LOCAL_HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
    const REMOTE_HEAD: &str = "fedcba9876543210fedcba9876543210fedcba98";
    let local = format!("refs/heads/origin/dev\0{LOCAL_HEAD}\0commit\0\n");
    let remote = format!("refs/remotes/origin/dev\0{REMOTE_HEAD}\0commit\0\n");
    let nested = format!("refs/heads/origin/dev/nested\0{LOCAL_HEAD}\0commit\0\n");
    let symbolic = format!("refs/remotes/origin/HEAD\0{REMOTE_HEAD}\0commit\0refs/remotes/origin/dev\n");
    let candidates = base_candidates("origin/dev").unwrap();
    let commits = format!("{nested}{remote}");
    assert_eq!(
      select_base("origin/dev", &candidates, commits.as_bytes()).unwrap(),
      ("refs/remotes/origin/dev".into(), REMOTE_HEAD.into())
    );
    assert!(select_base("origin/dev", &candidates, format!("{local}{remote}").as_bytes()).is_err());
    assert!(select_base("origin/dev", &candidates, nested.as_bytes()).is_err());
    assert!(
      select_base(
        "origin/HEAD",
        &base_candidates("origin/HEAD").unwrap(),
        symbolic.as_bytes()
      )
      .is_err()
    );
  }

  #[test]
  fn integration_checks_reachability_between_exact_commits() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    git_success(&root, &["init", "--initial-branch=dev"])?;
    let commit = |title| {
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
          "--allow-empty",
          "-m",
          title,
        ],
      )
    };
    commit("seed fixture")?;
    git_success(&root, &["switch", "-c", "fixture"])?;
    commit("advance fixture")?;
    let target = inspect(&root, "dev")?;
    assert!(is_ancestor(&target, &target.base_head, &target.head)?);
    assert!(!is_ancestor(&target, &target.head, &target.base_head)?);
    assert!(!is_ancestor(&target, &"0".repeat(40), &target.base_head)?);
    assert!(is_ancestor(&target, "HEAD", &target.base_head).is_err());
    Ok(())
  }
}
