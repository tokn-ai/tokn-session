use std::{
  io::{self, Write},
  path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use tokn_session_storage::{read_private_json, update_private_json};
use uuid::Uuid;

use crate::{
  managed::{ActionStatus, Delivery, Receipt, follow_up_fingerprints},
  runs::{Run, absolute_destination},
};

use super::super::{Command, cli, follow_up::session_identity, local_job::LocalJobs};
use super::{
  DeliveryOutcome, FeedbackDelivery, FeedbackView, ProjectReview, ReviewJobs, SharedReviewLink, action_outcome,
  feedback_daemon, feedback_prompt, find_feedback, verify_delivery,
};

#[cfg(test)]
mod tests;

const VERSION: u32 = 1;
const MAX_RECORD_BYTES: u64 = 4 * 1024;
// Manual delivery uses the runtime's existing default. An explicit prompt has a different receipt fingerprint.
const DELIVERY: Option<Delivery> = None;

#[derive(Clone, Copy, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Scope {
  project: Uuid,
  owner: Uuid,
  runner: Uuid,
  job: Uuid,
  feedback: Uuid,
}

#[derive(Clone, Copy, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
  Prepared,
  MayHaveSubmitted,
  Delivered,
  NotSent,
}

#[derive(Clone, Copy, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Attempt {
  version: u32,
  scope: Scope,
  action_id: Uuid,
  claim_revision: u64,
  worker: [u8; 32],
  feedback: [u8; 32],
  session: [u8; 32],
  input: [u8; 32],
  #[serde(default, skip_serializing_if = "Option::is_none")]
  daemon_input: Option<[u8; 32]>,
  phase: Phase,
}

struct AttemptFile {
  path: PathBuf,
  scope: Scope,
}

