use std::{fmt, future::Future};

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use uuid::Uuid;

use crate::forge::{GitHub, Repository, ReviewAuth};

use super::peer_exchange::PinnedPeerReview;
use super::reviews::{ReportedReviewDecision, ReviewHistory, ReviewRevision, SharedReviewLink};
use super::transport::Client;
use super::{Command, Credential, Reply};

mod discussion;
use discussion::Discussion;

#[derive(Clone, Copy, Debug)]
pub(super) enum ReviewReadError {
  Unavailable,
  Changed,
  ForgeUnavailable,
}

impl fmt::Display for ReviewReadError {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter.write_str(match self {
      Self::Unavailable => "Link a pull request to this job before opening review history",
      Self::Changed => "The selected review changed. Read its history and select the exact revision again",
      Self::ForgeUnavailable => "Could not access the linked pull request through the local GitHub CLI account",
    })
  }
}

impl std::error::Error for ReviewReadError {}

#[derive(Serialize)]
pub(super) struct HistoricalReview {
  pub(super) link: SharedReviewLink,
  pub(super) current_epoch: u64,
  pub(super) revision: ReviewRevision,
  #[serde(skip_serializing_if = "Vec::is_empty")]
  pub(super) reported_decisions: Vec<ReportedReviewDecision>,
  pub(super) diff: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub(super) discussion: Option<Discussion>,
}

pub(super) struct ReviewHistoryJobs<'a> {
  client: &'a Client,
  credential: &'a Credential,
}

impl<'a> ReviewHistoryJobs<'a> {
  pub(super) fn new(client: &'a Client, credential: &'a Credential) -> Self {
    Self { client, credential }
  }

  pub(super) async fn list(&self, job: Uuid) -> Result<ReviewHistory> {
    match self
      .client
      .command(Some(self.credential), Command::ReviewHistory { job })
      .await?
    {
      Reply::ReviewHistory(history) => history.context(ReviewReadError::Unavailable),
      _ => bail!("Unexpected review history response from the Swarm project host"),
    }
  }

  pub(super) async fn inspect(&self, job: Uuid, epoch: u64, diff: bool, comments: bool) -> Result<HistoricalReview> {
    self
      .inspect_selected(job, epoch, None, None, diff, comments.then(ReviewAuth::connect))
      .await
  }

  pub(super) async fn inspect_pinned(
    &self,
    job: Uuid,
    epoch: u64,
    pair: (&str, &str),
    auth: impl Future<Output = Result<ReviewAuth>>,
  ) -> Result<HistoricalReview> {
    self
      .inspect_selected(job, epoch, Some(pair), None, true, Some(auth))
      .await
  }

  pub(super) async fn inspect_handoff(&self, pin: &PinnedPeerReview) -> Result<HistoricalReview> {
    self
      .inspect_selected(
        pin.job,
        pin.epoch,
        Some((&pin.base_sha, &pin.head_sha)),
        Some(&pin.link),
        true,
        Some(ReviewAuth::connect()),
      )
      .await
  }

  async fn inspect_selected(
    &self,
    job: Uuid,
    epoch: u64,
    expected_pair: Option<(&str, &str)>,
    expected_link: Option<&SharedReviewLink>,
    diff: bool,
    auth: Option<impl Future<Output = Result<ReviewAuth>>>,
  ) -> Result<HistoricalReview> {
    let history = self.list(job).await?;
    ensure!(
      expected_link.is_none_or(|link| history.link == *link),
      ReviewReadError::Changed
    );
    let revision = if let Some(pair) = expected_pair {
      let revision = select(&history, epoch).context(ReviewReadError::Changed)?;
      ensure!(commit_pair(&revision) == pair, ReviewReadError::Changed);
      revision
    } else {
      select(&history, epoch)?
    };
    if !diff && auth.is_none() {
      return Ok(detail(history, revision, None, None));
    }

    let (patch, sample) = if let Some(auth) = auth {
      let auth = auth.await.context(ReviewReadError::ForgeUnavailable)?;
      let (patch, sample) = discussion::read(
        &auth,
        &history.link,
        &revision,
        history.current_epoch,
        expected_pair.is_some(),
      )
      .await?;
      (patch, Some(sample))
    } else {
      (read_diff(&history.link, &revision).await?, None)
    };
    // Reauthenticate project membership and binding before exposing private
    // forge content. Same-epoch CI updates may still refresh the public evidence.
    let latest = match self.list(job).await {
      Err(error) if matches!(error.downcast_ref(), Some(ReviewReadError::Unavailable)) => {
        return Err(error.context(ReviewReadError::Changed));
      }
      result => result?,
    };
    let retained = select(&latest, epoch).context(ReviewReadError::Changed)?;
    ensure!(
      latest.link == history.link && commit_pair(&retained) == commit_pair(&revision),
      ReviewReadError::Changed
    );
    let discussion = sample.map(|sample| sample.for_epoch(&retained, latest.current_epoch));
    Ok(detail(latest, retained, Some(patch), discussion))
  }
}

fn commit_pair(revision: &ReviewRevision) -> (&str, &str) {
  (&revision.evidence.base_sha, &revision.evidence.head_sha)
}

async fn read_diff(link: &SharedReviewLink, revision: &ReviewRevision) -> Result<String> {
  let repository = verify_repository(link, GitHub::repository(&link.repository).await?)?;
  let patch = GitHub::diff(&repository, &revision.evidence.base_sha, &revision.evidence.head_sha)
    .await
    .with_context(|| format!("Could not read the GitHub diff for review epoch {}", revision.epoch))?;
  confirm_repository_name(
    &repository,
    &verify_repository(link, GitHub::repository(&link.repository).await?)?,
  )?;
  Ok(patch)
}

fn select(history: &ReviewHistory, epoch: u64) -> Result<ReviewRevision> {
  history
    .revisions
    .iter()
    .find(|revision| revision.epoch == epoch)
    .cloned()
    .with_context(|| {
      format!("Review epoch {epoch} is unavailable. List the retained revisions with project review-history")
    })
}

fn detail(
  history: ReviewHistory,
  revision: ReviewRevision,
  diff: Option<String>,
  discussion: Option<Discussion>,
) -> HistoricalReview {
  let reported_decisions = history
    .reported_decisions
    .into_iter()
    .filter(|report| report.epoch == revision.epoch)
    .collect();
  HistoricalReview {
    link: history.link,
    current_epoch: history.current_epoch,
    revision,
    reported_decisions,
    diff,
    discussion,
  }
}

pub(super) fn verify_repository(link: &SharedReviewLink, repository: Repository) -> Result<Repository> {
  ensure!(
    repository.id == link.repository_id,
    "The linked GitHub repository identity changed"
  );
  Ok(repository)
}

pub(super) fn confirm_repository_name(previous: &Repository, current: &Repository) -> Result<()> {
  ensure!(
    current.full_name.eq_ignore_ascii_case(&previous.full_name),
    "The GitHub repository name changed while reading the review"
  );
  Ok(())
}
