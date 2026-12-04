use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::board::validate_text;
use crate::forge::validate_repository;

use super::{Access, ProjectError, ProjectResult, State, invalid};

mod ci;
pub(crate) use ci::FailureDiagnostics;
pub(super) use ci::sample as sample_checks;
#[cfg(test)]
pub(crate) use ci::{CiFailure, CiFailureConclusion, CiFailureSource};

const MAX_FEEDBACK_BYTES: usize = 1024;
const MAX_REVIEW_FEEDBACK: usize = 32;
const MAX_PROJECT_FEEDBACK: usize = 256;
const MAX_DELIVERY_ATTEMPTS: usize = 8;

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
pub(crate) struct ReviewSummary {
  pub(crate) job: Uuid,
  pub(crate) link: SharedReviewLink,
  pub(crate) revision: u64,
  pub(crate) epoch: u64,
  pub(crate) evidence: Option<ReviewEvidence>,
  pub(crate) pending_feedback: usize,
  #[serde(default, skip_serializing_if = "is_zero")]
  pub(crate) feedback_needs_confirmation: usize,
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
  feedback: Vec<StoredFeedback>,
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
      feedback: Vec::new(),
    };
    let view = review.view();
    self.reviews.insert(job, review);
    self.advance_activity();
    Ok(view)
  }

  pub(super) fn review(&self, job: Uuid) -> ProjectResult<Option<ProjectReview>> {
    Ok(self.reviews.get(&job).map(StoredReview::view))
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
    if review
      .evidence
      .as_ref()
      .is_none_or(|previous| previous.base_sha != evidence.base_sha || previous.head_sha != evidence.head_sha)
    {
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
    validate_text(&input.note, "Shared review feedback", MAX_FEEDBACK_BYTES).map_err(invalid)?;
    if input
      .note
      .chars()
      .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))
    {
      return Err(invalid_message(
        "Shared review feedback contains unsupported control characters",
      ));
    }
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
        .filter(|item| item.view.route_to_worker && matches!(item.view.delivery, FeedbackDelivery::Uncertain { .. }))
        .count(),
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
  use super::super::{Credential, JobObservation, JobStatus, SharedTarget, Store, WorktreeStatus, jobs::Admit};
  use super::*;
  use crate::board::Task;
  use anyhow::Result;

  fn project() -> Result<(State, Uuid, Uuid)> {
    let directory = tempfile::tempdir()?;
    let store = Store::new(directory.path().join("state.json"));
    let owner = Credential::generate(Uuid::new_v4(), Uuid::new_v4());
    store.init(
      &owner,
      "owner",
      "Prepare the change.".into(),
      vec![Task::new("review", "owner", "Inspect dev.")?],
    )?;
    let mut state = store.read()?;
    let job = Uuid::new_v4();
    state
      .admit_job(
        owner.member_id,
        "owner",
        Admit {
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
    Ok((state, job, owner.member_id))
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
    assert!(matches!(
      restarted.claim_feedback(job, owner, second.id, not_sent.revision, Uuid::new_v4(), None),
      Err(ProjectError::Conflict(_))
    ));
    Ok(())
  }
}
