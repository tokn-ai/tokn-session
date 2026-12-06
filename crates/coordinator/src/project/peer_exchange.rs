use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::board::{validate_slug, validate_text};

use super::reviews::{ReviewEvidence, SharedReviewLink};
use super::{Access, ProjectError, ProjectResult, State, invalid, unknown_task};

const MAX_PEER_REQUESTS: usize = 256;
const MAX_PEER_TEXT_BYTES: usize = 1024;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PeerRequestKind {
  Review,
  Clarify,
  Verify,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PeerRequestInput {
  pub(crate) id: Uuid,
  pub(crate) recipient: Uuid,
  pub(crate) task: String,
  pub(crate) kind: PeerRequestKind,
  pub(crate) note: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PeerReviewInput {
  pub(crate) id: Uuid,
  pub(crate) recipient: Uuid,
  pub(crate) job: Uuid,
  pub(crate) epoch: u64,
  pub(crate) base_sha: String,
  pub(crate) head_sha: String,
  pub(crate) note: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PinnedPeerReview {
  pub(crate) job: Uuid,
  pub(crate) epoch: u64,
  pub(crate) base_sha: String,
  pub(crate) head_sha: String,
  pub(crate) link: SharedReviewLink,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PeerReviewStatus {
  Current,
  Superseded,
  Unavailable,
}

impl PeerReviewStatus {
  pub(crate) fn label(self) -> &'static str {
    match self {
      Self::Current => "Current",
      Self::Superseded => "Superseded",
      Self::Unavailable => "Unavailable",
    }
  }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PeerOutcome {
  Answered,
  Blocked,
  Declined,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PeerResponseInput {
  pub(crate) outcome: PeerOutcome,
  pub(crate) summary: String,
  #[serde(default)]
  pub(crate) shared_job: Option<Uuid>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PeerResult {
  pub(crate) summary: String,
  pub(crate) shared_job: Option<Uuid>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum PeerState {
  Pending,
  Answered { result: PeerResult },
  Blocked { result: PeerResult },
  Declined { result: PeerResult },
  Cancelled,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PeerRequest {
  pub(crate) id: Uuid,
  pub(crate) sender: Uuid,
  pub(crate) recipient: Uuid,
  pub(crate) task: String,
  pub(crate) kind: PeerRequestKind,
  pub(crate) note: String,
  pub(crate) revision: u64,
  pub(crate) state: PeerState,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub(crate) pinned_review: Option<PinnedPeerReview>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PeerPending {
  pub(crate) incoming: usize,
  pub(crate) outgoing: usize,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PeerInbox {
  pub(crate) pending: PeerPending,
  pub(crate) requests: Vec<PeerRequest>,
  #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
  pub(crate) review_states: BTreeMap<Uuid, PeerReviewStatus>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PeerExchange {
  requests: Vec<PeerRequest>,
  #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
  routes: BTreeMap<Uuid, u64>,
}

impl PeerExchange {
  pub(super) fn is_empty(&self) -> bool {
    self.requests.is_empty()
  }

  fn index(&self, id: Uuid) -> Option<usize> {
    self.requests.iter().position(|request| request.id == id)
  }

  fn visible(&self, member: Uuid) -> impl DoubleEndedIterator<Item = &PeerRequest> {
    self
      .requests
      .iter()
      .filter(move |request| request.is_participant(member))
  }
}

impl State {
  pub(super) fn request_peer(&mut self, sender: Uuid, input: PeerRequestInput) -> ProjectResult<PeerRequest> {
    self.require_peer_actor(sender)?;
    if let Some(index) = self.peer_exchange.index(input.id) {
      let previous = &self.peer_exchange.requests[index];
      if previous.matches(sender, &input) {
        return Ok(previous.clone());
      }
      return Err(conflict("This peer request ID is already used"));
    }
    self.validate_peer_destination(sender, input.id, input.recipient)?;
    validate_slug(&input.task).map_err(invalid)?;
    if !self.tasks.contains_key(&input.task) {
      return Err(unknown_task());
    }
    self.save_peer_request(sender, input, None)
  }

  pub(super) fn request_peer_review(&mut self, sender: Uuid, input: PeerReviewInput) -> ProjectResult<PeerRequest> {
    self.require_peer_actor(sender)?;
    if let Some(index) = self.peer_exchange.index(input.id) {
      let previous = &self.peer_exchange.requests[index];
      if previous.matches_review(sender, &input) {
        return Ok(previous.clone());
      }
      return Err(conflict("This peer request ID is already used"));
    }
    self.validate_peer_destination(sender, input.id, input.recipient)?;
    let job = self
      .jobs
      .get(&input.job)
      .ok_or_else(|| invalid_message("Unknown project job"))?;
    let task = &job.admission.job.task;
    if !self.tasks.contains_key(task) {
      return Err(unknown_task());
    }
    let (link, epoch, evidence) = self
      .open_peer_review(input.job)
      .ok_or_else(|| conflict("Publish current evidence for the open pull request before requesting a review"))?;
    if epoch != input.epoch || evidence.base_sha != input.base_sha || evidence.head_sha != input.head_sha {
      return Err(conflict(
        "The review revision changed. Read its current epoch and commits",
      ));
    }
    let pin = PinnedPeerReview {
      job: input.job,
      epoch,
      base_sha: input.base_sha,
      head_sha: input.head_sha,
      link: link.clone(),
    };
    self.save_peer_request(
      sender,
      PeerRequestInput {
        id: input.id,
        recipient: input.recipient,
        task: task.clone(),
        kind: PeerRequestKind::Review,
        note: input.note,
      },
      Some(pin),
    )
  }

  fn save_peer_request(
    &mut self,
    sender: Uuid,
    input: PeerRequestInput,
    pinned_review: Option<PinnedPeerReview>,
  ) -> ProjectResult<PeerRequest> {
    validate_peer_text(&input.note, "Peer request note")?;
    if self.peer_exchange.requests.len() >= MAX_PEER_REQUESTS {
      return Err(conflict("The project reached its peer request limit"));
    }
    let request = PeerRequest {
      id: input.id,
      sender,
      recipient: input.recipient,
      task: input.task,
      kind: input.kind,
      note: input.note,
      revision: 1,
      state: PeerState::Pending,
      pinned_review,
    };
    self.peer_exchange.requests.push(request.clone());
    self.advance_activity();
    Ok(request)
  }

  pub(super) fn answer_peer(
    &mut self,
    recipient: Uuid,
    id: Uuid,
    expected_revision: u64,
    input: PeerResponseInput,
  ) -> ProjectResult<PeerRequest> {
    let index = self.peer_request_index(recipient, id)?;
    let request = &self.peer_exchange.requests[index];
    if request.recipient != recipient || !self.is_active_peer_member(request.sender) {
      return Err(ProjectError::Forbidden);
    }
    request.check_pending(expected_revision)?;
    validate_peer_text(&input.summary, "Peer response summary")?;
    if let Some(job) = input.shared_job
      && !self
        .jobs
        .get(&job)
        .is_some_and(|record| record.admission.job.task == request.task)
    {
      return Err(invalid_message(
        "Choose a shared job on the same task as this peer request",
      ));
    }
    let result = PeerResult {
      summary: input.summary,
      shared_job: input.shared_job,
    };
    let state = match input.outcome {
      PeerOutcome::Answered => PeerState::Answered { result },
      PeerOutcome::Blocked => PeerState::Blocked { result },
      PeerOutcome::Declined => PeerState::Declined { result },
    };
    Ok(self.settle_peer(index, state))
  }

  pub(super) fn cancel_peer(&mut self, sender: Uuid, id: Uuid, expected_revision: u64) -> ProjectResult<PeerRequest> {
    let index = self.peer_request_index(sender, id)?;
    let request = &self.peer_exchange.requests[index];
    if request.sender != sender {
      return Err(ProjectError::Forbidden);
    }
    request.check_pending(expected_revision)?;
    Ok(self.settle_peer(index, PeerState::Cancelled))
  }

  pub(super) fn route_peer(&mut self, sender: Uuid, id: Uuid, expected_revision: u64) -> ProjectResult<PeerRequest> {
    let index = self.peer_request_index(sender, id)?;
    let request = &self.peer_exchange.requests[index];
    if request.sender != sender || !self.is_active_peer_member(request.recipient) {
      return Err(ProjectError::Forbidden);
    }
    request.check_pending(expected_revision)?;
    // The route authorizes delivery of this exact request. Its content and
    // revision are shared with the manual import path.
    self.peer_exchange.routes.insert(id, expected_revision);
    Ok(request.clone())
  }

  pub(super) fn routed_peers(&self, recipient: Uuid, sender: Uuid, task: &str) -> ProjectResult<Vec<PeerRequest>> {
    self.require_peer_actor(recipient)?;
    validate_slug(task).map_err(invalid)?;
    if !self.is_active_peer_member(sender) {
      return Ok(Vec::new());
    }
    Ok(
      self
        .peer_exchange
        .requests
        .iter()
        .filter(|request| {
          request.recipient == recipient
            && request.sender == sender
            && request.task == task
            && request.state == PeerState::Pending
            && self.peer_exchange.routes.get(&request.id) == Some(&request.revision)
        })
        .cloned()
        .collect(),
    )
  }

  pub(super) fn peer_request(&self, member: Uuid, id: Uuid) -> ProjectResult<Option<PeerRequest>> {
    self.require_peer_actor(member)?;
    Ok(
      self
        .peer_exchange
        .visible(member)
        .find(|request| request.id == id)
        .cloned(),
    )
  }

  pub(super) fn peer_inbox(&self, member: Uuid) -> ProjectResult<PeerInbox> {
    let pending = self.peer_pending(member)?;
    let requests: Vec<_> = self.peer_exchange.visible(member).rev().cloned().collect();
    let review_states = requests
      .iter()
      .filter_map(|request| {
        let pin = request.pinned_review.as_ref()?;
        Some((request.id, self.peer_review_status(&request.task, pin)))
      })
      .collect();
    Ok(PeerInbox {
      pending,
      requests,
      review_states,
    })
  }

  /// Pending counts reflect requests whose counterpart can still participate.
  pub(super) fn peer_pending(&self, member: Uuid) -> ProjectResult<PeerPending> {
    self.require_peer_actor(member)?;
    let mut pending = PeerPending::default();
    for request in self
      .peer_exchange
      .visible(member)
      .filter(|request| request.state == PeerState::Pending)
    {
      if request.recipient == member && self.is_active_peer_member(request.sender) {
        pending.incoming += 1;
      }
      if request.sender == member && self.is_active_peer_member(request.recipient) {
        pending.outgoing += 1;
      }
    }
    Ok(pending)
  }

  fn peer_request_index(&self, member: Uuid, id: Uuid) -> ProjectResult<usize> {
    self.require_peer_actor(member)?;
    self
      .peer_exchange
      .index(id)
      .filter(|&index| self.peer_exchange.requests[index].is_participant(member))
      .ok_or_else(|| invalid_message("Unknown peer request"))
  }

  fn open_peer_review(&self, job: Uuid) -> Option<(&SharedReviewLink, u64, &ReviewEvidence)> {
    self
      .reviews
      .get(&job)?
      .observed_revision()
      .filter(|(_, _, evidence)| evidence.open)
  }

  fn peer_review_status(&self, task: &str, pin: &PinnedPeerReview) -> PeerReviewStatus {
    if !self.tasks.contains_key(task) || self.jobs.get(&pin.job).is_none_or(|job| job.admission.job.task != task) {
      return PeerReviewStatus::Unavailable;
    }
    match self.open_peer_review(pin.job) {
      Some((link, epoch, evidence)) if link == &pin.link => {
        if epoch == pin.epoch && evidence.base_sha == pin.base_sha && evidence.head_sha == pin.head_sha {
          PeerReviewStatus::Current
        } else {
          PeerReviewStatus::Superseded
        }
      }
      _ => PeerReviewStatus::Unavailable,
    }
  }

  fn validate_peer_destination(&self, sender: Uuid, id: Uuid, recipient: Uuid) -> ProjectResult<()> {
    if id.is_nil() {
      return Err(invalid_message("Invalid peer request ID"));
    }
    if recipient == sender || !self.is_active_peer_member(recipient) {
      return Err(invalid_message("Choose a different, active project member"));
    }
    Ok(())
  }

  fn is_active_peer_member(&self, member: Uuid) -> bool {
    self
      .members
      .get(&member)
      .is_some_and(|member| matches!(member.access, Access::Active { .. }))
  }

  fn require_peer_actor(&self, member: Uuid) -> ProjectResult<()> {
    if self.is_active_peer_member(member) {
      Ok(())
    } else {
      Err(ProjectError::Unauthorized)
    }
  }

  fn settle_peer(&mut self, index: usize, state: PeerState) -> PeerRequest {
    let request = &mut self.peer_exchange.requests[index];
    self.peer_exchange.routes.remove(&request.id);
    request.state = state;
    request.revision += 1;
    let request = request.clone();
    self.advance_activity();
    request
  }
}

impl PeerRequest {
  fn is_participant(&self, member: Uuid) -> bool {
    self.sender == member || self.recipient == member
  }

  fn matches(&self, sender: Uuid, input: &PeerRequestInput) -> bool {
    self.pinned_review.is_none()
      && self.sender == sender
      && self.recipient == input.recipient
      && self.task == input.task
      && self.kind == input.kind
      && self.note == input.note
  }

  fn matches_review(&self, sender: Uuid, input: &PeerReviewInput) -> bool {
    self.sender == sender
      && self.recipient == input.recipient
      && self.kind == PeerRequestKind::Review
      && self.note == input.note
      && self.pinned_review.as_ref().is_some_and(|pin| {
        pin.job == input.job
          && pin.epoch == input.epoch
          && pin.base_sha == input.base_sha
          && pin.head_sha == input.head_sha
      })
  }

  fn check_pending(&self, expected_revision: u64) -> ProjectResult<()> {
    if self.revision != expected_revision {
      return Err(conflict("Peer request changed. Read its current revision and retry"));
    }
    if self.state != PeerState::Pending {
      return Err(conflict("This peer request is already closed"));
    }
    Ok(())
  }
}

fn validate_peer_text(text: &str, label: &str) -> ProjectResult<()> {
  validate_text(text, label, MAX_PEER_TEXT_BYTES).map_err(invalid)?;
  if text
    .chars()
    .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))
  {
    return Err(invalid_message(
      "Peer exchange text contains unsupported control characters",
    ));
  }
  Ok(())
}

fn invalid_message(message: &str) -> ProjectError {
  ProjectError::Invalid(message.into())
}

fn conflict(message: &str) -> ProjectError {
  ProjectError::Conflict(message.into())
}

#[cfg(test)]
mod tests {
  use super::super::{Change, reviews::CiState};
  use super::super::{Command, Credential, MAX_PROJECT_BYTES, Reply, STATE_VERSION, SharedTarget, Store, jobs::Admit};
  use super::*;
  use crate::board::Task;
  use anyhow::Result;

  struct Team {
    state: State,
    owner: Uuid,
    sender: Uuid,
    recipient: Uuid,
  }

  fn team() -> Result<Team> {
    let directory = tempfile::tempdir()?;
    let store = Store::new(directory.path().join("state.json"));
    let owner = Credential::generate(Uuid::new_v4(), Uuid::new_v4());
    store.init(
      &owner,
      "owner",
      "Shared project brief.".into(),
      vec![
        Task::new("design", "recipient", "Verify the design.")?,
        Task::new("implementation", "recipient", "Verify the changes.")?,
      ],
    )?;
    let mut state = store.read()?;
    let mut invite = |name: &str| {
      let participant = Uuid::new_v4();
      let invitation = Credential::generate(owner.project_id, participant);
      let credential = Credential::generate(owner.project_id, participant);
      state.invite(name.into(), &invitation).unwrap();
      state.join(&invitation, &credential).unwrap();
      participant
    };
    let sender = invite("sender");
    let recipient = invite("recipient");
    Ok(Team {
      state,
      owner: owner.member_id,
      sender,
      recipient,
    })
  }

  fn input(recipient: Uuid) -> PeerRequestInput {
    PeerRequestInput {
      id: Uuid::new_v4(),
      recipient,
      task: "design".into(),
      kind: PeerRequestKind::Verify,
      note: "Please verify the scoped design claim.".into(),
    }
  }

  fn answer(shared_job: Option<Uuid>) -> PeerResponseInput {
    PeerResponseInput {
      outcome: PeerOutcome::Answered,
      summary: "Verified the requested claim.".into(),
      shared_job,
    }
  }

  #[test]
  fn route_markers_survive_restart_without_changing_the_peer_or_project_revision() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("state.json");
    let store = Store::new(path.clone());
    let owner = Credential::generate(Uuid::new_v4(), Uuid::new_v4());
    store.init(
      &owner,
      "owner",
      "Shared project brief.".into(),
      vec![
        Task::new("design", "recipient", "Verify the design.")?,
        Task::new("implementation", "recipient", "Verify the implementation.")?,
      ],
    )?;
    let join = |name: &str| {
      let invitation = Credential::generate(owner.project_id, Uuid::new_v4());
      let credential = Credential::generate(owner.project_id, invitation.member_id);
      store
        .command(
          Some(&owner),
          Command::Invite {
            name: name.to_owned(),
            invitation: Credential::from_bearer(&invitation.bearer()).unwrap(),
          },
        )
        .unwrap();
      store
        .command(
          None,
          Command::Join {
            invitation,
            credential: Credential::from_bearer(&credential.bearer()).unwrap(),
          },
        )
        .unwrap();
      credential
    };
    let sender = join("sender");
    let recipient = join("recipient");
    let send = |task: &str| {
      let Reply::PeerRequest(Some(request)) = store
        .command(
          Some(&sender),
          Command::SendPeer {
            input: PeerRequestInput {
              task: task.to_owned(),
              ..input(recipient.member_id)
            },
          },
        )
        .unwrap()
      else {
        unreachable!();
      };
      request
    };
    let first = send("design");
    let second = send("design");
    let manual = send("design");
    let different_task = send("implementation");

    tokn_session_storage::update_private_json(&path, MAX_PROJECT_BYTES, |state: Option<State>| {
      let mut state = state.unwrap();
      state.version = STATE_VERSION - 1;
      Ok(state)
    })
    .map_err(anyhow::Error::msg)?;
    let before = store.read()?;
    assert!(serde_json::to_value(&before.peer_exchange)?.get("routes").is_none());
    let changes = store.subscribe();
    let route = |actor, id, expected_revision| store.command(Some(actor), Command::RoutePeer { id, expected_revision });
    let read = |store: &Store, actor: &Credential, source| {
      store.command(
        Some(actor),
        Command::RoutedPeers {
          sender: source,
          task: "design".into(),
        },
      )
    };
    assert!(
      matches!(read(&store, &recipient, sender.member_id).unwrap(), Reply::RoutedPeers(items) if items.is_empty())
    );
    assert!(matches!(route(&sender, first.id, 2), Err(ProjectError::Conflict(_))));
    assert!(matches!(route(&recipient, first.id, 1), Err(ProjectError::Forbidden)));
    assert!(matches!(route(&owner, first.id, 1), Err(ProjectError::Invalid(_))));
    for request in [&second, &different_task, &first, &first] {
      assert!(matches!(
        route(&sender, request.id, request.revision).unwrap(),
        Reply::PeerRequest(Some(current)) if current == *request
      ));
    }
    assert!(!changes.has_changed()?);

    let restarted = Store::new(path);
    let after = restarted.read()?;
    assert_eq!(after.version, STATE_VERSION);
    assert_eq!(after.revision, before.revision);
    assert_eq!(after.board_revision(), before.board_revision());
    assert_eq!(
      after.peer_inbox(recipient.member_id).unwrap(),
      before.peer_inbox(recipient.member_id).unwrap()
    );
    assert!(matches!(
      read(&restarted, &recipient, sender.member_id).unwrap(),
      Reply::RoutedPeers(items) if items == vec![first.clone(), second.clone()]
    ));
    for (actor, source) in [
      (&sender, sender.member_id),
      (&owner, sender.member_id),
      (&recipient, owner.member_id),
    ] {
      assert!(matches!(read(&restarted, actor, source).unwrap(), Reply::RoutedPeers(items) if items.is_empty()));
    }

    restarted
      .command(
        Some(&recipient),
        Command::AnswerPeer {
          id: first.id,
          expected_revision: first.revision,
          input: answer(None),
        },
      )
      .unwrap();
    restarted
      .command(
        Some(&sender),
        Command::CancelPeer {
          id: second.id,
          expected_revision: second.revision,
        },
      )
      .unwrap();
    let state = restarted.read()?;
    assert_eq!(state.peer_exchange.routes.len(), 1);
    assert!(state.peer_exchange.routes.contains_key(&different_task.id));
    assert_eq!(
      state.peer_request(recipient.member_id, manual.id).unwrap(),
      Some(manual)
    );
    assert!(
      matches!(read(&restarted, &recipient, sender.member_id).unwrap(), Reply::RoutedPeers(items) if items.is_empty())
    );
    Ok(())
  }

  #[test]
  fn peer_routes_require_both_members_to_remain_active() -> Result<()> {
    let Team {
      mut state,
      sender,
      recipient,
      ..
    } = team()?;
    let request = state.request_peer(sender, input(recipient)).unwrap();
    state.route_peer(sender, request.id, request.revision).unwrap();
    state.revoke("sender").unwrap();
    assert!(state.routed_peers(recipient, sender, "design").unwrap().is_empty());
    assert_eq!(state.peer_request(recipient, request.id).unwrap(), Some(request));

    let Team {
      mut state,
      sender,
      recipient,
      ..
    } = team()?;
    let request = state.request_peer(sender, input(recipient)).unwrap();
    state.revoke("recipient").unwrap();
    assert!(matches!(
      state.route_peer(sender, request.id, request.revision),
      Err(ProjectError::Forbidden)
    ));
    assert!(matches!(
      state.routed_peers(recipient, sender, "design"),
      Err(ProjectError::Unauthorized)
    ));
    Ok(())
  }

  fn admit(state: &mut State, owner: Uuid, task: &str) -> Uuid {
    let job = Uuid::new_v4();
    state
      .admit_job(
        owner,
        "recipient",
        Admit {
          id: job,
          runner_id: Uuid::new_v4(),
          task: task.into(),
          expected_revision: state.board_revision(),
          provider: "pi".into(),
          preparation_revision: None,
          target: SharedTarget {
            repository: None,
            branch: Some("feature/project".into()),
            head: "a".repeat(40),
            base_ref: "refs/heads/dev".into(),
            base_head: "b".repeat(40),
            dirty: false,
          },
        },
      )
      .unwrap();
    job
  }

  fn pull_review(job: Uuid, recipient: Uuid) -> (PeerReviewInput, SharedReviewLink, ReviewEvidence) {
    let link = SharedReviewLink {
      repository_id: 51,
      repository: "fixture/reviews".into(),
      number: 7,
      base_branch: "dev".into(),
      head_branch: "feature/project".into(),
    };
    let evidence = ReviewEvidence {
      base_sha: "b".repeat(40),
      head_sha: "a".repeat(40),
      ci: CiState::Pending,
      failure_diagnostics: None,
      open: true,
      draft: false,
      merged: false,
      merge_commit: None,
    };
    let input = PeerReviewInput {
      id: Uuid::new_v4(),
      recipient,
      job,
      epoch: 1,
      base_sha: evidence.base_sha.clone(),
      head_sha: evidence.head_sha.clone(),
      note: "Please review the pinned revision.".into(),
    };
    (input, link, evidence)
  }

  #[test]
  fn pinned_review_requires_exact_open_shared_evidence_and_uses_the_job_task() -> Result<()> {
    let Team {
      mut state,
      sender,
      recipient,
      ..
    } = team()?;
    let job = admit(&mut state, recipient, "implementation");
    let (input, link, evidence) = pull_review(job, recipient);
    assert!(matches!(
      state.request_peer_review(sender, input.clone()),
      Err(ProjectError::Conflict(_))
    ));
    let linked = state.link_review(job, recipient, link.clone()).unwrap();
    assert!(matches!(
      state.request_peer_review(sender, input.clone()),
      Err(ProjectError::Conflict(_))
    ));
    let observed = state.publish_review(job, linked.revision, evidence.clone()).unwrap();
    for mismatch in [
      PeerReviewInput {
        epoch: 2,
        ..input.clone()
      },
      PeerReviewInput {
        base_sha: "c".repeat(40),
        ..input.clone()
      },
      PeerReviewInput {
        head_sha: "d".repeat(40),
        ..input.clone()
      },
    ] {
      assert!(matches!(
        state.request_peer_review(sender, mismatch),
        Err(ProjectError::Conflict(_))
      ));
    }
    let requested = state.request_peer_review(sender, input.clone()).unwrap();
    assert_eq!(requested.task, "implementation");
    assert_eq!(requested.kind, PeerRequestKind::Review);
    assert_eq!(requested.pinned_review.as_ref().unwrap().link, link);
    assert_eq!(
      state.peer_inbox(recipient).unwrap().review_states[&input.id],
      PeerReviewStatus::Current
    );
    state
      .publish_review(
        job,
        observed.revision,
        ReviewEvidence {
          open: false,
          ..evidence
        },
      )
      .unwrap();
    assert_eq!(
      state.peer_inbox(recipient).unwrap().review_states[&input.id],
      PeerReviewStatus::Unavailable
    );
    assert!(matches!(
      state.request_peer_review(
        sender,
        PeerReviewInput {
          id: Uuid::new_v4(),
          ..input
        }
      ),
      Err(ProjectError::Conflict(_))
    ));
    Ok(())
  }

  #[test]
  fn pinned_review_replays_after_revision_and_assignment_changes_with_private_status() -> Result<()> {
    let Team {
      mut state,
      owner,
      sender,
      recipient,
    } = team()?;
    let job = admit(&mut state, recipient, "design");
    let (input, link, evidence) = pull_review(job, recipient);
    let linked = state.link_review(job, recipient, link).unwrap();
    let observed = state.publish_review(job, linked.revision, evidence.clone()).unwrap();
    let old_revision = state.revision;
    let board_revision = state.board_revision();
    let first = state.request_peer_review(sender, input.clone()).unwrap();
    assert_eq!(state.revision, old_revision + 1);
    assert_eq!(state.board_revision(), board_revision);
    assert_eq!(state.peer_inbox(sender).unwrap().pending.outgoing, 1);
    assert_eq!(state.peer_inbox(recipient).unwrap().pending.incoming, 1);
    assert!(state.peer_inbox(owner).unwrap().review_states.is_empty());
    assert!(state.peer_request(owner, input.id).unwrap().is_none());
    let plain = PeerRequestInput {
      id: input.id,
      recipient,
      task: "design".into(),
      kind: PeerRequestKind::Review,
      note: input.note.clone(),
    };
    assert!(matches!(
      state.request_peer(sender, plain.clone()),
      Err(ProjectError::Conflict(_))
    ));
    let plain = state
      .request_peer(
        sender,
        PeerRequestInput {
          id: Uuid::new_v4(),
          ..plain
        },
      )
      .unwrap();
    assert!(matches!(
      state.request_peer_review(
        sender,
        PeerReviewInput {
          id: plain.id,
          ..input.clone()
        }
      ),
      Err(ProjectError::Conflict(_))
    ));

    let passing = state
      .publish_review(
        job,
        observed.revision,
        ReviewEvidence {
          ci: CiState::Passing,
          ..evidence.clone()
        },
      )
      .unwrap();
    assert_eq!(
      state.peer_inbox(recipient).unwrap().review_states[&input.id],
      PeerReviewStatus::Current
    );
    let revised = state
      .publish_review(
        job,
        passing.revision,
        ReviewEvidence {
          head_sha: "c".repeat(40),
          ..evidence.clone()
        },
      )
      .unwrap();
    let returned = state.publish_review(job, revised.revision, evidence).unwrap();
    assert_eq!(
      state.peer_inbox(recipient).unwrap().review_states[&input.id],
      PeerReviewStatus::Superseded
    );
    let next = state
      .request_peer_review(
        sender,
        PeerReviewInput {
          id: Uuid::new_v4(),
          recipient: owner,
          epoch: returned.epoch,
          ..input.clone()
        },
      )
      .unwrap();
    assert_eq!(
      state.peer_inbox(owner).unwrap().review_states,
      BTreeMap::from([(next.id, PeerReviewStatus::Current)])
    );
    assert!(state.peer_request(recipient, next.id).unwrap().is_none());

    state
      .change(
        state.board_revision(),
        "recipient",
        false,
        Change::Handoff {
          task: "design".into(),
          to: "sender".into(),
          note: "Continue the review workflow.".into(),
        },
      )
      .unwrap();
    state.revoke("recipient").unwrap();
    let mut restored: State = serde_json::from_slice(&serde_json::to_vec(&state)?)?;
    assert_eq!(restored.request_peer_review(sender, input.clone()).unwrap(), first);
    assert_eq!(restored.revision, state.revision);
    assert_eq!(restored.peer_inbox(sender).unwrap().pending.outgoing, 1);
    assert!(matches!(
      restored.peer_inbox(recipient),
      Err(ProjectError::Unauthorized)
    ));
    assert!(matches!(
      restored.request_peer_review(
        sender,
        PeerReviewInput {
          note: "Different scope".into(),
          ..input
        }
      ),
      Err(ProjectError::Conflict(_))
    ));
    Ok(())
  }

  #[test]
  fn requests_are_durable_idempotent_and_visible_only_to_active_participants() -> Result<()> {
    let Team {
      mut state,
      owner,
      sender,
      recipient,
    } = team()?;
    let input = input(recipient);
    let id = input.id;
    let revision = state.revision;
    let board_revision = state.board_revision();
    let requested = state.request_peer(sender, input.clone()).unwrap();
    assert_eq!(state.revision, revision + 1);
    assert_eq!(state.board_revision(), board_revision);
    assert_eq!(requested.sender, sender);
    assert_eq!(requested.state, PeerState::Pending);
    assert_eq!(
      state.peer_inbox(sender).unwrap().pending,
      PeerPending {
        incoming: 0,
        outgoing: 1
      }
    );
    assert_eq!(
      state.peer_inbox(recipient).unwrap().pending,
      PeerPending {
        incoming: 1,
        outgoing: 0
      }
    );
    assert_eq!(
      state.peer_inbox(owner).unwrap(),
      PeerInbox {
        pending: PeerPending::default(),
        requests: vec![],
        review_states: BTreeMap::new(),
      }
    );
    assert!(state.peer_request(owner, id).unwrap().is_none());
    assert!(matches!(
      state.peer_request(Uuid::new_v4(), id),
      Err(ProjectError::Unauthorized)
    ));
    let mut restored: State = serde_json::from_slice(&serde_json::to_vec(&state)?)?;
    assert_eq!(restored.request_peer(sender, input.clone()).unwrap(), requested);
    assert_eq!(restored.revision, revision + 1);
    assert!(matches!(
      restored.request_peer(
        sender,
        PeerRequestInput {
          kind: PeerRequestKind::Review,
          ..input
        }
      ),
      Err(ProjectError::Conflict(_))
    ));
    assert!(matches!(
      restored.cancel_peer(owner, id, 1),
      Err(ProjectError::Invalid(_))
    ));
    restored.revoke("sender").unwrap();
    assert!(matches!(
      restored.peer_request(sender, id),
      Err(ProjectError::Unauthorized)
    ));
    assert_eq!(restored.peer_inbox(recipient).unwrap().pending, PeerPending::default());
    assert_eq!(restored.peer_request(recipient, id).unwrap(), Some(requested));
    assert!(matches!(
      restored.answer_peer(recipient, id, 1, answer(None)),
      Err(ProjectError::Forbidden)
    ));
    Ok(())
  }

  #[test]
  fn recipient_result_binds_the_exact_task_and_cancellation_uses_the_same_cas() -> Result<()> {
    let Team {
      mut state,
      sender,
      recipient,
      ..
    } = team()?;
    let same_task = admit(&mut state, recipient, "design");
    let other_task = admit(&mut state, recipient, "implementation");
    let first = state.request_peer(sender, input(recipient)).unwrap();
    let next = state.request_peer(sender, input(recipient)).unwrap();
    assert_eq!(
      state.peer_inbox(recipient).unwrap().requests,
      vec![next.clone(), first.clone()]
    );
    assert!(matches!(
      state.answer_peer(sender, first.id, 1, answer(None)),
      Err(ProjectError::Forbidden)
    ));
    assert!(matches!(
      state.cancel_peer(recipient, next.id, 1),
      Err(ProjectError::Forbidden)
    ));
    assert!(matches!(
      state.answer_peer(recipient, first.id, 1, answer(Some(other_task))),
      Err(ProjectError::Invalid(_))
    ));
    assert!(matches!(
      state.answer_peer(recipient, first.id, 1, answer(Some(Uuid::new_v4()))),
      Err(ProjectError::Invalid(_))
    ));
    assert!(matches!(
      state.cancel_peer(sender, next.id, 0),
      Err(ProjectError::Conflict(_))
    ));
    let answered = state
      .answer_peer(recipient, first.id, 1, answer(Some(same_task)))
      .unwrap();
    assert_eq!(answered.revision, 2);
    assert_eq!(
      answered.state,
      PeerState::Answered {
        result: PeerResult {
          summary: "Verified the requested claim.".into(),
          shared_job: Some(same_task),
        }
      }
    );
    assert_eq!(state.peer_request(sender, first.id).unwrap(), Some(answered));
    assert!(matches!(
      state.answer_peer(recipient, first.id, 1, answer(None)),
      Err(ProjectError::Conflict(_))
    ));
    assert!(matches!(
      state.cancel_peer(sender, first.id, 2),
      Err(ProjectError::Conflict(_))
    ));
    let withdrawn = state.cancel_peer(sender, next.id, 1).unwrap();
    assert_eq!(withdrawn.state, PeerState::Cancelled);
    assert!(matches!(
      state.answer_peer(recipient, next.id, 2, answer(None)),
      Err(ProjectError::Conflict(_))
    ));
    assert_eq!(state.peer_pending(recipient).unwrap(), PeerPending::default());
    Ok(())
  }

  #[test]
  fn peer_messages_reject_unbounded_notes_and_unknown_payload_fields() -> Result<()> {
    let Team {
      mut state,
      sender,
      recipient,
      ..
    } = team()?;
    for bad in [
      PeerRequestInput {
        recipient: sender,
        ..input(recipient)
      },
      input(Uuid::new_v4()),
      PeerRequestInput {
        task: "missing".into(),
        ..input(recipient)
      },
      PeerRequestInput {
        note: "x".repeat(MAX_PEER_TEXT_BYTES + 1),
        ..input(recipient)
      },
      PeerRequestInput {
        note: "contains\u{1b}control".into(),
        ..input(recipient)
      },
    ] {
      assert!(matches!(state.request_peer(sender, bad), Err(ProjectError::Invalid(_))));
    }
    let request = state.request_peer(sender, input(recipient)).unwrap();
    assert!(matches!(
      state.answer_peer(
        recipient,
        request.id,
        1,
        PeerResponseInput {
          outcome: PeerOutcome::Declined,
          summary: " ".into(),
          shared_job: None,
        }
      ),
      Err(ProjectError::Invalid(_))
    ));
    let refused = state
      .answer_peer(
        recipient,
        request.id,
        1,
        PeerResponseInput {
          outcome: PeerOutcome::Declined,
          summary: "I am unavailable today.".into(),
          shared_job: None,
        },
      )
      .unwrap();
    assert!(matches!(refused.state, PeerState::Declined { .. }));
    let response_with_locator = serde_json::json!({
      "outcome": "answered", "summary": "The fixture succeeded", "session_key": "private locator"
    });
    assert!(serde_json::from_value::<PeerResponseInput>(response_with_locator).is_err());
    Ok(())
  }
}
