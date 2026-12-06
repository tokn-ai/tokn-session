use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::forge::{Checks, GitHub, Pull, Repository, Review};
use crate::runs::{Run, TaskRuns};
use crate::worktree;

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ReviewLink {
  pub(crate) repository: Repository,
  pub(crate) number: u64,
  pub(crate) base_branch: String,
  pub(crate) head_branch: String,
}

#[derive(Serialize)]
pub(crate) struct Snapshot {
  pub(crate) pull: Pull,
  pub(crate) checks: Checks,
  pub(crate) reviews: Vec<Review>,
  pub(crate) reviews_error: Option<String>,
  pub(crate) diff: Option<String>,
}

pub(crate) async fn link(history: &TaskRuns, mut record: Run, remote: &str, number: u64) -> Result<Pull> {
  let (link, pull) = resolve(&record, remote, number).await?;
  record
    .managed
    .as_mut()
    .context("a PR must be linked to a managed job")?
    .review = Some(link);
  history.save(&record)?;
  Ok(pull)
}

pub(crate) async fn resolve(record: &Run, remote: &str, number: u64) -> Result<(ReviewLink, Pull)> {
  let binding = record
    .managed
    .as_ref()
    .context("a PR must be linked to a managed job")?;
  let saved = &binding.target;
  let current = worktree::inspect(&saved.worktree, &saved.base_ref)?;
  ensure!(
    current.worktree == saved.worktree && current.git_common_dir == saved.git_common_dir,
    "the saved job worktree now resolves to a different checkout"
  );
  let head_branch = current
    .branch
    .as_ref()
    .context("check out the PR branch in this worktree before linking it")?
    .clone();
  let base_branch = base_branch(&saved.base_ref, remote)?.to_owned();
  let remote_slug = worktree::github_remote(&current, remote)?;
  let repository = GitHub::repository(&remote_slug).await?;
  let pull = GitHub::pull(&repository, number).await?;
  let link = ReviewLink {
    repository,
    number,
    base_branch,
    head_branch,
  };
  link.verify(&pull)?;
  ensure!(
    current.head == pull.head.sha,
    "the job checkout has a different HEAD from this PR; inspect the branch before linking it"
  );
  ensure!(
    current.same_anchors(&worktree::inspect(&saved.worktree, &saved.base_ref)?),
    "the worktree or base changed while linking the PR"
  );
  ensure!(
    worktree::github_remote(&current, remote)? == remote_slug,
    "the GitHub remote changed while linking the PR"
  );
  Ok((link, pull))
}

pub(crate) async fn snapshot(link: &ReviewLink, expected_head: Option<&str>, include_diff: bool) -> Result<Snapshot> {
  snapshot_pinned(link, None, expected_head, include_diff).await
}

pub(crate) async fn sample_ci(link: &ReviewLink) -> Result<(Pull, Checks)> {
  let pull = link.current().await?;
  let checks = GitHub::checks(&link.repository, &pull.head.sha).await?;
  let current = link.recheck(&pull).await?;
  validate_ci_lifecycle(&current)?;
  Ok((current, checks))
}

pub(crate) async fn snapshot_pinned(
  link: &ReviewLink,
  expected_base: Option<&str>,
  expected_head: Option<&str>,
  include_diff: bool,
) -> Result<Snapshot> {
  let pull = link.current().await?;
  ensure!(
    expected_base.is_none_or(|base| base == pull.base.sha),
    "the PR base changed; read the new revision before reviewing it"
  );
  ensure!(
    expected_head.is_none_or(|head| head == pull.head.sha),
    "the PR head changed; read the new revision before reviewing it"
  );
  let diff = async {
    if include_diff {
      return GitHub::diff(&link.repository, &pull.base.sha, &pull.head.sha)
        .await
        .map(Some);
    }
    Ok(None)
  };
  let (checks, reviews, diff) = tokio::join!(
    GitHub::checks(&link.repository, &pull.head.sha),
    GitHub::reviews(&link.repository, link.number),
    diff
  );
  let (reviews, reviews_error) = match reviews {
    Ok(reviews) => (reviews, None),
    Err(error) => (Vec::new(), Some(format!("{error:#}"))),
  };
  let current = link.recheck(&pull).await?;
  Ok(Snapshot {
    pull: current,
    checks: checks?,
    reviews,
    reviews_error,
    diff: diff?,
  })
}

