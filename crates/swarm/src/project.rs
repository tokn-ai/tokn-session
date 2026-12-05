mod artifact_cli;
mod artifacts;
mod attention;
mod blocker_cli;
mod blockers;
mod ci_inspect;
mod ci_watch;
mod cli;
mod coordinator;
mod feedback_route;
mod follow_up;
mod integration_close;
mod jobs;
mod local_job;
mod open_pr;
mod peer_cli;
mod peer_exchange;
mod prepare;
mod prepare_cli;
mod prepared_worktree;
mod publisher;
mod review_history;
mod review_job;
mod reviews;
mod revision;
mod stop;
mod task_cli;
mod timeline;
mod timeline_cli;
mod timeline_recording;
mod transport;
mod watch_process;
mod watcher_recovery;
mod worker_answer_prompt;
mod worker_answers;
mod worker_grants;
pub mod workspace;
mod worktree_job;

use artifacts::{Artifact, ArtifactCatalog, ArtifactInput, ArtifactSummary, DecisionInput};
use blockers::Blocker;
pub(crate) use cli::ProjectArgs;
pub use coordinator::run_workspace_coordinator_if_requested;
use integration_close::{IntegrationCompletion, IntegrationPin};
use jobs::StoredJob;
pub(super) use jobs::{JobAdmission, JobObservation, JobStatus, SharedJob, SharedTarget, WorktreeStatus};
use peer_exchange::{
  PeerExchange, PeerInbox, PeerPending, PeerRequest, PeerRequestInput, PeerResponseInput, PeerReviewInput,
};
use prepared_worktree::{PreparedWorktree, StoredPreparation};
pub use publisher::run_workspace_observer_if_requested;
use reviews::{
  DeliveryOutcome, FeedbackInput, FeedbackView, ProjectReview, ReportedReviewDecision, ReviewDecisionInput,
  ReviewEvidence, ReviewHistory, ReviewSummary, SharedReviewLink, StoredReview,
};
use timeline::{Journal, TimelineBatch};
use timeline_recording::ActivitySource;

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokn_session_storage::{read_private_json, update_private_json, update_private_json_with_compaction};
use uuid::Uuid;

use crate::board::{MAX_BRIEF_BYTES, Task, validate_slug, validate_text};

// Leave room for the bounded task timeline alongside existing project data.
const MAX_PROJECT_BYTES: u64 = 5 * 1024 * 1024;
const STATE_VERSION: u32 = 16;
const MAX_MEMBERS: usize = 64;
const MAX_INVITATION_HISTORY: usize = 1024;
const MAX_TASKS: usize = 128;
const INVITE_LIFETIME_SECONDS: u64 = 24 * 60 * 60;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Credential {
  project_id: Uuid,
  member_id: Uuid,
  secret: String,
}

