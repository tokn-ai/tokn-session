use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::board::validate_text;

use super::{ProjectError, ProjectResult, State, invalid, unix_time, unknown_task};

const MAX_BLOCKERS: usize = 256;
const MAX_NOTE_BYTES: usize = 1024;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Blocker {
  pub(super) id: Uuid,
  pub(super) task: String,
  pub(super) note: String,
  pub(super) reported_by: Uuid,
  pub(super) reporter: String,
  pub(super) reported_at: u64,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub(super) resolution: Option<BlockerResolution>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BlockerResolution {
  pub(super) by: Uuid,
  pub(super) resolver: String,
  pub(super) note: String,
  pub(super) resolved_at: u64,
}

impl State {
  pub(super) fn report_blocker(
    &mut self,
    member: Uuid,
    reporter: String,
    task: String,
    id: Uuid,
    note: String,
  ) -> ProjectResult<Blocker> {
    if let Some(previous) = self.blockers.get(&id) {
      if previous.reported_by == member && previous.task == task && previous.note == note {
        return Ok(previous.clone());
      }
      return Err(ProjectError::Conflict("Blocker ID is already in use".into()));
    }
    if id.is_nil() {
      return Err(ProjectError::Invalid("Choose a nonzero blocker ID".into()));
    }
    let assigned = self.tasks.get(&task).ok_or_else(unknown_task)?;
    if assigned.completion.is_some() {
      return Err(ProjectError::Conflict("This project task is complete".into()));
    }
    validate_note(&note)?;
    if self.blockers.len() >= MAX_BLOCKERS {
      return Err(ProjectError::Conflict(
        "Project reached its blocker record limit".into(),
      ));
    }
    let blocker = Blocker {
      id,
      task,
      note,
      reported_by: member,
      reporter,
      reported_at: unix_time()?,
      resolution: None,
    };
    self.blockers.insert(id, blocker.clone());
    self.advance_activity();
    Ok(blocker)
  }

  pub(super) fn resolve_blocker(
    &mut self,
    member: Uuid,
    resolver: String,
    id: Uuid,
    note: String,
  ) -> ProjectResult<Blocker> {
    let blocker = self
      .blockers
      .get_mut(&id)
      .ok_or_else(|| ProjectError::Invalid("No shared blocker with that ID".into()))?;
    if blocker
      .resolution
      .as_ref()
      .is_some_and(|previous| previous.by == member && previous.note == note)
    {
      return Ok(blocker.clone());
    }
    let task = self.tasks.get(&blocker.task).ok_or_else(unknown_task)?;
    if member != blocker.reported_by && member != self.owner && resolver != task.assignee {
      return Err(ProjectError::Forbidden);
    }
    if blocker.resolution.is_some() {
      return Err(ProjectError::Conflict("This blocker already has a resolution".into()));
    }
    validate_note(&note)?;
    blocker.resolution = Some(BlockerResolution {
      by: member,
      resolver,
      note,
      resolved_at: unix_time()?.max(blocker.reported_at),
    });
    let resolved = blocker.clone();
    self.advance_activity();
    Ok(resolved)
  }
}

fn validate_note(note: &str) -> ProjectResult<()> {
  validate_text(note, "Blocker note", MAX_NOTE_BYTES).map_err(invalid)?;
  if note
    .chars()
    .any(|character| character.is_control() && !matches!(character, '\n' | '\r' | '\t'))
  {
    return Err(ProjectError::Invalid(
      "Blocker note contains unsupported control characters".into(),
    ));
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::board::Task;
  use crate::project::timeline::Activity;
  use crate::project::{Change, Command, Credential, MAX_PROJECT_BYTES, ProjectSnapshot, Reply, STATE_VERSION, Store};
  use tokn_session_storage::update_private_json;

  struct Fixture {
    _directory: tempfile::TempDir,
    store: Store,
    owner: Credential,
  }

  impl Fixture {
    fn new() -> anyhow::Result<Self> {
      let directory = tempfile::tempdir()?;
      let store = Store::new(directory.path().join("state.json"));
      let owner = Credential::generate(Uuid::new_v4(), Uuid::new_v4());
      store.init(
        &owner,
        "owner",
        "Verify the shared project.".into(),
        vec![Task::new("review", "owner", "Review the pinned commit.")?],
      )?;
      Ok(Self {
        _directory: directory,
        store,
        owner,
      })
    }

    fn invite(&self, name: &str) -> Credential {
      let invitation = Credential::generate(self.owner.project_id, Uuid::new_v4());
      let credential = Credential::generate(invitation.project_id, invitation.member_id);
      self
        .store
        .command(
          Some(&self.owner),
          Command::Invite {
            name: name.into(),
            invitation: Credential::from_bearer(&invitation.bearer()).unwrap(),
          },
        )
        .unwrap();
      self
        .store
        .command(
          None,
          Command::Join {
            invitation,
            credential: Credential::from_bearer(&credential.bearer()).unwrap(),
          },
        )
        .unwrap();
      credential
    }

    fn snapshot(&self) -> ProjectSnapshot {
      let Reply::Snapshot(snapshot) = self.store.command(Some(&self.owner), Command::Snapshot).unwrap() else {
        panic!("Expected project snapshot")
      };
      snapshot
    }

    fn change(&self, actor: &Credential, change: Change) {
      self
        .store
        .command(
          Some(actor),
          Command::Update {
            expected_revision: self.snapshot().board_revision,
            change,
          },
        )
        .unwrap();
    }
  }

  fn report(id: Uuid, note: &str) -> Command {
    Command::ReportBlocker {
      task: "review".into(),
      id,
      note: note.into(),
    }
  }

  fn resolve(id: Uuid, note: &str) -> Command {
    Command::ResolveBlocker { id, note: note.into() }
  }

  fn record(reply: Reply) -> Blocker {
    let Reply::Blocker(blocker) = reply else {
      panic!("Expected blocker record")
    };
    blocker
  }

  #[test]
  fn reports_are_idempotent_at_the_same_activity_revision_and_survive_revocation() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    let reviewer = fixture.invite("reviewer");
    let path = fixture.store.path.clone();
    update_private_json(&path, MAX_PROJECT_BYTES, |value: Option<serde_json::Value>| {
      let mut state = value.unwrap();
      state["version"] = serde_json::json!(STATE_VERSION - 1);
      assert!(state.get("blockers").is_none());
      Ok(state)
    })
    .map_err(anyhow::Error::msg)?;
    let before = fixture.snapshot();
    let id = Uuid::new_v4();
    let note = "Inspect the workflow configuration.";
    let blocker = record(fixture.store.command(Some(&reviewer), report(id, note)).unwrap());
    assert_eq!(blocker.reported_by, reviewer.member_id);
    assert_eq!(blocker.reporter, "reviewer");
    assert_eq!(fixture.store.read()?.version, STATE_VERSION);
    let after = fixture.snapshot();
    assert_eq!(after.revision, before.revision + 1);
    assert_eq!(after.board_revision, before.board_revision);
    assert_eq!(after.blockers, vec![blocker.clone()]);
    assert_eq!(
      record(fixture.store.command(Some(&reviewer), report(id, note)).unwrap()),
      blocker
    );
    assert!(matches!(
      fixture
        .store
        .command(Some(&reviewer), report(id, "A different report.")),
      Err(ProjectError::Conflict(_))
    ));
    assert!(matches!(
      fixture.store.command(Some(&fixture.owner), report(id, note)),
      Err(ProjectError::Conflict(_))
    ));
    assert_eq!(fixture.snapshot().revision, after.revision);

    fixture
      .store
      .command(
        Some(&fixture.owner),
        Command::Update {
          expected_revision: before.board_revision,
          change: Change::Complete {
            task: "review".into(),
            note: "Reviewed.".into(),
          },
        },
      )
      .unwrap();
    assert_eq!(
      record(fixture.store.command(Some(&reviewer), report(id, note)).unwrap()),
      blocker
    );
    assert!(matches!(
      fixture.store.command(Some(&reviewer), report(Uuid::new_v4(), note)),
      Err(ProjectError::Conflict(_))
    ));
    fixture
      .store
      .command(
        Some(&fixture.owner),
        Command::Revoke {
          name: "reviewer".into(),
        },
      )
      .unwrap();
    fixture.store = Store::new(path);
    assert_eq!(fixture.snapshot().blockers, vec![blocker]);
    assert!(matches!(
      fixture.store.command(Some(&reviewer), report(id, note)),
      Err(ProjectError::Unauthorized)
    ));
    let closed = fixture.snapshot();
    let resolved = record(
      fixture
        .store
        .command(Some(&fixture.owner), resolve(id, "Confirmed."))
        .unwrap(),
    );
    assert_eq!(resolved.reporter, "reviewer");
    assert_eq!(resolved.resolution.unwrap().resolver, "owner");
    assert_eq!(fixture.snapshot().board_revision, closed.board_revision);
    assert_eq!(fixture.snapshot().revision, closed.revision + 1);
    Ok(())
  }

  #[test]
  fn resolution_is_immutable_and_exact_replay_survives_handoff() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let author = fixture.invite("author");
    let reviewer = fixture.invite("reviewer");
    let witness = fixture.invite("witness");
    let handoff = |to: &str| Change::Handoff {
      task: "review".into(),
      to: to.into(),
      note: "Continue the review.".into(),
    };
    fixture.change(&fixture.owner, handoff("reviewer"));
    let replay_after = fixture.snapshot().revision;
    let id = Uuid::new_v4();
    let before = record(
      fixture
        .store
        .command(Some(&author), report(id, "A check stalled."))
        .unwrap(),
    );
    assert!(matches!(
      fixture.store.command(Some(&witness), resolve(id, "Unconfirmed.")),
      Err(ProjectError::Forbidden)
    ));
    let cursor = fixture.snapshot().revision;
    let resolved = record(
      fixture
        .store
        .command(Some(&reviewer), resolve(id, "It completed."))
        .unwrap(),
    );
    assert_eq!(fixture.snapshot().revision, cursor + 1);
    let result = resolved.resolution.as_ref().unwrap();
    assert_eq!((result.by, result.resolver.as_str()), (reviewer.member_id, "reviewer"));
    assert!(result.resolved_at >= before.reported_at);

    fixture.change(&fixture.owner, handoff("witness"));
    let cursor = fixture.snapshot().revision;
    assert_eq!(
      record(
        fixture
          .store
          .command(Some(&reviewer), resolve(id, "It completed."))
          .unwrap()
      ),
      resolved
    );
    assert_eq!(fixture.snapshot().revision, cursor);
    assert!(matches!(
      fixture.store.command(Some(&witness), resolve(id, "It completed.")),
      Err(ProjectError::Conflict(_))
    ));
    assert!(matches!(
      fixture.store.command(Some(&author), resolve(id, "Overwrite it.")),
      Err(ProjectError::Conflict(_))
    ));

    let reopened = Store::new(fixture.store.path.clone());
    let Reply::Timeline(replay) = reopened
      .command(
        Some(&witness),
        Command::Timeline {
          task: "review".into(),
          after: Some(replay_after),
        },
      )
      .unwrap()
    else {
      panic!("expected task timeline");
    };
    assert!(!replay.history_gap);
    assert_eq!(replay.through_revision, cursor);
    assert_eq!(replay.events.len(), 3);
    assert_eq!(replay.events[0].revision, replay_after + 1);
    assert_eq!(replay.events[0].reported_by, Some(author.member_id));
    assert_eq!(replay.events[0].activity, Activity::BlockerReported { blocker: id });
    assert_eq!(replay.events[1].revision, replay_after + 2);
    assert_eq!(replay.events[1].reported_by, Some(reviewer.member_id));
    assert_eq!(replay.events[1].activity, Activity::BlockerResolved { blocker: id });
    let serialized = serde_json::to_string(&replay)?;
    assert!(!serialized.contains("A check stalled."));
    assert!(!serialized.contains("It completed."));

    let author_blocker = Uuid::new_v4();
    fixture
      .store
      .command(Some(&author), report(author_blocker, "A test was delayed."))
      .unwrap();
    let confirmed = record(
      fixture
        .store
        .command(Some(&author), resolve(author_blocker, "The test finished."))
        .unwrap(),
    );
    assert_eq!(confirmed.resolution.unwrap().by, author.member_id);

    let second = Uuid::new_v4();
    fixture
      .store
      .command(Some(&author), report(second, "Another check stalled."))
      .unwrap();
    fixture.change(
      &witness,
      Change::Complete {
        task: "review".into(),
        note: "Reviewed.".into(),
      },
    );
    let resolved = record(
      fixture
        .store
        .command(Some(&witness), resolve(second, "Also completed."))
        .unwrap(),
    );
    assert_eq!(resolved.resolution.unwrap().by, witness.member_id);
    Ok(())
  }
}
