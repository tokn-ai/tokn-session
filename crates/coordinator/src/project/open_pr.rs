use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use serde::{Deserialize, Serialize};
use tokn_session_storage::{acquire_private_lock, read_private_json, update_private_json};
use uuid::Uuid;

use crate::forge::{CreatePull, GitHub, PullCandidate, Repository, validate_pull_text};
use crate::review;
use crate::worktree::publication::{PublicationRemote, discover, verify_fast_forward};
use crate::worktree::{WorktreeTarget, github_remote};
use crate::{print_json, print_line};

use super::JobAdmission;
use super::local_job::LocalJobs;
use super::review_job::{ReviewJobs, forge_link};
use super::reviews::SharedReviewLink;
use super::revision::{github_commit, verify_checkout};

const MAX_INTENT_BYTES: u64 = 512 * 1024;
const MARKER_PREFIX: &str = "<!-- tokn-swarm-open-pr:";

#[derive(Args)]
pub(super) struct OpenPrArgs {
  #[command(flatten)]
  selection: Selection,
  /// Read the exact proposed PR without pushing a branch or opening a PR.
  #[arg(long)]
  preview: bool,
  /// Request ID printed by the preview.
  #[arg(long, required_unless_present = "preview", conflicts_with = "preview")]
  request_id: Option<Uuid>,
  /// Target fingerprint printed by the preview.
  #[arg(long, required_unless_present = "preview", conflicts_with = "preview")]
  expect_target: Option<String>,
}

#[derive(Args, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Selection {
  job: Uuid,
  /// Named GitHub remote used by the worker.
  #[arg(long, default_value = "origin")]
  remote: String,
  /// The admitted job's base branch, without the refs/heads prefix.
  #[arg(long)]
  base: String,
  /// The exact commit currently on the remote base branch.
  #[arg(long, value_parser = github_commit)]
  expect_base: String,
  /// The exact clean worker commit to open for review.
  #[arg(long, value_parser = github_commit)]
  commit: String,
  #[arg(long)]
  title: String,
  #[arg(long, default_value = "")]
  body: String,
}

#[derive(Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Target {
  repository: String,
  repository_id: u64,
  base_branch: String,
  head_branch: String,
  base_sha: String,
  head_sha: String,
}

#[derive(Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Plan {
  target: Target,
  checkout: WorktreeTarget,
}

struct Observed {
  plan: Plan,
  destination: PublicationRemote,
  remote_head: Option<String>,
}

#[derive(Serialize)]
struct Preview<'a> {
  job: Uuid,
  request_id: Uuid,
  target_fingerprint: String,
  worktree: &'a Path,
  title: &'a str,
  target: PreviewTarget<'a>,
}

#[derive(Serialize)]
struct PreviewTarget<'a> {
  #[serde(flatten)]
  exact: &'a Target,
  remote_head: Option<&'a str>,
}