impl Credential {
  fn generate(project_id: Uuid, member_id: Uuid) -> Self {
    Self {
      project_id,
      member_id,
      secret: format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple()),
    }
  }

  fn bearer(&self) -> String {
    format!(
      "{}.{}.{}",
      self.project_id.simple(),
      self.member_id.simple(),
      self.secret
    )
  }

  fn from_bearer(bearer: &str) -> Option<Self> {
    let (project_id, tail) = bearer.split_once('.')?;
    let (member_id, secret) = tail.split_once('.')?;
    let credential = Self {
      project_id: Uuid::parse_str(project_id).ok()?,
      member_id: Uuid::parse_str(member_id).ok()?,
      secret: secret.to_owned(),
    };
    credential.valid().then_some(credential)
  }

  fn valid(&self) -> bool {
    !self.project_id.is_nil()
      && !self.member_id.is_nil()
      && self.secret.len() == 64
      && self.secret.bytes().all(|byte| byte.is_ascii_hexdigit())
  }

  fn digest(&self) -> blake3::Hash {
    blake3::derive_key("tokn swarm project credential v1", self.bearer().as_bytes()).into()
  }
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
enum Command {
  Snapshot,
  Timeline {
    task: String,
    after: Option<u64>,
  },
  Invite {
    name: String,
    invitation: Credential,
  },
  Join {
    invitation: Credential,
    credential: Credential,
  },
  Revoke {
    name: String,
  },
  Update {
    expected_revision: u64,
    change: Change,
  },
  CompleteIntegrated {
    task: String,
    expected_board_revision: u64,
    integration: IntegrationPin,
  },
  PublishPreparedWorktree {
    task: String,
    publication_id: Uuid,
    expected_board_revision: u64,
    expected_preparation_revision: Option<u64>,
    target: SharedTarget,
  },
  AdmitJob {
    id: Uuid,
    runner_id: Uuid,
    task: String,
    expected_revision: u64,
    provider: String,
    target: SharedTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    preparation_revision: Option<u64>,
  },
  ObserveJob {
    id: Uuid,
    expected_revision: u64,
    observation: JobObservation,
  },
  Job {
    id: Uuid,
  },
  LinkReview {
    job: Uuid,
    link: SharedReviewLink,
  },
  Review {
    job: Uuid,
  },
  ReviewHistory {
    job: Uuid,
  },
  PublishReview {
    job: Uuid,
    expected_revision: u64,
    evidence: ReviewEvidence,
  },
  ReportReviewDecision {
    job: Uuid,
    input: ReviewDecisionInput,
  },
  QueueFeedback {
    job: Uuid,
    input: FeedbackInput,
  },
  ClaimFeedback {
    job: Uuid,
    id: Uuid,
    expected_revision: u64,
    action_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    automatic_reviewer: Option<Uuid>,
  },
  FinishFeedback {
    job: Uuid,
    id: Uuid,
    expected_revision: u64,
    action_id: Uuid,
    outcome: DeliveryOutcome,
  },
  PeerInbox,
  PeerRequest {
    id: Uuid,
  },
  RoutedPeers {
    sender: Uuid,
    task: String,
  },
  SendPeer {
    input: PeerRequestInput,
  },
  SendPeerReview {
    input: PeerReviewInput,
  },
  AnswerPeer {
    id: Uuid,
    expected_revision: u64,
    input: PeerResponseInput,
  },
  CancelPeer {
    id: Uuid,
    expected_revision: u64,
  },
  RoutePeer {
    id: Uuid,
    expected_revision: u64,
  },
  Artifact {
    id: Uuid,
  },
  PublishArtifact {
    input: ArtifactInput,
  },
  DecideArtifact {
    id: Uuid,
    expected_revision: u64,
    input: DecisionInput,
  },
  ReportBlocker {
    task: String,
    id: Uuid,
    note: String,
  },
  ResolveBlocker {
    id: Uuid,
    note: String,
  },
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Change {
  Add {
    task: String,
    assignee: String,
    prompt: String,
  },
  Handoff {
    task: String,
    to: String,
    note: String,
  },
  Complete {
    task: String,
    note: String,
  },
  SetBrief {
    brief: String,
  },
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
enum Reply {
  Snapshot(ProjectSnapshot),
  Timeline(TimelineBatch),
  IntegratedCompletion(IntegrationCompletion),
  Job(Option<JobAdmission>),
  Review(Option<ProjectReview>),
  ReviewHistory(Option<ReviewHistory>),
  ReportedReviewDecision(ReportedReviewDecision),
  Feedback(FeedbackView),
  PeerInbox(PeerInbox),
  PeerRequest(Option<PeerRequest>),
  RoutedPeers(Vec<PeerRequest>),
  Artifact(Option<Artifact>),
  Blocker(Blocker),
  PreparedWorktree(PreparedWorktree),
  Observed { revision: u64, task_closed: bool },
  Updated,
}

#[derive(Deserialize, Serialize)]
struct ProjectSnapshot {
  project_id: Uuid,
  revision: u64,
  board_revision: u64,
  brief: String,
  members: Vec<MemberView>,
  tasks: Vec<Task>,
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  integration_completions: Vec<IntegrationCompletion>,
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pending_integrations: Vec<IntegrationPin>,
  jobs: Vec<SharedJob>,
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  prepared_worktrees: Vec<PreparedWorktree>,
  #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
  stale_job_reports: BTreeSet<Uuid>,
  #[serde(default)]
  reviews: Vec<ReviewSummary>,
  #[serde(default)]
  peer_pending: PeerPending,
  #[serde(default)]
  artifacts: Vec<ArtifactSummary>,
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  blockers: Vec<Blocker>,
}

#[derive(Deserialize, Serialize)]
struct MemberView {
  id: Uuid,
  name: String,
  owner: bool,
}

#[derive(Debug)]
enum ProjectError {
  Unauthorized,
  Forbidden,
  Invalid(String),
  Conflict(String),
  Internal(anyhow::Error),
}

type ProjectResult<T> = Result<T, ProjectError>;

#[derive(Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Access {
  Invited { digest: String, expires_at: u64 },
  Active { digest: String, invitation: Option<String> },
  ClosedInvite,
  Revoked,
}

#[derive(Deserialize, Serialize)]
struct Member {
  name: String,
  access: Access,
}

#[derive(Deserialize, Serialize)]
struct State {
  version: u32,
  project_id: Uuid,
  owner: Uuid,
  revision: u64,
  #[serde(default)]
  board_revision: Option<u64>,
  brief: String,
  members: BTreeMap<Uuid, Member>,
  tasks: BTreeMap<String, Task>,
  #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
  integration_completions: BTreeMap<String, IntegrationCompletion>,
  #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
  jobs: BTreeMap<Uuid, StoredJob>,
  #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
  prepared_worktrees: BTreeMap<String, StoredPreparation>,
  #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
  prepared_worktree_publications: BTreeSet<Uuid>,
  #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
  stale_job_reports: BTreeSet<Uuid>,
  #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
  reviews: BTreeMap<Uuid, StoredReview>,
  #[serde(default, skip_serializing_if = "PeerExchange::is_empty")]
  peer_exchange: PeerExchange,
  #[serde(default, skip_serializing_if = "ArtifactCatalog::is_empty")]
  artifacts: ArtifactCatalog,
  #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
  blockers: BTreeMap<Uuid, Blocker>,
  #[serde(default)]
  timeline: Journal,
}

#[derive(Clone)]
struct Store {
  path: PathBuf,
  mutations: Arc<Mutex<()>>,
  changes: watch::Sender<()>,
}

impl Store {
  fn new(path: PathBuf) -> Self {
    Self {
      path,
      mutations: Arc::new(Mutex::new(())),
      changes: watch::channel(()).0,
    }
  }

