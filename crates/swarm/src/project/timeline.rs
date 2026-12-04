use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::artifacts::DecisionOutcome;
use super::integration_close::IntegrationCompletion;
use super::reviews::ReportedReviewDecision;
use super::{JobObservation, ProjectError, ProjectResult, ReviewEvidence, SharedTarget};

const MAX_EVENTS: usize = 256;

/// Shared activity is ordered by the revision of its committed project mutation.
#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Journal {
  #[serde(default, skip_serializing_if = "Option::is_none")]
  started_after: Option<u64>,
  #[serde(default, skip_serializing_if = "VecDeque::is_empty")]
  events: VecDeque<TimelineEvent>,
  #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
  dropped_through: BTreeMap<String, u64>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(super) struct TimelineBatch {
  pub(super) project_id: Uuid,
  pub(super) task: String,
  pub(super) through_revision: u64,
  /// Earliest cursor that can be used without losing retained task activity.
  pub(super) available_after: u64,
  pub(super) history_gap: bool,
  pub(super) events: Vec<TimelineEvent>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(super) struct TimelineEvent {
  pub(super) revision: u64,
  pub(super) task: String,
  /// Host-detected expiry has no teammate actor.
  pub(super) reported_by: Option<Uuid>,
  #[serde(flatten)]
  pub(super) activity: Activity,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Activity {
  TaskAssigned {
    assignee: String,
  },
  TaskCompleted,
  TaskIntegrationCompleted {
    completion: IntegrationCompletion,
  },
  JobAdmitted {
    job: Uuid,
    provider: String,
    target: SharedTarget,
  },
  JobObserved {
    job: Uuid,
    observation: JobObservation,
  },
  JobReportsStale {
    jobs: Vec<Uuid>,
  },
  JobReportRecovered {
    job: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    observation: Option<JobObservation>,
  },
  BlockerReported {
    blocker: Uuid,
  },
  BlockerResolved {
    blocker: Uuid,
  },
  ReviewUpdated {
    job: Uuid,
    repository: String,
    number: u64,
    epoch: u64,
    evidence: Option<ReviewEvidence>,
  },
  ReviewFeedback {
    job: Uuid,
    pending_feedback: usize,
    feedback_needs_confirmation: usize,
  },
  ReviewDecisionReported {
    report: ReportedReviewDecision,
  },
  ArtifactPublished {
    artifact: Uuid,
  },
  ArtifactDecided {
    artifact: Uuid,
    outcome: DecisionOutcome,
    artifact_revision: u64,
  },
}

impl TimelineBatch {
  pub(super) fn project_legacy(&mut self) {
    self.events.retain_mut(|event| match &mut event.activity {
      Activity::JobReportsStale { .. } | Activity::BlockerReported { .. } | Activity::BlockerResolved { .. } => false,
      Activity::JobReportRecovered { job, observation } => {
        let Some(observation) = observation.take() else {
          return false;
        };
        event.activity = Activity::JobObserved { job: *job, observation };
        true
      }
      _ => true,
    });
  }
}

impl Journal {
  pub(super) fn new(started_after: u64) -> Self {
    Self {
      started_after: Some(started_after),
      ..Self::default()
    }
  }

  pub(super) fn start(&mut self, revision: u64) {
    self.started_after.get_or_insert(revision);
  }

  pub(super) fn record(&mut self, revision: u64, task: String, reported_by: Uuid, activity: Activity) {
    self.append(TimelineEvent {
      revision,
      task,
      reported_by: Some(reported_by),
      activity,
    });
  }

  pub(super) fn record_stale_reports(&mut self, revision: u64, task: String, jobs: Vec<Uuid>) {
    self.append(TimelineEvent {
      revision,
      task,
      reported_by: None,
      activity: Activity::JobReportsStale { jobs },
    });
  }

  fn append(&mut self, event: TimelineEvent) {
    self.start(event.revision.saturating_sub(1));
    self.events.push_back(event);
    while self.events.len() > MAX_EVENTS {
      self.evict_oldest();
    }
  }

  pub(super) fn compact(&mut self, mut excess: u64) -> Result<bool, String> {
    let mut changed = false;
    while let Some(dropped) = self.evict_oldest() {
      changed = true;
      // Estimate the saving without encoding the full state for each event.
      // Storage checks the actual size, including the updated watermarks.
      let bytes = serde_json::to_vec(&dropped).map_err(|error| error.to_string())?;
      excess = excess.saturating_sub(bytes.len() as u64);
      if excess == 0 {
        break;
      }
    }
    Ok(changed)
  }

  fn evict_oldest(&mut self) -> Option<TimelineEvent> {
    let dropped = self.events.pop_front()?;
    self.dropped_through.insert(dropped.task.clone(), dropped.revision);
    Some(dropped)
  }

  pub(super) fn read(
    &self,
    project_id: Uuid,
    task: String,
    through_revision: u64,
    after: Option<u64>,
  ) -> ProjectResult<TimelineBatch> {
    if after.is_some_and(|cursor| cursor > through_revision) {
      return Err(ProjectError::Conflict(
        "Project revision moved backwards; read the task timeline again".into(),
      ));
    }
    let started_after = self.started_after.unwrap_or(through_revision);
    let available_after = self
      .dropped_through
      .get(&task)
      .copied()
      .unwrap_or(started_after)
      .max(started_after);
    let cursor = after.unwrap_or(available_after);
    let events = self
      .events
      .iter()
      .filter(|event| {
        event.task == task && event.revision > cursor.max(available_after) && event.revision <= through_revision
      })
      .cloned()
      .collect();
    Ok(TimelineBatch {
      project_id,
      task,
      through_revision,
      available_after,
      history_gap: cursor < available_after,
      events,
    })
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  const PROJECT: Uuid = Uuid::from_u128(1);
  const MEMBER: Uuid = Uuid::from_u128(2);

  fn assigned() -> Activity {
    Activity::TaskAssigned {
      assignee: "reviewer".into(),
    }
  }

  #[test]
  fn eviction_tracks_the_exact_task_boundary_across_reload() -> anyhow::Result<()> {
    let mut journal = Journal::new(1);
    journal.record(2, "quiet".into(), MEMBER, assigned());
    journal.record(6, "busy".into(), MEMBER, assigned());
    for offset in 0..MAX_EVENTS as u64 - 1 {
      journal.record(7 + offset, "busy".into(), MEMBER, Activity::TaskCompleted);
    }
    let through = 5 + MAX_EVENTS as u64;
    let mut journal: Journal = serde_json::from_slice(&serde_json::to_vec(&journal)?)?;
    let quiet = journal.read(PROJECT, "quiet".into(), through, Some(1)).unwrap();
    assert!(quiet.history_gap);
    assert_eq!(quiet.available_after, 2);
    assert!(quiet.events.is_empty());
    let quiet = journal.read(PROJECT, "quiet".into(), through, Some(2)).unwrap();
    assert!(!quiet.history_gap);

    let busy = journal.read(PROJECT, "busy".into(), through, Some(4)).unwrap();
    assert!(!busy.history_gap);
    assert_eq!(busy.available_after, 1);
    assert_eq!(busy.events.len(), MAX_EVENTS);
    assert_eq!(busy.events.first().map(|event| event.revision), Some(6));

    journal.record(through + 1, "busy".into(), MEMBER, Activity::TaskCompleted);
    let busy = journal.read(PROJECT, "busy".into(), through + 1, Some(5)).unwrap();
    assert!(busy.history_gap);
    assert_eq!(busy.available_after, 6);
    assert_eq!(busy.events.first().map(|event| event.revision), Some(7));
    assert_eq!(busy.events.last().map(|event| event.revision), Some(through + 1));
    Ok(())
  }

  #[test]
  fn sparse_project_revisions_are_valid_cursors() {
    let mut journal = Journal::new(3);
    journal.record(5, "selected".into(), MEMBER, assigned());
    journal.record(7, "other".into(), MEMBER, Activity::TaskCompleted);
    journal.record(11, "selected".into(), MEMBER, Activity::TaskCompleted);

    let batch = journal.read(PROJECT, "selected".into(), 12, Some(8)).unwrap();
    assert_eq!(batch.through_revision, 12);
    assert!(!batch.history_gap);
    assert_eq!(
      batch.events.iter().map(|event| event.revision).collect::<Vec<_>>(),
      vec![11]
    );
    let batch = journal.read(PROJECT, "selected".into(), 12, Some(12)).unwrap();
    assert!(!batch.history_gap);
    assert!(batch.events.is_empty());
    assert!(matches!(
      journal.read(PROJECT, "selected".into(), 12, Some(13)),
      Err(ProjectError::Conflict(_))
    ));
  }

  #[test]
  fn legacy_history_starts_at_the_first_persisted_baseline() -> anyhow::Result<()> {
    let mut journal: Journal = serde_json::from_str("{}")?;
    let legacy = journal.read(PROJECT, "selected".into(), 8, Some(3)).unwrap();
    assert!(legacy.history_gap);
    assert_eq!(legacy.available_after, 8);
    assert!(legacy.events.is_empty());

    journal.start(8);
    journal.start(9);
    journal.record(10, "selected".into(), MEMBER, assigned());
    let batch = journal.read(PROJECT, "selected".into(), 12, Some(8)).unwrap();
    assert!(!batch.history_gap);
    assert_eq!(batch.available_after, 8);
    assert_eq!(batch.events.len(), 1);
    let event = &serde_json::to_value(batch)?["events"][0];
    assert_eq!(event["kind"], "task_assigned");
    assert_eq!(event["assignee"], "reviewer");
    assert_eq!(event["reported_by"], MEMBER.to_string());
    assert!(event.get("activity").is_none());
    Ok(())
  }
}
