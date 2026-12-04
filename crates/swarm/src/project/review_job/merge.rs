use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use tokn_session_storage::{read_private_json, try_acquire_private_lock, update_private_json};
use uuid::Uuid;

use crate::forge::{
  GitCommit, GitHub, GitHubCliNotStarted, MergeAdmission, MergeOutcome, Pull, ReviewAuth, validate_commit,
};
use crate::review::ReviewLink;

use super::super::Credential;
use super::super::integration_close::IntegrationPin;
use super::{CiState, ProjectReview, ReviewJobs, SharedReviewLink, cli, forge_link, pull_evidence, selected};

mod status;

const MAX_ATTEMPT_BYTES: u64 = 12 * 1024;
const QUEUED: &str = "GitHub has queued this PR. Rerun the same command once GitHub reports a merge.";

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::project) enum Outcome {
  Squashed,
  AlreadyMerged,
}

impl Outcome {
  fn expected_head(self, head: &str) -> Option<&str> {
    match self {
      Self::Squashed => Some(head),
      Self::AlreadyMerged => None,
    }
  }

  pub(in crate::project) fn label(self) -> &'static str {
    match self {
      Self::Squashed => "Squash verified",
      Self::AlreadyMerged => "Existing merge verified",
    }
  }
}

#[derive(Serialize)]
pub(in crate::project) struct Receipt {
  pub(in crate::project) outcome: Outcome,
  pub(in crate::project) reviewed_base: String,
  pub(in crate::project) reviewed_head: String,
  pub(in crate::project) merge_commit: String,
  pub(in crate::project) merge_parent: String,
  pub(in crate::project) shared_review_published: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Attempt {
  link: SharedReviewLink,
  base: String,
  head: String,
  phase: Phase,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
enum Phase {
  Submitting,
  Pending { request_id: Uuid, outcome: Outcome },
  Queued,
  Merged { commit: String, outcome: Outcome },
  Rejected,
}

struct AttemptFile<'a> {
  path: PathBuf,
  link: &'a SharedReviewLink,
  base: &'a str,
  head: &'a str,
}

impl<'a> AttemptFile<'a> {
  fn new(
    state_dir: &Path,
    credential: &Credential,
    link: &'a SharedReviewLink,
    base: &'a str,
    head: &'a str,
  ) -> Result<Self> {
    let directory = cli::private_path(
      &state_dir
        .join("merge-attempts")
        .join(credential.project_id.to_string())
        .join(credential.member_id.to_string()),
    )?;
    Ok(Self {
      path: directory.join(format!("{}-{}.json", link.repository_id, link.number)),
      link,
      base,
      head,
    })
  }
}

impl ReviewJobs<'_> {
  pub(in crate::project) async fn verify_integration(link: &SharedReviewLink, pin: &IntegrationPin) -> Result<()> {
    validate_commit(&pin.base_sha).context("Use the full base SHA from the selected PR review")?;
    validate_commit(&pin.head_sha).context("Use the full head SHA from the selected PR review")?;
    validate_commit(&pin.merge_commit).context("Use the full merge commit SHA from the selected integration")?;

    let mut link = forge_link(link);
    let auth = ReviewAuth::connect().await?;
    let repository = auth.repository(&link.repository.full_name).await?;
    ensure!(
      repository.id == link.repository.id,
      "The linked GitHub repository identity changed"
    );
    link.repository = repository;
    let pull = auth.pull(&link.repository, link.number).await?;
    let commit = selected_integration_commit(&link, &pull, pin)?;

    // The PR's current base tip can advance independently of this immutable commit's parent.
    let object = auth.commit(&link.repository, &commit).await?;
    reviewed_parent(&object, &pin.base_sha.to_ascii_lowercase())?;
    Ok(())
  }

