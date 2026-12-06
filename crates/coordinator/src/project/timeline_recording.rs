use uuid::Uuid;

use super::timeline::Activity;
use super::{Change, Command, Reply, State};

/// Retain the subject and comparison state needed across the mutation.
/// The reply may contain private details. Project only the fields listed here.
pub(super) enum ActivitySource {
  Task(String, Activity),
  TaskIntegrationCompleted,
  Admission,
  Observation { job: Uuid, changed: bool, was_stale: bool },
  BlockerReported,
  BlockerResolved,
  Review(Uuid),
  Feedback(Uuid, (usize, usize)),
  ReviewDecisionReported,
  ArtifactPublished,
  ArtifactDecided,
}

impl ActivitySource {
  pub(super) fn before(state: &State, command: &Command) -> Option<Self> {
    Some(match command {
      Command::Update {
        change: Change::Add { task, assignee, .. } | Change::Handoff { task, to: assignee, .. },
        ..
      } => Self::Task(
        task.clone(),
        Activity::TaskAssigned {
          assignee: assignee.clone(),
        },
      ),
      Command::Update {
        change: Change::Complete { task, .. },
        ..
      } => Self::Task(task.clone(), Activity::TaskCompleted),
      Command::CompleteIntegrated { .. } => Self::TaskIntegrationCompleted,
      Command::AdmitJob { .. } => Self::Admission,
      Command::ObserveJob { id, observation, .. } => {
        let current = state.jobs.get(id)?.admission.job.observation.as_ref();
        let changed = current != Some(observation);
        let was_stale = state.stale_job_reports.contains(id);
        if !changed && !was_stale {
          return None;
        }
        Self::Observation {
          job: *id,
          changed,
          was_stale,
        }
      }
      Command::ReportBlocker { .. } => Self::BlockerReported,
      Command::ResolveBlocker { .. } => Self::BlockerResolved,
      Command::LinkReview { job, .. } | Command::PublishReview { job, .. } => Self::Review(*job),
      Command::QueueFeedback { job, .. } | Command::ClaimFeedback { job, .. } | Command::FinishFeedback { job, .. } => {
        let review = state.reviews.get(job)?.summary(*job);
        Self::Feedback(*job, (review.pending_feedback, review.feedback_needs_confirmation))
      }
      Command::ReportReviewDecision { .. } => Self::ReviewDecisionReported,
      Command::PublishArtifact { .. } => Self::ArtifactPublished,
      Command::DecideArtifact { .. } => Self::ArtifactDecided,
      _ => return None,
    })
  }