  fn init(&self, credential: &Credential, owner: &str, brief: String, tasks: Vec<Task>) -> Result<()> {
    validate_slug(owner).context("Invalid project owner name")?;
    validate_text(&brief, "Project brief", MAX_BRIEF_BYTES)?;
    anyhow::ensure!(tasks.len() <= MAX_TASKS, "Project has too many tasks to import");
    update_private_json(&self.path, MAX_PROJECT_BYTES, |existing: Option<State>| {
      if let Some(state) = existing {
        if !state.supported() {
          return Err("Unsupported live project state version".into());
        }
        if state.owner == credential.member_id
          && state
            .authenticate(Some(credential))
            .is_ok_and(|member| member.name == owner)
        {
          return Ok(state);
        }
        return Err("This live project already has a different owner profile".into());
      }
      Ok(State {
        version: STATE_VERSION,
        project_id: credential.project_id,
        owner: credential.member_id,
        revision: 1,
        board_revision: Some(1),
        brief,
        members: BTreeMap::from([(
          credential.member_id,
          Member {
            name: owner.to_owned(),
            access: Access::Active {
              digest: credential.digest().to_hex().to_string(),
              invitation: None,
            },
          },
        )]),
        tasks: tasks.into_iter().map(|task| (task.id.clone(), task)).collect(),
        integration_completions: BTreeMap::new(),
        jobs: BTreeMap::new(),
        prepared_worktrees: BTreeMap::new(),
        prepared_worktree_publications: BTreeSet::new(),
        stale_job_reports: BTreeSet::new(),
        reviews: BTreeMap::new(),
        peer_exchange: PeerExchange::default(),
        artifacts: ArtifactCatalog::default(),
        blockers: BTreeMap::new(),
        timeline: Journal::new(1),
      })
    })
    .map_err(anyhow::Error::msg)?;
    Ok(())
  }

  fn read(&self) -> Result<State> {
    let state: State = read_private_json(&self.path, MAX_PROJECT_BYTES)
      .map_err(anyhow::Error::msg)?
      .context("Initialize the live project before serving it")?;
    anyhow::ensure!(state.supported(), "Unsupported live project state version");
    Ok(state)
  }

  fn command(&self, credential: Option<&Credential>, command: Command) -> ProjectResult<Reply> {
    match command {
      Command::Snapshot => {
        let state = self.read().map_err(ProjectError::Internal)?;
        let actor = credential.ok_or(ProjectError::Unauthorized)?;
        state.authenticate(Some(actor))?;
        let pending = state.peer_pending(actor.member_id)?;
        return Ok(Reply::Snapshot(state.snapshot(pending)));
      }
      Command::Timeline { task, after } => {
        let state = self.read().map_err(ProjectError::Internal)?;
        state.authenticate(credential)?;
        if !state.tasks.contains_key(&task) {
          return Err(unknown_task());
        }
        return state
          .timeline
          .read(state.project_id, task, state.revision, after)
          .map(Reply::Timeline);
      }
      Command::Job { id } => {
        let state = self.read().map_err(ProjectError::Internal)?;
        let credential = credential.ok_or(ProjectError::Unauthorized)?;
        state.authenticate(Some(credential))?;
        return state.job(id, credential.member_id).map(Reply::Job);
      }
      Command::Review { job } => {
        let state = self.read().map_err(ProjectError::Internal)?;
        state.authenticate(credential)?;
        return state.review(job).map(Reply::Review);
      }
      Command::ReviewHistory { job } => {
        let state = self.read().map_err(ProjectError::Internal)?;
        state.authenticate(credential)?;
        return state.review_history(job).map(Reply::ReviewHistory);
      }
      Command::Artifact { id } => {
        let state = self.read().map_err(ProjectError::Internal)?;
        state.authenticate(credential)?;
        return Ok(Reply::Artifact(state.artifacts.get(id)));
      }
      Command::PeerInbox | Command::PeerRequest { .. } | Command::RoutedPeers { .. } => {
        let state = self.read().map_err(ProjectError::Internal)?;
        let actor = credential.ok_or(ProjectError::Unauthorized)?;
        state.authenticate(Some(actor))?;
        return match command {
          Command::PeerInbox => state.peer_inbox(actor.member_id).map(Reply::PeerInbox),
          Command::PeerRequest { id } => state.peer_request(actor.member_id, id).map(Reply::PeerRequest),
          Command::RoutedPeers { sender, task } => state
            .routed_peers(actor.member_id, sender, &task)
            .map(Reply::RoutedPeers),
          _ => unreachable!(),
        };
      }
      _ => {}
    }
    let _guard = self
      .mutations
      .lock()
      .map_err(|_| ProjectError::Internal(anyhow!("Project mutation lock is poisoned")))?;
    let mut rejection = None;
    let mut reply = Reply::Updated;
    let mut watch_changed = false;
    let retained_review = match &command {
      Command::ReportReviewDecision { job, input } => Some((*job, input.epoch)),
      _ => None,
    };
    update_private_json_with_compaction(
      &self.path,
      MAX_PROJECT_BYTES,
      |existing: Option<State>| {
        let mut state = existing
          .filter(State::supported)
          .ok_or("Unknown or uninitialized live project")?;
        let revision = state.revision;
        let activity = ActivitySource::before(&state, &command);
        match state.mutate(credential, command) {
          Ok(result) => {
            watch_changed = state.revision != revision;
            state.timeline.start(revision);
            if watch_changed
              && let Some(credential) = credential
              && let Some((task, event)) = activity.and_then(|source| source.after(&state, &result))
            {
              state.timeline.record(state.revision, task, credential.member_id, event);
            }
            reply = result;
            state.version = STATE_VERSION;
            Ok(state)
          }
          Err(error) => {
            rejection = Some(error);
            Err("Project operation rejected".into())
          }
        }
      },
      |state, excess| state.compact_history(excess, retained_review),
    )
    .map_err(|error| rejection.unwrap_or_else(|| ProjectError::Internal(anyhow!(error))))?;
    if watch_changed {
      self.changes.send_modify(|_| {});
    }
    Ok(reply)
  }

