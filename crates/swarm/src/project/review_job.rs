use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use uuid::Uuid;

use crate::forge::{Checks, GitHub, Pull, Repository, Review, ReviewEvent};
use crate::managed::ActionStatus;
use crate::review::{self, ReviewLink, Snapshot};
use crate::runs::Run;
use crate::worktree;

use super::local_job::LocalJobs;
use super::reviews::{
  CiState, DeliveryOutcome, FeedbackDelivery, FeedbackInput, FeedbackView, ProjectReview, ReviewEvidence,
  SharedReviewLink,
};
use super::transport::{Client, ProjectHttpError};
use super::{Command, Credential, Reply};

#[derive(Serialize)]
pub(super) struct Detail {
  pub(super) shared: ProjectReview,
  pub(super) snapshot: Snapshot,
}

#[derive(Clone, Copy, clap::ValueEnum)]
pub(super) enum Reconciled {
  Delivered,
  NotSent,
}

pub(super) enum PrIntegration {
  Unlinked,
  Unverified,
  Merged(String),
}

pub(super) struct ReviewJobs<'a> {
  client: &'a Client,
  credential: &'a Credential,
}

impl<'a> ReviewJobs<'a> {
  pub(super) fn new(client: &'a Client, credential: &'a Credential) -> Self {
    Self { client, credential }
  }

  pub(super) async fn link(&self, local: &LocalJobs<'_>, job: Uuid, remote: &str, number: u64) -> Result<Detail> {
    let (admission, run) = local.load(job).await?;
    let (resolved, pull) = review::resolve(&run, remote, number).await?;
    ensure!(
      admission.job.target.branch.as_deref() == Some(resolved.head_branch.as_str()),
      "Open the admitted job's branch before linking its pull request"
    );
    self
      .command_review(Command::LinkReview {
        job,
        link: SharedReviewLink {
          repository_id: resolved.repository.id,
          repository: resolved.repository.full_name,
          number,
          base_branch: resolved.base_branch,
          head_branch: resolved.head_branch,
        },
      })
      .await?;
    self
      .inspect(job, Some(&pull.base.sha), Some(&pull.head.sha), false)
      .await
  }

  pub(super) async fn inspect(
    &self,
    job: Uuid,
    expected_base: Option<&str>,
    expected_head: Option<&str>,
    diff: bool,
  ) -> Result<Detail> {
    let current = self.current(job).await?;
    let snapshot = review::snapshot_pinned(&forge_link(&current.link), expected_base, expected_head, diff).await?;
    let evidence = pull_evidence(&snapshot.pull, ci_state(&snapshot.checks));
    let shared = self.publish(job, &current, evidence).await?;
    Ok(Detail { shared, snapshot })
  }

  pub(super) async fn observe_ci(
    &self,
    job: Uuid,
    link: &SharedReviewLink,
    before_publish: impl FnOnce() -> Result<()>,
  ) -> Result<ProjectReview> {
    let current = self.current(job).await?;
    ensure!(
      &current.link == link,
      "The project review no longer matches the watched pull request"
    );
    let (pull, checks) = review::sample_ci(&forge_link(link)).await?;
    let evidence = pull_evidence(&pull, ci_state(&checks));
    if current.evidence.as_ref() == Some(&evidence) {
      return Ok(current);
    }
    before_publish()?;
    self.publish(job, &current, evidence).await
  }

  async fn publish(&self, job: Uuid, current: &ProjectReview, evidence: ReviewEvidence) -> Result<ProjectReview> {
    let publication = self
      .command_review(Command::PublishReview {
        job,
        expected_revision: current.revision,
        evidence: evidence.clone(),
      })
      .await;
    match publication {
      Ok(view) => Ok(view),
      Err(error)
        if error
          .downcast_ref::<ProjectHttpError>()
          .is_some_and(|error| error.status == reqwest::StatusCode::CONFLICT) =>
      {
        let view = self.current(job).await?;
        ensure!(
          view.link == current.link && view.evidence.as_ref() == Some(&evidence),
          "The shared review changed while reading this PR. Refresh the review"
        );
        Ok(view)
      }
      Err(error) => Err(error),
    }
  }