  pub(in crate::project) async fn merge(
    &self,
    state_dir: &Path,
    job: Uuid,
    expected_base: &str,
    expected_head: &str,
  ) -> Result<Receipt> {
    validate_commit(expected_base).context("Use the full base SHA from the selected PR review")?;
    validate_commit(expected_head).context("Use the full head SHA from the selected PR review")?;
    let normalized_base = expected_base.to_ascii_lowercase();
    let normalized_head = expected_head.to_ascii_lowercase();
    let (expected_base, expected_head) = (normalized_base.as_str(), normalized_head.as_str());
    let view = self.current(job).await?;
    let link = forge_link(&view.link);
    let file = AttemptFile::new(state_dir, self.credential, &view.link, expected_base, expected_head)?;
    // Several jobs can link the same PR. Give this client one writer per PR.
    let _lease = try_acquire_private_lock(&file.path.with_extension("operation.lock"))
      .map_err(anyhow::Error::msg)?
      .context("Another local merge is checking this pull request")?;
    let attempt = file.load()?;
    let pull = link.current().await?;
    let (pull, commit, outcome) = if pull.merged {
      let commit = merged_commit(&pull, expected_head)?;
      let outcome = file.recover(&link, attempt.as_ref(), &commit).await?;
      (pull, commit, outcome)
    } else {
      let (commit, outcome) = file.advance(&link, &view, &pull, attempt.as_ref()).await?;
      let observed = link.current().await.with_context(|| {
        format!("GitHub reported merge {commit}. Rerun the same command to verify it against the PR")
      })?;
      ensure!(
        merged_commit(&observed, expected_head).as_deref().ok() == Some(commit.as_str()),
        "GitHub reported merge {commit}, and the linked PR has yet to confirm that exact merge and head"
      );
      (observed, commit, outcome)
    };
    let parent = GitHub::commit(&link.repository, &commit)
      .await
      .with_context(|| {
        format!("GitHub merged as {commit}. Its parent is unavailable; rerun the same command to verify it")
      })
      .and_then(|object| reviewed_parent(&object, expected_base));

    // Shared evidence describes the forge's observed PR. The exact-parent
    // confirmation belongs to this receipt and is independent of the moving ref.
    let previous = view.evidence.as_ref().filter(|evidence| {
      parent.is_ok()
        && evidence.base_sha == expected_base
        && evidence.base_sha == pull.base.sha
        && evidence.head_sha == pull.head.sha
    });
    let mut evidence = pull_evidence(&pull, previous.map_or(CiState::Unknown, |evidence| evidence.ci));
    evidence.failure_diagnostics = previous.and_then(|evidence| evidence.failure_diagnostics.clone());
    let publication = self
      .publish_with_readback(job, &view, evidence, |actual, observed| {
        actual.merged && actual.head_sha == observed.head_sha && actual.merge_commit == observed.merge_commit
      })
      .await;
    let shared_review_published = publication.is_ok();
    if let Err(error) = publication {
      eprintln!(
        "GitHub merged as {commit}. Refresh the project review to share it. {}",
        crate::terminal_text(&error.to_string())
      );
    }
    Ok(Receipt {
      outcome,
      reviewed_base: expected_base.to_owned(),
      reviewed_head: expected_head.to_owned(),
      merge_commit: commit,
      merge_parent: parent?,
      shared_review_published,
    })
  }
}