  fn subscribe(&self) -> watch::Receiver<()> {
    self.changes.subscribe()
  }

  fn expire_job_reports(&self, now: u64) -> Result<()> {
    if !self.read()?.needs_job_report_sweep(now) {
      return Ok(());
    }
    let _guard = self
      .mutations
      .lock()
      .map_err(|_| anyhow!("Project mutation lock is poisoned"))?;
    let mut unchanged = false;
    let watch_changed = Cell::new(false);
    let result = update_private_json_with_compaction(
      &self.path,
      MAX_PROJECT_BYTES,
      |existing: Option<State>| {
        let mut state = existing
          .filter(State::supported)
          .ok_or("Unknown or uninitialized live project")?;
        let mut by_task = BTreeMap::<String, Vec<Uuid>>::new();
        for job in state.expired_job_reports(now) {
          by_task.entry(job.task.clone()).or_default().push(job.id);
        }
        // Legacy jobs start their grace period on the first committed sweep.
        let backfilled = state.backfill_first_report_deadlines(now);
        if by_task.is_empty() && !backfilled {
          unchanged = true;
          return Err("No worker report freshness changed".into());
        }
        if !by_task.is_empty() {
          watch_changed.set(true);
          state.timeline.start(state.revision);
          state.advance_activity();
          for (task, jobs) in by_task {
            state.stale_job_reports.extend(jobs.iter().copied());
            state.timeline.record_stale_reports(state.revision, task, jobs);
          }
        }
        state.version = STATE_VERSION;
        Ok(state)
      },
      |state, excess| {
        let compacted = state.compact_history(excess, None)?;
        if compacted && !watch_changed.replace(true) {
          // Compaction can change what teammates see even on a private backfill.
          state.timeline.start(state.revision);
          state.advance_activity();
        }
        Ok(compacted)
      },
    );
    if !unchanged {
      result.map_err(anyhow::Error::msg)?;
    }
    if watch_changed.get() {
      self.changes.send_modify(|_| {});
    }
    Ok(())
  }
}

impl State {
  fn compact_history(&mut self, excess: u64, retained_review: Option<(Uuid, u64)>) -> Result<bool, String> {
    if self.compact_review_history(excess, retained_review)? {
      // Retry the full encoding before removing any timeline entries.
      return Ok(true);
    }
    self.timeline.compact(excess)
  }

  fn supported(&self) -> bool {
    (1..=STATE_VERSION).contains(&self.version)
  }

  fn authenticate(&self, credential: Option<&Credential>) -> ProjectResult<&Member> {
    let credential = credential
      .filter(|credential| credential.project_id == self.project_id && credential.valid())
      .ok_or(ProjectError::Unauthorized)?;
    let member = self
      .members
      .get(&credential.member_id)
      .ok_or(ProjectError::Unauthorized)?;
    match &member.access {
      Access::Active { digest, .. } if matches_digest(digest, credential) => Ok(member),
      _ => Err(ProjectError::Unauthorized),
    }
  }