  pub(super) async fn feedback(
    &self,
    job: Uuid,
    expected_base: &str,
    expected_head: &str,
    note: String,
    id: Uuid,
  ) -> Result<FeedbackView> {
    let view = self.current(job).await?;
    let evidence = selected(&view, expected_base, expected_head)?;
    verify_selected(&forge_link(&view.link), evidence).await?;
    self
      .command_feedback(Command::QueueFeedback {
        job,
        input: FeedbackInput {
          id,
          epoch: view.epoch,
          base_sha: evidence.base_sha.clone(),
          head_sha: evidence.head_sha.clone(),
          note,
        },
      })
      .await
  }

  pub(super) async fn deliver(&self, local: &LocalJobs<'_>, job: Uuid, id: Uuid, remote: &str) -> Result<FeedbackView> {
    let view = self.current(job).await?;
    let feedback = find_feedback(&view, id)?;
    ensure!(
      matches!(
        feedback.delivery,
        FeedbackDelivery::Pending | FeedbackDelivery::NotSent { .. }
      ),
      "Inspect the current delivery before retrying this feedback"
    );
    let (_, run) = local.load(job).await?;
    let (daemon, receipt) = local.active(job).await?;
    ensure!(
      receipt.session_key.is_some(),
      "The daemon has not verified the native session yet"
    );
    verify_delivery(&view, feedback, &run, remote).await?;
    let action_id = Uuid::new_v4();
    let claimed = self
      .command_feedback(Command::ClaimFeedback {
        job,
        id,
        expected_revision: feedback.revision,
        action_id,
      })
      .await?;
    ensure!(
      claimed.delivery == (FeedbackDelivery::Claimed { action_id })
        && claimed.id == feedback.id
        && claimed.epoch == feedback.epoch
        && claimed.head_sha == feedback.head_sha
        && claimed.base_sha == feedback.base_sha
        && claimed.note == feedback.note,
      "The project host returned a different feedback claim"
    );

    let verified = async {
      let latest = self.current(job).await?;
      ensure!(
        latest.link == view.link && find_feedback(&latest, id)? == &claimed,
        "The review or feedback claim changed before delivery"
      );
      verify_delivery(&latest, &claimed, &run, remote).await
    }
    .await;
    if let Err(error) = verified {
      self.finish(job, &claimed, action_id, DeliveryOutcome::NotSent).await?;
      return Err(error);
    }
    let prompt = format!(
      "Teammate feedback on PR #{} at commit {}\n\n{}",
      view.link.number, claimed.head_sha, claimed.note
    );
    let outcome = match daemon.send(&receipt, action_id, &prompt, None).await {
      Ok(result) if result.status == ActionStatus::Accepted => DeliveryOutcome::Delivered,
      Ok(result) if result.status == ActionStatus::NotSent => DeliveryOutcome::NotSent,
      _ => DeliveryOutcome::Uncertain,
    };
    self
      .finish(job, &claimed, action_id, outcome)
      .await
      .context("Inspect the feedback claim and native session before attempting delivery again")
  }

  pub(super) async fn submit(
    &self,
    job: Uuid,
    expected_base: &str,
    expected_head: &str,
    event: ReviewEvent,
    note: Option<&str>,
  ) -> Result<Review> {
    let view = self.current(job).await?;
    let evidence = selected(&view, expected_base, expected_head)?;
    let link = forge_link(&view.link);
    verify_selected(&link, evidence).await?;
    GitHub::submit_review(&link.repository, link.number, expected_head, event, note).await
  }

  pub(super) async fn reconcile(
    &self,
    local: &LocalJobs<'_>,
    job: Uuid,
    id: Uuid,
    action_id: Uuid,
    outcome: Reconciled,
  ) -> Result<FeedbackView> {
    local.load(job).await?;
    let view = self.current(job).await?;
    let feedback = find_feedback(&view, id)?;
    ensure!(
      matches!(feedback.delivery,
      FeedbackDelivery::Claimed { action_id: previous } | FeedbackDelivery::Uncertain { action_id: previous }
        if previous == action_id),
      "Feedback does not have that outstanding delivery action"
    );
    let outcome = match outcome {
      Reconciled::Delivered => DeliveryOutcome::Delivered,
      Reconciled::NotSent => DeliveryOutcome::NotSent,
    };
    self.finish(job, feedback, action_id, outcome).await
  }

