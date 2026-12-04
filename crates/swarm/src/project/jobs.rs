use std::collections::BTreeMap;

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::board::{Task, validate_slug};

use super::{Access, Member, ProjectError, ProjectResult, State, invalid, unix_time, unknown_task};

const MAX_JOBS: usize = 128;
const MAX_REF_BYTES: usize = 1024;
pub(super) const REPORT_TIMEOUT_SECONDS: u64 = 45;

/// Git anchors the operator has selected to share with the project.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SharedTarget {
  pub(crate) repository: Option<String>,
  pub(crate) branch: Option<String>,
  pub(crate) head: String,
  pub(crate) base_ref: String,
  pub(crate) base_head: String,
  pub(crate) dirty: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct JobAdmission {
  pub(crate) job: SharedJob,
  pub(crate) runner_id: Uuid,
  pub(crate) task: Task,
  pub(crate) brief: String,
  #[serde(default)]
  pub(crate) task_closed: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SharedJob {
  pub(crate) id: Uuid,
  pub(crate) task: String,
  pub(crate) owner: Uuid,
  pub(crate) provider: String,
  pub(crate) target: SharedTarget,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub(crate) preparation_revision: Option<u64>,
  pub(crate) revision: u64,
  pub(crate) observed_at: Option<u64>,
  pub(crate) observation: Option<JobObservation>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct JobObservation {
  pub(crate) status: JobStatus,
  pub(crate) worktree: WorktreeStatus,
  pub(crate) needs_input: bool,
  pub(crate) has_session: bool,
  #[serde(default)]
  pub(crate) head: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum JobStatus {
  Starting,
  Running,
  Idle,
  Stopping,
  Stopped,
  Failed,
  Unavailable,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WorktreeStatus {
  Clean,
  Dirty,
  Changed,
  Missing,
  Unavailable,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredJob {
  pub(super) admission: JobAdmission,
  board_revision: u64,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  first_report_deadline: Option<u64>,
}

pub(super) struct Admit {
  pub(super) id: Uuid,
  pub(super) runner_id: Uuid,
  pub(super) task: String,
  pub(super) expected_revision: u64,
  pub(super) provider: String,
  pub(super) target: SharedTarget,
  pub(super) preparation_revision: Option<u64>,
}

impl SharedTarget {
  pub(crate) fn validate(&self) -> Result<()> {
    if let Some(repository) = &self.repository {
      crate::forge::validate_repository(repository)?;
    }
    ensure!(
      self.branch.as_deref().is_none_or(valid_ref_tail),
      "Invalid shared checkout branch"
    );
    let base = self.base_ref.strip_prefix("refs/heads/").or_else(|| {
      self
        .base_ref
        .strip_prefix("refs/remotes/")
        .filter(|base| base.contains('/'))
    });
    ensure!(base.is_some_and(valid_ref_tail), "Invalid shared base ref");
    ensure!(
      matches!(self.head.len(), 40 | 64)
        && valid_head(&self.head, self.head.len())
        && valid_head(&self.base_head, self.head.len()),
      "Shared target must use full Git commit IDs"
    );
    Ok(())
  }
}

fn valid_head(head: &str, width: usize) -> bool {
  head.len() == width && head.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn valid_ref_tail(value: &str) -> bool {
  value.len() <= MAX_REF_BYTES
    && !matches!(value, "HEAD" | "@")
    && !value.starts_with('-')
    && !value.ends_with('.')
    && !value.contains("..")
    && !value.contains("@{")
    && value
      .bytes()
      .all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\'))
    && value
      .split('/')
      .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"))
}

impl State {
  pub(super) fn needs_job_report_sweep(&self, now: u64) -> bool {
    self.expired_job_reports(now).next().is_some()
      || self
        .jobs
        .values()
        .any(|record| record.needs_first_report_deadline(&self.tasks, &self.members))
  }

  pub(super) fn backfill_first_report_deadlines(&mut self, now: u64) -> bool {
    let mut backfilled = false;
    for record in self.jobs.values_mut() {
      if record.needs_first_report_deadline(&self.tasks, &self.members) {
        record.first_report_deadline = Some(first_report_deadline(now));
        backfilled = true;
      }
    }
    backfilled
  }

  pub(super) fn expired_job_reports(&self, now: u64) -> impl Iterator<Item = &SharedJob> + '_ {
    self.jobs.values().filter_map(move |record| {
      let job = &record.admission.job;
      if self.stale_job_reports.contains(&job.id) {
        return None;
      }
      let expired = match &job.observation {
        None => {
          record.expects_first_report(&self.tasks, &self.members)
            && record.first_report_deadline.is_some_and(|deadline| now >= deadline)
        }
        Some(observation) => {
          // The publisher stops after a terminal sample, or when a completed task is idle.
          let expects_report = match observation.status {
            JobStatus::Stopped | JobStatus::Failed => false,
            JobStatus::Idle => !self.tasks.get(&job.task).is_some_and(completed),
            JobStatus::Starting | JobStatus::Running | JobStatus::Stopping | JobStatus::Unavailable => true,
          };
          expects_report && now.saturating_sub(job.observed_at?) >= REPORT_TIMEOUT_SECONDS
        }
      };
      expired.then_some(job)
    })
  }

  pub(super) fn job(&self, id: Uuid, owner: Uuid) -> ProjectResult<Option<JobAdmission>> {
    let Some(record) = self.jobs.get(&id) else {
      return Ok(None);
    };
    record.check_owner(owner)?;
    Ok(Some(self.current_admission(record)))
  }

  pub(super) fn admit_job(&mut self, owner: Uuid, actor: &str, request: Admit) -> ProjectResult<JobAdmission> {
    let Admit {
      id,
      runner_id,
      task,
      expected_revision,
      provider,
      target,
      preparation_revision,
    } = request;
    if let Some(existing) = self.jobs.get(&id) {
      existing.check_owner(owner)?;
      let job = &existing.admission.job;
      if existing.board_revision == expected_revision
        && existing.admission.runner_id == runner_id
        && job.task == task
        && job.provider == provider
        && job.target == target
        && job.preparation_revision == preparation_revision
      {
        return Ok(self.current_admission(existing));
      }
      return Err(ProjectError::Conflict(
        "Job ID already belongs to a different admission".into(),
      ));
    }
    if id.is_nil() || runner_id.is_nil() {
      return Err(ProjectError::Invalid("Invalid project job or runner ID".into()));
    }
    if !matches!(
      provider.as_str(),
      "codex" | "pi" | "opencode" | "zcode" | "qoder" | "grok" | "dsh"
    ) {
      return Err(ProjectError::Invalid("Unsupported managed job provider".into()));
    }
    validate_slug(&task).map_err(invalid)?;
    target.validate().map_err(invalid)?;
    self.check_board_revision(expected_revision)?;
    let task_snapshot = self.tasks.get(&task).ok_or_else(unknown_task)?;
    if task_snapshot.assignee != actor {
      return Err(ProjectError::Forbidden);
    }
    if task_snapshot.completion.is_some() {
      return Err(ProjectError::Conflict("This project task is already complete".into()));
    }
    if self.jobs.len() >= MAX_JOBS {
      return Err(ProjectError::Conflict("Project reached its job limit".into()));
    }
    let first_report_deadline = first_report_deadline(unix_time()?);
    let admission = JobAdmission {
      job: SharedJob {
        id,
        task,
        owner,
        provider,
        target,
        preparation_revision,
        revision: 1,
        observed_at: None,
        observation: None,
      },
      runner_id,
      task: task_snapshot.clone(),
      brief: self.brief.clone(),
      task_closed: false,
    };
    if let Some(revision) = preparation_revision {
      self.link_prepared_worktree(&admission.job.task, owner, revision, &admission.job.target, id)?;
    }
    self.jobs.insert(
      id,
      StoredJob {
        admission: admission.clone(),
        board_revision: expected_revision,
        first_report_deadline: Some(first_report_deadline),
      },
    );
    self.advance_activity();
    Ok(admission)
  }

  pub(super) fn observe_job(
    &mut self,
    owner: Uuid,
    id: Uuid,
    expected_revision: u64,
    observation: JobObservation,
  ) -> ProjectResult<(u64, bool)> {
    let record = self.jobs.get_mut(&id).ok_or_else(unknown_job)?;
    record.check_owner(owner)?;
    let job = &mut record.admission.job;
    if job.revision != expected_revision {
      return Err(ProjectError::Conflict(
        "Job changed. Read the current job revision and retry".into(),
      ));
    }
    if observation
      .head
      .as_ref()
      .is_some_and(|head| !valid_head(head, job.target.head.len()))
    {
      return Err(ProjectError::Invalid(
        "Observed head must be a full Git commit ID matching the target".into(),
      ));
    }
    job.observed_at = Some(unix_time()?);
    job.observation = Some(observation);
    record.first_report_deadline = None;
    job.revision += 1;
    let revision = job.revision;
    let task_closed = self.tasks.get(&job.task).is_some_and(completed);
    self.stale_job_reports.remove(&id);
    self.advance_activity();
    Ok((revision, task_closed))
  }

  fn current_admission(&self, record: &StoredJob) -> JobAdmission {
    let mut admission = record.admission.clone();
    admission.task_closed = self.tasks.get(&admission.job.task).is_some_and(completed);
    admission
  }
}

fn completed(task: &Task) -> bool {
  task.completion.is_some()
}

fn first_report_deadline(now: u64) -> u64 {
  now.saturating_add(REPORT_TIMEOUT_SECONDS)
}

impl StoredJob {
  fn needs_first_report_deadline(&self, tasks: &BTreeMap<String, Task>, members: &BTreeMap<Uuid, Member>) -> bool {
    self.first_report_deadline.is_none() && self.expects_first_report(tasks, members)
  }

  fn expects_first_report(&self, tasks: &BTreeMap<String, Task>, members: &BTreeMap<Uuid, Member>) -> bool {
    let job = &self.admission.job;
    job.observation.is_none()
      && tasks.get(&job.task).is_some_and(|task| !completed(task))
      && members
        .get(&job.owner)
        .is_some_and(|member| matches!(member.access, Access::Active { .. }))
  }

  fn check_owner(&self, owner: Uuid) -> ProjectResult<()> {
    if self.admission.job.owner == owner {
      return Ok(());
    }
    Err(ProjectError::Forbidden)
  }
}

fn unknown_job() -> ProjectError {
  ProjectError::Invalid("Unknown project job".into())
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::project::timeline::{Activity, TimelineBatch};
  use crate::project::{Change, Command, Credential, MAX_PROJECT_BYTES, ProjectSnapshot, Reply, Store};
  use serde_json::{Value, json};

  fn target() -> SharedTarget {
    SharedTarget {
      repository: Some("example/repo".into()),
      branch: Some("feature/task".into()),
      head: "a".repeat(40),
      base_ref: "refs/remotes/origin/dev".into(),
      base_head: "b".repeat(40),
      dirty: false,
    }
  }

  fn admit(id: Uuid, runner_id: Uuid, expected_revision: u64) -> Command {
    Command::AdmitJob {
      id,
      runner_id,
      task: "review".into(),
      expected_revision,
      provider: "grok".into(),
      target: target(),
      preparation_revision: None,
    }
  }

  fn snapshot(store: &Store, credential: &Credential) -> ProjectSnapshot {
    let Reply::Snapshot(snapshot) = store.command(Some(credential), Command::Snapshot).unwrap() else {
      panic!("expected project snapshot");
    };
    snapshot
  }

  fn admission(reply: Reply) -> JobAdmission {
    let Reply::Job(Some(admission)) = reply else {
      panic!("expected job admission")
    };
    admission
  }

  fn timeline(store: &Store, credential: &Credential, task: &str, after: u64) -> TimelineBatch {
    let Reply::Timeline(batch) = store
      .command(
        Some(credential),
        Command::Timeline {
          task: task.into(),
          after: Some(after),
        },
      )
      .unwrap()
    else {
      panic!("expected task timeline");
    };
    batch
  }

  fn running_observation() -> JobObservation {
    JobObservation {
      status: JobStatus::Running,
      worktree: WorktreeStatus::Clean,
      needs_input: false,
      has_session: true,
      head: None,
    }
  }

  #[test]
  fn only_the_assignee_can_admit_and_retry_recovers_original_inputs_after_handoff() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("state.json");
    let store = Store::new(path.clone());
    let owner = Credential::generate(Uuid::new_v4(), Uuid::new_v4());
    let operator = Credential::generate(owner.project_id, Uuid::new_v4());
    let invitation = Credential::generate(owner.project_id, operator.member_id);
    store.init(
      &owner,
      "owner",
      "Original brief.".into(),
      vec![Task::new("review", "operator", "Review dev.")?],
    )?;
    store
      .command(
        Some(&owner),
        Command::Invite {
          name: "operator".into(),
          invitation: Credential::from_bearer(&invitation.bearer()).unwrap(),
        },
      )
      .unwrap();
    store
      .command(
        None,
        Command::Join {
          invitation,
          credential: Credential::from_bearer(&operator.bearer()).unwrap(),
        },
      )
      .unwrap();

    let id = Uuid::new_v4();
    let runner = Uuid::new_v4();
    let revision = snapshot(&store, &operator).board_revision;
    assert!(matches!(
      store.command(Some(&operator), Command::Job { id }),
      Ok(Reply::Job(None))
    ));
    assert!(matches!(
      store.command(Some(&owner), admit(id, runner, revision)),
      Err(ProjectError::Forbidden)
    ));
    let first = admission(store.command(Some(&operator), admit(id, runner, revision)).unwrap());
    assert_eq!(first.job.revision, 1);
    assert_eq!(first.runner_id, runner);
    let public = snapshot(&store, &owner);
    assert_eq!(public.jobs, vec![first.job.clone()]);
    assert!(!serde_json::to_string(&public)?.contains(&runner.to_string()));
    assert!(matches!(
      store.command(Some(&owner), Command::Job { id }),
      Err(ProjectError::Forbidden)
    ));
    assert!(matches!(
      store.command(
        Some(&owner),
        Command::ObserveJob {
          id,
          expected_revision: 1,
          observation: JobObservation {
            status: JobStatus::Failed,
            worktree: WorktreeStatus::Unavailable,
            needs_input: false,
            has_session: false,
            head: None,
          },
        },
      ),
      Err(ProjectError::Forbidden)
    ));

    store
      .command(
        Some(&operator),
        Command::Update {
          expected_revision: revision,
          change: Change::Handoff {
            task: "review".into(),
            to: "owner".into(),
            note: "Continue reviewing.".into(),
          },
        },
      )
      .unwrap();
    let after_handoff = snapshot(&store, &owner).board_revision;
    store
      .command(
        Some(&owner),
        Command::Update {
          expected_revision: after_handoff,
          change: Change::SetBrief {
            brief: "Revised brief.".into(),
          },
        },
      )
      .unwrap();
    let restarted = Store::new(path);
    let before_retry = snapshot(&restarted, &owner).revision;
    let retry = admission(restarted.command(Some(&operator), admit(id, runner, revision)).unwrap());
    assert_eq!(retry.job, first.job);
    assert_eq!(retry.task.assignee, "operator");
    assert!(retry.task.handoffs.is_empty());
    assert_eq!(retry.brief, "Original brief.");
    assert_eq!(snapshot(&restarted, &owner).revision, before_retry);
    assert!(matches!(
      restarted.command(Some(&operator), admit(id, Uuid::new_v4(), revision)),
      Err(ProjectError::Conflict(_))
    ));
    let recovered = admission(restarted.command(Some(&operator), Command::Job { id }).unwrap());
    assert_eq!(recovered.job, first.job);
    restarted.expire_job_reports(u64::MAX)?;
    assert_eq!(snapshot(&restarted, &owner).stale_job_reports, [id].into());
    restarted
      .command(
        Some(&owner),
        Command::Revoke {
          name: "operator".into(),
        },
      )
      .unwrap();
    restarted.expire_job_reports(u64::MAX)?;
    assert!(snapshot(&restarted, &owner).stale_job_reports.is_empty());
    assert!(matches!(
      restarted.command(Some(&operator), Command::Job { id }),
      Err(ProjectError::Unauthorized)
    ));
    Ok(())
  }

  #[test]
  fn first_report_expires_at_45_seconds_without_changing_the_admission() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::new(directory.path().join("state.json"));
    let owner = Credential::generate(Uuid::new_v4(), Uuid::new_v4());
    store.init(
      &owner,
      "owner",
      "Review dev.".into(),
      vec![Task::new("review", "owner", "Inspect changes.")?],
    )?;
    let id = Uuid::new_v4();
    let runner = Uuid::new_v4();
    let before_admission = unix_time().unwrap();
    let first = admission(store.command(Some(&owner), admit(id, runner, 1)).unwrap());
    let after_admission = unix_time().unwrap();
    let deadline = store.read()?.jobs[&id].first_report_deadline.unwrap();
    assert!((before_admission + 45..=after_admission + 45).contains(&deadline));
    assert!(!serde_json::to_string(&first)?.contains("first_report_deadline"));

    let restarted = Store::new(store.path.clone());
    let mut changes = restarted.subscribe();
    let before = snapshot(&restarted, &owner);
    restarted.expire_job_reports(deadline - 1)?;
    assert!(snapshot(&restarted, &owner).stale_job_reports.is_empty());
    assert!(!changes.has_changed()?);
    restarted.expire_job_reports(deadline)?;
    assert!(changes.has_changed()?);
    changes.borrow_and_update();

    let stale = snapshot(&restarted, &owner);
    assert_eq!(stale.stale_job_reports, [id].into());
    assert_eq!(stale.jobs, [first.job.clone()]);
    assert_eq!(stale.jobs[0].observed_at, None);
    assert_eq!(stale.jobs[0].observation, None);
    assert_eq!(stale.revision, before.revision + 1);
    assert_eq!(stale.board_revision, before.board_revision);

    let retry = admission(restarted.command(Some(&owner), admit(id, runner, 1)).unwrap());
    assert_eq!(retry.job, first.job);
    assert_eq!(restarted.read()?.jobs[&id].first_report_deadline, Some(deadline));
    restarted.expire_job_reports(u64::MAX)?;
    assert!(!changes.has_changed()?);
    let observed = running_observation();
    let report = |expected_revision| Command::ObserveJob {
      id,
      expected_revision,
      observation: observed.clone(),
    };
    assert!(matches!(
      restarted.command(Some(&owner), report(first.job.revision + 1)),
      Err(ProjectError::Conflict(_))
    ));
    assert_eq!(snapshot(&restarted, &owner).stale_job_reports, [id].into());
    assert!(matches!(
      restarted.command(Some(&owner), report(first.job.revision)),
      Ok(Reply::Observed {
        revision: 2,
        task_closed: false
      })
    ));
    let recovered = snapshot(&restarted, &owner);
    assert!(recovered.stale_job_reports.is_empty());
    assert_eq!(recovered.jobs[0].observation, Some(observed.clone()));
    assert!(recovered.jobs[0].observed_at.is_some());
    assert_eq!(restarted.read()?.jobs[&id].first_report_deadline, None);

    let events = timeline(&restarted, &owner, "review", before.revision).events;
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].reported_by, None);
    assert_eq!(events[0].activity, Activity::JobReportsStale { jobs: vec![id] });
    assert_eq!(events[1].reported_by, Some(owner.member_id));
    assert_eq!(
      events[1].activity,
      Activity::JobReportRecovered {
        job: id,
        observation: Some(observed)
      }
    );
    Ok(())
  }

  #[test]
  fn legacy_first_report_grace_survives_restart_and_yields_to_an_accepted_report() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::new(directory.path().join("state.json"));
    let owner = Credential::generate(Uuid::new_v4(), Uuid::new_v4());
    store.init(
      &owner,
      "owner",
      "Review dev.".into(),
      vec![Task::new("review", "owner", "Inspect changes.")?],
    )?;
    let waiting = Uuid::new_v4();
    let about_to_report = Uuid::new_v4();
    let runner = Uuid::new_v4();
    for id in [waiting, about_to_report] {
      store.command(Some(&owner), admit(id, runner, 1)).unwrap();
    }
    tokn_session_storage::update_private_json(&store.path, MAX_PROJECT_BYTES, |previous: Option<State>| {
      let mut state = previous.unwrap();
      state.version = 11;
      for record in state.jobs.values_mut() {
        record.first_report_deadline = None;
      }
      Ok(state)
    })
    .map_err(anyhow::Error::msg)?;
    let before = snapshot(&store, &owner);
    let changes = store.subscribe();
    let upgrade_time = 100;
    store.expire_job_reports(upgrade_time)?;
    assert!(!changes.has_changed()?);
    assert_eq!(snapshot(&store, &owner).revision, before.revision);
    assert!(timeline(&store, &owner, "review", before.revision).events.is_empty());
    let updated = store.read()?;
    assert_eq!(updated.version, super::super::STATE_VERSION);
    let deadline = upgrade_time + 45;
    assert_eq!(updated.jobs[&waiting].first_report_deadline, Some(deadline));
    assert_eq!(updated.jobs[&about_to_report].first_report_deadline, Some(deadline));

    let restarted = Store::new(store.path.clone());
    restarted.command(Some(&owner), admit(waiting, runner, 1)).unwrap();
    restarted.expire_job_reports(deadline - 1)?;
    assert!(snapshot(&restarted, &owner).stale_job_reports.is_empty());
    assert!(restarted.read()?.needs_job_report_sweep(deadline));
    restarted
      .command(
        Some(&owner),
        Command::ObserveJob {
          id: about_to_report,
          expected_revision: 1,
          observation: running_observation(),
        },
      )
      .unwrap();
    restarted.expire_job_reports(deadline)?;
    let stale = snapshot(&restarted, &owner);
    assert_eq!(stale.stale_job_reports, [waiting].into());
    assert_eq!(restarted.read()?.jobs[&waiting].first_report_deadline, Some(deadline));
    assert_eq!(restarted.read()?.jobs[&about_to_report].first_report_deadline, None);

    restarted
      .command(
        Some(&owner),
        Command::Update {
          expected_revision: stale.board_revision,
          change: Change::Complete {
            task: "review".into(),
            note: "Verified.".into(),
          },
        },
      )
      .unwrap();
    restarted.expire_job_reports(deadline)?;
    assert!(snapshot(&restarted, &owner).stale_job_reports.is_empty());
    Ok(())
  }

  #[test]
  fn legacy_first_report_backfill_publishes_a_retention_gap_when_storage_is_full() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::new(directory.path().join("state.json"));
    let owner = Credential::generate(Uuid::new_v4(), Uuid::new_v4());
    store.init(
      &owner,
      "owner",
      "Review dev.".into(),
      vec![Task::new("review", "owner", "Inspect changes.")?],
    )?;
    let job = Uuid::new_v4();
    store.command(Some(&owner), admit(job, Uuid::new_v4(), 1)).unwrap();
    let before = snapshot(&store, &owner);
    let cursor = before.revision - 1;
    let retained = timeline(&store, &owner, "review", cursor);
    assert_eq!(retained.events.len(), 1);
    assert!(!retained.history_gap);
    tokn_session_storage::update_private_json(&store.path, MAX_PROJECT_BYTES, |previous: Option<State>| {
      let mut state = previous.unwrap();
      state.version = 11;
      state.jobs.get_mut(&job).unwrap().first_report_deadline = None;
      let bytes = serde_json::to_vec_pretty(&state).map_err(|error| error.to_string())?;
      state
        .brief
        .push_str(&"x".repeat(MAX_PROJECT_BYTES as usize - bytes.len() - 1));
      Ok(state)
    })
    .map_err(anyhow::Error::msg)?;

    let mut changes = store.subscribe();
    store.expire_job_reports(100)?;
    assert!(changes.has_changed()?);
    changes.borrow_and_update();
    let after = snapshot(&store, &owner);
    assert_eq!(after.revision, before.revision + 1);
    assert_eq!(after.board_revision, before.board_revision);
    assert_eq!(after.jobs, before.jobs);
    assert!(after.stale_job_reports.is_empty());
    let replay = timeline(&store, &owner, "review", cursor);
    assert!(replay.history_gap);
    assert_eq!(replay.available_after, before.revision);
    assert_eq!(replay.through_revision, after.revision);
    assert!(replay.events.is_empty());
    store.expire_job_reports(144)?;
    assert!(!changes.has_changed()?);
    assert_eq!(store.read()?.jobs[&job].first_report_deadline, Some(145));
    Ok(())
  }

  #[test]
  fn a_stale_report_preserves_the_sample_and_clears_on_an_unchanged_heartbeat() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::new(directory.path().join("state.json"));
    let owner = Credential::generate(Uuid::new_v4(), Uuid::new_v4());
    store.init(
      &owner,
      "owner",
      "Review dev.".into(),
      vec![Task::new("review", "owner", "Inspect changes.")?],
    )?;
    let id = Uuid::new_v4();
    store.command(Some(&owner), admit(id, Uuid::new_v4(), 1)).unwrap();
    let publish = |store: &Store, expected_revision, status| {
      store.command(
        Some(&owner),
        Command::ObserveJob {
          id,
          expected_revision,
          observation: JobObservation {
            status,
            worktree: WorktreeStatus::Dirty,
            needs_input: false,
            has_session: true,
            head: Some("c".repeat(40)),
          },
        },
      )
    };
    let mut changes = store.subscribe();
    let first_deadline = store.read()?.jobs[&id].first_report_deadline.unwrap();
    store.expire_job_reports(first_deadline - 1)?;
    assert!(!changes.has_changed()?);
    publish(&store, 1, JobStatus::Running).unwrap();
    changes.borrow_and_update();
    let before = snapshot(&store, &owner);
    let observed_at = before.jobs[0].observed_at.unwrap();
    store.expire_job_reports(observed_at + REPORT_TIMEOUT_SECONDS - 1)?;
    assert!(!changes.has_changed()?);

    store.expire_job_reports(observed_at + REPORT_TIMEOUT_SECONDS)?;
    assert!(changes.has_changed()?);
    changes.borrow_and_update();
    let stale = snapshot(&store, &owner);
    assert_eq!(stale.stale_job_reports, [id].into());
    assert_eq!(stale.jobs, before.jobs);
    assert_eq!(stale.revision, before.revision + 1);
    assert_eq!(stale.board_revision, before.board_revision);
    store.expire_job_reports(u64::MAX)?;
    assert!(!changes.has_changed()?);

    let restarted = Store::new(store.path.clone());
    restarted.expire_job_reports(observed_at - 1)?;
    assert_eq!(snapshot(&restarted, &owner).stale_job_reports, [id].into());
    assert!(matches!(
      publish(&restarted, 1, JobStatus::Running),
      Err(ProjectError::Conflict(_))
    ));
    assert_eq!(snapshot(&restarted, &owner).stale_job_reports, [id].into());
    publish(&restarted, 2, JobStatus::Running).unwrap();
    let recovered = snapshot(&restarted, &owner);
    assert!(recovered.stale_job_reports.is_empty());
    assert_eq!(recovered.jobs[0].observation, stale.jobs[0].observation);
    assert_eq!(recovered.jobs[0].revision, stale.jobs[0].revision + 1);
    assert_eq!(recovered.revision, stale.revision + 1);
    assert_eq!(recovered.board_revision, stale.board_revision);

    publish(&restarted, 3, JobStatus::Idle).unwrap();
    restarted.expire_job_reports(u64::MAX)?;
    assert_eq!(snapshot(&restarted, &owner).stale_job_reports, [id].into());
    restarted
      .command(
        Some(&owner),
        Command::Update {
          expected_revision: recovered.board_revision,
          change: Change::Complete {
            task: "review".into(),
            note: "Verified.".into(),
          },
        },
      )
      .unwrap();
    restarted.expire_job_reports(u64::MAX)?;
    assert!(snapshot(&restarted, &owner).stale_job_reports.is_empty());

    publish(&restarted, 4, JobStatus::Running).unwrap();
    restarted.expire_job_reports(u64::MAX)?;
    assert_eq!(snapshot(&restarted, &owner).stale_job_reports, [id].into());
    publish(&restarted, 5, JobStatus::Stopped).unwrap();
    restarted.expire_job_reports(u64::MAX)?;
    assert!(snapshot(&restarted, &owner).stale_job_reports.is_empty());
    let batch = timeline(&restarted, &owner, "review", before.revision);
    assert!(!batch.history_gap);
    assert_eq!(batch.events.len(), 8);
    assert_eq!(batch.events[0].reported_by, None);
    assert_eq!(batch.events[0].activity, Activity::JobReportsStale { jobs: vec![id] });
    assert_eq!(batch.events[1].reported_by, Some(owner.member_id));
    assert_eq!(
      batch.events[1].activity,
      Activity::JobReportRecovered {
        job: id,
        observation: None
      }
    );
    assert_eq!(batch.events[4].activity, Activity::TaskCompleted);
    assert_eq!(
      batch.events[7].activity,
      Activity::JobReportRecovered {
        job: id,
        observation: snapshot(&restarted, &owner).jobs[0].observation.clone(),
      }
    );
    assert!(
      timeline(&restarted, &owner, "review", batch.through_revision)
        .events
        .is_empty()
    );
    Ok(())
  }

  #[test]
  fn expiry_groups_one_committed_event_per_affected_task() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("state.json");
    let store = Store::new(path.clone());
    let owner = Credential::generate(Uuid::new_v4(), Uuid::new_v4());
    store.init(
      &owner,
      "owner",
      "Grouped expiry.".into(),
      vec![
        Task::new("review", "owner", "Review dev.")?,
        Task::new("other", "owner", "Review feature.")?,
        Task::new("quiet", "owner", "Waiting.")?,
      ],
    )?;
    let first = Uuid::from_u128(1);
    let second = Uuid::from_u128(2);
    let sibling = Uuid::from_u128(3);
    for (task, id) in [("review", second), ("other", sibling), ("review", first)] {
      store
        .command(
          Some(&owner),
          Command::AdmitJob {
            id,
            runner_id: Uuid::new_v4(),
            task: task.into(),
            expected_revision: 1,
            provider: "grok".into(),
            target: target(),
            preparation_revision: None,
          },
        )
        .unwrap();
      store
        .command(
          Some(&owner),
          Command::ObserveJob {
            id,
            expected_revision: 1,
            observation: JobObservation {
              status: JobStatus::Running,
              worktree: WorktreeStatus::Clean,
              has_session: true,
              needs_input: false,
              head: None,
            },
          },
        )
        .unwrap();
    }
    let before = snapshot(&store, &owner);
    store.expire_job_reports(u64::MAX)?;
    let restarted = Store::new(path);
    restarted.expire_job_reports(u64::MAX)?;
    let after = snapshot(&restarted, &owner);
    assert_eq!(after.revision, before.revision + 1);
    assert_eq!(after.board_revision, before.board_revision);
    assert_eq!(after.jobs, before.jobs);
    assert_eq!(after.stale_job_reports, [first, second, sibling].into());
    for (task, jobs) in [("review", vec![first, second]), ("other", vec![sibling])] {
      let batch = timeline(&restarted, &owner, task, before.revision);
      assert_eq!(batch.events.len(), 1);
      assert_eq!(batch.events[0].revision, after.revision);
      assert_eq!(batch.events[0].reported_by, None);
      assert_eq!(batch.events[0].activity, Activity::JobReportsStale { jobs });
    }
    assert!(timeline(&restarted, &owner, "quiet", before.revision).events.is_empty());
    Ok(())
  }

  #[test]
  fn job_heartbeats_use_job_cas_without_changing_the_legacy_board_precondition() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::new(directory.path().join("state.json"));
    let owner = Credential::generate(Uuid::new_v4(), Uuid::new_v4());
    store.init(
      &owner,
      "owner",
      "Review dev.".into(),
      vec![Task::new("review", "owner", "Inspect changes.")?],
    )?;
    tokn_session_storage::update_private_json(&store.path, MAX_PROJECT_BYTES, |previous: Option<Value>| {
      let mut state = previous.unwrap();
      state.as_object_mut().unwrap().remove("board_revision");
      state["version"] = json!(1);
      state["revision"] = json!(7);
      Ok(state)
    })
    .map_err(anyhow::Error::msg)?;
    assert_eq!(snapshot(&store, &owner).board_revision, 7);
    let id = Uuid::new_v4();
    let runner_id = Uuid::new_v4();
    let mut updates = store.subscribe();
    let first = admission(store.command(Some(&owner), admit(id, runner_id, 7)).unwrap());
    assert_eq!(store.read()?.version, super::super::STATE_VERSION);
    assert!(updates.has_changed()?);
    updates.borrow_and_update();
    assert_eq!(first.job.observed_at, None);
    assert!(!first.task_closed);
    let observation = JobObservation {
      status: JobStatus::Running,
      worktree: WorktreeStatus::Clean,
      needs_input: false,
      has_session: true,
      head: Some("c".repeat(40)),
    };
    let heartbeat = |expected_revision| Command::ObserveJob {
      id,
      expected_revision,
      observation: observation.clone(),
    };
    for head in ["/private/path".to_owned(), "F".repeat(40), "d".repeat(64)] {
      assert!(matches!(
        store.command(
          Some(&owner),
          Command::ObserveJob {
            id,
            expected_revision: 1,
            observation: JobObservation {
              head: Some(head),
              ..observation.clone()
            },
          }
        ),
        Err(ProjectError::Invalid(_))
      ));
    }
    assert!(!updates.has_changed()?);
    assert!(matches!(
      store.command(Some(&owner), heartbeat(1)),
      Ok(Reply::Observed {
        revision: 2,
        task_closed: false
      })
    ));
    assert!(updates.has_changed()?);
    assert!(matches!(
      store.command(Some(&owner), heartbeat(1)),
      Err(ProjectError::Conflict(_))
    ));
    store.command(Some(&owner), heartbeat(2)).unwrap();
    let next = snapshot(&store, &owner);
    assert_eq!(next.revision, 10);
    assert_eq!(next.board_revision, 7);
    assert_eq!(next.jobs[0].revision, 3);
    assert_eq!(next.jobs[0].observation, Some(observation.clone()));
    assert!(next.jobs[0].observed_at.is_some());
    store
      .command(
        Some(&owner),
        Command::Update {
          expected_revision: 7,
          change: Change::Complete {
            task: "review".into(),
            note: "Reviewed.".into(),
          },
        },
      )
      .unwrap();
    let next = snapshot(&store, &owner);
    assert_eq!(next.board_revision, 8);
    assert_eq!(next.revision, 11);
    let replay = admission(store.command(Some(&owner), admit(id, runner_id, 7)).unwrap());
    let fetched = admission(store.command(Some(&owner), Command::Job { id }).unwrap());
    for prior in [replay, fetched] {
      assert!(prior.task_closed);
      assert!(prior.task.completion.is_none());
    }
    let final_observation = JobObservation {
      status: JobStatus::Idle,
      worktree: WorktreeStatus::Changed,
      head: None,
      ..observation
    };
    assert!(matches!(
      store.command(
        Some(&owner),
        Command::ObserveJob {
          id,
          expected_revision: 3,
          observation: final_observation
        }
      ),
      Ok(Reply::Observed {
        revision: 4,
        task_closed: true
      })
    ));
    assert!(matches!(
      store.command(Some(&owner), admit(Uuid::new_v4(), Uuid::new_v4(), next.board_revision)),
      Err(ProjectError::Conflict(_))
    ));
    Ok(())
  }

  #[test]
  fn shared_job_payload_accepts_only_git_anchors_and_typed_status() {
    assert!(target().validate().is_ok());
    let mut changed = target();
    changed.repository = Some("https://token@github.com/example/repo".into());
    assert!(changed.validate().is_err());
    let mut changed = target();
    changed.branch = Some("/private/worktree".into());
    assert!(changed.validate().is_err());
    let mut changed = target();
    changed.base_ref = "refs/remotes/dev".into();
    assert!(changed.validate().is_err());
    let mut changed = target();
    changed.head = "abc123".into();
    assert!(changed.validate().is_err());
    let legacy: JobObservation = serde_json::from_value(json!({
      "status": "running", "worktree": "clean", "needs_input": false, "has_session": true
    }))
    .unwrap();
    assert_eq!(legacy.head, None);
    assert!(
      serde_json::from_value::<JobObservation>(json!({
        "status": "running", "worktree": "clean", "needs_input": false, "has_session": true,
        "session_key": "provider-private-session-key"
      }))
      .is_err()
    );
  }
}