impl AttemptFile<'_> {
  fn load(&self) -> Result<Option<Attempt>> {
    let record: Option<Attempt> = read_private_json(&self.path, MAX_ATTEMPT_BYTES).map_err(anyhow::Error::msg)?;
    ensure!(
      record.as_ref().is_none_or(|attempt| attempt.link == *self.link),
      "The saved merge attempt refers to a different pull request binding"
    );
    Ok(record)
  }

  fn save(&self, phase: Phase) -> Result<()> {
    update_private_json(&self.path, MAX_ATTEMPT_BYTES, |_| {
      Ok(Attempt {
        link: self.link.clone(),
        base: self.base.to_owned(),
        head: self.head.to_owned(),
        phase,
      })
    })
    .map_err(anyhow::Error::msg)?;
    Ok(())
  }

  fn same_review(&self, attempt: &Attempt) -> bool {
    attempt.base == self.base && attempt.head == self.head
  }

  async fn advance(
    &self,
    link: &ReviewLink,
    view: &ProjectReview,
    pull: &Pull,
    attempt: Option<&Attempt>,
  ) -> Result<(String, Outcome)> {
    if let Some(attempt) = attempt.filter(|attempt| match attempt.phase {
      Phase::Rejected => false,
      // A pending request on GitHub is pinned to the former head.
      Phase::Submitting => attempt.head == pull.head.sha,
      _ => true,
    }) {
      ensure!(
        self.same_review(attempt),
        "Reconcile the existing merge attempt using its original base {} and head {}",
        attempt.base,
        attempt.head
      );
      return match &attempt.phase {
        Phase::Pending { request_id, outcome } => self.wait(link, *request_id, *outcome).await,
        Phase::Queued => bail!("{QUEUED}"),
        Phase::Merged { commit, outcome } => Ok((commit.clone(), *outcome)),
        Phase::Submitting => bail!(concat!(
          "The earlier GitHub merge request has no confirmed admission. ",
          "Check the linked PR on GitHub and rerun this command once GitHub reports a merge."
        )),
        Phase::Rejected => unreachable!(),
      };
    }

    let evidence = selected(view, self.base, self.head)?;
    ensure!(
      pull.base.sha == evidence.base_sha && pull.head.sha == evidence.head_sha,
      "The PR base or head changed. Refresh the review before acting"
    );
    ensure!(pull.state == "open", "The linked pull request is closed");
    ensure!(!pull.draft, "Mark the PR ready for review before requesting a merge");
    self.save(Phase::Submitting)?;
    let admission = GitHub::request_squash(&link.repository, link.number, self.head).await;
    if let Err(error) = &admission
      && error.is::<GitHubCliNotStarted>()
    {
      self.save(Phase::Rejected)?;
    }
    let (request_id, outcome) = match admission
      .context("GitHub did not confirm admission of the squash request. Inspect the linked PR before retrying")?
    {
      MergeAdmission::Pending(request_id) => (request_id, Outcome::Squashed),
      MergeAdmission::ExistingRequest(request_id) => (request_id, Outcome::AlreadyMerged),
      MergeAdmission::AlreadyMerged(commit) => return self.remember_merged(commit, Outcome::AlreadyMerged),
      MergeAdmission::Enqueued => {
        self.save(Phase::Queued)?;
        bail!("{QUEUED}");
      }
      MergeAdmission::Rejected(status) => {
        self.save(Phase::Rejected)?;
        bail!("GitHub rejected the squash request (HTTP {status}). Inspect the PR before retrying");
      }
    };
    self
      .save(Phase::Pending { request_id, outcome })
      .with_context(|| format!("Could not save GitHub merge request {request_id}"))?;
    self.wait(link, request_id, outcome).await
  }

  async fn wait(&self, link: &ReviewLink, request_id: Uuid, outcome: Outcome) -> Result<(String, Outcome)> {
    match GitHub::wait_squash(
      &link.repository,
      link.number,
      outcome.expected_head(self.head),
      request_id,
    )
    .await
    .with_context(|| format!("Rerun the same command to check GitHub merge request {request_id}"))?
    {
      MergeOutcome::Merged(commit) => self.remember_merged(commit, outcome),
      MergeOutcome::Failed => {
        self.save(Phase::Rejected)?;
        bail!("GitHub could not merge the PR under its current requirements")
      }
      MergeOutcome::Enqueued => {
        self.save(Phase::Queued)?;
        bail!("{QUEUED}");
      }
    }
  }

  fn remember_merged(&self, commit: String, outcome: Outcome) -> Result<(String, Outcome)> {
    self
      .save(Phase::Merged {
        commit: commit.clone(),
        outcome,
      })
      .with_context(|| format!("GitHub reported merge {commit}, and saving the local merge receipt failed"))?;
    Ok((commit, outcome))
  }

  async fn recover(&self, link: &ReviewLink, attempt: Option<&Attempt>, observed: &str) -> Result<Outcome> {
    let Some(attempt) = attempt.filter(|attempt| self.same_review(attempt)) else {
      return Ok(Outcome::AlreadyMerged);
    };
    match &attempt.phase {
      Phase::Merged { commit, outcome } => {
        ensure!(
          commit == observed,
          "GitHub reports merge {observed}; the saved merge is {commit}"
        );
        Ok(*outcome)
      }
      Phase::Pending { request_id, outcome } => {
        // GitHub can expire the async receipt even though the PR remains merged.
        match GitHub::wait_squash(
          &link.repository,
          link.number,
          outcome.expected_head(self.head),
          *request_id,
        )
        .await
        {
          Ok(MergeOutcome::Merged(commit)) => {
            ensure!(
              commit == observed,
              "GitHub reports merge {observed}; the admitted merge returned {commit}"
            );
            self.remember_merged(commit, *outcome).map(|(_, outcome)| outcome)
          }
          _ => Ok(Outcome::AlreadyMerged),
        }
      }
      Phase::Submitting | Phase::Queued | Phase::Rejected => Ok(Outcome::AlreadyMerged),
    }
  }
}

fn selected_integration_commit(link: &ReviewLink, pull: &Pull, pin: &IntegrationPin) -> Result<String> {
  link.verify(pull)?;
  let commit = merged_commit(pull, &pin.head_sha.to_ascii_lowercase())?;
  ensure!(
    commit.eq_ignore_ascii_case(&pin.merge_commit),
    "The linked PR reports a different merge commit from the selected integration"
  );
  Ok(commit)
}