  pub(super) async fn merge(&self, job: Uuid, expected_base: &str, expected_head: &str) -> Result<String> {
    let view = self.current(job).await?;
    let evidence = selected(&view, expected_base, expected_head)?;
    let link = forge_link(&view.link);
    let pull = verify_selected(&link, evidence).await?;
    ensure!(!pull.draft, "Mark the PR ready for review before requesting a merge");
    let commit = GitHub::merge_squash(&link.repository, link.number, expected_head).await?;
    let publication = async {
      let pull = link.current().await?;
      let merged = confirmed_merge_evidence(&pull, evidence, &commit)?;
      self.publish(job, &view, merged).await
    }
    .await;
    if let Err(error) = publication {
      eprintln!(
        "GitHub confirmed the merge. Refresh the project review to publish the merged commit. {}",
        crate::terminal_text(&error.to_string())
      );
    }
    Ok(commit)
  }

  pub(super) async fn integration(&self, job: Uuid, worktree: &worktree::WorktreeTarget) -> Result<PrIntegration> {
    let current = match self
      .client
      .command(Some(self.credential), Command::Review { job })
      .await?
    {
      Reply::Review(Some(current)) => current,
      Reply::Review(None) => return Ok(PrIntegration::Unlinked),
      _ => bail!("Unexpected review response from the Swarm project host"),
    };
    if worktree.branch.as_deref() != Some(current.link.head_branch.as_str()) {
      return Ok(PrIntegration::Unverified);
    }
    if let Some(reference) = worktree.base_ref.strip_prefix("refs/remotes/") {
      let suffix = format!("/{}", current.link.base_branch);
      let Some(remote) = reference.strip_suffix(&suffix) else {
        return Ok(PrIntegration::Unverified);
      };
      let repository = worktree::github_remote(worktree, remote)?;
      if GitHub::repository(&repository).await?.id != current.link.repository_id {
        return Ok(PrIntegration::Unverified);
      }
    }
    let pull = forge_link(&current.link).current().await?;
    Ok(
      pull
        .merge_commit_sha
        .filter(|_| pull.merged && pull.state == "closed" && pull.head.sha == worktree.head)
        .map_or(PrIntegration::Unverified, PrIntegration::Merged),
    )
  }

  pub(super) async fn current(&self, job: Uuid) -> Result<ProjectReview> {
    self.command_review(Command::Review { job }).await
  }

  async fn command_review(&self, command: Command) -> Result<ProjectReview> {
    match self.client.command(Some(self.credential), command).await? {
      Reply::Review(Some(view)) => Ok(view),
      Reply::Review(None) => bail!("Link a pull request to this job before opening a review"),
      _ => bail!("Unexpected review response from the Swarm project host"),
    }
  }

  async fn command_feedback(&self, command: Command) -> Result<FeedbackView> {
    match self.client.command(Some(self.credential), command).await? {
      Reply::Feedback(feedback) => Ok(feedback),
      _ => bail!("Unexpected feedback response from the Swarm project host"),
    }
  }

  async fn finish(
    &self,
    job: Uuid,
    claimed: &FeedbackView,
    action_id: Uuid,
    outcome: DeliveryOutcome,
  ) -> Result<FeedbackView> {
    match self
      .command_feedback(Command::FinishFeedback {
        job,
        id: claimed.id,
        expected_revision: claimed.revision,
        action_id,
        outcome,
      })
      .await
    {
      Ok(feedback) => Ok(feedback),
      Err(error) => {
        // A lost response can follow a successful write. Reconcile only the report, never re-send native input.
        let view = self.current(job).await?;
        let current = find_feedback(&view, claimed.id)?;
        let expected = match outcome {
          DeliveryOutcome::Delivered => FeedbackDelivery::Delivered { action_id },
          DeliveryOutcome::NotSent => FeedbackDelivery::NotSent { action_id },
          DeliveryOutcome::Uncertain => FeedbackDelivery::Uncertain { action_id },
        };
        if current.delivery == expected {
          Ok(current.clone())
        } else if current.delivery == (FeedbackDelivery::Claimed { action_id }) {
          self
            .command_feedback(Command::FinishFeedback {
              job,
              id: claimed.id,
              expected_revision: current.revision,
              action_id,
              outcome,
            })
            .await
        } else {
          Err(error)
        }
      }
    }
  }
}