impl ReviewJobs<'_> {
  pub(in crate::project) async fn deliver(
    &self,
    local: &LocalJobs<'_>,
    root: &Path,
    job: Uuid,
    id: Uuid,
    remote: &str,
  ) -> Result<FeedbackView> {
    let _lease = local.runs.feedback_lock(job)?;
    let (admission, run) = local.reader().load(job).await?;
    let view = self.current(job).await?;
    let feedback = find_feedback(&view, id)?;
    ensure!(
      matches!(
        feedback.delivery,
        FeedbackDelivery::Pending | FeedbackDelivery::NotSent { .. }
      ),
      "Inspect the current delivery and use recover-feedback for an outstanding action before retrying"
    );
    let (_, receipt) = feedback_daemon(&run).await?;
    verify_delivery(&view, feedback, &run, remote).await?;
    let files = AttemptFile::new(root, Scope::new(local, admission.runner_id, job, id))?;
    let prompt = feedback_prompt(&view.link, feedback);
    let mut attempt = files.prepare(&run, &receipt, &view.link, feedback, &prompt)?;
    let action_id = attempt.action_id;
    let recovery = || recovery_command(job, id, action_id);
    writeln!(
      io::stderr().lock(),
      "Feedback delivery action {}\n{}",
      action_id,
      recovery(),
    )?;
    let claimed = self
      .claim_manual(&view, feedback, &attempt)
      .await
      .with_context(recovery)?;

    let verified = async {
      let latest = self.current(job).await?;
      ensure!(
        latest.link == view.link && find_feedback(&latest, id)? == &claimed,
        "The review or feedback claim changed before delivery"
      );
      let (admission, run) = local.reader().load(job).await?;
      attempt.verify_worker(Scope::new(local, admission.runner_id, job, id), &run)?;
      let (daemon, receipt) = feedback_daemon(&run).await?;
      attempt.verify_session(&receipt)?;
      verify_delivery(&latest, &claimed, &run, remote).await?;
      Ok::<_, anyhow::Error>((daemon, receipt))
    }
    .await;
    let (daemon, receipt) = match verified {
      Ok(verified) => verified,
      Err(error) => {
        files
          .remember(&mut attempt, DeliveryOutcome::NotSent)
          .with_context(recovery)?;
        self
          .report_manual(&attempt, &claimed, DeliveryOutcome::NotSent)
          .await
          .with_context(recovery)?;
        return Err(error);
      }
    };
    // A crash from this point on cannot prove non-delivery without a native receipt.
    files
      .set_phase(&mut attempt, Phase::MayHaveSubmitted)
      .with_context(recovery)?;
    let outcome = daemon
      .send(&receipt, action_id, &prompt, DELIVERY)
      .await
      .ok()
      .and_then(|result| action_outcome(result.status));
    if let Some(outcome) = outcome {
      files.remember(&mut attempt, outcome).with_context(recovery)?;
    }
    self
      .report_manual(&attempt, &claimed, outcome.unwrap_or(DeliveryOutcome::Uncertain))
      .await
      .with_context(recovery)
  }

  pub(in crate::project) async fn recover_manual(
    &self,
    local: &LocalJobs<'_>,
    root: &Path,
    job: Uuid,
    id: Uuid,
    action_id: Uuid,
  ) -> Result<FeedbackView> {
    let _lease = local.runs.feedback_lock(job)?;
    let (admission, run) = local.reader().load(job).await?;
    let scope = Scope::new(local, admission.runner_id, job, id);
    let files = AttemptFile::new(root, scope)?;
    let mut attempt = files.read()?.filter(|attempt| attempt.action_id == action_id).context(
      "No private manual delivery matches this action. Inspect the original worker before using reconcile-feedback.",
    )?;
    attempt.verify_worker(scope, &run)?;
    let view = self.current(job).await?;
    let feedback = find_feedback(&view, id)?;
    attempt.verify_feedback(&view.link, feedback)?;
    match feedback.delivery {
      FeedbackDelivery::Delivered { action_id: current } | FeedbackDelivery::NotSent { action_id: current }
        if current == action_id && feedback.revision > attempt.claim_revision =>
      {
        attempt.confirm_shared_outcome(feedback.delivery)?;
        return Ok(feedback.clone());
      }
      FeedbackDelivery::Claimed { action_id: current }
        if current == action_id && attempt.claim_revision.checked_add(1) == Some(feedback.revision) => {}
      FeedbackDelivery::Uncertain { action_id: current }
        if current == action_id && attempt.phase != Phase::Prepared && feedback.revision > attempt.claim_revision => {}
      _ if attempt.phase == Phase::Prepared && feedback.revision == attempt.claim_revision => {
        anyhow::bail!(
          "The project has not confirmed this feedback claim. Retry deliver-feedback to continue this action."
        )
      }
      _ => anyhow::bail!("The shared feedback no longer matches this delivery action"),
    }

    // The saved dispatch binding remains verifiable after the live checkout or PR moves.
    let outcome = attempt
      .recover_outcome(async |id, fingerprint| {
        let (daemon, receipt) = feedback_daemon(&run).await?;
        attempt.verify_session(&receipt)?;
        Ok(daemon.lookup_input_receipt(&receipt, id, fingerprint).await?.status)
      })
      .await?;
    let Some(outcome) = outcome else {
      return Ok(feedback.clone());
    };
    files.remember(&mut attempt, outcome)?;
    self.report_manual(&attempt, feedback, outcome).await
  }

  async fn claim_manual(
    &self,
    view: &ProjectReview,
    feedback: &FeedbackView,
    attempt: &Attempt,
  ) -> Result<FeedbackView> {
    let expected = FeedbackView {
      revision: feedback.revision.checked_add(1).context("Invalid feedback revision")?,
      delivery: FeedbackDelivery::Claimed {
        action_id: attempt.action_id,
      },
      ..feedback.clone()
    };
    let job = attempt.scope.job;
    let error = match self
      .command_feedback(Command::ClaimFeedback {
        job,
        id: feedback.id,
        expected_revision: attempt.claim_revision,
        action_id: attempt.action_id,
        automatic_reviewer: None,
      })
      .await
    {
      Ok(claimed) if claimed == expected => return Ok(claimed),
      Ok(_) => anyhow!("The project host returned a different feedback claim"),
      Err(error) => error,
    };
    if let Ok(latest) = self.current(job).await
      && latest.link == view.link
      && find_feedback(&latest, feedback.id).is_ok_and(|claimed| claimed == &expected)
    {
      return Ok(expected);
    }
    // Keep the prepared action while the host may still be committing the claim.
    Err(error)
  }

  async fn report_manual(
    &self,
    attempt: &Attempt,
    feedback: &FeedbackView,
    outcome: DeliveryOutcome,
  ) -> Result<FeedbackView> {
    let action_id = attempt.action_id;
    let reported = self.finish(attempt.scope.job, feedback, action_id, outcome).await?;
    let expected = match outcome {
      DeliveryOutcome::Delivered => FeedbackDelivery::Delivered { action_id },
      DeliveryOutcome::NotSent => FeedbackDelivery::NotSent { action_id },
      DeliveryOutcome::Uncertain => FeedbackDelivery::Uncertain { action_id },
    };
    ensure!(
      reported
        == (FeedbackView {
          delivery: expected,
          revision: reported.revision,
          ..feedback.clone()
        })
        && reported.revision > feedback.revision,
      "The project host did not confirm the expected feedback delivery outcome"
    );
    Ok(reported)
  }
}

