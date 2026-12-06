use anyhow::{Context, Result, ensure};
use clap::Args;
use serde::Serialize;
use uuid::Uuid;

use crate::forge::GitHub;
use crate::worktree::publication::{discover, verify_fast_forward};
use crate::worktree::{self, WorktreeTarget};
use crate::{print_json, print_line};

use super::local_job::LocalJobs;
use super::review_job::{ReviewJobs, forge_link};
use super::reviews::SharedReviewLink;

#[derive(Args, Clone)]
pub(super) struct PublishRevisionArgs {
  job: Uuid,
  /// Full commit ID of the reviewed PR base.
  #[arg(long, value_parser = github_commit)]
  expect_base: String,
  /// Full commit ID of the reviewed PR head before this revision.
  #[arg(long, value_parser = github_commit)]
  expect_head: String,
  /// Full commit ID to publish from the clean worker checkout.
  #[arg(long, value_parser = github_commit)]
  commit: String,
  #[arg(long, default_value = "origin")]
  remote: String,
  /// Verify the checkout and remote commits without publishing anything.
  #[arg(long)]
  preview: bool,
}

#[derive(Serialize)]
struct Publication<'a> {
  status: PublicationStatus,
  repository: &'a str,
  number: u64,
  base_sha: &'a str,
  previous_head: &'a str,
  commit: &'a str,
  review: ReviewStatus,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum PublicationStatus {
  Preview,
  Published,
  AlreadyPublished,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum ReviewStatus {
  Skipped,
  Observed,
  Pending,
}

pub(super) async fn run(
  local: &LocalJobs<'_>,
  reviews: &ReviewJobs<'_>,
  args: PublishRevisionArgs,
  json: bool,
) -> Result<()> {
  ensure!(
    args.expect_head != args.commit,
    "Choose a new commit for the PR revision"
  );
  let (_, run) = local.load(args.job).await?;
  let saved = run.managed.context("Local job has no daemon request binding")?.target;
  let current = reviews.current(args.job).await?;
  let link = current.link;
  ensure!(
    link.base_branch != link.head_branch,
    "The linked PR needs a separate head branch"
  );

  let repository = GitHub::repository(&link.repository).await?;
  ensure!(
    repository.id == link.repository_id && repository.full_name.eq_ignore_ascii_case(&link.repository),
    "The GitHub repository no longer matches the linked PR"
  );
  let pull = forge_link(&link).current().await?;
  ensure!(pull.state == "open" && !pull.merged, "The linked PR must be open");
  ensure!(
    pull.base.sha == args.expect_base,
    "The PR base changed; inspect the current revision before publishing"
  );
  ensure!(
    pull.head.sha == args.expect_head || pull.head.sha == args.commit,
    "The PR head changed; inspect the current revision before publishing"
  );

  let branch = link.clone();
  let input = args.clone();
  let (status, exact_base) =
    tokio::task::spawn_blocking(move || publish_git(&saved, &branch, &input, &pull.head.sha)).await??;

  let review = if args.preview {
    ReviewStatus::Skipped
  } else if exact_base
    && reviews
      .observe_publication(args.job, &link, &args.expect_base, &args.expect_head, &args.commit)
      .await
      .is_ok()
  {
    ReviewStatus::Observed
  } else {
    ReviewStatus::Pending
  };
  let publication = Publication {
    status,
    repository: &link.repository,
    number: link.number,
    base_sha: &args.expect_base,
    previous_head: &args.expect_head,
    commit: &args.commit,
    review,
  };
  if json {
    return print_json(&publication);
  }
  let message = match status {
    PublicationStatus::Preview => "Verified publication preview for",
    PublicationStatus::Published => "Published",
    PublicationStatus::AlreadyPublished => "Already published",
  };
  print_line(format_args!(
    "{message} {} on {}#{}",
    args.commit, link.repository, link.number
  ))?;
  if matches!(publication.review, ReviewStatus::Pending) {
    print_line(format_args!(
      "Shared review confirmation is pending. Inspect the current PR revision and CI."
    ))?;
  }
  Ok(())
}

fn publish_git(
  saved: &WorktreeTarget,
  link: &SharedReviewLink,
  args: &PublishRevisionArgs,
  observed_pr_head: &str,
) -> Result<(PublicationStatus, bool)> {
  let base = args.expect_base.as_str();
  let previous = args.expect_head.as_str();
  let commit = args.commit.as_str();
  let checkout = verify_checkout(saved, &link.head_branch, commit)?;
  verify_fast_forward(&checkout, previous, commit)?;
  let destination = discover(&checkout.worktree, &args.remote, &link.repository)?;
  let read_heads = || destination.read_heads(&checkout.worktree, &link.base_branch, &link.head_branch);
  let (remote_base, remote_head) = read_heads()?;
  ensure!(remote_base == base, "The Git remote base changed; inspect the PR again");
  ensure!(
    remote_head == commit || (remote_head == previous && observed_pr_head == previous),
    "The Git remote and PR heads do not match the requested revision; inspect the PR again"
  );
  if args.preview {
    return Ok((PublicationStatus::Preview, true));
  }
  if remote_head == commit {
    return Ok((PublicationStatus::AlreadyPublished, true));
  }

  verify_checkout(saved, &link.head_branch, commit)?;
  let push = destination.push(&checkout.worktree, &link.head_branch, previous, commit);
  let (remote_base, remote_head) =
    read_heads().context("The revision push outcome could not be confirmed; inspect the linked PR")?;
  if remote_head == commit {
    return Ok((PublicationStatus::Published, remote_base == base));
  }
  ensure!(
    remote_head == previous,
    "The Git remote head moved during publication; inspect the PR again"
  );
  push?;
  anyhow::bail!("Git did not confirm the requested revision; inspect the linked PR")
}

pub(super) fn verify_checkout(saved: &WorktreeTarget, branch: &str, commit: &str) -> Result<WorktreeTarget> {
  let checkout = worktree::inspect(&saved.worktree, &saved.base_ref)?;
  ensure!(
    checkout.worktree == saved.worktree && checkout.git_common_dir == saved.git_common_dir,
    "The saved job worktree now resolves to a different checkout"
  );
  ensure!(
    checkout.branch.as_deref() == Some(branch) && checkout.head == commit && !checkout.dirty,
    "The original job worktree must be clean and on the selected branch at the requested commit"
  );
  Ok(checkout)
}

pub(super) fn github_commit(commit: &str) -> Result<String, &'static str> {
  if commit.len() == 40 && commit.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')) {
    Ok(commit.to_owned())
  } else {
    Err("Use a full lowercase GitHub commit ID")
  }
}
