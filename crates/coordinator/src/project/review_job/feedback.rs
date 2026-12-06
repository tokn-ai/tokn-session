use anyhow::{Context, Result, ensure};
use uuid::Uuid;

use crate::forge::ReviewAuth;
use crate::project::review_history::ReviewReadError;
use crate::project::reviews::FeedbackInput;
use crate::project::transport::retryable_project_read;

use super::super::Command;
use super::{
  FeedbackDelivery, FeedbackReceipt, FeedbackReceiptDelivery, FeedbackRequest, FeedbackView, ProjectHttpError,
  ProjectReview, ReviewEvidence, ReviewJobs, ReviewLink, forge_link, selected, verify_selected, verify_selected_pull,
};

#[cfg(test)]
mod tests;

#[derive(Debug)]
pub(in crate::project) struct FeedbackIdConflict;

impl std::fmt::Display for FeedbackIdConflict {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    formatter.write_str("Feedback ID already belongs to another note")
  }
}

impl std::error::Error for FeedbackIdConflict {}

impl ReviewJobs<'_> {
  pub(in crate::project) async fn feedback(&self, job: Uuid, request: FeedbackRequest) -> Result<FeedbackView> {
    self
      .submit_feedback(job, request, async |link, evidence| {
        verify_selected(link, evidence).await?;
        Ok(())
      })
      .await
  }

  pub(in crate::project) async fn feedback_with_auth(
    &self,
    job: Uuid,
    request: FeedbackRequest,
    auth: impl Future<Output = Result<ReviewAuth>>,
  ) -> Result<FeedbackView> {
    self
      .submit_feedback(job, request, async |link, evidence| {
        let auth = auth.await.context(ReviewReadError::ForgeUnavailable)?;
        let pull = auth
          .pull(&link.repository, link.number)
          .await
          .context(ReviewReadError::ForgeUnavailable)?;
        link.verify(&pull).context(ReviewReadError::Changed)?;
        verify_selected_pull(&pull, evidence).context(ReviewReadError::Changed)
      })
      .await
  }

  async fn submit_feedback(
    &self,
    job: Uuid,
    mut request: FeedbackRequest,
    verify_forge: impl AsyncFnOnce(&ReviewLink, &ReviewEvidence) -> Result<()>,
  ) -> Result<FeedbackView> {
    ensure!(!request.id.is_nil(), "Invalid review feedback ID");
    let author = self.credential.member_id;
    let view = self
      .linked(job)
      .await?
      .context(ReviewReadError::Unavailable)
      .context("Link a pull request to this job before opening a review")?;
    if let Some(existing) = request.existing(&view, author)? {
      return Ok(existing.clone());
    }

    if request.expected_epoch.is_some_and(|epoch| epoch != view.epoch) {
      return Err(
        anyhow::Error::new(ReviewReadError::Changed)
          .context("The selected review epoch changed. Refresh the review before adding feedback"),
      );
    }
    let evidence = selected(&view, &request.base_sha, &request.head_sha)
      .map_err(|error| anyhow::Error::new(ReviewReadError::Changed).context(error))?;
    verify_forge(&forge_link(&view.link), evidence).await?;
    // Keep the exact admitted epoch for acknowledgement readback, even when
    // the caller chose the current epoch instead of specifying it explicitly.
    request.expected_epoch = Some(view.epoch);
    let result = self
      .command_feedback(Command::QueueFeedback {
        job,
        input: FeedbackInput {
          id: request.id,
          epoch: view.epoch,
          base_sha: request.base_sha.clone(),
          head_sha: request.head_sha.clone(),
          note: request.note.clone(),
          route_to_worker: request.route_to_worker,
        },
      })
      .await;
    let error = match result {
      Ok(feedback) if request.matches(&feedback, author) => return Ok(feedback),
      Ok(_) => anyhow::anyhow!("The project host returned a different feedback acknowledgement"),
      Err(error) => error,
    };
    if (retryable_project_read(&error)
      || !error
        .downcast_ref::<ProjectHttpError>()
        .is_some_and(|failure| failure.status.is_client_error()))
      && let Ok(latest) = self.current(job).await
      && latest.link == view.link
      && let Ok(Some(confirmed)) = request.existing(&latest, author)
    {
      return Ok(confirmed.clone());
    }
    Err(error)
  }

  /// Read only the authenticated author's receipt. Delivery details remain on the job and runner.
  pub(in crate::project) async fn feedback_status(&self, job: Uuid, id: Uuid) -> Result<Option<FeedbackReceipt>> {
    ensure!(!id.is_nil(), "Invalid review feedback ID");
    let Some(view) = self.linked(job).await? else {
      return Ok(None);
    };
    let Some(feedback) = view
      .feedback
      .into_iter()
      .find(|feedback| feedback.id == id && feedback.author == self.credential.member_id)
    else {
      return Ok(None);
    };
    let historical = feedback.epoch != view.epoch
      || view
        .evidence
        .is_none_or(|evidence| feedback.base_sha != evidence.base_sha || feedback.head_sha != evidence.head_sha);
    Ok(Some(FeedbackReceipt {
      job,
      id,
      epoch: feedback.epoch,
      base_sha: feedback.base_sha,
      head_sha: feedback.head_sha,
      route_to_worker: feedback.route_to_worker,
      historical,
      delivery: FeedbackReceiptDelivery::from(feedback.delivery),
    }))
  }
}

impl FeedbackRequest {
  fn existing<'a>(&self, view: &'a ProjectReview, author: Uuid) -> Result<Option<&'a FeedbackView>> {
    let item = view.feedback.iter().find(|feedback| feedback.id == self.id);
    ensure!(
      item.is_none_or(|feedback| self.matches(feedback, author)),
      FeedbackIdConflict
    );
    Ok(item)
  }

  fn matches(&self, feedback: &FeedbackView, author: Uuid) -> bool {
    feedback.id == self.id
      && feedback.author == author
      && self.expected_epoch.is_none_or(|epoch| feedback.epoch == epoch)
      && feedback.base_sha == self.base_sha
      && feedback.head_sha == self.head_sha
      && feedback.note == self.note
      && feedback.route_to_worker == self.route_to_worker
  }
}

impl FeedbackReceiptDelivery {
  pub(in crate::project) fn as_str(self) -> &'static str {
    match self {
      Self::Pending => "pending",
      Self::Claimed => "claimed",
      Self::Delivered => "delivered",
      Self::NotSent => "not_sent",
      Self::Uncertain => "uncertain",
    }
  }
}

impl From<FeedbackDelivery> for FeedbackReceiptDelivery {
  fn from(delivery: FeedbackDelivery) -> Self {
    match delivery {
      FeedbackDelivery::Pending => Self::Pending,
      FeedbackDelivery::Claimed { .. } => Self::Claimed,
      FeedbackDelivery::Delivered { .. } => Self::Delivered,
      FeedbackDelivery::NotSent { .. } => Self::NotSent,
      FeedbackDelivery::Uncertain { .. } => Self::Uncertain,
    }
  }
}