  pub(super) fn after(self, state: &State, reply: &Reply) -> Option<(String, Activity)> {
    Some(match self {
      Self::Task(task, activity) => (task, activity),
      Self::TaskIntegrationCompleted => {
        let Reply::IntegratedCompletion(completion) = reply else {
          return None;
        };
        (
          completion.task.clone(),
          Activity::TaskIntegrationCompleted {
            completion: completion.clone(),
          },
        )
      }
      Self::Admission => {
        let Reply::Job(Some(admission)) = reply else {
          return None;
        };
        let job = &admission.job;
        (
          job.task.clone(),
          Activity::JobAdmitted {
            job: job.id,
            provider: job.provider.clone(),
            target: job.target.clone(),
          },
        )
      }
      Self::Observation {
        job,
        changed,
        was_stale,
      } => {
        let shared = &state.jobs.get(&job)?.admission.job;
        let activity = if was_stale {
          Activity::JobReportRecovered {
            job,
            observation: if changed { shared.observation.clone() } else { None },
          }
        } else {
          Activity::JobObserved {
            job,
            observation: shared.observation.clone()?,
          }
        };
        (shared.task.clone(), activity)
      }
      Self::BlockerReported | Self::BlockerResolved => {
        let Reply::Blocker(blocker) = reply else {
          return None;
        };
        let activity = if matches!(self, Self::BlockerResolved) {
          Activity::BlockerResolved { blocker: blocker.id }
        } else {
          Activity::BlockerReported { blocker: blocker.id }
        };
        (blocker.task.clone(), activity)
      }
      Self::Review(job) => {
        let review = state.reviews.get(&job)?.summary(job);
        (
          state.jobs.get(&job)?.admission.job.task.clone(),
          Activity::ReviewUpdated {
            job,
            repository: review.link.repository,
            number: review.link.number,
            epoch: review.epoch,
            evidence: review.evidence,
          },
        )
      }
      Self::Feedback(job, before) => {
        let review = state.reviews.get(&job)?.summary(job);
        let after = (review.pending_feedback, review.feedback_needs_confirmation);
        if before == after {
          return None;
        }
        (
          state.jobs.get(&job)?.admission.job.task.clone(),
          Activity::ReviewFeedback {
            job,
            pending_feedback: after.0,
            feedback_needs_confirmation: after.1,
          },
        )
      }
      Self::ReviewDecisionReported => {
        let Reply::ReportedReviewDecision(report) = reply else {
          return None;
        };
        (
          state.jobs.get(&report.job)?.admission.job.task.clone(),
          Activity::ReviewDecisionReported { report: report.clone() },
        )
      }
      Self::ArtifactPublished | Self::ArtifactDecided => {
        let Reply::Artifact(Some(artifact)) = reply else {
          return None;
        };
        let summary = &artifact.summary;
        let activity = if matches!(self, Self::ArtifactDecided) {
          Activity::ArtifactDecided {
            artifact: summary.id,
            outcome: summary.latest_decision.as_ref()?.outcome,
            artifact_revision: summary.revision,
          }
        } else {
          Activity::ArtifactPublished { artifact: summary.id }
        };
        (summary.task.clone(), activity)
      }
    })
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::board::Task;
  use crate::project::{
    Credential, JobObservation, JobStatus, MAX_PROJECT_BYTES, ProjectError, SharedTarget, Store, WorktreeStatus,
  };
  use tokn_session_storage::update_private_json;

  #[test]
  fn store_replays_job_transitions_without_heartbeats_or_rejected_observations() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("project.json");
    let store = Store::new(path.clone());
    let owner = Credential::generate(Uuid::new_v4(), Uuid::new_v4());
    let job = Uuid::new_v4();
    let runner = Uuid::new_v4();
    let prompt = "TIMELINE_OMIT_TASK_PROMPT";
    let completion_note = "TIMELINE_OMIT_COMPLETION_NOTE";
    store.init(
      &owner,
      "owner",
      "Synthetic timeline fixture.".into(),
      vec![Task::new("other", "owner", "Other task.")?],
    )?;
    let update = |revision, change| Command::Update {
      expected_revision: revision,
      change,
    };
    store
      .command(
        Some(&owner),
        update(
          1,
          Change::Add {
            task: "selected".into(),
            assignee: "owner".into(),
            prompt: prompt.into(),
          },
        ),
      )
      .unwrap();

    let target = SharedTarget {
      repository: Some("fixture-org/fixture-repo".into()),
      branch: Some("feature".into()),
      head: "a".repeat(40),
      base_ref: "refs/heads/dev".into(),
      base_head: "b".repeat(40),
      dirty: false,
    };
    let admission = store
      .command(
        Some(&owner),
        Command::AdmitJob {
          id: job,
          runner_id: runner,
          task: "selected".into(),
          expected_revision: 2,
          provider: "grok".into(),
          target: target.clone(),
          preparation_revision: None,
        },
      )
      .unwrap();
    assert!(matches!(admission, Reply::Job(Some(ref admission)) if admission.runner_id == runner));

    let running = JobObservation {
      status: JobStatus::Running,
      worktree: WorktreeStatus::Clean,
      needs_input: false,
      has_session: true,
      head: Some(target.head.clone()),
    };
    let stopped = JobObservation {
      status: JobStatus::Stopped,
      ..running.clone()
    };
    let observe = |revision, observation| Command::ObserveJob {
      id: job,
      expected_revision: revision,
      observation,
    };
    assert!(matches!(
      store.command(Some(&owner), observe(1, running.clone())),
      Ok(Reply::Observed { revision: 2, .. })
    ));
    assert!(matches!(
      store.command(Some(&owner), observe(2, running.clone())),
      Ok(Reply::Observed { revision: 3, .. })
    ));
    assert!(matches!(
      store.command(Some(&owner), observe(2, stopped.clone())),
      Err(ProjectError::Conflict(_))
    ));
    store
      .command(
        Some(&owner),
        update(
          2,
          Change::Complete {
            task: "other".into(),
            note: completion_note.into(),
          },
        ),
      )
      .unwrap();
    assert!(matches!(
      store.command(Some(&owner), observe(3, stopped.clone())),
      Ok(Reply::Observed { revision: 4, .. })
    ));

    drop(store);
    let reopened = Store::new(path);
    let timeline = |task: &str, after| {
      let Reply::Timeline(batch) = reopened
        .command(
          Some(&owner),
          Command::Timeline {
            task: task.into(),
            after,
          },
        )
        .unwrap()
      else {
        panic!("expected task timeline");
      };
      batch
    };
    let batch = timeline("selected", Some(2));
    assert_eq!(batch.project_id, owner.project_id);
    assert_eq!(batch.task, "selected");
    assert_eq!(batch.through_revision, 7);
    assert!(!batch.history_gap);
    assert!(
      batch
        .events
        .iter()
        .all(|event| event.task == "selected" && event.reported_by == Some(owner.member_id))
    );
    assert_eq!(
      batch
        .events
        .iter()
        .map(|event| (event.revision, event.activity.clone()))
        .collect::<Vec<_>>(),
      vec![
        (
          3,
          Activity::JobAdmitted {
            job,
            provider: "grok".into(),
            target
          }
        ),
        (
          4,
          Activity::JobObserved {
            job,
            observation: running
          }
        ),
        (
          7,
          Activity::JobObserved {
            job,
            observation: stopped.clone()
          }
        ),
      ]
    );
    assert_eq!(timeline("selected", Some(4)).events.as_slice(), &batch.events[2..]);
    let other = timeline("other", Some(5));
    assert_eq!(other.events.len(), 1);
    assert_eq!(other.events[0].revision, 6);
    assert_eq!(other.events[0].activity, Activity::TaskCompleted);
    let serialized = serde_json::to_string(&(batch, other))?;
    for private in [runner.to_string(), prompt.into(), completion_note.into()] {
      assert!(!serialized.contains(&private), "unexpected private timeline value");
    }

    // Simulate a nearly full store without building hundreds of fixtures.
    update_private_json(&reopened.path, MAX_PROJECT_BYTES, |state: Option<State>| {
      let mut state = state.unwrap();
      let bytes = serde_json::to_vec_pretty(&state).map_err(|error| error.to_string())?;
      state
        .brief
        .push_str(&"x".repeat(MAX_PROJECT_BYTES as usize - bytes.len() - 16));
      Ok(state)
    })
    .map_err(anyhow::Error::msg)?;
    let paused = JobObservation {
      needs_input: true,
      ..stopped
    };
    assert!(matches!(
      reopened.command(Some(&owner), observe(4, paused.clone())),
      Ok(Reply::Observed { revision: 5, .. })
    ));
    let selected = timeline("selected", Some(2));
    assert!(selected.history_gap);
    assert_eq!(selected.available_after, 3);
    assert_eq!(selected.through_revision, 8);
    assert_eq!(
      selected.events.last().unwrap().activity,
      Activity::JobObserved {
        job,
        observation: paused
      }
    );
    assert!(!timeline("other", Some(2)).history_gap);
    Ok(())
  }
}