fn find_feedback(view: &ProjectReview, id: Uuid) -> Result<&FeedbackView> {
  view
    .feedback
    .iter()
    .find(|item| item.id == id)
    .context("The review has no feedback with that ID")
}

fn forge_link(shared: &SharedReviewLink) -> ReviewLink {
  ReviewLink {
    repository: Repository {
      id: shared.repository_id,
      full_name: shared.repository.clone(),
    },
    number: shared.number,
    base_branch: shared.base_branch.clone(),
    head_branch: shared.head_branch.clone(),
  }
}

fn selected<'a>(view: &'a ProjectReview, expected_base: &str, expected_head: &str) -> Result<&'a ReviewEvidence> {
  let evidence = view
    .evidence
    .as_ref()
    .context("Inspect current PR evidence before acting on its revision")?;
  ensure!(evidence.open && !evidence.merged, "The linked pull request is closed");
  ensure!(
    evidence.base_sha == expected_base && evidence.head_sha == expected_head,
    "The shared PR base or head changed. Refresh the review before acting"
  );
  Ok(evidence)
}

async fn verify_selected(link: &ReviewLink, evidence: &ReviewEvidence) -> Result<Pull> {
  let pull = link.current().await?;
  ensure!(
    pull.head.sha == evidence.head_sha && pull.base.sha == evidence.base_sha,
    "The PR base or head changed. Refresh the review before acting"
  );
  ensure!(
    pull.state == "open" && !pull.merged,
    "The linked pull request is closed"
  );
  Ok(pull)
}

async fn verify_delivery(view: &ProjectReview, feedback: &FeedbackView, run: &Run, remote: &str) -> Result<()> {
  let evidence = selected(view, &feedback.base_sha, &feedback.head_sha)?;
  ensure!(
    view.epoch == feedback.epoch,
    "This feedback belongs to a previous review epoch"
  );
  let pull = verify_selected(&forge_link(&view.link), evidence).await?;
  let saved = &run
    .managed
    .as_ref()
    .context("The worker has no managed dispatch binding")?
    .target;
  let current = worktree::inspect(&saved.worktree, &saved.base_ref)?;
  ensure!(
    current.worktree == saved.worktree
      && current.git_common_dir == saved.git_common_dir
      && current.branch.as_deref() == Some(pull.head.reference.as_str())
      && current.head == pull.head.sha,
    "The worker checkout no longer matches this reviewed branch and commit"
  );
  let repository = worktree::github_remote(&current, remote)?;
  ensure!(
    repository.eq_ignore_ascii_case(&view.link.repository),
    "The worker remote does not match the reviewed repository"
  );
  Ok(())
}

fn pull_evidence(pull: &Pull, ci: CiState) -> ReviewEvidence {
  ReviewEvidence {
    base_sha: pull.base.sha.clone(),
    head_sha: pull.head.sha.clone(),
    ci,
    open: pull.state == "open",
    draft: pull.draft,
    merged: pull.merged,
    merge_commit: pull.merge_commit_sha.clone().filter(|_| pull.merged),
  }
}

fn confirmed_merge_evidence(pull: &Pull, reviewed: &ReviewEvidence, merge_commit: &str) -> Result<ReviewEvidence> {
  ensure!(
    pull.merged
      && pull.state == "closed"
      && !pull.draft
      && pull.head.sha == reviewed.head_sha
      && pull.merge_commit_sha.as_deref() == Some(merge_commit),
    "GitHub's pull request state has not confirmed this merge commit"
  );
  let ci = if pull.base.sha == reviewed.base_sha {
    reviewed.ci
  } else {
    CiState::Unknown
  };
  Ok(pull_evidence(pull, ci))
}