impl Scope {
  fn new(local: &LocalJobs<'_>, runner: Uuid, job: Uuid, feedback: Uuid) -> Self {
    let (project, owner) = local.profile_ids();
    Self {
      project,
      owner,
      runner,
      job,
      feedback,
    }
  }
}

impl AttemptFile {
  fn new(root: &Path, scope: Scope) -> Result<Self> {
    let directory = cli::private_path(root)?
      .join("feedback-delivery")
      .join(scope.project.to_string())
      .join(scope.owner.to_string())
      .join(scope.job.to_string());
    ensure!(
      absolute_destination(&directory)? == directory,
      "The private feedback delivery directory must not be redirected"
    );
    Ok(Self {
      path: directory.join(format!("{}.json", scope.feedback)),
      scope,
    })
  }

  fn read(&self) -> Result<Option<Attempt>> {
    let saved: Option<Attempt> = read_private_json(&self.path, MAX_RECORD_BYTES).map_err(anyhow::Error::msg)?;
    ensure!(
      saved
        .is_none_or(|attempt| attempt.version == VERSION && attempt.scope == self.scope && !attempt.action_id.is_nil()),
      "The private feedback delivery record does not match this project runner and action"
    );
    Ok(saved)
  }

  fn prepare(
    &self,
    run: &Run,
    receipt: &Receipt,
    link: &SharedReviewLink,
    feedback: &FeedbackView,
    prompt: &str,
  ) -> Result<Attempt> {
    let previous = self.read()?;
    ensure!(
      previous.is_none_or(|attempt| attempt.phase != Phase::Delivered),
      "The saved native receipt confirms delivery. Recover that action before attempting delivery again."
    );
    let repeating = previous.filter(|attempt| attempt.claim_revision == feedback.revision);
    let action_id = repeating.map_or_else(Uuid::new_v4, |attempt| attempt.action_id);
    let fingerprints = follow_up_fingerprints(action_id, prompt, DELIVERY)?;
    let attempt = Attempt {
      version: VERSION,
      scope: self.scope,
      action_id,
      claim_revision: feedback.revision,
      worker: worker_identity(run)?,
      feedback: feedback_identity(link, feedback)?,
      session: session_identity(receipt)?,
      input: fingerprints.intent,
      daemon_input: Some(fingerprints.daemon),
      phase: Phase::Prepared,
    };
    if let Some(repeating) = repeating {
      ensure!(
        Attempt {
          daemon_input: repeating.daemon_input.or(attempt.daemon_input),
          ..repeating
        } == attempt,
        "The saved feedback delivery changed before the claim was confirmed"
      );
      if repeating.daemon_input.is_none() {
        // Only an exact, still-prepared legacy attempt can adopt a new digest.
        self.save(Some(&repeating), &attempt)?;
      }
      return Ok(attempt);
    }
    ensure!(
      previous.is_none_or(|saved| saved.claim_revision < feedback.revision),
      "The project returned an older feedback revision than the saved delivery"
    );
    self.save(previous.as_ref(), &attempt)?;
    Ok(attempt)
  }