fn merged_commit(pull: &Pull, expected_head: &str) -> Result<String> {
  let commit = pull
    .merge_commit_sha
    .as_ref()
    .context("GitHub did not supply a merge commit")?;
  validate_commit(commit).context("GitHub returned an invalid merge commit")?;
  ensure!(
    pull.merged && pull.state == "closed" && !pull.draft && pull.head.sha == expected_head,
    "GitHub's PR state does not confirm merge {commit} for selected head {expected_head}"
  );
  Ok(commit.to_ascii_lowercase())
}

fn reviewed_parent(object: &GitCommit, expected_base: &str) -> Result<String> {
  let [parent] = &object.parents[..] else {
    bail!(
      "GitHub merged as {} with {} parents. Expected one parent equal to reviewed base {expected_base}",
      object.sha,
      object.parents.len()
    );
  };
  ensure!(
    parent == expected_base,
    "GitHub merged as {} on parent {parent}; the reviewed base was {expected_base}",
    object.sha
  );
  Ok(parent.clone())
}

#[cfg(test)]
mod tests {
  use crate::forge::PullRef;

  use super::*;

  fn integration_fixture() -> (ReviewLink, IntegrationPin, Pull) {
    let link = forge_link(&SharedReviewLink {
      repository_id: 42,
      repository: "fixture/reviews".into(),
      number: 7,
      base_branch: "dev".into(),
      head_branch: "worker".into(),
    });
    let repository = || crate::forge::Repository {
      id: link.repository.id,
      full_name: link.repository.full_name.clone(),
    };
    let pin = IntegrationPin {
      job: Uuid::new_v4(),
      epoch: 1,
      base_sha: "a".repeat(40),
      head_sha: "b".repeat(40),
      merge_commit: "c".repeat(40),
    };
    let pull = Pull {
      number: link.number,
      title: "Synthetic worker integration".into(),
      html_url: "https://github.com/fixture/reviews/pull/7".into(),
      state: "closed".into(),
      draft: false,
      merged: true,
      merge_commit_sha: Some(pin.merge_commit.clone()),
      base: PullRef {
        reference: link.base_branch.clone(),
        sha: "d".repeat(40),
        repo: Some(repository()),
      },
      head: PullRef {
        reference: link.head_branch.clone(),
        sha: pin.head_sha.clone(),
        repo: Some(repository()),
      },
    };
    (link, pin, pull)
  }

  #[test]
  fn selects_only_the_pinned_merged_pull_even_when_its_live_base_moves() {
    let (link, pin, pull) = integration_fixture();
    assert_ne!(pull.base.sha, pin.base_sha);
    assert_eq!(
      selected_integration_commit(&link, &pull, &pin).unwrap(),
      pin.merge_commit
    );

    let mismatches: [fn(&mut Pull); 9] = [
      |pull| pull.number += 1,
      |pull| pull.base.repo.as_mut().unwrap().id += 1,
      |pull| pull.head.repo = None,
      |pull| pull.base.reference.push_str("-different"),
      |pull| pull.head.reference.push_str("-different"),
      |pull| pull.head.sha = "e".repeat(40),
      |pull| pull.state = "open".into(),
      |pull| pull.draft = true,
      |pull| pull.merged = false,
    ];
    for change in mismatches {
      let (link, pin, mut pull) = integration_fixture();
      change(&mut pull);
      assert!(selected_integration_commit(&link, &pull, &pin).is_err());
    }
  }

  #[test]
  fn requires_the_exact_merge_commit_before_reading_its_parent() {
    let (link, pin, mut pull) = integration_fixture();
    pull.merge_commit_sha = Some("f".repeat(40));
    let error = selected_integration_commit(&link, &pull, &pin).unwrap_err();
    assert!(error.to_string().contains("different merge commit"));
    pull.merge_commit_sha = None;
    assert!(selected_integration_commit(&link, &pull, &pin).is_err());
  }

  #[test]
  fn verifies_only_the_selected_immutable_parent() {
    let sha = "c".repeat(40);
    let base = "a".repeat(40);
    let advanced = "b".repeat(40);
    for (parents, result) in [
      (vec![base.clone()], Some(base.clone())),
      (vec![advanced.clone()], None),
      (vec![base.clone(), advanced], None),
      (vec![], None),
    ] {
      let object = GitCommit {
        sha: sha.clone(),
        parents,
      };
      assert_eq!(reviewed_parent(&object, &base).ok(), result);
    }
  }
}