  fn snapshot(self, peer_pending: PeerPending) -> ProjectSnapshot {
    let board_revision = self.board_revision();
    let pending_integrations = self
      .reviews
      .iter()
      .filter(|(job, _)| {
        self
          .jobs
          .get(*job)
          .and_then(|record| self.tasks.get(&record.admission.job.task))
          .is_some_and(|task| task.completion.is_none())
      })
      .flat_map(|(&job, review)| review.pending_integrations(job))
      .collect();
    let mut blockers: Vec<_> = self.blockers.into_values().collect();
    blockers.sort_unstable_by_key(|blocker| (blocker.reported_at, blocker.id));
    ProjectSnapshot {
      project_id: self.project_id,
      revision: self.revision,
      board_revision,
      brief: self.brief,
      members: self
        .members
        .into_iter()
        .filter(|(_, member)| matches!(member.access, Access::Active { .. }))
        .map(|(id, member)| MemberView {
          id,
          name: member.name,
          owner: id == self.owner,
        })
        .collect(),
      tasks: self.tasks.into_values().collect(),
      integration_completions: self.integration_completions.into_values().collect(),
      pending_integrations,
      jobs: self.jobs.into_values().map(|job| job.admission.job).collect(),
      prepared_worktrees: self
        .prepared_worktrees
        .into_values()
        .map(|record| record.prepared)
        .collect(),
      stale_job_reports: self.stale_job_reports,
      reviews: self
        .reviews
        .into_iter()
        .map(|(job, review)| review.summary(job))
        .collect(),
      peer_pending,
      artifacts: self.artifacts.summaries(),
      blockers,
    }
  }

  fn mutate(&mut self, credential: Option<&Credential>, command: Command) -> ProjectResult<Reply> {
    if let Command::Join {
      invitation,
      credential: joining,
    } = command
    {
      self.join(&invitation, &joining)?;
      return Ok(Reply::Updated);
    }
    let credential = credential.ok_or(ProjectError::Unauthorized)?;
    let actor = self.authenticate(Some(credential))?.name.clone();
    let member = credential.member_id;
    let owner = member == self.owner;
    match command {
      Command::Invite { name, invitation } if owner => self.invite(name, &invitation),
      Command::Revoke { name } if owner => self.revoke(&name),
      Command::Update {
        expected_revision,
        change,
      } => self.change(expected_revision, &actor, owner, change),
      Command::CompleteIntegrated {
        task,
        expected_board_revision,
        integration,
      } => {
        return self
          .complete_integrated(task, member, &actor, expected_board_revision, integration)
          .map(Reply::IntegratedCompletion);
      }
      Command::PublishPreparedWorktree {
        task,
        publication_id,
        expected_board_revision,
        expected_preparation_revision,
        target,
      } => {
        return self
          .publish_prepared_worktree(
            member,
            &actor,
            prepared_worktree::Publication {
              task,
              publication_id,
              expected_board_revision,
              expected_preparation_revision,
              target,
            },
          )
          .map(Reply::PreparedWorktree);
      }
      Command::AdmitJob {
        id,
        runner_id,
        task,
        expected_revision,
        provider,
        target,
        preparation_revision,
      } => {
        return self
          .admit_job(
            member,
            &actor,
            jobs::Admit {
              id,
              runner_id,
              task,
              expected_revision,
              provider,
              target,
              preparation_revision,
            },
          )
          .map(|admission| Reply::Job(Some(admission)));
      }
      Command::ObserveJob {
        id,
        expected_revision,
        observation,
      } => {
        let (revision, task_closed) = self.observe_job(member, id, expected_revision, observation)?;
        return Ok(Reply::Observed { revision, task_closed });
      }
      Command::LinkReview { job, link } => {
        return self
          .link_review(job, member, link)
          .map(|view| Reply::Review(Some(view)));
      }
      Command::PublishReview {
        job,
        expected_revision,
        evidence,
      } => {
        return self
          .publish_review(job, expected_revision, evidence)
          .map(|view| Reply::Review(Some(view)));
      }
      Command::ReportReviewDecision { job, input } => {
        return self
          .report_review_decision(job, member, actor, input)
          .map(Reply::ReportedReviewDecision);
      }
      Command::QueueFeedback { job, input } => return self.queue_feedback(job, member, input).map(Reply::Feedback),
      Command::PublishArtifact { input } => {
        if !self.tasks.contains_key(&input.task) {
          return Err(unknown_task());
        }
        let (artifact, changed) = self.artifacts.publish(member, input)?;
        return Ok(self.artifact_reply(artifact, changed));
      }
      Command::DecideArtifact {
        id,
        expected_revision,
        input,
      } => {
        let (artifact, changed) = self.artifacts.decide(member, id, expected_revision, input)?;
        return Ok(self.artifact_reply(artifact, changed));
      }
      Command::ReportBlocker { task, id, note } => {
        return self.report_blocker(member, actor, task, id, note).map(Reply::Blocker);
      }
      Command::ResolveBlocker { id, note } => {
        return self.resolve_blocker(member, actor, id, note).map(Reply::Blocker);
      }
      Command::ClaimFeedback {
        job,
        id,
        expected_revision,
        action_id,
        automatic_reviewer,
      } => {
        return self
          .claim_feedback(job, member, id, expected_revision, action_id, automatic_reviewer)
          .map(Reply::Feedback);
      }
      Command::FinishFeedback {
        job,
        id,
        expected_revision,
        action_id,
        outcome,
      } => {
        return self
          .finish_feedback(job, member, id, expected_revision, action_id, outcome)
          .map(Reply::Feedback);
      }
      Command::SendPeer { input } => {
        return self
          .request_peer(member, input)
          .map(|value| Reply::PeerRequest(Some(value)));
      }
      Command::SendPeerReview { input } => {
        return self
          .request_peer_review(member, input)
          .map(|value| Reply::PeerRequest(Some(value)));
      }
      Command::AnswerPeer {
        id,
        expected_revision,
        input,
      } => {
        return self
          .answer_peer(member, id, expected_revision, input)
          .map(|value| Reply::PeerRequest(Some(value)));
      }
      Command::CancelPeer { id, expected_revision } => {
        return self
          .cancel_peer(member, id, expected_revision)
          .map(|value| Reply::PeerRequest(Some(value)));
      }
      Command::RoutePeer { id, expected_revision } => {
        return self
          .route_peer(member, id, expected_revision)
          .map(|value| Reply::PeerRequest(Some(value)));
      }
      _ => Err(ProjectError::Forbidden),
    }?;
    Ok(Reply::Updated)
  }

