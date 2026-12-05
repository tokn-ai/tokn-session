use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::forge::{Checks, GitHub, Pull, Repository, ReviewAuth};
use crate::managed::{ActionStatus, Delivery, FirstInputState, Managed, Receipt, SessionStatus};
use crate::review::{self, ReviewLink, Snapshot};
use crate::runs::Run;
use crate::worktree;

use super::local_job::LocalJobs;
use super::review_history::{ReviewReadError, verify_repository};
use super::reviews::{
  CiState, DeliveryOutcome, FeedbackDelivery, FeedbackView, ProjectReview, ReviewEvidence, SharedReviewLink,
  sample_checks,
};
use super::transport::{Client, ProjectHttpError};
use super::{Command, Credential, JobAdmission, Reply, cli};

mod action;
mod feedback;
mod manual_delivery;
mod merge;

pub(super) use action::WorkspaceApprovalStatus;
pub(super) use feedback::FeedbackIdConflict;
pub(super) use merge::WorkspaceMergeResult;

#[derive(Debug)]
pub(super) struct ReviewActionAccountChanged;

impl std::fmt::Display for ReviewActionAccountChanged {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    formatter.write_str("Use the original GitHub account for this review action")
  }
}

impl std::error::Error for ReviewActionAccountChanged {}

#[derive(Debug)]
pub(super) struct ReviewActionUnconfirmed;

impl std::fmt::Display for ReviewActionUnconfirmed {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    formatter.write_str("Recover the earlier approval for this review revision")
  }
}

impl std::error::Error for ReviewActionUnconfirmed {}

#[derive(Clone, Copy)]
pub(super) struct ReviewActionSelection<'a> {
  pub job: Uuid,
  pub epoch: u64,
  pub base: &'a str,
  pub head: &'a str,
  pub link: &'a SharedReviewLink,
  pub profile_scope: [u8; 32],
}

impl ReviewActionSelection<'_> {
  fn verify<'a>(&self, view: &'a ProjectReview) -> Result<&'a ReviewEvidence> {
    ensure!(
      view.epoch == self.epoch && &view.link == self.link,
      ReviewReadError::Changed
    );
    selected(view, self.base, self.head).context(ReviewReadError::Changed)
  }
}

#[derive(Serialize)]
pub(super) struct Detail {
  pub(super) shared: ProjectReview,
  pub(super) snapshot: Snapshot,
  #[serde(skip_serializing_if = "std::ops::Not::not")]
  pub(super) checks_superseded: bool,
}

pub(super) struct FeedbackRequest {
  pub(super) id: Uuid,
  pub(super) expected_epoch: Option<u64>,
  pub(super) base_sha: String,
  pub(super) head_sha: String,
  pub(super) note: String,
  pub(super) route_to_worker: bool,
}