fn ci_state(checks: &Checks) -> CiState {
  let states = checks
    .runs
    .iter()
    .map(|check| {
      if check.status != "completed" {
        return match check.status.as_str() {
          "in_progress" | "queued" | "requested" | "waiting" | "pending" => CiState::Pending,
          _ => CiState::Unknown,
        };
      }
      match check.conclusion.as_deref() {
        Some("success" | "neutral" | "skipped") => CiState::Passing,
        Some("failure" | "cancelled" | "action_required" | "startup_failure" | "stale" | "timed_out") => {
          CiState::Failing
        }
        _ => CiState::Unknown,
      }
    })
    .chain(checks.statuses.iter().map(|status| match status.state.as_str() {
      "error" | "failure" => CiState::Failing,
      "expected" | "pending" => CiState::Pending,
      "success" => CiState::Passing,
      _ => CiState::Unknown,
    }));
  states.fold(CiState::None, |current, state| match (current, state) {
    (CiState::Failing, _) | (_, CiState::Failing) => CiState::Failing,
    (CiState::Pending, _) | (_, CiState::Pending) => CiState::Pending,
    (CiState::Unknown, _) | (_, CiState::Unknown) => CiState::Unknown,
    (CiState::Passing, _) | (_, CiState::Passing) => CiState::Passing,
    _ => CiState::None,
  })
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::forge::PullRef;

  fn evidence() -> ReviewEvidence {
    ReviewEvidence {
      base_sha: "a".repeat(40),
      head_sha: "b".repeat(40),
      ci: CiState::Passing,
      open: true,
      draft: false,
      merged: false,
      merge_commit: None,
    }
  }

  #[test]
  fn a_teammates_refresh_cannot_replace_the_callers_reviewed_base() {
    let reviewed = evidence();
    let mut refreshed = reviewed.clone();
    refreshed.base_sha = "c".repeat(40);
    let shared = ProjectReview {
      link: SharedReviewLink {
        repository_id: 1,
        repository: "example/repo".into(),
        number: 42,
        base_branch: "dev".into(),
        head_branch: "work".into(),
      },
      revision: 2,
      epoch: 2,
      evidence: Some(refreshed.clone()),
      feedback: Vec::new(),
    };
    assert!(selected(&shared, &reviewed.base_sha, &reviewed.head_sha).is_err());
    assert_eq!(
      selected(&shared, &refreshed.base_sha, &reviewed.head_sha).ok(),
      Some(&refreshed)
    );
  }

  #[test]
  fn merged_evidence_requires_the_confirmed_commit_and_uses_githubs_actual_base() -> Result<()> {
    let reviewed = evidence();
    let merge_commit = "d".repeat(40);
    let mut pull = Pull {
      number: 42,
      title: "Review the work".into(),
      html_url: "https://github.com/example/repo/pull/42".into(),
      state: "open".into(),
      draft: false,
      merged: false,
      merge_commit_sha: Some(merge_commit.clone()),
      base: PullRef {
        reference: "dev".into(),
        sha: "c".repeat(40),
        repo: None,
      },
      head: PullRef {
        reference: "work".into(),
        sha: reviewed.head_sha.clone(),
        repo: None,
      },
    };
    assert!(confirmed_merge_evidence(&pull, &reviewed, &merge_commit).is_err());
    pull.state = "closed".into();
    pull.merged = true;
    assert!(confirmed_merge_evidence(&pull, &reviewed, &"e".repeat(40)).is_err());
    let merged = confirmed_merge_evidence(&pull, &reviewed, &merge_commit)?;
    assert!(!merged.open && merged.merged);
    assert_eq!(merged.base_sha, pull.base.sha);
    assert_eq!(merged.merge_commit.as_deref(), Some(merge_commit.as_str()));
    assert_eq!(merged.ci, CiState::Unknown);
    Ok(())
  }
}