  fn set_phase(&self, attempt: &mut Attempt, phase: Phase) -> Result<()> {
    if attempt.phase != phase {
      ensure!(
        matches!(
          (attempt.phase, phase),
          (Phase::Prepared, Phase::MayHaveSubmitted | Phase::NotSent)
            | (Phase::MayHaveSubmitted, Phase::Delivered | Phase::NotSent)
        ),
        "The requested feedback phase conflicts with the saved delivery"
      );
      let next = Attempt { phase, ..*attempt };
      self.save(Some(attempt), &next)?;
      *attempt = next;
    }
    Ok(())
  }

  fn remember(&self, attempt: &mut Attempt, outcome: DeliveryOutcome) -> Result<()> {
    let phase = match outcome {
      DeliveryOutcome::Delivered => Phase::Delivered,
      DeliveryOutcome::NotSent => Phase::NotSent,
      DeliveryOutcome::Uncertain => anyhow::bail!("An unconfirmed feedback outcome cannot be recorded as settled"),
    };
    self.set_phase(attempt, phase)
  }

  fn save(&self, previous: Option<&Attempt>, attempt: &Attempt) -> Result<()> {
    update_private_json(&self.path, MAX_RECORD_BYTES, |current: Option<Attempt>| {
      if current.as_ref() != previous {
        return Err("The private feedback delivery record changed during this operation".into());
      }
      Ok(*attempt)
    })
    .map(|_| ())
    .map_err(anyhow::Error::msg)
  }
}

impl Attempt {
  fn confirm_shared_outcome(&self, delivery: FeedbackDelivery) -> Result<()> {
    ensure!(
      !matches!(
        (self.phase, delivery),
        (Phase::Delivered, FeedbackDelivery::NotSent { .. }) | (Phase::NotSent, FeedbackDelivery::Delivered { .. })
      ),
      "The project reports a different outcome from the saved native delivery result"
    );
    Ok(())
  }

  fn verify_worker(&self, scope: Scope, run: &Run) -> Result<()> {
    ensure!(
      self.scope == scope && self.worker == worker_identity(run)?,
      "The saved feedback delivery belongs to a different job or checkout binding"
    );
    Ok(())
  }

  fn verify_feedback(&self, link: &SharedReviewLink, item: &FeedbackView) -> Result<()> {
    ensure!(
      self.feedback == feedback_identity(link, item)?,
      "The saved delivery belongs to a different review or feedback item"
    );
    Ok(())
  }

  fn verify_session(&self, receipt: &Receipt) -> Result<()> {
    ensure!(
      self.session == session_identity(receipt)?,
      "The saved feedback delivery belongs to a different native worker session"
    );
    Ok(())
  }

  async fn recover_outcome(
    &self,
    lookup: impl AsyncFnOnce(Uuid, [u8; 32]) -> Result<ActionStatus>,
  ) -> Result<Option<DeliveryOutcome>> {
    match self.phase {
      Phase::Prepared | Phase::NotSent => Ok(Some(DeliveryOutcome::NotSent)),
      Phase::Delivered => Ok(Some(DeliveryOutcome::Delivered)),
      Phase::MayHaveSubmitted => Ok(action_outcome(
        lookup(self.action_id, self.daemon_input.unwrap_or(self.input)).await?,
      )),
    }
  }
}

fn worker_identity(run: &Run) -> Result<[u8; 32]> {
  let binding = run
    .managed
    .as_ref()
    .context("The original managed worker is unavailable")?;
  let exact = serde_json::to_vec(&(
    &run.task_id,
    binding.request_id,
    binding.daemon_request_id,
    &binding.provider,
    &binding.target,
  ))?;
  Ok(blake3::derive_key("tokn swarm manual feedback worker v1", &exact))
}

fn feedback_identity(link: &SharedReviewLink, item: &FeedbackView) -> Result<[u8; 32]> {
  let exact = serde_json::to_vec(&(
    link,
    item.id,
    item.author,
    item.epoch,
    &item.base_sha,
    &item.head_sha,
    &item.note,
    item.route_to_worker,
  ))?;
  Ok(blake3::derive_key("tokn swarm manual feedback review v1", &exact))
}

fn recovery_command(job: Uuid, id: Uuid, action: Uuid) -> String {
  format!("To check this action, run project recover-feedback {job} {id} --action-id {action} on the original runner")
}