  fn invite(&mut self, name: String, invitation: &Credential) -> ProjectResult<()> {
    validate_slug(&name).map_err(invalid)?;
    if invitation.project_id != self.project_id || !invitation.valid() {
      return Err(ProjectError::Invalid("Invalid project invitation".into()));
    }
    let now = unix_time()?;
    match self.members.get_mut(&invitation.member_id) {
      Some(member) if member.name == name => match &mut member.access {
        Access::Invited { digest, expires_at } if matches_digest(digest, invitation) => {
          if *expires_at <= now {
            return Err(ProjectError::Conflict(
              "Invitation expired. Create a new invitation file".into(),
            ));
          }
          return Ok(());
        }
        Access::Active {
          invitation: Some(digest),
          ..
        } if matches_digest(digest, invitation) => return Ok(()),
        _ => return Err(ProjectError::Conflict("Invitation identity is already used".into())),
      },
      Some(_) => return Err(ProjectError::Conflict("Invitation identity is already used".into())),
      None => {}
    }
    // Keep closed invitation IDs so a stale file can never reopen its grant.
    // A fresh invitation can reuse the name of a grant that was never redeemed.
    for member in self.members.values_mut() {
      if matches!(member.access, Access::Invited { expires_at, .. } if expires_at <= now) {
        member.access = Access::ClosedInvite;
      }
    }
    let reserved = self
      .members
      .values()
      .filter(|member| !matches!(member.access, Access::ClosedInvite));
    if self.members.len() >= MAX_INVITATION_HISTORY
      || reserved.clone().count() >= MAX_MEMBERS
      || reserved.clone().any(|member| member.name == name)
    {
      return Err(ProjectError::Conflict(
        "Member name is reserved or project reached its member limit".into(),
      ));
    }
    self.members.insert(
      invitation.member_id,
      Member {
        name,
        access: Access::Invited {
          digest: invitation.digest().to_hex().to_string(),
          expires_at: now.saturating_add(INVITE_LIFETIME_SECONDS),
        },
      },
    );
    Ok(())
  }

  fn join(&mut self, invitation: &Credential, credential: &Credential) -> ProjectResult<()> {
    if invitation.project_id != self.project_id
      || credential.project_id != self.project_id
      || invitation.member_id != credential.member_id
      || !invitation.valid()
      || !credential.valid()
      || invitation.digest() == credential.digest()
    {
      return Err(ProjectError::Unauthorized);
    }
    let member = self
      .members
      .get_mut(&credential.member_id)
      .ok_or(ProjectError::Unauthorized)?;
    match &member.access {
      Access::Invited { digest, expires_at } if matches_digest(digest, invitation) && *expires_at > unix_time()? => {
        member.access = Access::Active {
          digest: credential.digest().to_hex().to_string(),
          invitation: Some(digest.clone()),
        };
        self.advance();
        Ok(())
      }
      Access::Active {
        digest,
        invitation: Some(redeemed),
      } if matches_digest(digest, credential) && matches_digest(redeemed, invitation) => Ok(()),
      _ => Err(ProjectError::Unauthorized),
    }
  }

  fn revoke(&mut self, name: &str) -> ProjectResult<()> {
    let present = self
      .members
      .iter_mut()
      .find(|(_, member)| member.name == name && !matches!(member.access, Access::ClosedInvite));
    let Some((id, member)) = present else {
      return if self.members.values().any(|member| member.name == name) {
        Ok(())
      } else {
        Err(ProjectError::Invalid("Unknown project member".into()))
      };
    };
    if *id == self.owner {
      return Err(ProjectError::Forbidden);
    }
    match member.access {
      Access::Revoked | Access::ClosedInvite => return Ok(()),
      Access::Invited { .. } => {
        member.access = Access::ClosedInvite;
        return Ok(());
      }
      Access::Active { .. } => member.access = Access::Revoked,
    }
    self.prepared_worktrees.retain(|_, record| record.prepared.owner != *id);
    self.stale_job_reports.retain(|job_id| {
      self.jobs.get(job_id).is_some_and(|record| {
        let job = &record.admission.job;
        job.owner != *id || job.observation.is_some()
      })
    });
    self.advance();
    Ok(())
  }

