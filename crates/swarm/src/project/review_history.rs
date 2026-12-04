use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use uuid::Uuid;

use crate::forge::{GitHub, Repository};

use super::reviews::{ReviewHistory, ReviewRevision, SharedReviewLink};
use super::transport::Client;
use super::{Command, Credential, Reply};

#[derive(Serialize)]
pub(super) struct HistoricalReview {
  pub(super) link: SharedReviewLink,
  pub(super) current_epoch: u64,
  pub(super) revision: ReviewRevision,
  pub(super) diff: Option<String>,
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

  pub(super) async fn inspect(&self, job: Uuid, epoch: u64, diff: bool) -> Result<HistoricalReview> {
    let history = self.list(job).await?;
    let revision = select(&history, epoch)?;
    if !diff {
      return Ok(detail(history, revision, None));
    }

    let repository = verify_repository(&history.link).await?;
    let patch = GitHub::diff(&repository, &revision.evidence.base_sha, &revision.evidence.head_sha)
      .await
      .with_context(|| format!("Could not read the GitHub diff for review epoch {epoch}"))?;
    // The compare endpoint is addressed by repository name. Verify its identity
    // again and recheck membership before exposing a private repository diff.
    let confirmed_repository = verify_repository(&history.link).await?;
    ensure!(
      confirmed_repository
        .full_name
        .eq_ignore_ascii_case(&repository.full_name),
      "The GitHub repository name changed while reading the diff"
    );
    let latest = self.list(job).await?;
    let retained = select(&latest, epoch)?;
    ensure!(
      latest.link == history.link
        && retained.evidence.base_sha == revision.evidence.base_sha
        && retained.evidence.head_sha == revision.evidence.head_sha,
      "The project review binding changed while opening its history"
    );
    Ok(detail(latest, retained, Some(patch)))
  }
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

fn detail(history: ReviewHistory, revision: ReviewRevision, diff: Option<String>) -> HistoricalReview {
  HistoricalReview {
    link: history.link,
    current_epoch: history.current_epoch,
    revision,
    diff,
  }
}

async fn verify_repository(link: &SharedReviewLink) -> Result<Repository> {
  let repository = GitHub::repository(&link.repository).await?;
  ensure!(
    repository.id == link.repository_id,
    "The linked GitHub repository identity changed"
  );
  Ok(repository)
}
