use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::board::validate_text;
use crate::forge::validate_repository;

use super::{Access, IntegrationPin, ProjectError, ProjectResult, State, invalid};

mod ci;
mod decisions;
pub(crate) use ci::FailureDiagnostics;
pub(super) use ci::sample as sample_checks;
#[cfg(test)]
pub(crate) use ci::{CiFailure, CiFailureConclusion, CiFailureSource};
pub(crate) use decisions::{ReportedReviewDecision, ReviewDecision, ReviewDecisionInput};

const MAX_FEEDBACK_BYTES: usize = 1024;
const MAX_REVIEW_FEEDBACK: usize = 32;
const MAX_PROJECT_FEEDBACK: usize = 256;
const MAX_DELIVERY_ATTEMPTS: usize = 8;
const MAX_PRIOR_REVIEW_EPOCHS: usize = 4;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SharedReviewLink {
  pub(crate) repository_id: u64,
  pub(crate) repository: String,
  pub(crate) number: u64,
  pub(crate) base_branch: String,
  pub(crate) head_branch: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReviewEvidence {
  pub(crate) base_sha: String,
  pub(crate) head_sha: String,
  pub(crate) ci: CiState,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub(crate) failure_diagnostics: Option<FailureDiagnostics>,
  pub(crate) open: bool,
  pub(crate) draft: bool,
  pub(crate) merged: bool,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub(crate) merge_commit: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CiState {
  Pending,
  Failing,
  Passing,
  None,
  Unknown,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProjectReview {
  pub(crate) link: SharedReviewLink,
  pub(crate) revision: u64,
  pub(crate) epoch: u64,
  pub(crate) evidence: Option<ReviewEvidence>,
  pub(crate) feedback: Vec<FeedbackView>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReviewHistory {
  pub(super) link: SharedReviewLink,
  pub(super) current_epoch: u64,
  pub(super) revisions: Vec<ReviewRevision>,
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub(super) reported_decisions: Vec<ReportedReviewDecision>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReviewRevision {
  pub(super) epoch: u64,
  pub(super) evidence: ReviewEvidence,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReviewSummary {
  pub(crate) job: Uuid,
  pub(crate) link: SharedReviewLink,
  pub(crate) revision: u64,
  pub(crate) epoch: u64,
  pub(crate) evidence: Option<ReviewEvidence>,
  pub(crate) pending_feedback: usize,
  #[serde(default, skip_serializing_if = "is_zero")]
  pub(crate) feedback_needs_confirmation: usize,
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub(crate) reported_decisions: Vec<ReportedReviewDecision>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FeedbackInput {
  pub(crate) id: Uuid,
  pub(crate) epoch: u64,
  pub(crate) base_sha: String,
  pub(crate) head_sha: String,
  pub(crate) note: String,
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub(crate) route_to_worker: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FeedbackView {
  pub(crate) id: Uuid,
  pub(crate) author: Uuid,
  pub(crate) epoch: u64,
  pub(crate) base_sha: String,
  pub(crate) head_sha: String,
  pub(crate) revision: u64,
  pub(crate) note: String,
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub(crate) route_to_worker: bool,
  pub(crate) delivery: FeedbackDelivery,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum FeedbackDelivery {
  Pending,
  Claimed { action_id: Uuid },
  Delivered { action_id: Uuid },
  NotSent { action_id: Uuid },
  Uncertain { action_id: Uuid },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DeliveryOutcome {
  Delivered,
  NotSent,
  Uncertain,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredReview {
  link: SharedReviewLink,
  revision: u64,
  epoch: u64,
  evidence: Option<ReviewEvidence>,
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  prior_revisions: Vec<ReviewRevision>,
  #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
  open_ready_epochs: BTreeSet<u64>,
  feedback: Vec<StoredFeedback>,
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  reported_decisions: Vec<ReportedReviewDecision>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StoredFeedback {
  view: FeedbackView,
  attempts: Vec<Uuid>,
}

impl State {
  pub(super) fn link_review(&mut self, job: Uuid, owner: Uuid, link: SharedReviewLink) -> ProjectResult<ProjectReview> {
    self.require_review_owner(job, owner)?;
    if let Some(review) = self.reviews.get(&job) {
      if review.link == link {
        return Ok(review.view());
      }
      return Err(conflict("This job is already linked to another pull request"));
    }
    let target = &self.jobs[&job].admission.job.target;
    validate_repository(&link.repository).map_err(invalid)?;
    if link.repository_id == 0 || link.number == 0 {
      return Err(invalid_message("Invalid GitHub repository or pull request ID"));
    }
    if target
      .repository
      .as_ref()
      .is_some_and(|repository| !repository.eq_ignore_ascii_case(&link.repository))
    {
      return Err(conflict("The pull request uses a different repository from the job"));
    }
    let base = target.base_ref.strip_prefix("refs/heads/").or_else(|| {
      let remote_ref = target.base_ref.strip_prefix("refs/remotes/")?;
      remote_ref.split_once('/').map(|(_, branch)| branch)
    });
    if target.branch.as_deref() != Some(link.head_branch.as_str()) || base != Some(link.base_branch.as_str()) {
      return Err(conflict(
        "The pull request uses different branches from the admitted job",
      ));
    }
    let review = StoredReview {
      link,
      revision: 1,
      epoch: 0,
      evidence: None,
      prior_revisions: Vec::new(),
      open_ready_epochs: BTreeSet::new(),
      feedback: Vec::new(),
      reported_decisions: Vec::new(),
    };
    let view = review.view();
    self.reviews.insert(job, review);
    self.advance_activity();
    Ok(view)
  }

  pub(super) fn review(&self, job: Uuid) -> ProjectResult<Option<ProjectReview>> {
    Ok(self.reviews.get(&job).map(StoredReview::view))
  }

  pub(super) fn review_history(&self, job: Uuid) -> ProjectResult<Option<ReviewHistory>> {
    Ok(self.reviews.get(&job).map(StoredReview::history))
  }

  pub(super) fn compact_review_history(
    &mut self,
    mut excess: u64,
    retained_review: Option<(Uuid, u64)>,
  ) -> Result<bool, String> {
    let mut changed = false;
    while let Some((review, dropped)) = self
      .reviews
      .iter_mut()
      // Keep the reported epoch available in the same transaction that acknowledges its report.
      .filter(|(job, review)| {
        review
          .prior_revisions
          .last()
          .is_some_and(|revision| retained_review != Some((**job, revision.epoch)))
      })
      .max_by_key(|(job, review)| (review.prior_revisions.len(), std::cmp::Reverse(**job)))
      .and_then(|(_, review)| {
        let dropped = review.prior_revisions.pop()?;
        Some((review, dropped))
      })
    {
      changed = true;
      let bytes = serde_json::to_vec(&dropped).map_err(|error| error.to_string())?;
      excess = excess.saturating_sub(bytes.len() as u64);
      for report in review
        .reported_decisions
        .iter()
        .filter(|report| report.epoch == dropped.epoch)
      {
        let bytes = serde_json::to_vec(report).map_err(|error| error.to_string())?;
        excess = excess.saturating_sub(bytes.len() as u64);
      }
      review.reported_decisions.retain(|report| report.epoch != dropped.epoch);
      review.open_ready_epochs.remove(&dropped.epoch);
      if excess == 0 {
        break;
      }
    }
    Ok(changed)
  }

  pub(super) fn publish_review(
    &mut self,
    job: Uuid,
    expected_review_revision: u64,
    evidence: ReviewEvidence,
  ) -> ProjectResult<ProjectReview> {
    evidence.validate()?;
    let review = self.reviews.get_mut(&job).ok_or_else(unknown_review)?;
    if review.revision != expected_review_revision {
      return Err(conflict("Review changed. Read its current revision and retry"));
    }
    if review
      .evidence
      .as_ref()
      .is_some_and(|previous| previous == &evidence || previous.matches_legacy(&evidence))
    {
      return Ok(review.view());
    }
    // Preserve an observed non-draft pair when its latest sample changes.
    // This also carries forward current open evidence from older stores.
    if review.evidence.as_ref().is_some_and(ReviewEvidence::open_ready) {
      review.open_ready_epochs.insert(review.epoch);
    }
    if review
      .evidence
      .as_ref()
      .is_none_or(|previous| previous.base_sha != evidence.base_sha || previous.head_sha != evidence.head_sha)
    {
      if let Some(previous) = review.evidence.take() {
        review.prior_revisions.insert(
          0,
          ReviewRevision {
            epoch: review.epoch,
            evidence: previous,
          },
        );
        while review.prior_revisions.len() > MAX_PRIOR_REVIEW_EPOCHS {
          let dropped = review.prior_revisions.pop().expect("retained review history");
          review.reported_decisions.retain(|report| report.epoch != dropped.epoch);
          review.open_ready_epochs.remove(&dropped.epoch);
        }
      }
      review.epoch += 1;
    }
    review.revision += 1;
    review.evidence = Some(evidence);
    let view = review.view();
    self.advance_activity();
    Ok(view)
  }

  pub(super) fn queue_feedback(
    &mut self,
    job: Uuid,
    author: Uuid,
    input: FeedbackInput,
  ) -> ProjectResult<FeedbackView> {
    let project_feedback: usize = self.reviews.values().map(|review| review.feedback.len()).sum();
    let review = self.reviews.get_mut(&job).ok_or_else(unknown_review)?;
    if let Some(previous) = review.feedback.iter().find(|feedback| feedback.view.id == input.id) {
      if previous.view.matches(author, &input) {
        return Ok(previous.view.clone());
      }
      return Err(conflict("Feedback ID already belongs to another note"));
    }
    if input.id.is_nil() {
      return Err(invalid_message("Invalid review feedback ID"));
    }
    validate_feedback_note(&input.note).map_err(invalid)?;
    review.require_current(input.epoch, &input.base_sha, &input.head_sha)?;
    if review.feedback.len() >= MAX_REVIEW_FEEDBACK || project_feedback >= MAX_PROJECT_FEEDBACK {
      return Err(conflict("The review or project reached its feedback limit"));
    }
    let view = FeedbackView {
      id: input.id,
      author,
      epoch: input.epoch,
      base_sha: input.base_sha,
      head_sha: input.head_sha,
      revision: 1,
      note: input.note,
      route_to_worker: input.route_to_worker,
      delivery: FeedbackDelivery::Pending,
    };
    review.feedback.push(StoredFeedback {
      view: view.clone(),
      attempts: Vec::new(),
    });
    self.advance_activity();
    Ok(view)
  }

  pub(super) fn claim_feedback(
    &mut self,
    job: Uuid,
    owner: Uuid,
    id: Uuid,
    expected_revision: u64,
    action_id: Uuid,
    automatic_reviewer: Option<Uuid>,
  ) -> ProjectResult<FeedbackView> {
    self.require_review_owner(job, owner)?;
    if let Some(reviewer) = automatic_reviewer {
      let admission = &self.jobs[&job].admission;
      let active_reviewer = self
        .members
        .get(&reviewer)
        .is_some_and(|member| matches!(member.access, Access::Active { .. }));
      let assigned = self.tasks.get(&admission.job.task).is_some_and(|task| {
        task.completion.is_none()
          && self
            .members
            .get(&owner)
            .is_some_and(|member| member.name == task.assignee)
      });
      if reviewer == owner || !active_reviewer || !assigned {
        return Err(ProjectError::Forbidden);
      }
    }
    if action_id.is_nil() {
      return Err(invalid_message("Invalid feedback delivery action ID"));
    }
    let review = self.reviews.get_mut(&job).ok_or_else(unknown_review)?;
    let index = review.feedback_index(id)?;
    let view = &review.feedback[index].view;
    view.check_revision(expected_revision)?;
    review.require_current(view.epoch, &view.base_sha, &view.head_sha)?;
    if let Some(reviewer) = automatic_reviewer
      && (view.author != reviewer || !view.route_to_worker || view.delivery != FeedbackDelivery::Pending)
    {
      return Err(conflict("This feedback is not eligible for automatic delivery"));
    }
    if !matches!(
      view.delivery,
      FeedbackDelivery::Pending | FeedbackDelivery::NotSent { .. }
    ) {
      return Err(conflict("This feedback is no longer available for delivery"));
    }
    if review
      .feedback
      .iter()
      .any(|feedback| feedback.attempts.contains(&action_id))
    {
      return Err(conflict(
        "This delivery action ID already belongs to a feedback attempt",
      ));
    }
    let item = &mut review.feedback[index];
    if item.attempts.len() >= MAX_DELIVERY_ATTEMPTS {
      return Err(conflict("Feedback reached its delivery attempt limit"));
    }
    item.attempts.push(action_id);
    item.view.delivery = FeedbackDelivery::Claimed { action_id };
    item.view.revision += 1;
    let view = item.view.clone();
    self.advance_activity();
    Ok(view)
  }

  pub(super) fn finish_feedback(
    &mut self,
    job: Uuid,
    owner: Uuid,
    id: Uuid,
    expected_revision: u64,
    action_id: Uuid,
    outcome: DeliveryOutcome,
  ) -> ProjectResult<FeedbackView> {
    self.require_review_owner(job, owner)?;
    let review = self.reviews.get_mut(&job).ok_or_else(unknown_review)?;
    let index = review.feedback_index(id)?;
    let view = &mut review.feedback[index].view;
    view.check_revision(expected_revision)?;
    match view.delivery {
      FeedbackDelivery::Claimed { action_id: claimed } | FeedbackDelivery::Uncertain { action_id: claimed }
        if claimed == action_id => {}
      _ => return Err(conflict("Feedback delivery does not match the claimed action")),
    }
    let delivery = match outcome {
      DeliveryOutcome::Delivered => FeedbackDelivery::Delivered { action_id },
      DeliveryOutcome::NotSent => FeedbackDelivery::NotSent { action_id },
      DeliveryOutcome::Uncertain => FeedbackDelivery::Uncertain { action_id },
    };
    if view.delivery == delivery {
      return Ok(view.clone());
    }
    view.delivery = delivery;
    view.revision += 1;
    let view = view.clone();
    self.advance_activity();
    Ok(view)
  }

  fn require_review_owner(&self, job: Uuid, owner: Uuid) -> ProjectResult<()> {
    let job = self
      .jobs
      .get(&job)
      .ok_or_else(|| invalid_message("Unknown project job"))?;
    if job.admission.job.owner != owner {
      return Err(ProjectError::Forbidden);
    }
    Ok(())
  }
}

impl ReviewEvidence {
  fn open_ready(&self) -> bool {
    self.open && !self.draft && !self.merged
  }

  pub(super) fn matches_legacy(&self, legacy: &Self) -> bool {
    if self.failure_diagnostics.is_none() || legacy.failure_diagnostics.is_some() {
      return false;
    }
    let mut projected = self.clone();
    projected.failure_diagnostics = None;
    &projected == legacy
  }

  fn validate(&self) -> ProjectResult<()> {
    for sha in [&self.base_sha, &self.head_sha]
      .into_iter()
      .chain(self.merge_commit.iter())
    {
      if sha.len() != 40 || !sha.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(invalid_message("Review evidence must use full GitHub commit SHAs"));
      }
    }
    if (self.merged && (self.open || self.draft)) || (!self.merged && self.merge_commit.is_some()) {
      return Err(invalid_message(
        "Merged review evidence must identify a closed pull request",
      ));
    }
    if self
      .failure_diagnostics
      .as_ref()
      .is_some_and(|failures| self.ci != CiState::Failing || !failures.valid())
    {
      return Err(invalid_message("Invalid named CI failure evidence"));
    }
    Ok(())
  }
}

impl StoredReview {
  pub(super) fn pending_integrations(&self, job: Uuid) -> Vec<IntegrationPin> {
    let Some(merged) = self
      .evidence
      .as_ref()
      .filter(|evidence| evidence.merged && !evidence.open)
    else {
      return Vec::new();
    };
    let Some(merge_commit) = &merged.merge_commit else {
      return Vec::new();
    };
    // The merged sample supplies the head and result. The selected base
    // comes from an epoch that was actually observed ready for review.
    std::iter::once((self.epoch, merged))
      .chain(
        self
          .prior_revisions
          .iter()
          .map(|revision| (revision.epoch, &revision.evidence)),
      )
      .filter(|(epoch, evidence)| {
        evidence.head_sha == merged.head_sha && (evidence.open_ready() || self.open_ready_epochs.contains(epoch))
      })
      .map(|(epoch, evidence)| IntegrationPin {
        job,
        epoch,
        base_sha: evidence.base_sha.clone(),
        head_sha: evidence.head_sha.clone(),
        merge_commit: merge_commit.clone(),
      })
      .collect()
  }

  pub(super) fn observed_revision(&self) -> Option<(&SharedReviewLink, u64, &ReviewEvidence)> {
    self
      .evidence
      .as_ref()
      .map(|evidence| (&self.link, self.epoch, evidence))
  }

  pub(super) fn summary(&self, job: Uuid) -> ReviewSummary {
    let pending_feedback = self
      .feedback
      .iter()
      .filter(|item| {
        item.attempts.len() < MAX_DELIVERY_ATTEMPTS
          && matches!(
            item.view.delivery,
            FeedbackDelivery::Pending | FeedbackDelivery::NotSent { .. }
          )
          && self.evidence.as_ref().is_some_and(|current| {
            current.open && self.is_epoch(current, item.view.epoch, &item.view.base_sha, &item.view.head_sha)
          })
      })
      .count();
    ReviewSummary {
      job,
      link: self.link.clone(),
      revision: self.revision,
      epoch: self.epoch,
      evidence: self.evidence.clone(),
      pending_feedback,
      feedback_needs_confirmation: self
        .feedback
        .iter()
        .filter(|item| matches!(item.view.delivery, FeedbackDelivery::Uncertain { .. }))
        .count(),
      reported_decisions: self
        .reported_decisions
        .iter()
        .filter(|report| report.epoch == self.epoch)
        .cloned()
        .collect(),
    }
  }

  fn view(&self) -> ProjectReview {
    ProjectReview {
      link: self.link.clone(),
      revision: self.revision,
      epoch: self.epoch,
      evidence: self.evidence.clone(),
      feedback: self.feedback.iter().map(|feedback| feedback.view.clone()).collect(),
    }
  }

  fn history(&self) -> ReviewHistory {
    let current = self.evidence.as_ref().map(|evidence| ReviewRevision {
      epoch: self.epoch,
      evidence: evidence.clone(),
    });
    ReviewHistory {
      link: self.link.clone(),
      current_epoch: self.epoch,
      revisions: current
        .into_iter()
        .chain(self.prior_revisions.iter().cloned())
        .collect(),
      reported_decisions: self.reported_decisions.clone(),
    }
  }

  fn require_current(&self, epoch: u64, base_sha: &str, head_sha: &str) -> ProjectResult<()> {
    let current = self
      .evidence
      .as_ref()
      .ok_or_else(|| conflict("Publish the current review evidence first"))?;
    if !self.is_epoch(current, epoch, base_sha, head_sha) {
      return Err(conflict("The review commit pair changed. Read its current epoch"));
    }
    if !current.open {
      return Err(conflict("The linked pull request is closed"));
    }
    Ok(())
  }

  fn is_epoch(&self, current: &ReviewEvidence, epoch: u64, base_sha: &str, head_sha: &str) -> bool {
    epoch == self.epoch && base_sha == current.base_sha && head_sha == current.head_sha
  }

  fn feedback_index(&self, id: Uuid) -> ProjectResult<usize> {
    self
      .feedback
      .iter()
      .position(|feedback| feedback.view.id == id)
      .ok_or_else(|| invalid_message("Unknown review feedback"))
  }
}

impl FeedbackView {
  fn matches(&self, author: Uuid, input: &FeedbackInput) -> bool {
    self.author == author
      && self.epoch == input.epoch
      && self.base_sha == input.base_sha
      && self.head_sha == input.head_sha
      && self.note == input.note
      && self.route_to_worker == input.route_to_worker
  }

  fn check_revision(&self, expected_revision: u64) -> ProjectResult<()> {
    if self.revision != expected_revision {
      return Err(conflict("Feedback changed. Read its current revision and retry"));
    }
    Ok(())
  }
}

pub(super) fn validate_feedback_note(note: &str) -> anyhow::Result<()> {
  validate_text(note, "Shared review feedback", MAX_FEEDBACK_BYTES)?;
  anyhow::ensure!(
    !note
      .chars()
      .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t')),
    "Shared review feedback contains unsupported control characters"
  );
  Ok(())
}

fn invalid_message(message: &str) -> ProjectError {
  ProjectError::Invalid(message.into())
}

fn is_zero(count: &usize) -> bool {
  *count == 0
}

fn conflict(message: &str) -> ProjectError {
  ProjectError::Conflict(message.into())
}

fn unknown_review() -> ProjectError {
  invalid_message("No pull request is linked to this project job")
}

#[cfg(test)]
mod tests {
  use super::super::{
    Command, Credential, JobObservation, JobStatus, MAX_PROJECT_BYTES, Reply, STATE_VERSION, SharedTarget, Store,
    WorktreeStatus,
  };
  use super::*;
  use crate::board::Task;
  use anyhow::Result;

  fn project() -> Result<(State, Uuid, Uuid)> {
    let (_directory, store, owner, job) = project_store()?;
    Ok((store.read()?, job, owner.member_id))
  }

  fn project_store() -> Result<(tempfile::TempDir, Store, Credential, Uuid)> {
    let directory = tempfile::tempdir()?;
    let store = Store::new(directory.path().join("state.json"));
    let owner = Credential::generate(Uuid::new_v4(), Uuid::new_v4());
    store.init(
      &owner,
      "owner",
      "Prepare the change.".into(),
      vec![Task::new("review", "owner", "Inspect dev.")?],
    )?;
    let job = Uuid::new_v4();
    store
      .command(
        Some(&owner),
        Command::AdmitJob {
          id: job,
          runner_id: Uuid::new_v4(),
          task: "review".into(),
          expected_revision: 1,
          provider: "grok".into(),
          preparation_revision: None,
          target: SharedTarget {
            repository: Some("example/repo".into()),
            branch: Some("feature/review".into()),
            head: "a".repeat(40),
            base_ref: "refs/remotes/origin/dev".into(),
            base_head: "b".repeat(40),
            dirty: false,
          },
        },
      )
      .unwrap();
    Ok((directory, store, owner, job))
  }

  fn link() -> SharedReviewLink {
    SharedReviewLink {
      repository_id: 9,
      repository: "example/repo".into(),
      number: 42,
      base_branch: "dev".into(),
      head_branch: "feature/review".into(),
    }
  }

  fn evidence() -> ReviewEvidence {
    ReviewEvidence {
      base_sha: "b".repeat(40),
      head_sha: "c".repeat(40),
      ci: CiState::Passing,
      failure_diagnostics: None,
      open: true,
      draft: false,
      merged: false,
      merge_commit: None,
    }
  }

  fn feedback(review: &ProjectReview) -> FeedbackInput {
    let evidence = review.evidence.as_ref().unwrap();
    FeedbackInput {
      id: Uuid::new_v4(),
      epoch: review.epoch,
      base_sha: evidence.base_sha.clone(),
      head_sha: evidence.head_sha.clone(),
      note: "Verify the reused review receipt.".into(),
      route_to_worker: false,
    }
  }

  #[test]
  fn integration_candidate_uses_a_ready_observation_before_same_epoch_merge() -> Result<()> {
    for previous in [None, Some(false), Some(true)] {
      let (mut state, job, owner) = project()?;
      let linked = state.link_review(job, owner, link()).unwrap();
      let reviewed = evidence();
      let revision = previous.map_or(linked.revision, |draft| {
        state
          .publish_review(
            job,
            linked.revision,
            ReviewEvidence {
              draft,
              ..reviewed.clone()
            },
          )
          .unwrap()
          .revision
      });
      let merged = ReviewEvidence {
        open: false,
        merged: true,
        ..reviewed.clone()
      };
      let unconfirmed = state.publish_review(job, revision, merged.clone()).unwrap();
      assert!(state.reviews[&job].pending_integrations(job).is_empty());
      let merge_commit = "d".repeat(40);
      let confirmed = state
        .publish_review(
          job,
          unconfirmed.revision,
          ReviewEvidence {
            merge_commit: Some(merge_commit.clone()),
            ..merged
          },
        )
        .unwrap();
      assert_eq!(confirmed.epoch, 1);
      let candidates = state.reviews[&job].pending_integrations(job);
      if previous == Some(false) {
        assert_eq!(
          candidates,
          vec![IntegrationPin {
            job,
            epoch: confirmed.epoch,
            base_sha: reviewed.base_sha,
            head_sha: reviewed.head_sha,
            merge_commit,
          }]
        );
      } else {
        assert!(candidates.is_empty());
      }
    }
    Ok(())
  }

  #[test]
  fn legacy_open_review_can_be_read_as_a_merge_candidate_after_restart() -> Result<()> {
    let (directory, store, owner, job) = project_store()?;
    store
      .command(Some(&owner), Command::LinkReview { job, link: link() })
      .unwrap();
    let reviewed = evidence();
    store
      .command(
        Some(&owner),
        Command::PublishReview {
          job,
          expected_revision: 1,
          evidence: reviewed.clone(),
        },
      )
      .unwrap();
    tokn_session_storage::update_private_json(&store.path, MAX_PROJECT_BYTES, |state: Option<serde_json::Value>| {
      let mut state = state.unwrap();
      state["version"] = serde_json::json!(STATE_VERSION - 1);
      state["reviews"][job.to_string()]
        .as_object_mut()
        .unwrap()
        .remove("open_ready_epochs");
      Ok(state)
    })
    .map_err(anyhow::Error::msg)?;
    let merge_commit = "d".repeat(40);
    store
      .command(
        Some(&owner),
        Command::PublishReview {
          job,
          expected_revision: 2,
          evidence: ReviewEvidence {
            open: false,
            merged: true,
            merge_commit: Some(merge_commit.clone()),
            ..reviewed.clone()
          },
        },
      )
      .unwrap();
    let restarted = Store::new(directory.path().join("state.json"));
    assert_eq!(restarted.read()?.version, STATE_VERSION);
    let Reply::Snapshot(snapshot) = restarted.command(Some(&owner), Command::Snapshot).unwrap() else {
      panic!("expected project snapshot");
    };
    assert_eq!(
      snapshot.pending_integrations,
      [IntegrationPin {
        job,
        epoch: 1,
        base_sha: reviewed.base_sha,
        head_sha: reviewed.head_sha,
        merge_commit,
      }]
    );
    Ok(())
  }

  #[test]
  fn exact_integration_closes_once_and_replays_after_review_history_expires() -> Result<()> {
    let (directory, store, assignee, job) = project_store()?;
    store
      .command(Some(&assignee), Command::LinkReview { job, link: link() })
      .unwrap();
    let publish = |revision, evidence| {
      let Reply::Review(Some(review)) = store
        .command(
          Some(&assignee),
          Command::PublishReview {
            job,
            expected_revision: revision,
            evidence,
          },
        )
        .unwrap()
      else {
        panic!("expected shared review");
      };
      review
    };
    let reviewed = evidence();
    let selected = publish(1, reviewed.clone());
    let pin = IntegrationPin {
      job,
      epoch: selected.epoch,
      base_sha: reviewed.base_sha.clone(),
      head_sha: reviewed.head_sha.clone(),
      merge_commit: "d".repeat(40),
    };
    let board = store.read()?.board_revision();
    let close = |integration, expected_board_revision| Command::CompleteIntegrated {
      task: "review".into(),
      expected_board_revision,
      integration,
    };
    let candidates = || {
      let Reply::Snapshot(snapshot) = store.command(Some(&assignee), Command::Snapshot).unwrap() else {
        panic!("expected project snapshot");
      };
      snapshot.pending_integrations
    };
    assert!(candidates().is_empty());
    assert!(matches!(
      store.command(Some(&assignee), close(pin.clone(), board)),
      Err(ProjectError::Conflict(_))
    ));

    let merged = ReviewEvidence {
      base_sha: "e".repeat(40),
      merge_commit: Some(pin.merge_commit.clone()),
      open: false,
      merged: true,
      ..reviewed
    };
    let current = publish(selected.revision, merged.clone());
    assert!(current.epoch > selected.epoch);
    assert_eq!(candidates(), [pin.clone()]);
    let before = store.read()?;
    assert!(matches!(
      store.command(
        Some(&assignee),
        close(
          IntegrationPin {
            job: Uuid::new_v4(),
            ..pin.clone()
          },
          board
        )
      ),
      Err(ProjectError::Invalid(_))
    ));
    for invalid in [
      close(
        IntegrationPin {
          epoch: current.epoch,
          ..pin.clone()
        },
        board,
      ),
      close(
        IntegrationPin {
          merge_commit: "f".repeat(40),
          ..pin.clone()
        },
        board,
      ),
      close(pin.clone(), board - 1),
    ] {
      assert!(matches!(
        store.command(Some(&assignee), invalid),
        Err(ProjectError::Conflict(_))
      ));
    }
    let mut state = store.read()?;
    assert!(matches!(
      state.complete_integrated("review".into(), Uuid::new_v4(), "other", board, pin.clone()),
      Err(ProjectError::Forbidden)
    ));
    assert_eq!(state.revision, before.revision);
    assert!(state.tasks["review"].completion.is_none());

    let Reply::IntegratedCompletion(saved) = store.command(Some(&assignee), close(pin.clone(), board)).unwrap() else {
      panic!("expected verified completion");
    };
    let after = store.read()?;
    assert_eq!(after.revision, before.revision + 1);
    assert_eq!(after.board_revision(), board + 1);
    assert_eq!(after.tasks["review"].completion.as_ref().unwrap().by, "owner");
    assert_eq!(saved.integration, pin);
    assert_eq!(saved.link, link());
    assert!(candidates().is_empty());

    let mut revision = current.revision;
    for digit in ['0', '1', '2', '3', '4'] {
      revision = publish(
        revision,
        ReviewEvidence {
          base_sha: digit.to_string().repeat(40),
          ..merged.clone()
        },
      )
      .revision;
    }
    let restarted = Store::new(directory.path().join("state.json"));
    let state = restarted.read()?;
    assert!(
      !state
        .review_history(job)
        .unwrap()
        .unwrap()
        .revisions
        .iter()
        .any(|item| item.epoch == pin.epoch)
    );
    assert!(!state.reviews[&job].open_ready_epochs.contains(&pin.epoch));
    let Reply::IntegratedCompletion(replayed) = restarted.command(Some(&assignee), close(pin, board)).unwrap() else {
      panic!("expected the original completion");
    };
    assert_eq!(replayed, saved);
    let reloaded = restarted.read()?;
    assert_eq!(reloaded.revision, state.revision);
    assert_eq!(reloaded.board_revision(), state.board_revision());
    assert_eq!(reloaded.integration_completions["review"], saved);
    Ok(())
  }

  #[test]
  fn reported_decisions_remain_with_their_exact_epoch_and_leave_review_revisions_usable() -> Result<()> {
    let (mut state, job, owner) = project()?;
    state.link_review(job, owner, link()).unwrap();
    let verified = evidence();
    let first = state.publish_review(job, 1, verified.clone()).unwrap();
    let input = ReviewDecisionInput {
      id: Uuid::new_v4(),
      epoch: first.epoch,
      base_sha: verified.base_sha.clone(),
      head_sha: verified.head_sha.clone(),
      decision: ReviewDecision::ChangesRequested,
    };
    let before = state.revision;
    let board = state.board_revision();
    let report = state
      .report_review_decision(job, owner, "owner".into(), input.clone())
      .unwrap();
    assert_eq!(state.revision, before + 1);
    assert_eq!(state.board_revision(), board);
    assert_eq!(
      state.reviews[&job].summary(job).reported_decisions,
      vec![report.clone()]
    );
    assert_eq!(
      state
        .report_review_decision(job, owner, "owner".into(), input.clone())
        .unwrap(),
      report
    );
    assert!(
      state
        .report_review_decision(job, Uuid::new_v4(), "other".into(), input.clone())
        .is_err()
    );
    assert!(
      state
        .report_review_decision(
          job,
          owner,
          "owner".into(),
          ReviewDecisionInput {
            decision: ReviewDecision::Approved,
            ..input.clone()
          }
        )
        .is_err()
    );
    assert_eq!(state.revision, before + 1);

    let second = state
      .publish_review(
        job,
        first.revision,
        ReviewEvidence {
          head_sha: "d".repeat(40),
          ..verified.clone()
        },
      )
      .unwrap();
    let third = state.publish_review(job, second.revision, verified).unwrap();
    assert!(state.reviews[&job].summary(job).reported_decisions.is_empty());
    assert!(
      state
        .report_review_decision(
          job,
          owner,
          "owner".into(),
          ReviewDecisionInput {
            id: Uuid::new_v4(),
            epoch: second.epoch,
            ..input.clone()
          }
        )
        .is_err()
    );
    assert_eq!(
      state.review_history(job).unwrap().unwrap().reported_decisions,
      vec![report]
    );

    assert!(!state.compact_review_history(1, Some((job, first.epoch))).unwrap());
    assert!(state.reviews[&job].open_ready_epochs.contains(&first.epoch));
    assert!(state.compact_review_history(1, Some((job, third.epoch))).unwrap());
    assert!(!state.reviews[&job].open_ready_epochs.contains(&first.epoch));
    assert!(
      state
        .review_history(job)
        .unwrap()
        .unwrap()
        .reported_decisions
        .is_empty()
    );
    assert!(state.report_review_decision(job, owner, "owner".into(), input).is_err());
    Ok(())
  }

  #[test]
  fn history_keeps_the_final_sample_of_only_four_prior_epochs() -> Result<()> {
    let (mut state, job, owner) = project()?;
    state.link_review(job, owner, link()).unwrap();
    let empty = state.review_history(job).unwrap().unwrap();
    assert_eq!(empty.current_epoch, 0);
    assert!(empty.revisions.is_empty());

    let first = state.publish_review(job, 1, evidence()).unwrap();
    let failed = ReviewEvidence {
      ci: CiState::Failing,
      ..evidence()
    };
    let checked = state.publish_review(job, first.revision, failed.clone()).unwrap();
    assert_eq!(checked.epoch, first.epoch);
    assert_eq!(state.review_history(job).unwrap().unwrap().revisions.len(), 1);
    let rebased = state
      .publish_review(
        job,
        checked.revision,
        ReviewEvidence {
          base_sha: "d".repeat(40),
          ..evidence()
        },
      )
      .unwrap();
    let history = state.review_history(job).unwrap().unwrap();
    assert_eq!(history.current_epoch, rebased.epoch);
    assert_eq!(
      history.revisions[1],
      ReviewRevision {
        epoch: first.epoch,
        evidence: failed
      }
    );

    let returned = state.publish_review(job, rebased.revision, evidence()).unwrap();
    let history = state.review_history(job).unwrap().unwrap();
    assert_eq!(
      history.revisions.iter().map(|entry| entry.epoch).collect::<Vec<_>>(),
      [3, 2, 1]
    );
    assert_eq!(
      history.revisions[0].evidence.base_sha,
      history.revisions[2].evidence.base_sha
    );
    assert_eq!(
      history.revisions[0].evidence.head_sha,
      history.revisions[2].evidence.head_sha
    );

    let mut current = returned;
    for head in ['d', 'e', 'f'] {
      current = state
        .publish_review(
          job,
          current.revision,
          ReviewEvidence {
            head_sha: head.to_string().repeat(40),
            ..evidence()
          },
        )
        .unwrap();
    }
    let history = state.review_history(job).unwrap().unwrap();
    assert_eq!(history.current_epoch, 6);
    assert_eq!(
      history.revisions.iter().map(|entry| entry.epoch).collect::<Vec<_>>(),
      [6, 5, 4, 3, 2]
    );
    assert_eq!(history.revisions.len(), MAX_PRIOR_REVIEW_EPOCHS + 1);
    assert_eq!(history.link, link());
    Ok(())
  }

  #[test]
  fn history_survives_a_legacy_store_upgrade_and_requires_active_membership() -> Result<()> {
    let (_directory, store, owner, job) = project_store()?;
    let invitation = Credential::generate(owner.project_id, Uuid::new_v4());
    let reviewer = Credential::generate(owner.project_id, invitation.member_id);
    store
      .command(
        Some(&owner),
        Command::Invite {
          name: "reviewer".into(),
          invitation: Credential::from_bearer(&invitation.bearer()).unwrap(),
        },
      )
      .unwrap();
    store
      .command(
        None,
        Command::Join {
          invitation,
          credential: Credential::from_bearer(&reviewer.bearer()).unwrap(),
        },
      )
      .unwrap();
    store
      .command(Some(&owner), Command::LinkReview { job, link: link() })
      .unwrap();
    store
      .command(
        Some(&reviewer),
        Command::PublishReview {
          job,
          expected_revision: 1,
          evidence: evidence(),
        },
      )
      .unwrap();
    let old_current = ReviewEvidence {
      head_sha: "d".repeat(40),
      ..evidence()
    };
    store
      .command(
        Some(&reviewer),
        Command::PublishReview {
          job,
          expected_revision: 2,
          evidence: old_current.clone(),
        },
      )
      .unwrap();

    let read = |store: &Store| {
      let Reply::ReviewHistory(Some(history)) = store.command(Some(&reviewer), Command::ReviewHistory { job }).unwrap()
      else {
        panic!("expected available review history");
      };
      history
    };
    tokn_session_storage::update_private_json(&store.path, MAX_PROJECT_BYTES, |state: Option<serde_json::Value>| {
      let mut state = state.unwrap();
      state["version"] = serde_json::json!(STATE_VERSION - 1);
      state["reviews"][job.to_string()]
        .as_object_mut()
        .unwrap()
        .remove("prior_revisions");
      Ok(state)
    })
    .map_err(anyhow::Error::msg)?;
    let store = Store::new(store.path);
    let legacy = read(&store);
    assert_eq!(legacy.current_epoch, 2);
    assert_eq!(
      legacy.revisions,
      [ReviewRevision {
        epoch: 2,
        evidence: old_current
      }]
    );
    assert_eq!(store.read()?.version, STATE_VERSION - 1);

    let revised = ReviewEvidence {
      head_sha: "e".repeat(40),
      ..evidence()
    };
    store
      .command(
        Some(&reviewer),
        Command::PublishReview {
          job,
          expected_revision: 3,
          evidence: revised.clone(),
        },
      )
      .unwrap();
    let restarted = Store::new(store.path);
    let before = std::fs::read(&restarted.path)?;
    let restored = read(&restarted);
    assert_eq!(restored.link, link());
    assert_eq!(restored.current_epoch, 3);
    assert_eq!(
      restored.revisions,
      [
        ReviewRevision {
          epoch: 3,
          evidence: revised
        },
        legacy.revisions[0].clone()
      ]
    );
    let existing_view = restarted.command(Some(&reviewer), Command::Review { job }).unwrap();
    assert!(serde_json::to_value(existing_view)?["data"].get("revisions").is_none());
    assert_eq!(std::fs::read(&restarted.path)?, before);
    assert_eq!(restarted.read()?.version, STATE_VERSION);
    assert!(matches!(
      restarted.command(Some(&reviewer), Command::ReviewHistory { job: Uuid::new_v4() }),
      Ok(Reply::ReviewHistory(None))
    ));
    assert!(matches!(
      restarted.command(None, Command::ReviewHistory { job }),
      Err(ProjectError::Unauthorized)
    ));
    restarted
      .command(
        Some(&owner),
        Command::Revoke {
          name: "reviewer".into(),
        },
      )
      .unwrap();
    assert!(matches!(
      restarted.command(Some(&reviewer), Command::ReviewHistory { job }),
      Err(ProjectError::Unauthorized)
    ));
    Ok(())
  }

  #[test]
  fn review_archive_compaction_preserves_existing_timeline_at_the_storage_limit() -> Result<()> {
    let (_directory, store, owner, job) = project_store()?;
    store
      .command(Some(&owner), Command::LinkReview { job, link: link() })
      .unwrap();
    let publish = |revision, evidence| {
      store
        .command(
          Some(&owner),
          Command::PublishReview {
            job,
            expected_revision: revision,
            evidence,
          },
        )
        .unwrap()
    };
    let failing = ReviewEvidence {
      ci: CiState::Failing,
      failure_diagnostics: Some(FailureDiagnostics {
        checks: (0..8)
          .map(|index| CiFailure {
            source: CiFailureSource::CheckRun,
            label: format!("{index}{}", "x".repeat(80)),
            conclusion: CiFailureConclusion::Failure,
          })
          .collect(),
        omitted_count: 0,
      }),
      ..evidence()
    };
    publish(1, failing);
    let timeline = || {
      let Reply::Timeline(batch) = store
        .command(
          Some(&owner),
          Command::Timeline {
            task: "review".into(),
            after: None,
          },
        )
        .unwrap()
      else {
        panic!("expected task timeline");
      };
      batch
    };
    let before = timeline();
    tokn_session_storage::update_private_json(&store.path, MAX_PROJECT_BYTES, |state: Option<State>| {
      let mut state = state.unwrap();
      let bytes = serde_json::to_vec_pretty(&state).map_err(|error| error.to_string())?;
      state
        .brief
        .push_str(&"x".repeat(MAX_PROJECT_BYTES as usize - bytes.len() - 64));
      Ok(state)
    })
    .map_err(anyhow::Error::msg)?;

    let revised = ReviewEvidence {
      head_sha: "d".repeat(40),
      ..evidence()
    };
    let Reply::Review(Some(current)) = publish(2, revised.clone()) else {
      panic!("expected current review");
    };
    assert_eq!(current.evidence, Some(revised.clone()));
    let history = store.read()?.review_history(job).unwrap().unwrap();
    assert_eq!(
      history.revisions,
      [ReviewRevision {
        epoch: 2,
        evidence: revised
      }]
    );
    let after = timeline();
    assert_eq!(after.events.len(), before.events.len() + 1);
    assert_eq!(&after.events[..before.events.len()], &before.events);
    assert_eq!(after.available_after, before.available_after);
    Ok(())
  }

  #[test]
  fn named_failures_preserve_the_exact_epoch_and_ignore_identical_legacy_samples() -> Result<()> {
    let (mut state, job, owner) = project()?;
    state.link_review(job, owner, link()).unwrap();
    let legacy = ReviewEvidence {
      ci: CiState::Failing,
      ..evidence()
    };
    let stored = serde_json::to_value(&legacy)?;
    assert!(stored.get("failure_diagnostics").is_none());
    assert_eq!(serde_json::from_value::<ReviewEvidence>(stored)?, legacy);
    let named = |label: &str| ReviewEvidence {
      failure_diagnostics: Some(FailureDiagnostics {
        checks: vec![CiFailure {
          source: CiFailureSource::CheckRun,
          label: label.into(),
          conclusion: CiFailureConclusion::Failure,
        }],
        omitted_count: 0,
      }),
      ..legacy.clone()
    };
    let first = state.publish_review(job, 1, named("Unit tests")).unwrap();
    let cursor = state.revision;
    for sample in [legacy.clone(), named("Unit tests")] {
      let replay = state.publish_review(job, first.revision, sample).unwrap();
      assert_eq!(replay.evidence, first.evidence);
      assert_eq!(replay.revision, first.revision);
      assert_eq!(state.revision, cursor);
    }
    let renamed = state
      .publish_review(job, first.revision, named("Integration tests"))
      .unwrap();
    assert_eq!(renamed.revision, first.revision + 1);
    assert_eq!(renamed.epoch, first.epoch);
    assert_eq!(state.revision, cursor + 1);
    assert!(matches!(
      state.publish_review(job, first.revision, named("Stale sample")),
      Err(ProjectError::Conflict(_))
    ));
    assert!(matches!(
      state.publish_review(job, renamed.revision, named("https://fixture.invalid/private")),
      Err(ProjectError::Invalid(_))
    ));
    assert!(matches!(
      state.publish_review(
        job,
        renamed.revision,
        ReviewEvidence {
          ci: CiState::Passing,
          ..named("Impossible")
        }
      ),
      Err(ProjectError::Invalid(_))
    ));
    assert_eq!(state.revision, cursor + 1);
    let passing = state
      .publish_review(
        job,
        renamed.revision,
        ReviewEvidence {
          head_sha: "d".repeat(40),
          ..evidence()
        },
      )
      .unwrap();
    assert_eq!(passing.epoch, renamed.epoch + 1);
    assert!(passing.evidence.unwrap().failure_diagnostics.is_none());
    Ok(())
  }

  #[test]
  fn routing_claim_requires_the_exact_active_reviewer_and_an_explicit_note() -> Result<()> {
    let (mut state, job, owner) = project()?;
    state.link_review(job, owner, link()).unwrap();
    let review = state.publish_review(job, 1, evidence()).unwrap();
    let mut peers = Vec::new();
    for name in ["reviewer", "observer"] {
      let invitation = Credential::generate(state.project_id, Uuid::new_v4());
      let member = Credential::generate(state.project_id, invitation.member_id);
      state.invite(name.into(), &invitation).unwrap();
      state.join(&invitation, &member).unwrap();
      peers.push(member.member_id);
    }
    let [reviewer, observer] = [peers[0], peers[1]];
    let input = feedback(&review);
    let manual = state.queue_feedback(job, reviewer, input.clone()).unwrap();
    assert!(!serde_json::to_string(&manual)?.contains("route_to_worker"));
    assert!(matches!(
      state.queue_feedback(
        job,
        reviewer,
        FeedbackInput {
          route_to_worker: true,
          ..input
        }
      ),
      Err(ProjectError::Conflict(_))
    ));
    assert!(matches!(
      state.claim_feedback(job, owner, manual.id, manual.revision, Uuid::new_v4(), Some(reviewer)),
      Err(ProjectError::Conflict(_))
    ));

    let opted_in = || FeedbackInput {
      route_to_worker: true,
      ..feedback(&review)
    };
    let other = state.queue_feedback(job, observer, opted_in()).unwrap();
    assert!(matches!(
      state.claim_feedback(job, owner, other.id, other.revision, Uuid::new_v4(), Some(reviewer)),
      Err(ProjectError::Conflict(_))
    ));
    let routed = state.queue_feedback(job, reviewer, opted_in()).unwrap();
    let action = Uuid::new_v4();
    let claimed = state
      .claim_feedback(job, owner, routed.id, routed.revision, action, Some(reviewer))
      .unwrap();
    assert_eq!(claimed.delivery, FeedbackDelivery::Claimed { action_id: action });
    assert!(matches!(
      state.claim_feedback(job, owner, routed.id, routed.revision, Uuid::new_v4(), None),
      Err(ProjectError::Conflict(_))
    ));

    let pending = state.queue_feedback(job, reviewer, opted_in()).unwrap();
    state.revoke("reviewer").unwrap();
    assert!(matches!(
      state.claim_feedback(job, owner, pending.id, pending.revision, Uuid::new_v4(), Some(reviewer)),
      Err(ProjectError::Forbidden)
    ));
    assert_eq!(
      state.reviews[&job].view().feedback.last().unwrap().delivery,
      FeedbackDelivery::Pending
    );
    Ok(())
  }

  #[test]
  fn link_is_owner_only_immutable_and_bound_to_the_admitted_target() -> Result<()> {
    let (mut state, job, owner) = project()?;
    assert!(state.review(job).unwrap().is_none());
    assert!(matches!(
      state.link_review(job, Uuid::new_v4(), link()),
      Err(ProjectError::Forbidden)
    ));
    for changed in [
      SharedReviewLink {
        repository: "example/other".into(),
        ..link()
      },
      SharedReviewLink {
        head_branch: "feature/displaced".into(),
        ..link()
      },
      SharedReviewLink {
        base_branch: "main".into(),
        ..link()
      },
    ] {
      assert!(matches!(
        state.link_review(job, owner, changed),
        Err(ProjectError::Conflict(_))
      ));
    }
    let linked = state.link_review(job, owner, link()).unwrap();
    let watch_revision = state.revision;
    assert_eq!(linked.revision, 1);
    assert_eq!(linked.epoch, 0);
    assert!(linked.evidence.is_none());
    assert_eq!(state.link_review(job, owner, link()).unwrap().revision, 1);
    assert_eq!(state.revision, watch_revision);
    assert!(matches!(
      state.link_review(
        job,
        owner,
        SharedReviewLink {
          repository_id: 10,
          ..link()
        }
      ),
      Err(ProjectError::Conflict(_))
    ));
    Ok(())
  }

  #[test]
  fn ci_and_worker_updates_preserve_feedback_epoch_but_base_change_fences_delivery() -> Result<()> {
    let (mut state, job, owner) = project()?;
    state.link_review(job, owner, link()).unwrap();
    state
      .observe_job(
        owner,
        job,
        1,
        JobObservation {
          status: JobStatus::Idle,
          worktree: WorktreeStatus::Clean,
          needs_input: false,
          has_session: true,
          head: Some("c".repeat(40)),
        },
      )
      .unwrap();
    assert_eq!(state.review(job).unwrap().unwrap().revision, 1);
    assert!(matches!(
      state.publish_review(
        job,
        1,
        ReviewEvidence {
          head_sha: "short".into(),
          ..evidence()
        }
      ),
      Err(ProjectError::Invalid(_))
    ));
    let first = state.publish_review(job, 1, evidence()).unwrap();
    let peer = Uuid::new_v4();
    let note = feedback(&first);
    let item = state.queue_feedback(job, peer, note.clone()).unwrap();
    assert_eq!(item.author, peer);
    assert_eq!(state.reviews[&job].summary(job).pending_feedback, 1);
    let refreshed = state
      .publish_review(
        job,
        2,
        ReviewEvidence {
          ci: CiState::Failing,
          ..evidence()
        },
      )
      .unwrap();
    assert_eq!(refreshed.epoch, first.epoch);
    assert_eq!(refreshed.feedback, vec![item.clone()]);
    let moved = state
      .publish_review(
        job,
        3,
        ReviewEvidence {
          base_sha: "d".repeat(40),
          ..evidence()
        },
      )
      .unwrap();
    assert_eq!(moved.epoch, first.epoch + 1);
    assert!(matches!(
      state.claim_feedback(job, owner, item.id, 1, Uuid::new_v4(), None),
      Err(ProjectError::Conflict(_))
    ));
    let returned = state.publish_review(job, 4, evidence()).unwrap();
    assert_eq!(returned.epoch, 3);
    assert_eq!(state.reviews[&job].summary(job).pending_feedback, 0);
    assert_eq!(state.queue_feedback(job, peer, note.clone()).unwrap(), item);
    assert!(matches!(
      state.queue_feedback(
        job,
        peer,
        FeedbackInput {
          id: Uuid::new_v4(),
          ..note
        }
      ),
      Err(ProjectError::Conflict(_))
    ));
    assert_eq!(state.board_revision(), 1);
    assert_eq!(state.jobs[&job].admission.job.revision, 2);
    assert!(!serde_json::to_string(&state.snapshot(Default::default()))?.contains(&item.note));
    Ok(())
  }

  #[test]
  fn delivery_claims_are_exclusive_and_can_reconcile_exact_uncertain_actions_after_restart() -> Result<()> {
    let (mut state, job, owner) = project()?;
    state.link_review(job, owner, link()).unwrap();
    let review = state.publish_review(job, 1, evidence()).unwrap();
    let peer = Uuid::new_v4();
    let first = state.queue_feedback(job, peer, feedback(&review)).unwrap();
    let second = state.queue_feedback(job, peer, feedback(&review)).unwrap();
    let action = Uuid::new_v4();
    assert!(matches!(
      state.claim_feedback(job, peer, first.id, first.revision, action, None),
      Err(ProjectError::Forbidden)
    ));
    let claimed = state
      .claim_feedback(job, owner, first.id, first.revision, action, None)
      .unwrap();
    assert_eq!(claimed.delivery, FeedbackDelivery::Claimed { action_id: action });
    assert_eq!(state.reviews[&job].summary(job).feedback_needs_confirmation, 0);
    assert!(matches!(
      state.claim_feedback(job, owner, first.id, first.revision, Uuid::new_v4(), None),
      Err(ProjectError::Conflict(_))
    ));
    assert!(matches!(
      state.claim_feedback(job, owner, second.id, second.revision, action, None),
      Err(ProjectError::Conflict(_))
    ));
    let uncertain = state
      .finish_feedback(
        job,
        owner,
        first.id,
        claimed.revision,
        action,
        DeliveryOutcome::Uncertain,
      )
      .unwrap();
    assert_eq!(uncertain.delivery, FeedbackDelivery::Uncertain { action_id: action });
    assert!(!uncertain.route_to_worker);
    assert_eq!(state.reviews[&job].summary(job).feedback_needs_confirmation, 1);
    let second_action = Uuid::new_v4();
    let second_claim = state
      .claim_feedback(job, owner, second.id, second.revision, second_action, None)
      .unwrap();
    let not_sent = state
      .finish_feedback(
        job,
        owner,
        second.id,
        second_claim.revision,
        second_action,
        DeliveryOutcome::NotSent,
      )
      .unwrap();
    assert_eq!(state.reviews[&job].summary(job).pending_feedback, 1);
    let mut restarted: State = serde_json::from_slice(&serde_json::to_vec(&state)?)?;
    assert!(matches!(
      restarted.claim_feedback(job, owner, first.id, uncertain.revision, Uuid::new_v4(), None),
      Err(ProjectError::Conflict(_))
    ));
    assert!(matches!(
      restarted.claim_feedback(job, owner, second.id, not_sent.revision, second_action, None),
      Err(ProjectError::Conflict(_))
    ));
    assert!(matches!(
      restarted.finish_feedback(
        job,
        owner,
        first.id,
        uncertain.revision,
        Uuid::new_v4(),
        DeliveryOutcome::Delivered
      ),
      Err(ProjectError::Conflict(_))
    ));
    restarted
      .publish_review(
        job,
        2,
        ReviewEvidence {
          head_sha: "d".repeat(40),
          ..evidence()
        },
      )
      .unwrap();
    assert_eq!(restarted.reviews[&job].summary(job).feedback_needs_confirmation, 1);
    let settled = restarted
      .finish_feedback(
        job,
        owner,
        first.id,
        uncertain.revision,
        action,
        DeliveryOutcome::Delivered,
      )
      .unwrap();
    assert_eq!(settled.delivery, FeedbackDelivery::Delivered { action_id: action });
    assert_eq!(settled.epoch, first.epoch);
    assert_eq!(restarted.reviews[&job].summary(job).feedback_needs_confirmation, 0);
    assert!(matches!(
      restarted.claim_feedback(job, owner, second.id, not_sent.revision, Uuid::new_v4(), None),
      Err(ProjectError::Conflict(_))
    ));
    Ok(())
  }
}