  fn change(&mut self, expected_revision: u64, actor: &str, owner: bool, change: Change) -> ProjectResult<()> {
    self.check_board_revision(expected_revision)?;
    match change {
      Change::Add { task, assignee, prompt } => {
        if self.tasks.contains_key(&task) || self.tasks.len() >= MAX_TASKS {
          return Err(ProjectError::Conflict(
            "Task ID is already used or project reached its task limit".into(),
          ));
        }
        self.require_active(&assignee)?;
        self
          .tasks
          .insert(task.clone(), Task::new(&task, &assignee, &prompt).map_err(invalid)?);
      }
      Change::Handoff { task, to, note } => {
        self.require_active(&to)?;
        let task = self.tasks.get_mut(&task).ok_or_else(unknown_task)?;
        if actor != task.assignee && !owner {
          return Err(ProjectError::Forbidden);
        }
        task.handoff(actor, &to, &note).map_err(invalid)?;
        self.prepared_worktrees.remove(&task.id);
      }
      Change::Complete { task, note } => {
        let task = self.tasks.get_mut(&task).ok_or_else(unknown_task)?;
        if actor != task.assignee {
          return Err(ProjectError::Forbidden);
        }
        task.complete(actor, &note).map_err(invalid)?;
        self.prepared_worktrees.remove(&task.id);
        self.stale_job_reports.retain(|id| {
          self.jobs.get(id).is_some_and(|record| {
            let job = &record.admission.job;
            job.task != task.id
              || job
                .observation
                .as_ref()
                .is_some_and(|sample| sample.status != JobStatus::Idle)
          })
        });
      }
      Change::SetBrief { brief } => {
        if !owner {
          return Err(ProjectError::Forbidden);
        }
        validate_text(&brief, "Project brief", MAX_BRIEF_BYTES).map_err(invalid)?;
        self.brief = brief;
      }
    }
    self.advance();
    Ok(())
  }

  fn require_active(&self, name: &str) -> ProjectResult<()> {
    if self
      .members
      .values()
      .any(|member| member.name == name && matches!(member.access, Access::Active { .. }))
    {
      return Ok(());
    }
    Err(ProjectError::Invalid("Choose an active project member".into()))
  }

  fn advance(&mut self) {
    self.board_revision = Some(self.board_revision() + 1);
    self.revision += 1;
  }

  fn board_revision(&self) -> u64 {
    self.board_revision.unwrap_or(self.revision)
  }

  fn check_board_revision(&self, expected_revision: u64) -> ProjectResult<()> {
    if self.board_revision() == expected_revision {
      return Ok(());
    }
    Err(ProjectError::Conflict(
      "Project board changed. Read the current board revision and retry".into(),
    ))
  }

  fn advance_activity(&mut self) {
    self.board_revision.get_or_insert(self.revision);
    self.revision += 1;
  }

  fn artifact_reply(&mut self, artifact: Artifact, changed: bool) -> Reply {
    if changed {
      self.advance_activity();
    }
    Reply::Artifact(Some(artifact))
  }
}

fn matches_digest(digest: &str, credential: &Credential) -> bool {
  blake3::Hash::from_hex(digest).is_ok_and(|hash| hash == credential.digest())
}

fn unix_time() -> ProjectResult<u64> {
  Ok(
    SystemTime::now()
      .duration_since(UNIX_EPOCH)
      .map_err(|error| ProjectError::Internal(error.into()))?
      .as_secs(),
  )
}

fn invalid(error: anyhow::Error) -> ProjectError {
  ProjectError::Invalid(error.to_string())
}

fn unknown_task() -> ProjectError {
  ProjectError::Invalid("Unknown project task".into())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn only_the_invited_profile_can_replay_join_and_revocation_survives_restart() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("project").join("state.json");
    let store = Store::new(path.clone());
    let id = Uuid::new_v4();
    let owner = Credential::generate(id, Uuid::new_v4());
    store.init(&owner, "owner", "Review scheduling changes.".into(), Vec::new())?;
    assert!(matches!(
      store.command(None, Command::Snapshot),
      Err(ProjectError::Unauthorized)
    ));

    let member = Uuid::new_v4();
    let invitation = Credential::generate(id, member);
    let reviewer = Credential::generate(id, member);
    let invite = || Command::Invite {
      name: "reviewer".into(),
      invitation: Credential::from_bearer(&invitation.bearer()).unwrap(),
    };
    let join = |credential: &Credential| Command::Join {
      invitation: Credential::from_bearer(&invitation.bearer()).unwrap(),
      credential: Credential::from_bearer(&credential.bearer()).unwrap(),
    };
    assert!(store.command(Some(&owner), invite()).is_ok());
    assert!(matches!(
      store.command(Some(&invitation), Command::Snapshot),
      Err(ProjectError::Unauthorized)
    ));
    assert!(store.command(None, join(&reviewer)).is_ok());
    assert!(store.command(None, join(&reviewer)).is_ok());
    assert!(matches!(
      store.command(None, join(&Credential::generate(id, member))),
      Err(ProjectError::Unauthorized)
    ));
    assert!(matches!(
      store.command(Some(&reviewer), Command::Revoke { name: "owner".into() }),
      Err(ProjectError::Forbidden)
    ));
    assert!(matches!(
      store.command(Some(&Credential::generate(Uuid::new_v4(), member)), Command::Snapshot),
      Err(ProjectError::Unauthorized)
    ));
    let state = std::fs::read_to_string(&path)?;
    for secret in [&owner.secret, &invitation.secret, &reviewer.secret] {
      assert!(!state.contains(secret));
    }
    let Reply::Snapshot(snapshot) = store.command(Some(&reviewer), Command::Snapshot).unwrap() else {
      panic!("missing project snapshot");
    };
    assert_eq!(snapshot.revision, 2);
    assert_eq!(snapshot.members.len(), 2);
    let published = serde_json::to_string(&snapshot)?;
    assert!(!published.contains("digest") && !published.contains("secret"));
    assert!(
      store
        .command(
          Some(&owner),
          Command::Revoke {
            name: "reviewer".into()
          }
        )
        .is_ok()
    );
    let restarted = Store::new(path);
    assert!(matches!(
      restarted.command(Some(&reviewer), Command::Snapshot),
      Err(ProjectError::Unauthorized)
    ));
    assert!(matches!(
      restarted.command(None, join(&reviewer)),
      Err(ProjectError::Unauthorized)
    ));
    Ok(())
  }

