use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{ProjectError, ProjectResult, SharedTarget, State, invalid, unix_time, unknown_task, validate_slug};

const MAX_PUBLICATION_HISTORY: usize = 1024;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PreparedWorktree {
  pub(super) task: String,
  pub(super) owner: Uuid,
  pub(super) publication_id: Uuid,
  pub(super) target: SharedTarget,
  pub(super) revision: u64,
  pub(super) verified_at: u64,
  pub(super) linked_job: Option<Uuid>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredPreparation {
  pub(super) prepared: PreparedWorktree,
  board_revision: u64,
  previous_revision: Option<u64>,
}

pub(super) struct Publication {
  pub(super) task: String,
  pub(super) publication_id: Uuid,
  pub(super) expected_board_revision: u64,
  pub(super) expected_preparation_revision: Option<u64>,
  pub(super) target: SharedTarget,
}

impl State {
  pub(super) fn publish_prepared_worktree(
    &mut self,
    owner: Uuid,
    actor: &str,
    publication: Publication,
  ) -> ProjectResult<PreparedWorktree> {
    let Publication {
      task,
      publication_id,
      expected_board_revision,
      expected_preparation_revision,
      target,
    } = publication;
    if publication_id.is_nil() {
      return Err(ProjectError::Invalid("Choose a nonzero worktree publication ID".into()));
    }
    validate_slug(&task).map_err(invalid)?;
    target.validate().map_err(invalid)?;
    if target.branch.is_none() || target.dirty || target.head != target.base_head {
      return Err(ProjectError::Invalid(
        "A prepared worktree must be clean and on a named branch at the selected base commit".into(),
      ));
    }
    let assigned = self.tasks.get(&task).ok_or_else(unknown_task)?;
    if assigned.assignee != actor {
      return Err(ProjectError::Forbidden);
    }
    if assigned.completion.is_some() {
      return Err(ProjectError::Conflict("This project task is already complete".into()));
    }

    let current = self.prepared_worktrees.get(&task);
    if let Some(record) = current.filter(|record| record.prepared.publication_id == publication_id) {
      if record.prepared.owner != owner || record.prepared.target != target {
        return Err(ProjectError::Conflict(
          "This worktree publication ID already belongs to a different owner or target".into(),
        ));
      }
      let original_request =
        record.board_revision == expected_board_revision && record.previous_revision == expected_preparation_revision;
      let current_request = self.board_revision() == expected_board_revision
        && Some(record.prepared.revision) == expected_preparation_revision;
      if original_request || current_request {
        return Ok(record.prepared.clone());
      }
    }
    self.check_board_revision(expected_board_revision)?;
    if current.map(|record| record.prepared.revision) != expected_preparation_revision {
      return Err(ProjectError::Conflict(
        "The worktree preparation changed. Read the current task before publishing again".into(),
      ));
    }
    if self.prepared_worktree_publications.contains(&publication_id) {
      return Err(ProjectError::Conflict(
        "This worktree publication was already used and is no longer current for this task".into(),
      ));
    }
    if self.prepared_worktree_publications.len() >= MAX_PUBLICATION_HISTORY {
      return Err(ProjectError::Conflict(
        "Project reached its worktree publication history limit".into(),
      ));
    }
    let verified_at = unix_time()?;
    self.advance_activity();
    self.prepared_worktree_publications.insert(publication_id);
    let prepared = PreparedWorktree {
      task: task.clone(),
      owner,
      publication_id,
      target,
      revision: self.revision,
      verified_at,
      linked_job: None,
    };
    self.prepared_worktrees.insert(
      task,
      StoredPreparation {
        prepared: prepared.clone(),
        board_revision: expected_board_revision,
        previous_revision: expected_preparation_revision,
      },
    );
    Ok(prepared)
  }

  pub(super) fn link_prepared_worktree(
    &mut self,
    task: &str,
    owner: Uuid,
    revision: u64,
    target: &SharedTarget,
    job: Uuid,
  ) -> ProjectResult<()> {
    let record = self
      .prepared_worktrees
      .get_mut(task)
      .ok_or_else(|| ProjectError::Conflict("There is no current prepared worktree for this task".into()))?;
    let prepared = &mut record.prepared;
    if prepared.owner != owner || prepared.revision != revision || prepared.target != *target {
      return Err(ProjectError::Conflict(
        "This dispatch does not match the current prepared worktree".into(),
      ));
    }
    if prepared.linked_job.is_some() {
      return Err(ProjectError::Conflict(
        "The prepared worktree is already linked to a job".into(),
      ));
    }
    prepared.linked_job = Some(job);
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::board::Task;
  use crate::project::{Change, Command, Credential, ProjectSnapshot, Reply, Store};

  struct Fixture {
    _directory: tempfile::TempDir,
    store: Store,
    lead: Credential,
    runner: Credential,
  }

  impl Fixture {
    fn new() -> anyhow::Result<Self> {
      let directory = tempfile::tempdir()?;
      let store = Store::new(directory.path().join("project.json"));
      let lead = Credential::generate(Uuid::new_v4(), Uuid::new_v4());
      let invitation = Credential::generate(lead.project_id, Uuid::new_v4());
      let runner = Credential::generate(lead.project_id, invitation.member_id);
      store.init(
        &lead,
        "lead",
        "Verify the fixture.".into(),
        vec![
          Task::new("review", "runner", "Review the fixture")?,
          Task::new("other", "lead", "Check the base")?,
        ],
      )?;
      store
        .command(
          Some(&lead),
          Command::Invite {
            name: "runner".into(),
            invitation: Credential::from_bearer(&invitation.bearer()).unwrap(),
          },
        )
        .unwrap();
      store
        .command(
          None,
          Command::Join {
            invitation,
            credential: Credential::from_bearer(&runner.bearer()).unwrap(),
          },
        )
        .unwrap();
      Ok(Self {
        _directory: directory,
        store,
        lead,
        runner,
      })
    }

    fn as_runner(&self, command: Command) -> ProjectResult<Reply> {
      self.store.command(Some(&self.runner), command)
    }

    fn as_lead(&self, command: Command) -> ProjectResult<Reply> {
      self.store.command(Some(&self.lead), command)
    }

    fn snapshot(&self) -> ProjectSnapshot {
      let Reply::Snapshot(snapshot) = self.as_lead(Command::Snapshot).unwrap() else {
        panic!("expected project snapshot");
      };
      snapshot
    }
  }

  fn target() -> SharedTarget {
    SharedTarget {
      repository: Some("fixture-org/repo".into()),
      branch: Some("review".into()),
      head: "a".repeat(40),
      base_ref: "refs/heads/dev".into(),
      base_head: "a".repeat(40),
      dirty: false,
    }
  }

  fn publish(task: &str, id: Uuid, board: u64, expected: Option<u64>, target: SharedTarget) -> Command {
    Command::PublishPreparedWorktree {
      task: task.into(),
      publication_id: id,
      expected_board_revision: board,
      expected_preparation_revision: expected,
      target,
    }
  }

  fn preparation(reply: Reply) -> PreparedWorktree {
    let Reply::PreparedWorktree(prepared) = reply else {
      panic!("expected prepared worktree");
    };
    prepared
  }

  #[test]
  fn publishes_only_clean_preparations_with_exact_replay_and_revision_checks() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    let initial = fixture.snapshot();
    let first_id = Uuid::new_v4();
    let publish_initial = |target| publish("review", first_id, initial.board_revision, None, target);
    assert!(matches!(
      fixture.as_lead(publish_initial(target())),
      Err(ProjectError::Forbidden)
    ));
    for target in [
      SharedTarget {
        dirty: true,
        ..target()
      },
      SharedTarget {
        branch: None,
        ..target()
      },
      SharedTarget {
        head: "b".repeat(40),
        ..target()
      },
    ] {
      assert!(matches!(
        fixture.as_runner(publish_initial(target)),
        Err(ProjectError::Invalid(_))
      ));
    }
    assert!(matches!(
      fixture.as_runner(publish("review", Uuid::nil(), initial.board_revision, None, target())),
      Err(ProjectError::Invalid(_))
    ));
    let first = preparation(fixture.as_runner(publish_initial(target())).unwrap());
    assert_eq!(first.revision, initial.revision + 1);
    assert_eq!(first.owner, fixture.runner.member_id);
    assert_eq!(first.linked_job, None);
    fixture.store = Store::new(fixture.store.path.clone());
    let published = fixture.snapshot();
    assert_eq!(published.prepared_worktrees, [first.clone()]);
    assert_eq!(published.board_revision, initial.board_revision);
    assert!(published.jobs.is_empty());

    fixture
      .as_lead(Command::Update {
        expected_revision: initial.board_revision,
        change: Change::SetBrief {
          brief: "An unrelated board edit".into(),
        },
      })
      .unwrap();
    let after_edit = fixture.snapshot();
    assert_eq!(
      preparation(fixture.as_runner(publish_initial(target())).unwrap()),
      first
    );
    let current = publish(
      "review",
      first_id,
      after_edit.board_revision,
      Some(first.revision),
      target(),
    );
    assert_eq!(preparation(fixture.as_runner(current).unwrap()), first);
    assert_eq!(fixture.snapshot().revision, after_edit.revision);
    let second_id = Uuid::new_v4();
    for (board, expected) in [
      (initial.board_revision, Some(first.revision)),
      (after_edit.board_revision, None),
    ] {
      assert!(matches!(
        fixture.as_runner(publish("review", second_id, board, expected, target())),
        Err(ProjectError::Conflict(_))
      ));
    }
    let changed = SharedTarget {
      branch: Some("review-next".into()),
      ..target()
    };
    assert!(matches!(
      fixture.as_runner(publish(
        "review",
        first_id,
        after_edit.board_revision,
        Some(first.revision),
        changed
      )),
      Err(ProjectError::Conflict(_))
    ));
    let second = preparation(
      fixture
        .as_runner(publish(
          "review",
          second_id,
          after_edit.board_revision,
          Some(first.revision),
          target(),
        ))
        .unwrap(),
    );
    assert_ne!(second.publication_id, first.publication_id);
    assert_eq!(second.target, first.target);
    assert_eq!(second.revision, after_edit.revision + 1);
    fixture.store = Store::new(fixture.store.path.clone());
    assert!(matches!(
      fixture.as_runner(publish_initial(target())),
      Err(ProjectError::Conflict(_))
    ));
    let refreshed_old = publish(
      "review",
      first_id,
      after_edit.board_revision,
      Some(second.revision),
      target(),
    );
    assert!(matches!(
      fixture.as_runner(refreshed_old),
      Err(ProjectError::Conflict(_))
    ));
    assert!(matches!(
      fixture.as_lead(publish("other", first_id, after_edit.board_revision, None, target())),
      Err(ProjectError::Conflict(_))
    ));
    assert_eq!(fixture.snapshot().revision, second.revision);
    assert_eq!(fixture.snapshot().prepared_worktrees, [second]);
    Ok(())
  }

  #[test]
  fn links_only_the_exact_admission_and_retains_its_binding_after_handoff() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    let board = fixture.snapshot().board_revision;
    let publication_id = Uuid::new_v4();
    let share = || publish("review", publication_id, board, None, target());
    let prepared = preparation(fixture.as_runner(share()).unwrap());
    let runner_id = Uuid::new_v4();
    let job_id = Uuid::new_v4();
    let admit = |id, preparation_revision, target| Command::AdmitJob {
      id,
      runner_id,
      task: "review".into(),
      expected_revision: board,
      provider: "grok".into(),
      target,
      preparation_revision,
    };
    let wrong = SharedTarget {
      branch: Some("wrong".into()),
      ..target()
    };
    for (revision, target) in [(prepared.revision + 1, target()), (prepared.revision, wrong)] {
      assert!(matches!(
        fixture.as_runner(admit(job_id, Some(revision), target)),
        Err(ProjectError::Conflict(_))
      ));
    }
    assert_eq!(fixture.snapshot().prepared_worktrees, [prepared.clone()]);
    assert_eq!(fixture.snapshot().revision, prepared.revision);
    let submit = || admit(job_id, Some(prepared.revision), target());
    assert!(matches!(fixture.as_runner(submit()), Ok(Reply::Job(Some(_)))));
    assert!(matches!(
      fixture.as_runner(admit(Uuid::new_v4(), Some(prepared.revision), target())),
      Err(ProjectError::Conflict(_))
    ));
    assert!(matches!(
      fixture.as_runner(admit(job_id, None, target())),
      Err(ProjectError::Conflict(_))
    ));
    let linked = preparation(fixture.as_runner(share()).unwrap());
    assert_eq!(linked.revision, prepared.revision);
    assert_eq!(linked.linked_job, Some(job_id));
    let current = publish("review", publication_id, board, Some(prepared.revision), target());
    assert_eq!(preparation(fixture.as_runner(current).unwrap()), linked);
    assert_eq!(fixture.snapshot().jobs[0].preparation_revision, Some(prepared.revision));

    fixture
      .as_runner(Command::Update {
        expected_revision: board,
        change: Change::Handoff {
          task: "review".into(),
          to: "lead".into(),
          note: "Proceed with the fixture".into(),
        },
      })
      .unwrap();
    fixture.store = Store::new(fixture.store.path.clone());
    let handed_off = fixture.snapshot();
    assert!(handed_off.prepared_worktrees.is_empty());
    assert!(matches!(fixture.as_runner(share()), Err(ProjectError::Forbidden)));
    let Reply::Job(Some(admission)) = fixture.as_runner(submit()).unwrap() else {
      panic!("expected original admission on replay");
    };
    assert_eq!(admission.job, handed_off.jobs[0]);
    assert_eq!(admission.job.preparation_revision, Some(prepared.revision));
    assert_eq!(fixture.snapshot().revision, handed_off.revision);
    Ok(())
  }

  #[test]
  fn removes_preparation_on_completion_or_member_revocation() -> anyhow::Result<()> {
    for revoke in [false, true] {
      let fixture = Fixture::new()?;
      let board = fixture.snapshot().board_revision;
      let publication_id = Uuid::new_v4();
      fixture
        .as_runner(publish("review", publication_id, board, None, target()))
        .unwrap();
      let sibling = preparation(
        fixture
          .as_lead(publish("other", Uuid::new_v4(), board, None, target()))
          .unwrap(),
      );
      if revoke {
        fixture.as_lead(Command::Revoke { name: "runner".into() }).unwrap();
        assert!(matches!(
          fixture.as_runner(publish("review", publication_id, board, None, target())),
          Err(ProjectError::Unauthorized)
        ));
      } else {
        fixture
          .as_runner(Command::Update {
            expected_revision: board,
            change: Change::Complete {
              task: "review".into(),
              note: "Verified the fixture".into(),
            },
          })
          .unwrap();
        assert!(matches!(
          fixture.as_runner(publish("review", publication_id, board + 1, None, target())),
          Err(ProjectError::Conflict(_))
        ));
      }
      assert_eq!(fixture.snapshot().prepared_worktrees, [sibling]);
    }
    Ok(())
  }
}