#[derive(Serialize)]
struct Receipt<'a> {
  request_id: Uuid,
  job: Uuid,
  target: &'a Target,
  link: SharedReviewLink,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Intent {
  selection: Selection,
  request_id: Uuid,
  target_fingerprint: String,
  plan: Plan,
  phase: Phase,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
enum Phase {
  Prepared,
  Sending,
  Created { number: u64 },
  Linking { number: u64 },
  Linked { number: u64 },
}

pub(super) async fn run(
  args: OpenPrArgs,
  local: &LocalJobs<'_>,
  reviews: &ReviewJobs<'_>,
  root: &Path,
  json: bool,
) -> Result<()> {
  let selection = args.selection;
  let request_id = if args.preview {
    Uuid::new_v4()
  } else {
    args.request_id.context("Use the preview's request ID")?
  };
  ensure!(!request_id.is_nil(), "A PR creation request ID cannot be nil");
  let marked_body = selection.marked_body(request_id)?;
  let (admission, run) = local.load(selection.job).await?;
  let saved = &run.managed.context("Missing the original worker checkout")?.target;
  if args.preview {
    require_unlinked(reviews, selection.job).await?;
    let observed = selection.inspect(&admission, saved).await?;
    let fingerprint = selection.fingerprint(local, &admission, request_id, &observed.plan)?;
    return show_preview(&selection, request_id, fingerprint, &observed, json);
  }

  let target_fingerprint = args.expect_target.context("Use the preview's target fingerprint")?;
  ensure!(
    blake3::Hash::from_hex(&target_fingerprint).is_ok(),
    "Invalid target fingerprint"
  );
  let (project, member) = local.profile_ids();
  let path = root
    .join("open-pr")
    .join(project.to_string())
    .join(member.to_string())
    .join(format!("{}.json", selection.job));
  let _operation = acquire_private_lock(&path.with_extension("operation.lock")).map_err(anyhow::Error::msg)?;
  let stored = read_private_json::<Intent>(&path, MAX_INTENT_BYTES).map_err(anyhow::Error::msg)?;
  let intent = match stored {
    Some(intent)
      if intent.selection == selection
        && intent.request_id == request_id
        && intent.target_fingerprint == target_fingerprint =>
    {
      intent
    }
    Some(intent) if !matches!(intent.phase, Phase::Prepared) => {
      bail!(
        "This job has a different PR creation request; resume request {}",
        intent.request_id
      );
    }
    _ => {
      require_unlinked(reviews, selection.job).await?;
      let observed = selection.inspect(&admission, saved).await?;
      ensure!(
        selection.fingerprint(local, &admission, request_id, &observed.plan)? == target_fingerprint,
        "The PR creation target changed since preview; preview it again"
      );
      Intent {
        selection,
        request_id,
        target_fingerprint,
        plan: observed.plan,
        phase: Phase::Prepared,
      }
      .save(&path, Phase::Prepared)?
    }
  };

  let intent = match intent.phase {
    Phase::Prepared => intent.send(&path, reviews, &admission, saved, &marked_body).await?,
    Phase::Sending => intent.recover(&path).await?,
    _ => intent,
  };
  let (intent, link) = intent.link(&path, reviews).await?;
  if json {
    print_json(&Receipt {
      request_id,
      job: intent.selection.job,
      target: &intent.plan.target,
      link,
    })
  } else {
    print_line(format_args!(
      "Linked {}#{} to job {}",
      link.repository, link.number, intent.selection.job
    ))?;
    print_line(format_args!(
      "Run project review {} to read commit-specific CI",
      intent.selection.job
    ))
  }
}

impl Selection {
  fn marked_body(&self, request_id: Uuid) -> Result<String> {
    ensure!(
      !self.body.contains(MARKER_PREFIX),
      "Use a PR description without a reserved PR request marker"
    );
    let body = format!("{}\n\n{}", self.body, marker(request_id));
    validate_pull_text(&self.title, &body)?;
    Ok(body)
  }

  async fn inspect(&self, admission: &JobAdmission, saved: &WorktreeTarget) -> Result<Observed> {
    let branch = admission
      .job
      .target
      .branch
      .as_deref()
      .context("The worker has no admitted branch")?;
    ensure!(
      review::base_branch(&saved.base_ref, &self.remote)? == self.base,
      "Select the job's admitted base branch"
    );
    ensure!(branch != self.base, "The worker branch must differ from its base");
    let checkout = verify_checkout(saved, branch, &self.commit)?;
    verify_fast_forward(&checkout, &self.expect_base, &self.commit)?;
    let slug = github_remote(&checkout, &self.remote)?;
    let repository = GitHub::repository(&slug).await?;
    ensure!(
      admission
        .job
        .target
        .repository
        .as_ref()
        .is_none_or(|admitted| admitted.eq_ignore_ascii_case(&repository.full_name)),
      "The GitHub repository differs from the admitted worker repository"
    );
    let destination = discover(&checkout.worktree, &self.remote, &repository.full_name)?;
    let (base, remote_head) = destination.read_opening_heads(&checkout.worktree, &self.base, branch)?;
    ensure!(
      base == self.expect_base,
      "The remote base changed; inspect the base and preview again"
    );
    ensure!(
      remote_head.as_deref().is_none_or(|head| head == self.commit),
      "The remote worker branch already points at a different commit"
    );
    let target = Target {
      repository_id: repository.id,
      repository: repository.full_name,
      base_branch: self.base.clone(),
      head_branch: branch.to_owned(),
      base_sha: self.expect_base.clone(),
      head_sha: self.commit.clone(),
    };
    Ok(Observed {
      plan: Plan { target, checkout },
      destination,
      remote_head,
    })
  }

  fn fingerprint(
    &self,
    local: &LocalJobs<'_>,
    admission: &JobAdmission,
    request_id: Uuid,
    plan: &Plan,
  ) -> Result<String> {
    let data = serde_json::to_vec(&(local.profile_ids(), admission.runner_id, request_id, self, plan))?;
    let mut hasher = blake3::Hasher::new_derive_key("tokn swarm worker pull request preview v1");
    hasher.update(&data);
    Ok(hasher.finalize().to_hex().to_string())
  }
}

impl Intent {
  fn save(mut self, path: &Path, phase: Phase) -> Result<Self> {
    self.phase = phase;
    update_private_json(path, MAX_INTENT_BYTES, |_: Option<Self>| Ok(self)).map_err(anyhow::Error::msg)
  }

  async fn send(
    self,
    path: &Path,
    reviews: &ReviewJobs<'_>,
    admission: &JobAdmission,
    saved: &WorktreeTarget,
    marked_body: &str,
  ) -> Result<Self> {
    require_unlinked(reviews, self.selection.job).await?;
    let observed = self.selection.inspect(admission, saved).await?;
    ensure!(
      observed.plan == self.plan,
      "The confirmed worker checkout or GitHub target changed; preview it again"
    );
    let target = &self.plan.target;
    let repository = target.repository();
    let candidates = GitHub::pull_candidates(&repository, &target.head_branch).await?;
    if let Some(number) = find_created(&candidates, target, self.request_id)? {
      return self.save(path, Phase::Created { number });
    }
    ensure!(
      !candidates
        .iter()
        .any(|candidate| target.same_head(candidate) && candidate.state == "open"),
      "A pull request is already open for this worker branch; inspect it before linking"
    );

    let checkout = verify_checkout(saved, &target.head_branch, &target.head_sha)?;
    let read_heads = || {
      observed
        .destination
        .read_opening_heads(&checkout.worktree, &target.base_branch, &target.head_branch)
    };
    let (base, head) = read_heads()?;
    ensure!(base == target.base_sha, "The remote base moved; preview it again");
    ensure!(
      head.as_deref().is_none_or(|head| head == target.head_sha),
      "The remote worker branch moved; inspect it before retrying"
    );
    let push = head.is_none().then(|| {
      observed.destination.push_new(
        &checkout.worktree,
        &target.head_branch,
        &target.base_sha,
        &target.head_sha,
      )
    });
    require_unlinked(reviews, self.selection.job).await?;
    let (base, head) = read_heads().context("Worker branch publication is unresolved; retry the same request")?;
    if head.is_none()
      && let Some(push) = push
    {
      push?;
    }
    ensure!(
      head.as_deref() == Some(target.head_sha.as_str()),
      "The remote worker branch no longer has the confirmed commit"
    );
    ensure!(
      base == target.base_sha,
      "The worker branch is published and the remote base moved; preview the new base"
    );
    let intent = self.save(path, Phase::Sending)?;
    let target = &intent.plan.target;
    let outcome = GitHub::create_pull(
      &repository,
      &target.base_branch,
      &target.head_branch,
      &intent.selection.title,
      marked_body,
    )
    .await
    .context("PR creation outcome is pending; retry the same request to recover it")?;
    match outcome {
      CreatePull::Created(number) => intent.save(path, Phase::Created { number }),
      CreatePull::Rejected(status) => {
        intent.save(path, Phase::Prepared)?;
        bail!(
          "GitHub declined PR creation (HTTP {status}). The worker branch is published; check repository permission before retrying"
        );
      }
    }
  }

  async fn recover(self, path: &Path) -> Result<Self> {
    let target = &self.plan.target;
    let candidates = GitHub::pull_candidates(&target.repository(), &target.head_branch)
      .await
      .context("PR creation outcome is pending; retry the same request once GitHub is readable")?;
    if let Some(number) = find_created(&candidates, target, self.request_id)? {
      return self.save(path, Phase::Created { number });
    }
    if let Some(other) = candidates
      .iter()
      .find(|candidate| target.same_head(candidate) && candidate.state == "open")
    {
      bail!(
        "GitHub reports an existing PR for this branch at {}#{}. Inspect it and use link-pr if it matches the job",
        target.repository,
        other.number
      );
    }
    bail!("PR creation outcome is pending. Inspect GitHub and retry the same request once the pull request is visible")
  }

  async fn link(self, path: &Path, reviews: &ReviewJobs<'_>) -> Result<(Self, SharedReviewLink)> {
    let job = self.selection.job;
    let number = match self.phase {
      Phase::Created { number } | Phase::Linking { number } | Phase::Linked { number } => number,
      _ => bail!("PR creation has no confirmed GitHub number"),
    };
    let target = &self.plan.target;
    let link = target.link(number);
    let existing = reviews.linked(job).await?;
    ensure!(
      existing.as_ref().is_none_or(|view| view.link == link),
      "This job is already linked to a different pull request"
    );
    if matches!(self.phase, Phase::Linked { .. }) {
      ensure!(existing.is_some(), "The saved PR link is missing from the project");
      return Ok((self, link));
    }
    // A previous LinkReview may have succeeded before its response was lost.
    // The saved Linking phase proves that the exact revision was read first.
    if matches!(self.phase, Phase::Linking { .. }) && existing.is_some() {
      return Ok((self.save(path, Phase::Linked { number })?, link));
    }

    let pull = forge_link(&link)
      .current()
      .await
      .with_context(|| format!("Inspect {}#{number} before linking the worker's PR", link.repository))?;
    ensure!(
      pull.state == "open" && !pull.merged && pull.base.sha == target.base_sha && pull.head.sha == target.head_sha,
      "GitHub PR {}#{number} changed from the confirmed commit pair; inspect it before linking",
      link.repository
    );
    let intent = self.save(path, Phase::Linking { number })?;
    let shared = reviews.bind(job, link.clone()).await?;
    ensure!(
      shared.link == link,
      "The project did not confirm the exact GitHub PR link"
    );
    Ok((intent.save(path, Phase::Linked { number })?, link))
  }
}

impl Target {
  fn repository(&self) -> Repository {
    Repository {
      id: self.repository_id,
      full_name: self.repository.clone(),
    }
  }

  fn link(&self, number: u64) -> SharedReviewLink {
    SharedReviewLink {
      repository_id: self.repository_id,
      repository: self.repository.clone(),
      number,
      base_branch: self.base_branch.clone(),
      head_branch: self.head_branch.clone(),
    }
  }

  fn same_head(&self, candidate: &PullCandidate) -> bool {
    candidate.head.reference == self.head_branch
      && candidate
        .head
        .repo
        .as_ref()
        .is_some_and(|repo| repo.id == self.repository_id)
      && candidate
        .base
        .repo
        .as_ref()
        .is_some_and(|repo| repo.id == self.repository_id)
  }
}

fn marker(request_id: Uuid) -> String {
  format!("{MARKER_PREFIX}{request_id} -->")
}

fn find_created(candidates: &[PullCandidate], target: &Target, request_id: Uuid) -> Result<Option<u64>> {
  let marker = marker(request_id);
  let mut matches = candidates.iter().filter(|candidate| {
    candidate
      .body
      .as_deref()
      .is_some_and(|body| body.lines().any(|line| line == marker))
  });
  let Some(found) = matches.next() else { return Ok(None) };
  ensure!(
    matches.next().is_none() && found.number > 0 && target.same_head(found),
    "GitHub returned ambiguous matches for this PR creation request; inspect the worker branch"
  );
  Ok(Some(found.number))
}

async fn require_unlinked(reviews: &ReviewJobs<'_>, job: Uuid) -> Result<()> {
  ensure!(
    reviews.linked(job).await?.is_none(),
    "This worker job already has a linked pull request"
  );
  Ok(())
}

fn show_preview(
  selection: &Selection,
  request_id: Uuid,
  target_fingerprint: String,
  observed: &Observed,
  json: bool,
) -> Result<()> {
  let target = &observed.plan.target;
  let worktree = &observed.plan.checkout.worktree;
  if json {
    return print_json(&Preview {
      job: selection.job,
      request_id,
      target_fingerprint,
      worktree,
      title: &selection.title,
      target: PreviewTarget {
        exact: target,
        remote_head: observed.remote_head.as_deref(),
      },
    });
  }
  print_line(format_args!("Job {} in {:?}", selection.job, worktree))?;
  print_line(format_args!(
    "{}  {} at {} → {} at {}",
    target.repository, target.head_branch, target.head_sha, target.base_branch, target.base_sha
  ))?;
  print_line(format_args!(
    "Remote worker branch  {}",
    observed.remote_head.as_deref().unwrap_or("absent")
  ))?;
  print_line(format_args!("{}", selection.title))?;
  print_line(format_args!(
    "Repeat without --preview and add --request-id {request_id} --expect-target {target_fingerprint}"
  ))
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::forge::PullRef;

  #[test]
  fn recovery_requires_one_exact_marker_in_the_original_repository() -> Result<()> {
    let target = Target {
      repository: "fixture/swarm".into(),
      repository_id: 4,
      base_branch: "dev".into(),
      head_branch: "worker".into(),
      base_sha: "a".repeat(40),
      head_sha: "b".repeat(40),
    };
    let request = Uuid::new_v4();
    let candidate = |number, body, repo_id| PullCandidate {
      number,
      state: "open".into(),
      body: Some(body),
      base: PullRef {
        reference: target.base_branch.clone(),
        sha: target.base_sha.clone(),
        repo: Some(target.repository()),
      },
      head: PullRef {
        reference: target.head_branch.clone(),
        sha: target.head_sha.clone(),
        repo: Some(Repository {
          id: repo_id,
          full_name: target.repository.clone(),
        }),
      },
    };
    assert_eq!(
      find_created(&[candidate(7, format!("> {}", marker(request)), 4)], &target, request)?,
      None
    );
    assert_eq!(
      find_created(&[candidate(7, marker(request), 4)], &target, request)?,
      Some(7)
    );
    assert!(find_created(&[candidate(7, marker(request), 5)], &target, request).is_err());
    assert!(
      find_created(
        &[candidate(7, marker(request), 4), candidate(8, marker(request), 4)],
        &target,
        request
      )
      .is_err()
    );
    Ok(())
  }
}