  #[test]
  fn cancelled_and_expired_invitation_files_cannot_be_reissued() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::new(directory.path().join("state.json"));
    let owner = Credential::generate(Uuid::new_v4(), Uuid::new_v4());
    store.init(&owner, "owner", "Choose a release date.".into(), Vec::new())?;
    let issue = |invitation: &Credential| {
      store.command(
        Some(&owner),
        Command::Invite {
          name: "reviewer".into(),
          invitation: Credential::from_bearer(&invitation.bearer()).unwrap(),
        },
      )
    };
    let cancelled = Credential::generate(owner.project_id, Uuid::new_v4());
    assert!(issue(&cancelled).is_ok());
    assert!(
      store
        .command(
          Some(&owner),
          Command::Revoke {
            name: "reviewer".into()
          }
        )
        .is_ok()
    );
    let expired = Credential::generate(owner.project_id, Uuid::new_v4());
    assert!(issue(&expired).is_ok());
    update_private_json(&store.path, MAX_PROJECT_BYTES, |state: Option<State>| {
      let mut state = state.unwrap();
      let entry = state.members.get_mut(&expired.member_id).unwrap();
      let Access::Invited { expires_at, .. } = &mut entry.access else {
        panic!("expected an invitation");
      };
      *expires_at = 0;
      Ok(state)
    })
    .map_err(anyhow::Error::msg)?;
    let next = Credential::generate(owner.project_id, Uuid::new_v4());
    assert!(issue(&next).is_ok());
    assert!(matches!(issue(&expired), Err(ProjectError::Conflict(_))));
    assert!(matches!(issue(&cancelled), Err(ProjectError::Conflict(_))));
    assert!(issue(&next).is_ok());
    Ok(())
  }

  #[test]
  fn stale_mutation_preserves_task_and_owner_handoff_records_actor() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::new(directory.path().join("state.json"));
    let owner = Credential::generate(Uuid::new_v4(), Uuid::new_v4());
    store.init(
      &owner,
      "owner",
      "Review scheduling changes.".into(),
      vec![Task::new("review", "original", "Inspect the proposed change.")?],
    )?;
    let update = |expected_revision, change| Command::Update {
      expected_revision,
      change,
    };
    let handoff = || Change::Handoff {
      task: "review".into(),
      to: "owner".into(),
      note: "Continue the review.".into(),
    };
    assert!(store.command(Some(&owner), update(1, handoff())).is_ok());
    assert!(matches!(
      store.command(
        Some(&owner),
        update(
          1,
          Change::Complete {
            task: "review".into(),
            note: "Stale completion.".into()
          }
        )
      ),
      Err(ProjectError::Conflict(_))
    ));
    let Reply::Snapshot(snapshot) = store.command(Some(&owner), Command::Snapshot).unwrap() else {
      panic!("missing project snapshot");
    };
    assert_eq!(snapshot.revision, 2);
    let [task] = snapshot.tasks.as_slice() else {
      panic!("expected one task")
    };
    let [handoff] = task.handoffs.as_slice() else {
      panic!("expected one handoff")
    };
    assert_eq!(task.assignee, "owner");
    assert_eq!(handoff.from, "original");
    assert_eq!(handoff.by.as_deref(), Some("owner"));
    assert!(task.completion.is_none());
    Ok(())
  }
}
