use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use uuid::Uuid;

use crate::forge::{GitHub, Repository};

use super::reviews::{ReviewHistory, ReviewRevision, SharedReviewLink};
use super::transport::Client;
use super::{Command, Credential, Reply};

mod discussion;
use discussion::Discussion;

#[derive(Serialize)]
pub(super) struct HistoricalReview {
  pub(super) link: SharedReviewLink,
  pub(super) current_epoch: u64,
  pub(super) revision: ReviewRevision,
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
      Reply::ReviewHistory(history) => history.context("Link a pull request to this job before opening review history"),
      _ => bail!("Unexpected review history response from the Swarm project host"),
    }
  }

  pub(super) async fn inspect(&self, job: Uuid, epoch: u64, diff: bool, comments: bool) -> Result<HistoricalReview> {
    let history = self.list(job).await?;
    let revision = select(&history, epoch)?;
    if !diff && !comments {
      return Ok(detail(history, revision, None, None));
    }

    let (patch, sample) = if comments {
      let (patch, sample) = discussion::read(&history.link, &revision, history.current_epoch).await?;
      (patch, Some(sample))
    } else {
      (read_diff(&history.link, &revision).await?, None)
    };
    // Reauthenticate project membership and binding before exposing private
    // forge content. Same-epoch CI updates may still refresh the public evidence.
    let latest = self.list(job).await?;
    let retained = select(&latest, epoch)?;
    ensure!(
      latest.link == history.link
        && retained.evidence.base_sha == revision.evidence.base_sha
        && retained.evidence.head_sha == revision.evidence.head_sha,
      "The project review binding changed while opening its history"
    );
    let discussion = sample.map(|sample| sample.for_epoch(&retained, latest.current_epoch));
    Ok(detail(latest, retained, Some(patch), discussion))
  }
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
  HistoricalReview {
    link: history.link,
    current_epoch: history.current_epoch,
    revision,
    diff,
    discussion,
  }
}

fn verify_repository(link: &SharedReviewLink, repository: Repository) -> Result<Repository> {
  ensure!(
    repository.id == link.repository_id,
    "The linked GitHub repository identity changed"
  );
  Ok(repository)
}

fn confirm_repository_name(previous: &Repository, current: &Repository) -> Result<()> {
  ensure!(
    current.full_name.eq_ignore_ascii_case(&previous.full_name),
    "The GitHub repository name changed while reading the review"
  );
  Ok(())
}
