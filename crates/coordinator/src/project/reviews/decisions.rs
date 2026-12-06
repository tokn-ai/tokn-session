use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{ProjectResult, State, conflict, invalid_message, unknown_review};

const MAX_REVIEW_DECISIONS: usize = 32;
const MAX_PROJECT_DECISIONS: usize = 256;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReviewDecision {
  Approved,
  ChangesRequested,
}

impl ReviewDecision {
  pub(in crate::project) fn label(self) -> &'static str {
    match self {
      Self::Approved => "approval",
      Self::ChangesRequested => "a request for changes",
    }
  }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReviewDecisionInput {
  pub(crate) id: Uuid,
  pub(crate) epoch: u64,
  pub(crate) base_sha: String,
  pub(crate) head_sha: String,
  pub(crate) decision: ReviewDecision,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReportedReviewDecision {
  pub(crate) id: Uuid,
  pub(crate) job: Uuid,
  pub(crate) reported_by: Uuid,
  pub(crate) reported_by_name: String,
  pub(crate) epoch: u64,
  pub(crate) base_sha: String,
  pub(crate) head_sha: String,
  pub(crate) decision: ReviewDecision,
}

impl State {
  pub(in crate::project) fn report_review_decision(
    &mut self,
    job: Uuid,
    member: Uuid,
    actor: String,
    input: ReviewDecisionInput,
  ) -> ProjectResult<ReportedReviewDecision> {
    let project_total: usize = self
      .reviews
      .values()
      .map(|review| review.reported_decisions.len())
      .sum();
    let review = self.reviews.get_mut(&job).ok_or_else(unknown_review)?;
    if let Some(previous) = review.reported_decisions.iter().find(|report| report.id == input.id) {
      if previous.reported_by == member
        && previous.epoch == input.epoch
        && previous.base_sha == input.base_sha
        && previous.head_sha == input.head_sha
        && previous.decision == input.decision
      {
        return Ok(previous.clone());
      }
      return Err(conflict("Review decision ID already belongs to another report"));
    }
    if input.id.is_nil() {
      return Err(invalid_message("Invalid review decision ID"));
    }
    let evidence = if input.epoch == review.epoch {
      review.evidence.as_ref()
    } else {
      review
        .prior_revisions
        .iter()
        .find(|revision| revision.epoch == input.epoch)
        .map(|revision| &revision.evidence)
    };
    if !evidence.is_some_and(|pin| pin.base_sha == input.base_sha && pin.head_sha == input.head_sha) {
      return Err(conflict(
        "This review commit pair is unavailable for the selected epoch",
      ));
    }
    if review.reported_decisions.len() >= MAX_REVIEW_DECISIONS || project_total >= MAX_PROJECT_DECISIONS {
      return Err(conflict("The review or project reached its review decision limit"));
    }
    let report = ReportedReviewDecision {
      id: input.id,
      job,
      reported_by: member,
      reported_by_name: actor,
      epoch: input.epoch,
      base_sha: input.base_sha,
      head_sha: input.head_sha,
      decision: input.decision,
    };
    review.reported_decisions.push(report.clone());
    self.advance_activity();
    Ok(report)
  }
}