impl ReviewLink {
  pub(crate) async fn current(&self) -> Result<Pull> {
    let pull = GitHub::pull(&self.repository, self.number).await?;
    self.verify(&pull)?;
    Ok(pull)
  }

  async fn recheck(&self, previous: &Pull) -> Result<Pull> {
    let current = self.current().await?;
    ensure_same_revision(previous, &current)?;
    Ok(current)
  }

  pub(crate) fn verify(&self, pull: &Pull) -> Result<()> {
    ensure!(
      pull.number == self.number
        && pull
          .base
          .repo
          .as_ref()
          .is_some_and(|repo| repo.id == self.repository.id),
      "the PR targets a different repository or number"
    );
    ensure!(
      pull
        .head
        .repo
        .as_ref()
        .is_some_and(|repo| repo.id == self.repository.id),
      "the PR head belongs to a different repository"
    );
    ensure!(
      pull.head.reference == self.head_branch,
      "the PR does not use the job's branch {}",
      self.head_branch
    );
    ensure!(
      pull.base.reference == self.base_branch,
      "the PR does not target the job's base branch {}",
      self.base_branch
    );
    Ok(())
  }
}

pub(crate) fn ensure_same_revision(previous: &Pull, current: &Pull) -> Result<()> {
  ensure!(
    current.head.sha == previous.head.sha && current.base.sha == previous.base.sha,
    "the PR revision changed while loading review evidence; refresh the review"
  );
  Ok(())
}

fn validate_ci_lifecycle(pull: &Pull) -> Result<()> {
  ensure!(
    matches!(pull.state.as_str(), "open" | "closed"),
    "GitHub did not return a recognized PR state"
  );
  ensure!(
    !pull.merged || (pull.state == "closed" && !pull.draft && pull.merge_commit_sha.is_some()),
    "GitHub did not confirm the merged PR and its commit"
  );
  Ok(())
}

pub(crate) fn base_branch<'a>(reference: &'a str, remote: &str) -> Result<&'a str> {
  reference
    .strip_prefix("refs/heads/")
    .or_else(|| {
      reference
        .strip_prefix("refs/remotes/")?
        .strip_prefix(remote)?
        .strip_prefix('/')
    })
    .filter(|branch| !branch.is_empty())
    .context("the job's base must be a local branch or a branch on the selected remote")
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::forge::PullRef;

  fn pull() -> Pull {
    Pull {
      number: 42,
      title: "Review the work".into(),
      html_url: "https://github.com/example/repo/pull/42".into(),
      state: "open".into(),
      draft: false,
      merged: false,
      merge_commit_sha: None,
      base: PullRef {
        reference: "dev".into(),
        sha: "a".repeat(40),
        repo: None,
      },
      head: PullRef {
        reference: "work".into(),
        sha: "b".repeat(40),
        repo: None,
      },
    }
  }

  #[test]
  fn resolves_the_saved_base_for_the_same_remote() -> Result<()> {
    assert_eq!(base_branch("refs/heads/dev", "origin")?, "dev");
    assert_eq!(base_branch("refs/remotes/origin/team/dev", "origin")?, "team/dev");
    assert!(base_branch("refs/remotes/origin-other/dev", "origin").is_err());
    assert!(base_branch("refs/tags/dev", "origin").is_err());
    Ok(())
  }

  #[test]
  fn a_ci_sample_requires_both_commits_to_stay_fixed() -> Result<()> {
    let captured = pull();
    let mut current = pull();
    current.state = "closed".into();
    ensure_same_revision(&captured, &current)?;
    current.base.sha = "c".repeat(40);
    assert!(ensure_same_revision(&captured, &current).is_err());
    current.base.sha.clone_from(&captured.base.sha);
    current.head.sha = "d".repeat(40);
    assert!(ensure_same_revision(&captured, &current).is_err());
    Ok(())
  }

  #[test]
  fn a_ci_sample_rejects_unrecognized_and_unconfirmed_terminal_states() -> Result<()> {
    let mut current = pull();
    validate_ci_lifecycle(&current)?;
    current.state = "unknown".into();
    assert!(validate_ci_lifecycle(&current).is_err());
    current.state = "closed".into();
    validate_ci_lifecycle(&current)?;
    current.merged = true;
    assert!(validate_ci_lifecycle(&current).is_err());
    current.merge_commit_sha = Some("c".repeat(40));
    validate_ci_lifecycle(&current)?;
    current.draft = true;
    assert!(validate_ci_lifecycle(&current).is_err());
    Ok(())
  }
}