/// Receipt visible to the authenticated author of an exact feedback request.
#[derive(Serialize)]
pub struct FeedbackReceipt {
  pub job: Uuid,
  pub id: Uuid,
  pub epoch: u64,
  pub base_sha: String,
  pub head_sha: String,
  pub route_to_worker: bool,
  pub historical: bool,
  pub delivery: FeedbackReceiptDelivery,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedbackReceiptDelivery {
  Pending,
  Claimed,
  Delivered,
  NotSent,
  Uncertain,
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

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FeedbackRoute {
  pub(super) job: Uuid,
  pub(super) reviewer: Uuid,
  pub(super) epoch: u64,
  pub(super) base_sha: String,
  pub(super) head_sha: String,
  pub(super) link: SharedReviewLink,
  project: Uuid,
  owner: Uuid,
  runner: Uuid,
  task: String,
  handoffs: usize,
  daemon_request: Uuid,
  session_digest: String,
  target: worktree::WorktreeTarget,
  remote: String,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum AutoGate {
  Claim,
  Submit,
  Outcome(DeliveryOutcome),
}

#[derive(Debug)]
pub(super) struct RouteChanged(&'static str);

impl std::fmt::Display for RouteChanged {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str(self.0)
  }
}

impl std::error::Error for RouteChanged {}

#[derive(Debug)]
pub(super) struct RouteWaiting(&'static str);

impl std::fmt::Display for RouteWaiting {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str(self.0)
  }
}

impl std::error::Error for RouteWaiting {}

pub(super) struct ReviewJobs<'a> {
  client: &'a Client,
  credential: &'a Credential,
}

impl<'a> ReviewJobs<'a> {
  pub(super) fn new(client: &'a Client, credential: &'a Credential) -> Self {
    Self { client, credential }
  }

  pub(super) async fn verify_action_preview(
    &self,
    selection: ReviewActionSelection<'_>,
    auth: &ReviewAuth,
    squash: bool,
  ) -> Result<()> {
    let current = self.current(selection.job).await?;
    let evidence = selection.verify(&current)?;
    let link = resolve_review_link(auth, &current.link)
      .await
      .context(ReviewReadError::ForgeUnavailable)?;
    let pull = read_review_pull(auth, &link)
      .await
      .context(ReviewReadError::ForgeUnavailable)?;
    verify_selected_pull(&pull, evidence).context(ReviewReadError::Changed)?;
    let latest = self.current(selection.job).await?;
    let exact = selection.verify(&latest)?;
    ensure!(!squash || (!pull.draft && !exact.draft), ReviewReadError::Changed);
    Ok(())
  }

  pub(super) async fn link(&self, local: &LocalJobs<'_>, job: Uuid, remote: &str, number: u64) -> Result<Detail> {
    let (admission, run) = local.load(job).await?;
    let (resolved, pull) = review::resolve(&run, remote, number).await?;
    ensure!(
      admission.job.target.branch.as_deref() == Some(resolved.head_branch.as_str()),
      "Open the admitted job's branch before linking its pull request"
    );
    self
      .bind(
        job,
        SharedReviewLink {
          repository_id: resolved.repository.id,
          repository: resolved.repository.full_name,
          number,
          base_branch: resolved.base_branch,
          head_branch: resolved.head_branch,
        },
      )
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
    let evidence = sampled_pull_evidence(&snapshot.pull, &snapshot.checks)?;
    let (shared, checks_superseded) = if snapshot.diff.is_some() {
      self
        .publish_reconciling(job, &current, evidence, |latest, sampled| {
          matching_diff_readback(&current, latest, sampled)
        })
        .await?
    } else {
      (self.publish(job, &current, evidence).await?, false)
    };
    Ok(Detail {
      shared,
      snapshot,
      checks_superseded,
    })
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
    let evidence = self.wire_evidence(sampled_pull_evidence(&pull, &checks)?).await?;
    if current.evidence.as_ref() == Some(&evidence) {
      return Ok(current);
    }
    before_publish()?;
    self.publish(job, &current, evidence).await
  }

  pub(super) async fn observe_publication(
    &self,
    job: Uuid,
    expected_link: &SharedReviewLink,
    expected_base: &str,
    previous_head: &str,
    commit: &str,
  ) -> Result<ProjectReview> {
    let current = self.current(job).await?;
    let already_shared = publication_evidence(&current, expected_link, expected_base, previous_head, commit)?;
    let link = forge_link(expected_link);
    let pull = link.current().await?;
    verify_published_pull(&pull, expected_base, commit)?;
    if already_shared {
      // A CI watcher or a previous invocation already advanced this review.
      // Preserve its latest check state, even if CI changes during readback.
      let latest = self.current(job).await?;
      ensure!(
        publication_evidence(&latest, expected_link, expected_base, previous_head, commit)?,
        "The shared review no longer reports the published commit"
      );
      return Ok(latest);
    }

    let checks = GitHub::checks(&link.repository, commit).await?;
    let pull = link.current().await?;
    verify_published_pull(&pull, expected_base, commit)?;
    let evidence = sampled_pull_evidence(&pull, &checks)?;
    let view = self
      .publish_with_readback(job, &current, evidence, same_commit_pair)
      .await?;
    ensure!(
      publication_evidence(&view, expected_link, expected_base, previous_head, commit)?,
      "The shared review did not confirm the published commit"
    );
    Ok(view)
  }

  async fn publish(&self, job: Uuid, current: &ProjectReview, evidence: ReviewEvidence) -> Result<ProjectReview> {
    self
      .publish_with_readback(job, current, evidence, std::cmp::PartialEq::eq)
      .await
  }

  async fn wire_evidence(&self, mut evidence: ReviewEvidence) -> Result<ReviewEvidence> {
    if evidence.failure_diagnostics.is_some() && !self.client.supports_failure_diagnostics().await? {
      evidence.failure_diagnostics = None;
    }
    Ok(evidence)
  }

  async fn publish_with_readback(
    &self,
    job: Uuid,
    current: &ProjectReview,
    evidence: ReviewEvidence,
    matches: impl FnOnce(&ReviewEvidence, &ReviewEvidence) -> bool,
  ) -> Result<ProjectReview> {
    let (view, _) = self
      .publish_reconciling(job, current, evidence, |view, sampled| {
        view.evidence.as_ref().is_some_and(|actual| matches(actual, sampled))
      })
      .await?;
    Ok(view)
  }

  async fn publish_reconciling(
    &self,
    job: Uuid,
    current: &ProjectReview,
    evidence: ReviewEvidence,
    matches: impl FnOnce(&ProjectReview, &ReviewEvidence) -> bool,
  ) -> Result<(ProjectReview, bool)> {
    let evidence = self.wire_evidence(evidence).await?;
    let publication = self
      .command_review(Command::PublishReview {
        job,
        expected_revision: current.revision,
        evidence: evidence.clone(),
      })
      .await;
    match publication {
      Ok(view) => Ok((view, false)),
      Err(error)
        if error
          .downcast_ref::<ProjectHttpError>()
          .is_some_and(|error| error.status == reqwest::StatusCode::CONFLICT) =>
      {
        let view = self.current(job).await?;
        let evidence = self.wire_evidence(evidence).await?;
        ensure!(
          view.link == current.link && matches(&view, &evidence),
          "The shared review changed while reading this PR. Refresh the review"
        );
        let checks_superseded = view.evidence.as_ref() != Some(&evidence);
        Ok((view, checks_superseded))
      }
      Err(error) => Err(error),
    }
  }

  pub(super) async fn pin_feedback_route(
    &self,
    local: &LocalJobs<'_>,
    job: Uuid,
    reviewer: Uuid,
    epoch: u64,
    base: &str,
    head: &str,
    remote: &str,
  ) -> Result<FeedbackRoute> {
    let (admission, run) = local.load(job).await?;
    let (project, owner) = local.profile_ids();
    let handoffs = self.verify_route_members(&admission, reviewer, None).await?;
    let review = self.current(job).await?;
    let evidence = selected(&review, base, head)?;
    require_route(review.epoch == epoch, "The review epoch changed")?;
    verify_selected(&forge_link(&review.link), evidence).await?;
    let binding = run
      .managed
      .as_ref()
      .context("The worker has no managed dispatch binding")?;
    let target = feedback_checkout(&binding.target, &review.link, base, head, remote)?;
    let (_, receipt) = feedback_daemon(&run).await?;
    require_route(
      receipt.provider == "grok" && receipt.creation_input_state == Some(FirstInputState::Accepted),
      "An established Grok worker is required",
    )?;
    let session_digest = feedback_session_digest(&receipt)?;
    Ok(FeedbackRoute {
      job,
      reviewer,
      epoch,
      base_sha: base.into(),
      head_sha: head.into(),
      link: review.link,
      project,
      owner,
      runner: admission.runner_id,
      task: admission.job.task,
      handoffs,
      daemon_request: binding.daemon_request_id,
      session_digest,
      target,
      remote: remote.into(),
    })
  }

  pub(super) async fn observe_feedback_route(
    &self,
    local: &LocalJobs<'_>,
    route: &FeedbackRoute,
  ) -> Result<ProjectReview> {
    let (review, _, _) = self.ready_feedback_route(local, route, false).await?;
    Ok(review)
  }

  pub(super) async fn deliver_auto(
    &self,
    local: &LocalJobs<'_>,
    route: &FeedbackRoute,
    id: Uuid,
    action_id: Uuid,
    mut gate: impl FnMut(AutoGate) -> Result<()>,
  ) -> Result<FeedbackView> {
    let _lease = local.runs.feedback_lock(route.job)?;
    let (view, _, _) = self.ready_feedback_route(local, route, true).await?;
    let feedback = route.feedback(&view, id)?;
    ensure!(
      feedback.delivery == FeedbackDelivery::Pending,
      "Feedback is already being handled"
    );
    gate(AutoGate::Claim)?;
    let claimed = self
      .command_feedback(Command::ClaimFeedback {
        job: route.job,
        id,
        expected_revision: feedback.revision,
        action_id,
        automatic_reviewer: Some(route.reviewer),
      })
      .await?;
    let expected = FeedbackView {
      revision: feedback.revision + 1,
      delivery: FeedbackDelivery::Claimed { action_id },
      ..feedback.clone()
    };
    ensure!(
      claimed == expected,
      "The project host returned a different feedback claim"
    );

    let ready = async {
      let (view, daemon, receipt) = self.ready_feedback_route(local, route, true).await?;
      ensure!(
        route.feedback(&view, id)? == &claimed,
        "The feedback claim changed before routing"
      );
      gate(AutoGate::Submit)?;
      Ok((daemon, receipt))
    }
    .await;
    let (daemon, receipt) = match ready {
      Ok(ready) => ready,
      Err(error) => {
        self
          .finish_auto(route, &claimed, action_id, DeliveryOutcome::NotSent, &mut gate)
          .await?;
        return Err(error);
      }
    };
    let prompt = feedback_prompt(&route.link, &claimed);
    let outcome = match daemon.send(&receipt, action_id, &prompt, Some(Delivery::Prompt)).await {
      Ok(result) => action_outcome(result.status).unwrap_or(DeliveryOutcome::Uncertain),
      Err(_) => DeliveryOutcome::Uncertain,
    };
    self.finish_auto(route, &claimed, action_id, outcome, &mut gate).await
  }

  pub(super) async fn recover_auto(
    &self,
    local: &LocalJobs<'_>,
    route: &FeedbackRoute,
    id: Uuid,
    action_id: Uuid,
    known_outcome: Option<DeliveryOutcome>,
  ) -> Result<FeedbackView> {
    let _lease = local.runs.feedback_lock(route.job)?;
    let (_, run) = self.feedback_route_run(local, route).await?;
    // Settlement can refer to the pinned historical epoch after a checkout,
    // assignment or review change. None of those states permits another send.
    let view = self.current(route.job).await?;
    let feedback = route.feedback(&view, id)?;
    match feedback.delivery {
      FeedbackDelivery::Claimed { action_id: current } | FeedbackDelivery::Uncertain { action_id: current }
        if current == action_id => {}
      _ => return Ok(feedback.clone()),
    }
    if let Some(outcome @ (DeliveryOutcome::Delivered | DeliveryOutcome::NotSent)) = known_outcome {
      return self.finish(route.job, feedback, action_id, outcome).await;
    }
    let retained = async {
      let (daemon, receipt) = feedback_daemon(&run).await?;
      route.verify_receipt(&receipt)?;
      let prompt = feedback_prompt(&route.link, feedback);
      let response = daemon
        .input_receipt(&receipt, action_id, &prompt, Some(Delivery::Prompt))
        .await?;
      Ok::<_, anyhow::Error>(action_outcome(response.status))
    }
    .await;
    let outcome = match retained {
      Ok(retained) => retained.or(known_outcome),
      Err(_) if known_outcome == Some(DeliveryOutcome::Uncertain) => known_outcome,
      Err(error) => return Err(error),
    };
    if let Some(outcome) = outcome {
      if feedback.delivery != (FeedbackDelivery::Uncertain { action_id }) || outcome != DeliveryOutcome::Uncertain {
        return self.finish(route.job, feedback, action_id, outcome).await;
      }
    }
    Ok(feedback.clone())
  }

  async fn finish_auto(
    &self,
    route: &FeedbackRoute,
    feedback: &FeedbackView,
    action_id: Uuid,
    outcome: DeliveryOutcome,
    gate: &mut impl FnMut(AutoGate) -> Result<()>,
  ) -> Result<FeedbackView> {
    let recorded = gate(AutoGate::Outcome(outcome));
    let report = self.finish(route.job, feedback, action_id, outcome).await;
    if report.is_err() {
      recorded.context("Could not retain or report this feedback delivery outcome")?;
    }
    report
  }

  async fn feedback_route_run(&self, local: &LocalJobs<'_>, route: &FeedbackRoute) -> Result<(JobAdmission, Run)> {
    require_route(
      local.profile_ids() == (route.project, route.owner) && local.runs.runner_id()? == route.runner,
      "The feedback route belongs to another project profile or runner",
    )?;
    let (admission, run) = local.load(route.job).await?;
    let binding = run
      .managed
      .as_ref()
      .context("The original managed worker is unavailable")?;
    require_route(
      admission.runner_id == route.runner
        && admission.job.task == route.task
        && admission.job.provider == "grok"
        && binding.daemon_request_id == route.daemon_request
        && binding.target.worktree == route.target.worktree
        && binding.target.git_common_dir == route.target.git_common_dir
        && binding.target.base_ref == route.target.base_ref,
      "The original feedback worker or checkout binding changed",
    )?;
    Ok((admission, run))
  }

  async fn verify_route_members(
    &self,
    admission: &JobAdmission,
    reviewer: Uuid,
    expected_handoffs: Option<usize>,
  ) -> Result<usize> {
    let snapshot = cli::snapshot(self.client, self.credential).await?;
    require_route(
      snapshot.project_id == self.credential.project_id,
      "The project identity changed",
    )?;
    let owner = snapshot.members.iter().find(|member| member.id == admission.job.owner);
    require_route(
      reviewer != admission.job.owner && snapshot.members.iter().any(|member| member.id == reviewer),
      "The pinned reviewer is no longer an active teammate",
    )?;
    let task = snapshot
      .tasks
      .iter()
      .find(|task| task.id == admission.job.task)
      .filter(|task| {
        !admission.task_closed && task.completion.is_none() && owner.is_some_and(|owner| task.assignee == owner.name)
      })
      .ok_or(RouteChanged(
        "The task closed or is no longer assigned to its launching teammate",
      ))?;
    let handoffs = task.handoffs.len();
    require_route(
      expected_handoffs.is_none_or(|expected| expected == handoffs),
      "The task was handed off after this route was armed",
    )?;
    Ok(handoffs)
  }

  async fn ready_feedback_route(
    &self,
    local: &LocalJobs<'_>,
    route: &FeedbackRoute,
    verify_forge: bool,
  ) -> Result<(ProjectReview, Managed, Receipt)> {
    let (admission, run) = self.feedback_route_run(local, route).await?;
    self
      .verify_route_members(&admission, route.reviewer, Some(route.handoffs))
      .await?;
    let mut view = self.current(route.job).await?;
    route.verify_review(&view)?;
    if verify_forge {
      let pull = forge_link(&route.link).current().await?;
      require_route(
        pull.state == "open" && !pull.merged && pull.base.sha == route.base_sha && pull.head.sha == route.head_sha,
        "The linked pull request moved or closed",
      )?;
    }
    let (daemon, receipt) = feedback_daemon(&run).await?;
    route.verify_receipt(&receipt)?;
    let (live, attention) = tokio::try_join!(daemon.live(&receipt), daemon.attention(&receipt))?;
    if receipt.status != SessionStatus::Idle
      || !live.is_some_and(|state| state.available && state.is_running == Some(false))
      || attention.unavailable_reason.is_some()
      || !attention.interactions.is_empty()
      || attention.pi_dialog.is_some()
    {
      return Err(RouteWaiting("Wait for the live Grok worker to be idle and free of pending input").into());
    }
    if verify_forge {
      self
        .verify_route_members(&admission, route.reviewer, Some(route.handoffs))
        .await?;
      view = self.current(route.job).await?;
      route.verify_review(&view)?;
    }
    feedback_checkout(
      &route.target,
      &route.link,
      &route.base_sha,
      &route.head_sha,
      &route.remote,
    )?;
    Ok((view, daemon, receipt))
  }

  pub(super) async fn reconcile(
    &self,
    local: &LocalJobs<'_>,
    job: Uuid,
    id: Uuid,
    action_id: Uuid,
    outcome: Reconciled,
  ) -> Result<FeedbackView> {
    let _lease = local.runs.feedback_lock(job)?;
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

  pub(super) async fn bind(&self, job: Uuid, link: SharedReviewLink) -> Result<ProjectReview> {
    self.command_review(Command::LinkReview { job, link }).await
  }

  pub(super) async fn linked(&self, job: Uuid) -> Result<Option<ProjectReview>> {
    self.review_reply(Command::Review { job }).await
  }

  async fn command_review(&self, command: Command) -> Result<ProjectReview> {
    self
      .review_reply(command)
      .await?
      .context("Link a pull request to this job before opening a review")
  }

  async fn review_reply(&self, command: Command) -> Result<Option<ProjectReview>> {
    match self.client.command(Some(self.credential), command).await? {
      Reply::Review(view) => Ok(view),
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

impl FeedbackRoute {
  fn verify_review(&self, review: &ProjectReview) -> Result<()> {
    require_route(
      self.link == review.link
        && self.epoch == review.epoch
        && review.evidence.as_ref().is_some_and(|evidence| {
          evidence.open && !evidence.merged && evidence.base_sha == self.base_sha && evidence.head_sha == self.head_sha
        }),
      "The pinned review epoch or commit pair is no longer current",
    )
  }

  fn verify_receipt(&self, receipt: &Receipt) -> Result<()> {
    require_route(
      receipt.request_id == self.daemon_request
        && receipt.provider == "grok"
        && receipt.creation_input_state == Some(FirstInputState::Accepted)
        && feedback_session_digest(receipt)? == self.session_digest,
      "The original native Grok worker receipt changed",
    )
  }

  fn feedback<'a>(&self, view: &'a ProjectReview, id: Uuid) -> Result<&'a FeedbackView> {
    let item = find_feedback(view, id)?;
    require_route(
      self.link == view.link
        && item.route_to_worker
        && item.author == self.reviewer
        && item.epoch == self.epoch
        && item.base_sha == self.base_sha
        && item.head_sha == self.head_sha,
      "The feedback does not match the approved reviewer and review epoch",
    )?;
    Ok(item)
  }
}

fn require_route(matches: bool, message: &'static str) -> Result<()> {
  if matches {
    Ok(())
  } else {
    Err(RouteChanged(message).into())
  }
}

fn feedback_checkout(
  saved: &worktree::WorktreeTarget,
  link: &SharedReviewLink,
  base: &str,
  head: &str,
  remote: &str,
) -> Result<worktree::WorktreeTarget> {
  let current = worktree::inspect(&saved.worktree, &saved.base_ref)?;
  require_route(
    current.worktree == saved.worktree
      && current.git_common_dir == saved.git_common_dir
      && current.base_ref == saved.base_ref
      && current.base_head == base
      && current.branch.as_deref() == Some(&link.head_branch)
      && current.head == head,
    "The worker checkout or Git anchors changed from the approved review",
  )?;
  require_route(
    worktree::github_remote(&current, remote)?.eq_ignore_ascii_case(&link.repository),
    "The worker remote changed from the approved repository",
  )?;
  if current.dirty {
    return Err(RouteWaiting("Wait for the original worker checkout to be clean").into());
  }
  Ok(current)
}

async fn feedback_daemon(run: &Run) -> Result<(Managed, Receipt)> {
  let binding = run
    .managed
    .as_ref()
    .context("The original managed worker is unavailable")?;
  let daemon = Managed::existing()
    .await?
    .ok_or(RouteWaiting("The local Tokn daemon is unavailable"))?;
  let receipt = crate::dispatch::current_receipt(&daemon, binding)
    .await?
    .ok_or(RouteWaiting("The daemon has no receipt for the original worker"))?;
  if let Some(saved) = &binding.receipt {
    crate::managed::verify_receipt(saved, &receipt)
      .map_err(|_| RouteChanged("The original managed worker receipt changed"))?;
  }
  Ok((daemon, receipt))
}

fn feedback_session_digest(receipt: &Receipt) -> Result<String> {
  let key = receipt
    .session_key
    .as_deref()
    .ok_or(RouteWaiting("Wait for the daemon to verify the original Grok session"))?;
  Ok(blake3::hash(key.as_bytes()).to_hex().to_string())
}

fn feedback_prompt(link: &SharedReviewLink, feedback: &FeedbackView) -> String {
  format!(
    "Teammate feedback on PR #{} at commit {}\n\n{}",
    link.number, feedback.head_sha, feedback.note
  )
}

fn action_outcome(status: ActionStatus) -> Option<DeliveryOutcome> {
  match status {
    ActionStatus::Accepted => Some(DeliveryOutcome::Delivered),
    ActionStatus::NotSent => Some(DeliveryOutcome::NotSent),
    ActionStatus::Pending | ActionStatus::Unknown => None,
  }
}

fn find_feedback(view: &ProjectReview, id: Uuid) -> Result<&FeedbackView> {
  view
    .feedback
    .iter()
    .find(|item| item.id == id)
    .context("The review has no feedback with that ID")
}

pub(super) fn forge_link(shared: &SharedReviewLink) -> ReviewLink {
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

fn publication_evidence(
  review: &ProjectReview,
  link: &SharedReviewLink,
  base: &str,
  previous_head: &str,
  commit: &str,
) -> Result<bool> {
  ensure!(
    &review.link == link,
    "The project review is linked to a different pull request"
  );
  let evidence = review
    .evidence
    .as_ref()
    .context("Inspect the linked review before publishing a revision")?;
  ensure!(
    evidence.base_sha == base && (evidence.head_sha == previous_head || evidence.head_sha == commit),
    "The shared review has moved to another commit pair"
  );
  Ok(evidence.head_sha == commit)
}

fn same_commit_pair(left: &ReviewEvidence, right: &ReviewEvidence) -> bool {
  left.base_sha == right.base_sha && left.head_sha == right.head_sha
}

fn matching_diff_readback(before: &ProjectReview, latest: &ProjectReview, sampled: &ReviewEvidence) -> bool {
  let pair_changed = before
    .evidence
    .as_ref()
    .is_none_or(|previous| !same_commit_pair(previous, sampled));
  // Only the epoch our own successful publication would have recorded is eligible.
  let expected_epoch = before.epoch.checked_add(u64::from(pair_changed));
  latest.revision > before.revision
    && Some(latest.epoch) == expected_epoch
    && latest.evidence.as_ref().is_some_and(|actual| {
      same_commit_pair(actual, sampled)
        && actual.open == sampled.open
        && actual.draft == sampled.draft
        && actual.merged == sampled.merged
        && actual.merge_commit == sampled.merge_commit
    })
}

fn verify_published_pull(pull: &Pull, base: &str, commit: &str) -> Result<()> {
  ensure!(
    pull.base.sha == base && pull.head.sha == commit,
    "GitHub has not confirmed the expected base and published commit"
  );
  ensure!(
    pull.state == "open" && !pull.merged,
    "The linked pull request is closed"
  );
  Ok(())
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
  verify_selected_pull(&pull, evidence)?;
  Ok(pull)
}

async fn resolve_review_link(auth: &ReviewAuth, shared: &SharedReviewLink) -> Result<ReviewLink> {
  let mut link = forge_link(shared);
  link.repository = verify_repository(shared, auth.repository(&shared.repository).await?)?;
  Ok(link)
}

async fn read_review_pull(auth: &ReviewAuth, link: &ReviewLink) -> Result<Pull> {
  let pull = auth.pull(&link.repository, link.number).await?;
  link.verify(&pull)?;
  Ok(pull)
}

fn verify_selected_pull(pull: &Pull, evidence: &ReviewEvidence) -> Result<()> {
  ensure!(
    pull.head.sha == evidence.head_sha && pull.base.sha == evidence.base_sha,
    "The PR base or head changed. Refresh the review before acting"
  );
  ensure!(
    pull.state == "open" && !pull.merged,
    "The linked pull request is closed"
  );
  Ok(())
}

fn verify_review_selection<'a>(
  initial: &ProjectReview,
  latest: &'a ProjectReview,
  base: &str,
  head: &str,
) -> Result<&'a ReviewEvidence> {
  ensure!(
    latest.link == initial.link && latest.epoch == initial.epoch,
    "The shared PR review changed. Refresh the review before acting"
  );
  selected(latest, base, head)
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
    failure_diagnostics: None,
    open: pull.state == "open",
    draft: pull.draft,
    merged: pull.merged,
    merge_commit: pull.merge_commit_sha.clone().filter(|_| pull.merged),
  }
}

fn sampled_pull_evidence(pull: &Pull, checks: &Checks) -> Result<ReviewEvidence> {
  ensure!(
    pull.head.sha == checks.head_sha,
    "GitHub returned CI evidence for a different pull request head"
  );
  let (ci, failure_diagnostics) = sample_checks(checks);
  let mut evidence = pull_evidence(pull, ci);
  evidence.failure_diagnostics = failure_diagnostics;
  Ok(evidence)
}

#[cfg(test)]
mod tests {
  use super::*;

  fn evidence() -> ReviewEvidence {
    ReviewEvidence {
      base_sha: "a".repeat(40),
      head_sha: "b".repeat(40),
      ci: CiState::Passing,
      failure_diagnostics: None,
      open: true,
      draft: false,
      merged: false,
      merge_commit: None,
    }
  }

  fn review_for_diff(epoch: u64, evidence: Option<ReviewEvidence>) -> ProjectReview {
    ProjectReview {
      link: SharedReviewLink {
        repository_id: 1,
        repository: "example/repo".into(),
        number: 42,
        base_branch: "dev".into(),
        head_branch: "work".into(),
      },
      revision: 10,
      epoch,
      evidence,
      feedback: Vec::new(),
    }
  }

  #[test]
  fn pinned_diff_accepts_a_concurrent_ci_sample_on_the_same_review_epoch() {
    let sampled = ReviewEvidence {
      ci: CiState::Pending,
      ..evidence()
    };
    let before = review_for_diff(3, Some(sampled.clone()));
    let mut latest = before.clone();
    latest.revision += 1;
    latest.evidence = Some(evidence());
    assert_ne!(latest.evidence.as_ref(), Some(&sampled));
    assert!(matching_diff_readback(&before, &latest, &sampled));

    latest.epoch += 2; // An A -> B -> A transition changed the review epoch.
    assert!(!matching_diff_readback(&before, &latest, &sampled));
    latest.epoch = before.epoch;
    latest.revision = before.revision;
    assert!(!matching_diff_readback(&before, &latest, &sampled));
  }

  #[test]
  fn pinned_diff_accepts_only_the_first_epoch_for_a_new_commit_pair() {
    let sampled = ReviewEvidence {
      ci: CiState::Pending,
      ..evidence()
    };
    for before in [
      review_for_diff(0, None),
      review_for_diff(
        3,
        Some(ReviewEvidence {
          base_sha: "c".repeat(40),
          ..evidence()
        }),
      ),
    ] {
      let mut latest = before.clone();
      latest.revision += 1;
      latest.epoch += 1;
      latest.evidence = Some(evidence());
      assert!(matching_diff_readback(&before, &latest, &sampled));

      latest.epoch += 1;
      assert!(!matching_diff_readback(&before, &latest, &sampled));
      latest.epoch -= 1;
      for changed in [
        ReviewEvidence {
          base_sha: "d".repeat(40),
          ..evidence()
        },
        ReviewEvidence {
          head_sha: "d".repeat(40),
          ..evidence()
        },
        ReviewEvidence {
          open: false,
          ..evidence()
        },
        ReviewEvidence {
          draft: true,
          ..evidence()
        },
      ] {
        latest.evidence = Some(changed);
        assert!(!matching_diff_readback(&before, &latest, &sampled));
      }
    }
  }

  #[test]
  fn pinned_diff_requires_the_same_merge_lifecycle() {
    let sampled = ReviewEvidence {
      open: false,
      merged: true,
      merge_commit: Some("c".repeat(40)),
      ..evidence()
    };
    let before = review_for_diff(3, Some(sampled.clone()));
    let mut latest = before.clone();
    latest.revision += 1;
    latest.evidence = Some(ReviewEvidence {
      ci: CiState::Unknown,
      ..sampled.clone()
    });
    assert!(matching_diff_readback(&before, &latest, &sampled));

    latest.evidence = Some(ReviewEvidence {
      merge_commit: Some("d".repeat(40)),
      ..sampled.clone()
    });
    assert!(!matching_diff_readback(&before, &latest, &sampled));
    latest.evidence = Some(ReviewEvidence {
      merged: false,
      merge_commit: None,
      ..sampled.clone()
    });
    assert!(!matching_diff_readback(&before, &latest, &sampled));
  }

  #[test]
  fn publication_accepts_only_the_linked_previous_or_published_pair() -> Result<()> {
    let previous = evidence();
    let commit = "c".repeat(40);
    let link = SharedReviewLink {
      repository_id: 1,
      repository: "example/repo".into(),
      number: 42,
      base_branch: "dev".into(),
      head_branch: "work".into(),
    };
    let mut shared = ProjectReview {
      link: link.clone(),
      revision: 2,
      epoch: 1,
      evidence: Some(previous.clone()),
      feedback: Vec::new(),
    };
    assert!(!publication_evidence(
      &shared,
      &link,
      &previous.base_sha,
      &previous.head_sha,
      &commit
    )?);

    let mut sampled = previous.clone();
    sampled.head_sha = commit.clone();
    sampled.ci = CiState::Pending;
    let mut newer = sampled.clone();
    newer.ci = CiState::Passing;
    shared.evidence = Some(newer.clone());
    assert!(publication_evidence(
      &shared,
      &link,
      &previous.base_sha,
      &previous.head_sha,
      &commit
    )?);
    assert_ne!(sampled, newer);
    assert!(same_commit_pair(&newer, &sampled));

    newer.head_sha = "d".repeat(40);
    assert!(!same_commit_pair(&newer, &sampled));
    shared.evidence = Some(newer);
    assert!(publication_evidence(&shared, &link, &previous.base_sha, &previous.head_sha, &commit).is_err());
    shared.evidence = Some(sampled);
    shared.link.number += 1;
    assert!(publication_evidence(&shared, &link, &previous.base_sha, &previous.head_sha, &commit).is_err());
    Ok(())
  }

  #[test]
  fn automatic_feedback_keeps_historical_claims_distinct_from_current_send_authority() -> Result<()> {
    let base = evidence();
    let link = SharedReviewLink {
      repository_id: 1,
      repository: "example/repo".into(),
      number: 42,
      base_branch: "dev".into(),
      head_branch: "work".into(),
    };
    let route = FeedbackRoute {
      job: Uuid::new_v4(),
      reviewer: Uuid::new_v4(),
      epoch: 2,
      base_sha: base.base_sha.clone(),
      head_sha: base.head_sha.clone(),
      link: link.clone(),
      project: Uuid::new_v4(),
      owner: Uuid::new_v4(),
      runner: Uuid::new_v4(),
      task: "work".into(),
      handoffs: 0,
      daemon_request: Uuid::new_v4(),
      session_digest: "unused in review fence test".into(),
      target: worktree::WorktreeTarget {
        worktree: "/fixture/checkout".into(),
        git_common_dir: "/fixture/checkout/.git".into(),
        branch: Some("work".into()),
        head: base.head_sha.clone(),
        base_ref: "refs/heads/dev".into(),
        base_head: base.base_sha.clone(),
        dirty: false,
      },
      remote: "origin".into(),
    };
    let id = Uuid::new_v4();
    let mut view = ProjectReview {
      link,
      epoch: route.epoch,
      revision: 2,
      evidence: Some(base),
      feedback: vec![FeedbackView {
        id,
        author: route.reviewer,
        epoch: route.epoch,
        base_sha: route.base_sha.clone(),
        head_sha: route.head_sha.clone(),
        revision: 2,
        note: "Check the edge case.".into(),
        route_to_worker: true,
        delivery: FeedbackDelivery::Claimed {
          action_id: Uuid::new_v4(),
        },
      }],
    };
    route.verify_review(&view)?;
    route.feedback(&view, id)?;
    view.epoch += 2; // The same commits can return after a different review epoch.
    assert!(route.verify_review(&view).unwrap_err().is::<RouteChanged>());
    route.feedback(&view, id)?; // Historical settlement still addresses that exact note.
    view.feedback[0].route_to_worker = false;
    assert!(route.feedback(&view, id).unwrap_err().is::<RouteChanged>());
    view.feedback[0].route_to_worker = true;
    view.feedback[0].author = Uuid::new_v4();
    assert!(route.feedback(&view, id).unwrap_err().is::<RouteChanged>());
    assert_eq!(action_outcome(ActionStatus::Pending), None);
    assert_eq!(action_outcome(ActionStatus::Unknown), None);
    Ok(())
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
}
