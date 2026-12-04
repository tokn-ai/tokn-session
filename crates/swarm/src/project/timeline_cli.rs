use std::time::Duration;

use anyhow::{Result, bail, ensure};
use uuid::Uuid;

use crate::{print_json, print_json_line, print_line};

use super::timeline::{Activity, TimelineBatch};
use super::transport::{Client, retryable_project_read};
use super::{Command, Credential, JobObservation, Reply};

const RETRY_INITIAL: Duration = Duration::from_millis(250);
const RETRY_MAX: Duration = Duration::from_secs(5);

pub(super) async fn read(
  client: &Client,
  credential: &Credential,
  task: &str,
  after: Option<u64>,
  json: bool,
) -> Result<()> {
  let batch = load(client, credential, task, after).await?;
  validate(&batch, credential, task, after)?;
  if json { print_json(&batch) } else { display(&batch) }
}

pub(super) async fn watch(
  client: &Client,
  credential: &Credential,
  task: &str,
  after: Option<u64>,
  json: bool,
) -> Result<()> {
  let mut cursor = after;
  let mut initial = true;
  let mut retry = RETRY_INITIAL;
  loop {
    let update = if initial {
      load(client, credential, task, cursor).await.map(Some)
    } else {
      let revision = cursor.expect("a timeline batch established the watch cursor");
      client.watch_timeline(credential, task, revision).await
    };
    match update {
      Ok(batch) => {
        retry = RETRY_INITIAL;
        if let Some(batch) = batch {
          validate(&batch, credential, task, cursor)?;
          ensure!(
            initial || Some(batch.through_revision) > cursor,
            "The project host did not advance the timeline watch"
          );
          if initial || batch.history_gap || !batch.events.is_empty() {
            if json {
              print_json_line(&batch)?;
            } else {
              display(&batch)?;
            }
          }
          cursor = Some(batch.through_revision);
          initial = false;
        }
      }
      Err(error) if retryable_project_read(&error) => {
        tokio::time::sleep(retry).await;
        retry = (retry * 2).min(RETRY_MAX);
      }
      Err(error) => return Err(error),
    }
  }
}

async fn load(client: &Client, credential: &Credential, task: &str, after: Option<u64>) -> Result<TimelineBatch> {
  let command = Command::Timeline {
    task: task.to_owned(),
    after,
  };
  let Reply::Timeline(batch) = client.command(Some(credential), command).await? else {
    bail!("Unexpected timeline response from the Swarm project host");
  };
  Ok(batch)
}

fn validate(batch: &TimelineBatch, credential: &Credential, task: &str, after: Option<u64>) -> Result<()> {
  ensure!(
    batch.project_id == credential.project_id
      && batch.task == task
      && after.is_none_or(|cursor| batch.through_revision >= cursor),
    "The project host returned a timeline for a different task or cursor"
  );
  Ok(())
}

fn display(batch: &TimelineBatch) -> Result<()> {
  print_line(format_args!(
    "Task {}  through revision {}",
    batch.task, batch.through_revision
  ))?;
  if batch.history_gap || batch.available_after > 1 {
    print_line(format_args!(
      "Retained history starts after revision {}",
      batch.available_after
    ))?;
  }
  for event in &batch.events {
    let line = match &event.activity {
      Activity::TaskAssigned { assignee } => format!("Assigned to {assignee}"),
      Activity::TaskCompleted => "Task completed".to_owned(),
      Activity::TaskIntegrationCompleted { completion } => format!(
        "{} completed the task  PR {} #{}  merged as {}  job {}  review epoch {}  base {}  head {}",
        completion.completed_by_name,
        completion.link.repository,
        completion.link.number,
        completion.integration.merge_commit,
        completion.integration.job,
        completion.integration.epoch,
        completion.integration.base_sha,
        completion.integration.head_sha,
      ),
      Activity::JobAdmitted { job, provider, target } => format!(
        "Admitted {provider} job {job}  {}  {} at {}  base {} at {}",
        target.repository.as_deref().unwrap_or("local repository"),
        target.branch.as_deref().unwrap_or("detached"),
        target.head,
        target.base_ref,
        target.base_head,
      ),
      Activity::JobObserved { job, observation } => observed_job(*job, observation),
      Activity::JobReportsStale { jobs } => {
        let jobs = jobs.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ");
        format!("Project host detected stale worker reports  jobs {jobs}")
      }
      Activity::JobReportRecovered { job, observation } => {
        if let Some(observation) = observation {
          format!("Worker report recovered  {}", observed_job(*job, observation))
        } else {
          format!("Worker report recovered  job {job}")
        }
      }
      Activity::ReviewUpdated {
        job,
        repository,
        number,
        epoch,
        evidence,
      } => {
        let mut line = format!("PR {repository}#{number}  job {job}  review epoch {epoch}");
        if let Some(evidence) = evidence {
          line.push_str(&format!(
            "  CI {:?}  base {}  head {}",
            evidence.ci, evidence.base_sha, evidence.head_sha
          ));
          if let Some(merge_commit) = &evidence.merge_commit {
            line.push_str(&format!("  merged as {merge_commit}"));
          } else if !evidence.open {
            line.push_str("  closed");
          } else if evidence.draft {
            line.push_str("  draft");
          }
        } else {
          line.push_str("  linked");
        }
        line
      }
      Activity::ReviewFeedback {
        job,
        pending_feedback,
        feedback_needs_confirmation,
      } => format!("Job {job} feedback  {pending_feedback} pending  {feedback_needs_confirmation} need confirmation"),
      Activity::ReviewDecisionReported { report } => {
        format!(
          "{} reported {} for job {}  review epoch {}  base {}  head {}",
          report.reported_by_name,
          report.decision.label(),
          report.job,
          report.epoch,
          report.base_sha,
          report.head_sha,
        )
      }
      Activity::ArtifactPublished { artifact } => format!("Shared artifact {artifact}"),
      Activity::ArtifactDecided {
        artifact,
        outcome,
        artifact_revision,
      } => format!("Artifact {artifact} revision {artifact_revision}  {outcome:?}"),
      Activity::BlockerReported { blocker } | Activity::BlockerResolved { blocker } => {
        let action = if matches!(&event.activity, Activity::BlockerReported { .. }) {
          "Reported"
        } else {
          "Resolved"
        };
        let actor = event
          .reported_by
          .map(|member| format!("  by {member}"))
          .unwrap_or_default();
        format!("{action} blocker {blocker}{actor}")
      }
    };
    print_line(format_args!("{}  {}", event.revision, crate::terminal_text(&line)))?;
    if let Activity::ReviewUpdated {
      evidence: Some(evidence),
      ..
    } = &event.activity
    {
      super::cli::display_failure_diagnostics(evidence.failure_diagnostics.as_ref())?;
    }
  }
  Ok(())
}

fn observed_job(job: Uuid, observation: &JobObservation) -> String {
  let mut line = format!(
    "Job {job}  {:?}  worktree {:?}",
    observation.status, observation.worktree
  );
  if let Some(head) = &observation.head {
    line.push_str(&format!("  HEAD {head}"));
  }
  if observation.needs_input {
    line.push_str("  needs input");
  }
  line
}
