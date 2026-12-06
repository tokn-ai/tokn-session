use std::future::Future;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use tokn_session_storage::{acquire_private_lock, read_private_json, update_private_json};
use uuid::Uuid;

use crate::board::{Board, validate_slug};
use crate::forge::ReviewEvent;
use crate::managed::{ActionResult, ActionStatus, ControlResult, Delivery, Managed, Receipt};
use crate::runs::{Runs, absolute_destination};
use crate::{print_json, print_json_line, print_line};

use super::artifact_cli::{self, ArtifactCommand};
use super::blocker_cli::{self, BlockerCommand};
use super::ci_watch::{self, CiCommand};
use super::coordinator::{self, CoordinatorCommand};
use super::feedback_route::{self, FeedbackRouteCommand};
use super::follow_up::{self, FollowUps, Target};
use super::integration_close::CloseIntegratedArgs;
use super::local_job::{DispatchArgs, LocalJobReader, LocalJobs, NotLocalRunner};
use super::open_pr::{self, OpenPrArgs};
use super::peer_cli::{self, PeerCommand};
use super::prepare_cli::{self, PrepareArgs};
use super::publisher;
use super::review_history::{HistoricalReview, ReviewHistoryJobs};
use super::review_job::{Detail, FeedbackReceiptDelivery, FeedbackRequest, Reconciled, ReviewJobs};
use super::reviews::{FeedbackDelivery, ReportedReviewDecision, ReviewRevision, ReviewSummary, SharedReviewLink};
use super::revision::{self, PublishRevisionArgs};
use super::stop::{StopTarget, Stops};
use super::transport::{Client, retryable_project_read, serve};
use super::worker_answer_prompt;
use super::worker_answers::WorkerAnswers;
use super::{Change, Command, Credential, JobStatus, ProjectSnapshot, Reply, SharedJob, Store, WorktreeStatus};

const DEFAULT_PORT: u16 = 7668;
const MAX_PROFILE_BYTES: u64 = 12 * 1024;
const WATCH_RETRY_INITIAL: Duration = Duration::from_millis(250);
const WATCH_RETRY_MAX: Duration = Duration::from_secs(5);

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct HostIdentity {
  certificate_der: Vec<u8>,
  private_key_der: Vec<u8>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Profile {
  pub(super) credential: Credential,
  pub(super) certificate_der: Vec<u8>,
}

impl Profile {
  pub(super) fn coordinator_pin(&self) -> blake3::Hash {
    let mut hasher = blake3::Hasher::new_derive_key("tokn swarm workspace coordinator profile v1");
    hasher.update(self.credential.digest().as_bytes());
    hasher.update(&self.certificate_der);
    hasher.finalize()
  }
}

#[derive(Serialize)]
struct SharedJobDetail<'a> {
  #[serde(flatten)]
  job: &'a SharedJob,
  #[serde(skip_serializing_if = "std::ops::Not::not")]
  report_stale: bool,
  #[serde(skip_serializing_if = "Option::is_none")]
  review: Option<&'a ReviewSummary>,
}

#[derive(Serialize)]
struct FeedbackRecoveryReport<'a> {
  job: Uuid,
  id: Uuid,
  epoch: u64,
  base_sha: &'a str,
  head_sha: &'a str,
  route_to_worker: bool,
  delivery: FeedbackReceiptDelivery,
}

#[derive(Args)]
pub(crate) struct ProjectArgs {
  /// Loopback port of the project host.
  #[arg(long, global = true, default_value_t = DEFAULT_PORT)]
  port: u16,
  /// Dedicated private directory holding this client's project credential.
  #[arg(long, global = true)]
  profile: Option<PathBuf>,
  #[command(subcommand)]
  command: ProjectCommand,
}

#[derive(Subcommand)]
enum ProjectCommand {
  /// Import the Git board into a live project and create the owner profile.
  Init {
    #[arg(long)]
    owner: String,
  },
  /// Serve the live project from this host until stopped.
  Serve,
  /// Issue a single-use invitation in a dedicated private directory.
  Invite {
    name: String,
    #[arg(long)]
    out: PathBuf,
  },
  /// Redeem an invitation into this client's own project profile.
  Join {
    #[arg(long)]
    invite: PathBuf,
  },
  /// Cancel a pending invitation or revoke a teammate's access.
  Revoke { name: String },
  /// Show the shared project and activity at the current revision.
  Status,
  /// Follow shared project updates. Use --after to continue after a disconnect.
  Watch {
    #[arg(long)]
    after: Option<u64>,
  },
  /// Inspect one shared task, its jobs, worktrees, PRs and attention.
  Task(super::task_cli::TaskArgs),
  /// Show a task's retained activity. Follow it or resume from a previous revision.
  Timeline {
    task: String,
    #[arg(long)]
    watch: bool,
    #[arg(long)]
    after: Option<u64>,
  },
  /// Show what needs human attention across the project.
  Attention {
    #[arg(long)]
    watch: bool,
    #[arg(long, requires = "watch")]
    after: Option<u64>,
  },
  /// Watch a linked pull request's CI from this client.
  #[command(subcommand)]
  Ci(CiCommand),
  /// Restore this client's saved job observers and explicitly enabled CI watches.
  RecoverWatchers,
  /// Send project requests and results between teammates.
  #[command(subcommand)]
  Peer(PeerCommand),
  /// Share task artifacts and record teammate decisions.
  #[command(subcommand)]
  Artifact(ArtifactCommand),
  /// Report or resolve a shared task blocker.
  #[command(subcommand)]
  Blocker(BlockerCommand),
  /// Preview or prepare a linked Git worktree for an assigned task.
  PrepareWorktree(PrepareArgs),
  /// Share a verified prepared Git worktree for an assigned task.
  SharePreparedWorktree {
    task: String,
    /// Request ID from this profile's finalized private preparation receipt.
    #[arg(long)]
    request_id: Uuid,
  },
  /// Dispatch an assigned project task to a worker on this client.
  Dispatch(DispatchArgs),
  /// Check a saved dispatch and its exact receipts on the original client.
  DispatchStatus {
    task: String,
    #[arg(long)]
    request_id: Uuid,
  },
  /// Inspect a shared job, or inspect and follow its private native activity on the worker client.
  Job {
    job: Uuid,
    #[arg(long)]
    local: bool,
    /// Follow native output and pending input until interrupted.
    #[arg(long, requires = "local")]
    watch: bool,
  },
  /// Check the exact local job worktree and whether its work is integrated.
  Worktree { job: Uuid },
  /// Reconnect this client's project observer and publish job status.
  Observe { job: Uuid },
  /// Send a follow-up from the worker's own client.
  Send {
    job: Uuid,
    /// Message text. Use --stdin to keep private text out of command arguments.
    #[arg(long, required_unless_present = "stdin")]
    prompt: Option<String>,
    /// Read the message from stdin.
    #[arg(long, conflicts_with = "prompt")]
    stdin: bool,
    #[arg(long, value_enum)]
    delivery: Option<Delivery>,
    /// Give this send a known ID so its result can be recovered later.
    #[arg(long)]
    request_id: Option<Uuid>,
  },
  /// Read a private worker follow-up receipt, or list recent sends for this job.
  SendStatus { job: Uuid, request_id: Option<Uuid> },
  /// Stop a job on its worker client.
  Stop {
    job: Uuid,
    /// Give Stop a known ID so you can recover its original result.
    #[arg(long)]
    request_id: Option<Uuid>,
  },
  /// Read the original worker's private Stop receipt without interrupting its current turn.
  StopStatus {
    job: Uuid,
    #[arg(long)]
    request_id: Uuid,
  },
  /// Answer an exact pending interaction using JSON on stdin or a terminal prompt.
  ///
  /// Use answer-status with the request ID from that answer to check its outcome.
  Answer {
    job: Uuid,
    /// Open the original worker's pending requests and confirm a reply.
    #[arg(long)]
    interactive: bool,
  },
  /// Read the original worker's private answer receipt by request ID.
  AnswerStatus {
    job: Uuid,
    /// The private request ID from the original worker answer.
    #[arg(long)]
    request_id: Uuid,
  },
  /// Preview or open and link a PR for a confirmed worker revision.
  OpenPr(OpenPrArgs),
  /// Pin a pull request to this client's worktree job.
  LinkPr {
    job: Uuid,
    #[arg(long = "pr")]
    number: u64,
    #[arg(long, default_value = "origin")]
    remote: String,
  },
  /// Review the linked PR and publish commit-specific CI to the project.
  Review {
    job: Uuid,
    #[arg(long)]
    expect_head: Option<String>,
    #[arg(long)]
    expect_base: Option<String>,
    #[arg(long)]
    diff: bool,
  },
  /// Read retained PR evidence, with up to four previous epochs and the current one per job.
  ReviewHistory {
    job: Uuid,
    /// Select a retained review epoch. The list shows the newest epochs first.
    #[arg(long)]
    epoch: Option<u64>,
    /// Fetch the diff for the selected epoch's exact base and head.
    #[arg(long, requires = "epoch")]
    diff: bool,
    /// Read GitHub inline discussion and the selected epoch's diff without publishing to the project.
    #[arg(long, requires = "epoch")]
    comments: bool,
  },
  /// Leave shared feedback on the inspected PR base and head.
  Feedback {
    job: Uuid,
    #[arg(long)]
    expect_head: String,
    #[arg(long)]
    expect_base: String,
    /// Pin the review epoch from the inspected task or review.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    expect_epoch: Option<u64>,
    #[arg(long)]
    note: String,
    #[arg(long)]
    request_id: Option<Uuid>,
    /// Let a matching owner-approved route send the note to the original worker.
    #[arg(long)]
    route_to_worker: bool,
  },
  /// Read the queue and delivery receipt for one exact feedback request.
  FeedbackStatus {
    job: Uuid,
    /// The request ID printed when feedback submission began.
    #[arg(long)]
    request_id: Uuid,
  },
  /// Authorize one review note to reach the original local worker.
  #[command(subcommand)]
  FeedbackRoute(FeedbackRouteCommand),
  /// Deliver one teammate's feedback to this client's original worker.
  DeliverFeedback {
    job: Uuid,
    feedback: Uuid,
    #[arg(long, default_value = "origin")]
    remote: String,
  },
  /// Recover the original worker's feedback delivery receipt.
  RecoverFeedback {
    job: Uuid,
    feedback: Uuid,
    /// The delivery action ID printed by deliver-feedback.
    #[arg(long)]
    action_id: Uuid,
  },
  /// Record the outcome of a delivery after inspecting the original native session.
  ReconcileFeedback {
    job: Uuid,
    feedback: Uuid,
    #[arg(long)]
    action_id: Uuid,
    #[arg(long, value_enum)]
    outcome: Reconciled,
  },
  /// Publish one exact commit from the worker's original checkout to its linked PR.
  PublishRevision(PublishRevisionArgs),
  /// Submit a GitHub review on the inspected commit using the local GitHub account.
  ReviewAction {
    job: Uuid,
    #[arg(long)]
    expect_head: String,
    #[arg(long)]
    expect_base: String,
    #[arg(long, value_enum)]
    event: ReviewEvent,
    #[arg(long)]
    note: Option<String>,
    /// Recover a saved submission using the original base, head, event, and note.
    #[arg(long)]
    request_id: Option<Uuid>,
  },
  /// Inspect a private GitHub review receipt, or list this profile's saved reviews for the job.
  ReviewActionStatus { job: Uuid, request_id: Option<Uuid> },
  /// Share your confirmed approval or change request for its exact review revision.
  ShareReviewDecision {
    job: Uuid,
    #[arg(long)]
    request_id: Uuid,
  },
  /// Request a squash or verify the result of an earlier merge against the selected base and head.
  Merge {
    job: Uuid,
    #[arg(long)]
    expect_head: String,
    #[arg(long)]
    expect_base: String,
  },
  /// Read the saved merge attempt and GitHub evidence for the selected base and head.
  MergeStatus {
    job: Uuid,
    #[arg(long)]
    expect_head: String,
    #[arg(long)]
    expect_base: String,
  },
  /// Start or continue this teammate's private local conversation.
  #[command(subcommand)]
  Coordinator(CoordinatorCommand),
  /// Create a shared task and assign it to a project member.
  Add {
    task: String,
    #[arg(long)]
    assignee: String,
    #[arg(long)]
    prompt: String,
    #[arg(long)]
    at: Option<u64>,
  },
  /// Hand a task and a shared note to another member.
  Handoff {
    task: String,
    #[arg(long)]
    to: String,
    #[arg(long)]
    note: String,
    #[arg(long)]
    at: Option<u64>,
  },
  /// Record a completed task with a shared note.
  Complete {
    task: String,
    #[arg(long)]
    note: String,
    #[arg(long)]
    at: Option<u64>,
  },
  /// Close a task against a verified linked PR merge and retained review revision.
  CompleteIntegrated(CloseIntegratedArgs),
  /// Update the shared brief as the owner.
  Brief {
    #[arg(long)]
    text: String,
    #[arg(long)]
    at: Option<u64>,
  },
}

impl ProjectArgs {
  pub(crate) async fn run(
    self,
    workspace: &Path,
    state_dir: Option<&Path>,
    tokn_session: &Path,
    json: bool,
  ) -> Result<()> {
    let command = self.command;
    if matches!(command, ProjectCommand::Init { .. } | ProjectCommand::Serve) {
      let workspace = workspace
        .canonicalize()
        .context("Open the Git board with --workspace")?;
      let board = Board::open(&workspace)?;
      let directory = private_path(
        &local_state_dir(state_dir)?
          .join("projects")
          .join(board.project_id().to_string()),
      )?;
      ensure!(
        !directory.starts_with(&workspace),
        "Project state must be outside the shared board"
      );
      let store = Store::new(directory.join("state.json"));
      let host_identity = directory.join("host-identity.json");
      match command {
        ProjectCommand::Init { owner } => {
          validate_slug(&owner).context("Invalid project owner name")?;
          let profile = profile_path(self.profile.as_deref())?;
          ensure!(
            !profile.starts_with(&workspace),
            "Project profile must be outside the shared board"
          );
          let identity = provision_host(&host_identity)?;
          let profile = provision(&profile, board.project_id(), None, &identity.certificate_der)?;
          store.init(&profile.credential, &owner, board.brief()?, board.tasks()?)?;
          return if json {
            print_json(&board.project_id())
          } else {
            print_line(format_args!("Initialized live project {}", board.project_id()))
          };
        }
        ProjectCommand::Serve => {
          let _lease = acquire_private_lock(&directory.join("serve.lock")).map_err(anyhow::Error::msg)?;
          store.read()?;
          let identity: HostIdentity = read_private_json(&host_identity, MAX_PROFILE_BYTES)
            .map_err(anyhow::Error::msg)?
            .context("The live project is missing its host identity")?;
          return serve(store, self.port, identity.certificate_der, identity.private_key_der).await;
        }
        _ => unreachable!(),
      }
    }

    let is_worker_answer = matches!(
      command,
      ProjectCommand::Answer { .. } | ProjectCommand::AnswerStatus { .. }
    );
    let profile_error = |error| {
      if is_worker_answer {
        anyhow::anyhow!("Could not read the project teammate profile. Check --profile")
      } else {
        error
      }
    };
    let profile = profile_path(self.profile.as_deref()).map_err(profile_error)?;
    if let ProjectCommand::Join { invite } = command {
      let invitation = load(&invitation_path(&invite)?)?;
      let client = Client::new(self.port, &invitation.certificate_der)?;
      let profile = provision(
        &profile,
        invitation.credential.project_id,
        Some(invitation.credential.member_id),
        &invitation.certificate_der,
      )?;
      return send(
        &client,
        None,
        Command::Join {
          invitation: invitation.credential,
          credential: profile.credential,
        },
        json,
      )
      .await;
    }

    let Profile {
      credential,
      certificate_der,
    } = load(&profile).map_err(profile_error)?;
    let client = Client::new(self.port, &certificate_der)?;
    let reviews = ReviewJobs::new(&client, &credential);
    let local_jobs = || {
      let root = private_path(&local_state_dir(state_dir)?.join("project-workers"))?;
      LocalJobs::new(&client, &credential, tokn_session, &root)
    };
    let worker_control_state = || {
      let state_root = local_state_dir(state_dir)
        .and_then(|path| private_path(&path))
        .map_err(|_| anyhow::anyhow!("Could not open private worker state. Check --state-dir"))?;
      let runs = Runs::open_existing_project(
        &state_root.join("project-workers"),
        credential.project_id,
        credential.member_id,
      )
      .map_err(|_| NotLocalRunner)?
      .ok_or(NotLocalRunner)?;
      Ok::<_, anyhow::Error>((state_root, runs))
    };
    let change = match command {
      ProjectCommand::Invite { name, out } => {
        validate_slug(&name).context("Invalid invited teammate name")?;
        let invitation = provision(&invitation_path(&out)?, credential.project_id, None, &certificate_der)?;
        return send(
          &client,
          Some(&credential),
          Command::Invite {
            name,
            invitation: invitation.credential,
          },
          json,
        )
        .await;
      }
      ProjectCommand::Revoke { name } => {
        return send(&client, Some(&credential), Command::Revoke { name }, json).await;
      }
      ProjectCommand::Status => {
        let snapshot = snapshot(&client, &credential).await?;
        return if json {
          print_json(&snapshot)
        } else {
          display(&snapshot)
        };
      }
      ProjectCommand::Watch { after } => {
        return tokio::select! {
          result = watch(&client, &credential, after, |snapshot| {
            if json { print_json_line(snapshot) } else { display(snapshot) }
          }) => result,
          result = tokio::signal::ctrl_c() => result.context("Cannot listen for interrupt"),
        };
      }
      ProjectCommand::Task(args) => return args.run(&client, &credential, json).await,
      ProjectCommand::Timeline {
        task,
        watch: false,
        after,
      } => {
        return super::timeline_cli::read(&client, &credential, &task, after, json).await;
      }
      ProjectCommand::Timeline {
        task,
        watch: true,
        after,
      } => {
        return tokio::select! {
          result = super::timeline_cli::watch(&client, &credential, &task, after, json) => result,
          result = tokio::signal::ctrl_c() => result.context("Cannot listen for interrupt"),
        };
      }
      ProjectCommand::Attention { watch: false, .. } => {
        let snapshot = snapshot(&client, &credential).await?;
        let view = super::attention::project(&snapshot, credential.member_id);
        return super::attention::display(&view, json);
      }
      ProjectCommand::Attention { watch: true, after } => {
        return tokio::select! {
          result = watch(&client, &credential, after, |snapshot| {
            let view = super::attention::project(snapshot, credential.member_id);
            if json { print_json_line(&view) } else { super::attention::display(&view, false) }
          }) => result,
          result = tokio::signal::ctrl_c() => result.context("Cannot listen for interrupt"),
        };
      }
      ProjectCommand::Ci(CiCommand::Inspect(args)) => return args.run(&client, &credential, json).await,
      ProjectCommand::Ci(CiCommand::Watch(command)) => {
        let profile_dir = profile
          .parent()
          .and_then(Path::parent)
          .context("Missing project profile directory")?;
        let state_root = private_path(&local_state_dir(state_dir)?)?;
        return ci_watch::run(
          command,
          ci_watch::Context {
            client: &client,
            credential: &credential,
            profile_dir,
            state_root: &state_root,
            port: self.port,
            json,
          },
        )
        .await;
      }
      ProjectCommand::RecoverWatchers => {
        let profile_dir = profile
          .parent()
          .and_then(Path::parent)
          .context("Missing project profile directory")?;
        let state_root = private_path(&local_state_dir(state_dir)?)?;
        return super::watcher_recovery::run(
          &local_jobs()?,
          ci_watch::Context {
            client: &client,
            credential: &credential,
            profile_dir,
            state_root: &state_root,
            port: self.port,
            json,
          },
          tokn_session,
        )
        .await;
      }
      ProjectCommand::Peer(command) => return peer_cli::run(command, &client, &credential, json).await,
      ProjectCommand::Artifact(command) => return artifact_cli::run(command, &client, &credential, json).await,
      ProjectCommand::Blocker(command) => return blocker_cli::run(command, &client, &credential, json).await,
      ProjectCommand::PrepareWorktree(args) => {
        return prepare_cli::run(args, &client, &credential, state_dir, json).await;
      }
      ProjectCommand::SharePreparedWorktree { task, request_id } => {
        return prepare_cli::share(task, request_id, &client, &credential, state_dir, json).await;
      }
      ProjectCommand::Dispatch(args) => {
        if args.preview {
          return args.show_preview(&client, &credential, state_dir, json).await;
        }
        let profile = profile
          .parent()
          .and_then(Path::parent)
          .context("Missing project profile directory")?;
        let state_root = local_state_dir(state_dir)?;
        let job = local_jobs()?
          .dispatch(args, state_dir, json, |id| {
            publisher::spawn(profile, self.port, &state_root, tokn_session, id)
          })
          .await?;
        return if json {
          print_json(&job)
        } else {
          display_job(&job, None)
        };
      }
      ProjectCommand::DispatchStatus { task, request_id } => {
        let (_, runs) = worker_control_state()?;
        return LocalJobReader::new(&client, &credential, &runs)
          .dispatch_status(&task, request_id, json)
          .await;
      }
      ProjectCommand::Job {
        job,
        local: true,
        watch,
      } => {
        let local = local_jobs()?;
        if watch {
          return tokio::select! {
            result = local.watch(job, json) => result,
            result = tokio::signal::ctrl_c() => result.context("Cannot listen for interrupt"),
          };
        }
        let (_, run) = local.load(job).await?;
        return crate::print_job(&crate::dispatch::observe_existing(run).await?, json);
      }
      ProjectCommand::Job { job, local: false, .. } => {
        let snapshot = snapshot(&client, &credential).await?;
        let job = snapshot
          .jobs
          .iter()
          .find(|candidate| candidate.id == job)
          .context("The project has no job with that ID")?;
        let review = snapshot.reviews.iter().find(|review| review.job == job.id);
        if json {
          return print_json(&SharedJobDetail {
            job,
            report_stale: snapshot.stale_job_reports.contains(&job.id),
            review,
          });
        }
        display_job(job, Some(&snapshot))?;
        if let Some(review) = review {
          display_review_summary(review)?;
        }
        return Ok(());
      }
      ProjectCommand::Worktree { job } => {
        return super::worktree_job::inspect(&local_jobs()?, &reviews, job, json).await;
      }
      ProjectCommand::Observe { job } => {
        let local = local_jobs()?;
        let (admission, _) = local.load(job).await?;
        return tokio::select! {
          result = publisher::publish(&client, &credential, &local.runs, admission) => result,
          result = tokio::signal::ctrl_c() => result.context("Cannot listen for interrupt"),
        };
      }
      ProjectCommand::Send {
        job,
        prompt,
        stdin,
        delivery,
        request_id,
      } => {
        let prompt = if stdin {
          follow_up::read_prompt(std::io::stdin().lock())?
        } else {
          prompt.context("Choose --prompt or --stdin")?
        };
        ensure!(
          !prompt.trim().is_empty() && !prompt.contains('\0'),
          "Prompt must contain text without NUL bytes"
        );
        let state_root = private_path(&local_state_dir(state_dir)?)?;
        let result = FollowUps::new(&state_root, &credential)
          .send(Target::Worker { job }, request_id, &prompt, delivery, |_| async {
            local_jobs()?.follow_up_session(job).await
          })
          .await?;
        return crate::print_control(&result, json);
      }
      ProjectCommand::SendStatus { job, request_id } => {
        let state_root = private_path(&local_state_dir(state_dir)?)?;
        return FollowUps::new(&state_root, &credential)
          .status(
            Target::Worker { job },
            request_id,
            || async { local_jobs()?.follow_up_session(job).await },
            json,
          )
          .await;
      }
      ProjectCommand::Stop { job, request_id } => {
        let (state_root, runs) = worker_control_state()?;
        let local = LocalJobReader::new(&client, &credential, &runs);
        let stops = Stops::new(&state_root, &credential);
        return worker_stop(StopRequest::Submit(request_id), &stops, &local, job, json).await;
      }
      ProjectCommand::StopStatus { job, request_id } => {
        let (state_root, runs) = worker_control_state()?;
        let local = LocalJobReader::new(&client, &credential, &runs);
        let stops = Stops::new(&state_root, &credential);
        return worker_stop(StopRequest::Status(request_id), &stops, &local, job, json).await;
      }
      ProjectCommand::Answer { job, interactive } => {
        let scripted = (!interactive).then(crate::read_answer).transpose()?;
        let (state_root, runs) = worker_control_state()?;
        let local = LocalJobReader::new(&client, &credential, &runs);
        let (answer, preview) = if let Some(answer) = scripted {
          (answer, None)
        } else {
          let preview = WorkerAnswers::preview(&local, job).await?;
          let Some(answer) = worker_answer_prompt::prompt(&preview.attention, io::stdin().lock(), io::stderr().lock())?
          else {
            eprintln!("No worker answer sent.");
            return Ok(());
          };
          (answer, Some(preview))
        };
        let result = WorkerAnswers::new(&state_root, &credential)
          .submit(&local, job, answer, preview.as_ref())
          .await?;
        display_worker_answer(&result, json)?;
        ensure!(
          matches!(result.status, ActionStatus::Accepted | ActionStatus::Pending),
          "Inspect the original response with `tokn-coordinator project answer-status {job} --request-id {}`",
          result.request_id
        );
        return Ok(());
      }
      ProjectCommand::AnswerStatus { job, request_id } => {
        let (state_root, runs) = worker_control_state()?;
        let local = LocalJobReader::new(&client, &credential, &runs);
        let result = WorkerAnswers::new(&state_root, &credential)
          .status(&local, job, request_id)
          .await?;
        return display_worker_answer(&result, json);
      }
      ProjectCommand::LinkPr { job, number, remote } => {
        return display_review(&reviews.link(&local_jobs()?, job, &remote, number).await?, json);
      }
      ProjectCommand::OpenPr(args) => {
        let root = private_path(&local_state_dir(state_dir)?)?;
        return open_pr::run(args, &local_jobs()?, &reviews, &root, json).await;
      }
      ProjectCommand::Review {
        job,
        expect_head,
        expect_base,
        diff,
      } => {
        let review = reviews
          .inspect(job, expect_base.as_deref(), expect_head.as_deref(), diff)
          .await?;
        return display_review(&review, json);
      }
      ProjectCommand::ReviewHistory {
        job,
        epoch,
        diff,
        comments,
      } => {
        let history_jobs = ReviewHistoryJobs::new(&client, &credential);
        if let Some(epoch) = epoch {
          let history = history_jobs.inspect(job, epoch, diff, comments).await?;
          if json {
            return print_json(&history);
          }
          return display_historical_review(&history);
        }
        let history = history_jobs.list(job).await?;
        if json {
          return print_json(&history);
        }
        display_review_history_link(&history.link)?;
        if history.revisions.is_empty() {
          return print_line(format_args!("No verified review evidence retained"));
        }
        for revision in &history.revisions {
          display_review_revision(revision, history.current_epoch)?;
          for report in history
            .reported_decisions
            .iter()
            .filter(|report| report.epoch == revision.epoch)
          {
            display_review_decision(report)?;
          }
        }
        return Ok(());
      }
      ProjectCommand::Feedback {
        job,
        expect_head,
        expect_base,
        expect_epoch,
        note,
        request_id,
        route_to_worker,
      } => {
        let id = request_id.unwrap_or_else(Uuid::new_v4);
        let _ = writeln!(io::stderr().lock(), "Feedback request {id}");
        let feedback = reviews
          .feedback(
            job,
            FeedbackRequest {
              id,
              expected_epoch: expect_epoch,
              base_sha: expect_base,
              head_sha: expect_head,
              note,
              route_to_worker,
            },
          )
          .await?;
        return if json {
          print_json(&feedback)
        } else {
          print_line(format_args!(
            "Queued feedback {} for {}",
            feedback.id, feedback.head_sha
          ))
        };
      }
      ProjectCommand::FeedbackStatus { job, request_id } => {
        let receipt = reviews.feedback_status(job, request_id).await?;
        if json {
          return print_json(&receipt);
        }
        let Some(receipt) = receipt else {
          return print_line(format_args!("No feedback receipt found for this request."));
        };
        let historical = if receipt.historical { "  previous review" } else { "" };
        let route = if receipt.route_to_worker {
          "  worker route requested"
        } else {
          ""
        };
        return print_line(format_args!(
          "Feedback {}  {}{historical}{route}\n  job {}  epoch {}\n  base {}\n  HEAD {}",
          receipt.id,
          receipt.delivery.as_str(),
          receipt.job,
          receipt.epoch,
          receipt.base_sha,
          receipt.head_sha,
        ));
      }
      ProjectCommand::FeedbackRoute(command) => {
        let profile_dir = profile
          .parent()
          .and_then(Path::parent)
          .context("Missing project profile directory")?;
        let state_root = private_path(&local_state_dir(state_dir)?)?;
        return feedback_route::run(
          command,
          feedback_route::Context {
            client: &client,
            credential: &credential,
            profile_dir,
            state_root: &state_root,
            tokn_session,
            port: self.port,
            json,
          },
        )
        .await;
      }
      ProjectCommand::DeliverFeedback { job, feedback, remote } => {
        let feedback = reviews
          .deliver(&local_jobs()?, &local_state_dir(state_dir)?, job, feedback, &remote)
          .await?;
        if json {
          print_json(&feedback)?;
        } else {
          print_line(format_args!("Feedback {}  {:?}", feedback.id, feedback.delivery))?;
        }
        ensure!(
          matches!(feedback.delivery, FeedbackDelivery::Delivered { .. }),
          "Inspect the native session and feedback delivery status before retrying"
        );
        return Ok(());
      }
      ProjectCommand::RecoverFeedback {
        job,
        feedback,
        action_id,
      } => {
        let feedback = reviews
          .recover_manual(&local_jobs()?, &local_state_dir(state_dir)?, job, feedback, action_id)
          .await?;
        let delivery = FeedbackReceiptDelivery::from(feedback.delivery);
        if json {
          print_json(&FeedbackRecoveryReport {
            job,
            id: feedback.id,
            epoch: feedback.epoch,
            base_sha: &feedback.base_sha,
            head_sha: &feedback.head_sha,
            route_to_worker: feedback.route_to_worker,
            delivery,
          })?;
        } else {
          print_line(format_args!(
            "Feedback {}  {}\n  job {}  epoch {}\n  base {}\n  HEAD {}",
            feedback.id,
            delivery.as_str(),
            job,
            feedback.epoch,
            feedback.base_sha,
            feedback.head_sha,
          ))?;
        }
        return match feedback.delivery {
          FeedbackDelivery::Delivered { .. } | FeedbackDelivery::NotSent { .. } => Ok(()),
          FeedbackDelivery::Claimed { .. } | FeedbackDelivery::Uncertain { .. } => {
            bail!(
              "Inspect the native session and use project reconcile-feedback with this action ID after confirming the delivery outcome"
            )
          }
          FeedbackDelivery::Pending => bail!("This feedback has no outstanding delivery action"),
        };
      }
      ProjectCommand::ReconcileFeedback {
        job,
        feedback,
        action_id,
        outcome,
      } => {
        let feedback = reviews
          .reconcile(&local_jobs()?, job, feedback, action_id, outcome)
          .await?;
        return if json {
          print_json(&feedback)
        } else {
          print_line(format_args!("Feedback {}  {:?}", feedback.id, feedback.delivery))
        };
      }
      ProjectCommand::PublishRevision(args) => {
        return revision::run(&local_jobs()?, &reviews, args, json).await;
      }
      ProjectCommand::ReviewAction {
        job,
        expect_head,
        expect_base,
        event,
        note,
        request_id,
      } => {
        let review = reviews
          .submit(
            &local_state_dir(state_dir)?,
            job,
            (&expect_base, &expect_head),
            event,
            note.as_deref(),
            request_id,
          )
          .await?;
        return if json {
          print_json(&review)
        } else {
          print_line(format_args!(
            "GitHub review {}  {}  {}",
            review.id,
            crate::terminal_text(&review.state),
            expect_head
          ))
        };
      }
      ProjectCommand::ReviewActionStatus { job, request_id } => {
        return reviews
          .action_status(&local_state_dir(state_dir)?, job, request_id, json)
          .await;
      }
      ProjectCommand::ShareReviewDecision { job, request_id } => {
        let report = reviews
          .share_decision(&local_state_dir(state_dir)?, job, request_id)
          .await?;
        return if json {
          print_json(&report)
        } else {
          display_review_decision(&report)
        };
      }
      ProjectCommand::Merge {
        job,
        expect_head,
        expect_base,
      } => {
        let receipt = reviews
          .merge(&local_state_dir(state_dir)?, job, &expect_base, &expect_head)
          .await?;
        return if json {
          print_json(&receipt)
        } else {
          print_line(format_args!(
            "{} at {}  head {}  parent {}",
            receipt.outcome.label(),
            receipt.merge_commit,
            receipt.reviewed_head,
            receipt.merge_parent,
          ))
        };
      }
      ProjectCommand::MergeStatus {
        job,
        expect_head,
        expect_base,
      } => {
        let status = reviews
          .merge_status(&local_state_dir(state_dir)?, job, &expect_base, &expect_head)
          .await?;
        return if json { print_json(&status) } else { status.display() };
      }
      ProjectCommand::Coordinator(command) => {
        let state_root = private_path(&local_state_dir(state_dir)?)?;
        let profile_dir = profile
          .parent()
          .and_then(Path::parent)
          .context("Missing project profile directory")?;
        let tokn_session = if tokn_session.components().count() == 1 && !tokn_session.is_absolute() {
          tokn_session.to_path_buf()
        } else {
          std::path::absolute(tokn_session)?
        };
        let path = coordinator::conversation_path(&state_root, &credential)?;
        if let CoordinatorCommand::ServeTools { request_id } = command {
          return coordinator::serve_tools(
            path,
            request_id,
            client,
            credential,
            profile_dir.to_path_buf(),
            state_root,
            tokn_session,
            self.port,
            None,
          )
          .await;
        }
        let brief = if matches!(command, CoordinatorCommand::Start { .. }) {
          let project = snapshot(&client, &credential).await?;
          ensure!(
            project.project_id == credential.project_id
              && project.members.iter().any(|member| member.id == credential.member_id),
            "The project host did not confirm this profile's membership"
          );
          project.brief
        } else {
          String::new()
        };
        let context = coordinator::BrokerContext {
          client: &client,
          credential: &credential,
          profile: profile_dir,
          state_root: &state_root,
          tokn_session: &tokn_session,
          project_port: self.port,
          workspace: None,
        };
        if let CoordinatorCommand::Import { id, at } = command {
          coordinator::restore_tools(&path, &context).await?;
          return coordinator::import(&path, &client, &credential, id, at, json).await;
        }
        return coordinator::run(command, path, &context, &brief, json).await;
      }
      ProjectCommand::Add {
        task,
        assignee,
        prompt,
        at,
      } => (Change::Add { task, assignee, prompt }, at),
      ProjectCommand::Handoff { task, to, note, at } => (Change::Handoff { task, to, note }, at),
      ProjectCommand::Complete { task, note, at } => (Change::Complete { task, note }, at),
      ProjectCommand::CompleteIntegrated(args) => return args.run(&client, &credential, json).await,
      ProjectCommand::Brief { text, at } => (Change::SetBrief { brief: text }, at),
      ProjectCommand::Init { .. } | ProjectCommand::Serve | ProjectCommand::Join { .. } => unreachable!(),
    };
    let (change, expected_revision) = change;
    let expected_revision = match expected_revision {
      Some(revision) => revision,
      None => snapshot(&client, &credential).await?.board_revision,
    };
    send(
      &client,
      Some(&credential),
      Command::Update {
        expected_revision,
        change,
      },
      json,
    )
    .await
  }
}

pub(super) fn local_state_dir(path: Option<&Path>) -> Result<PathBuf> {
  path
    .map(Path::to_path_buf)
    .or_else(|| dirs::home_dir().map(|home| home.join(".tokn/swarm")))
    .context("Set --state-dir when your home directory is unavailable")
}

pub(super) fn private_path(path: &Path) -> Result<PathBuf> {
  let path = absolute_destination(&std::env::current_dir()?.join(path))?;
  ensure!(
    !path
      .ancestors()
      .any(|ancestor| ancestor.join(".git").exists() || Board::open(ancestor).is_ok()),
    "Project state and profiles must be outside Git checkouts and shared boards"
  );
  Ok(path)
}

pub(super) fn profile_path(profile: Option<&Path>) -> Result<PathBuf> {
  let directory = profile.context("Choose a private directory with --profile")?;
  Ok(private_path(&directory.join(".tokn-swarm-profile"))?.join("credential.json"))
}

fn invitation_path(directory: &Path) -> Result<PathBuf> {
  Ok(private_path(&directory.join(".tokn-swarm-invite"))?.join("invitation.json"))
}

pub(super) fn load(path: &Path) -> Result<Profile> {
  let profile: Profile = read_private_json(path, MAX_PROFILE_BYTES)
    .map_err(anyhow::Error::msg)?
    .context("No credential is saved in the supplied directory")?;
  ensure!(profile.credential.valid(), "Invalid project credential");
  Ok(profile)
}

fn provision_host(path: &Path) -> Result<HostIdentity> {
  update_private_json(path, MAX_PROFILE_BYTES, |existing| {
    if let Some(identity) = existing {
      return Ok(identity);
    }
    let identity = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).map_err(|error| error.to_string())?;
    Ok(HostIdentity {
      certificate_der: identity.cert.der().to_vec(),
      private_key_der: identity.key_pair.serialize_der(),
    })
  })
  .map_err(anyhow::Error::msg)
}

fn provision(path: &Path, project_id: Uuid, member_id: Option<Uuid>, certificate_der: &[u8]) -> Result<Profile> {
  update_private_json(path, MAX_PROFILE_BYTES, |existing: Option<Profile>| {
    if let Some(profile) = existing {
      if profile.credential.valid()
        && profile.credential.project_id == project_id
        && member_id.is_none_or(|id| id == profile.credential.member_id)
        && profile.certificate_der == certificate_der
      {
        return Ok(profile);
      }
      return Err("The destination already belongs to a different project or teammate".into());
    }
    Ok(Profile {
      credential: Credential::generate(project_id, member_id.unwrap_or_else(Uuid::new_v4)),
      certificate_der: certificate_der.to_vec(),
    })
  })
  .map_err(anyhow::Error::msg)
}

async fn send(client: &Client, credential: Option<&Credential>, command: Command, json: bool) -> Result<()> {
  match client.command(credential, command).await? {
    Reply::Updated if json => print_json(&Reply::Updated),
    Reply::Updated => print_line(format_args!("Project updated")),
    _ => bail!("Unexpected response from the project host"),
  }
}

pub(super) async fn snapshot(client: &Client, credential: &Credential) -> Result<ProjectSnapshot> {
  match client.command(Some(credential), Command::Snapshot).await? {
    Reply::Snapshot(snapshot) => Ok(snapshot),
    _ => bail!("Unexpected response from the project host"),
  }
}

pub(super) async fn watch(
  client: &Client,
  credential: &Credential,
  after: Option<u64>,
  mut emit: impl FnMut(&ProjectSnapshot) -> Result<()>,
) -> Result<()> {
  let mut revision = after;
  let mut retry = WATCH_RETRY_INITIAL;
  loop {
    let update = match revision {
      Some(cursor) => client.watch(credential, cursor).await,
      None => snapshot(client, credential).await.map(Some),
    };
    match update {
      Ok(update) => {
        retry = WATCH_RETRY_INITIAL;
        if let Some(snapshot) = update {
          ensure!(
            snapshot.project_id == credential.project_id && revision.is_none_or(|cursor| snapshot.revision > cursor),
            "The project host returned an unexpected watch revision"
          );
          emit(&snapshot)?;
          revision = Some(snapshot.revision);
        }
      }
      Err(error) if retryable_project_read(&error) => {
        tokio::time::sleep(retry).await;
        retry = (retry * 2).min(WATCH_RETRY_MAX);
      }
      Err(error) => return Err(error),
    }
  }
}

fn display(snapshot: &ProjectSnapshot) -> Result<()> {
  print_line(format_args!(
    "Project {}  board revision {}  activity revision {}",
    snapshot.project_id, snapshot.board_revision, snapshot.revision
  ))?;
  print_line(format_args!("{}", crate::terminal_text(&snapshot.brief)))?;
  for member in &snapshot.members {
    let role = if member.owner { "owner" } else { "teammate" };
    print_line(format_args!("{}  {role}", member.name))?;
  }
  for task in &snapshot.tasks {
    crate::print_task(task, false)?;
  }
  for blocker in snapshot.blockers.iter().filter(|blocker| blocker.resolution.is_none()) {
    blocker_cli::display(blocker)?;
  }
  for job in &snapshot.jobs {
    display_job(job, Some(snapshot))?;
  }
  for review in &snapshot.reviews {
    display_review_summary(review)?;
  }
  for artifact in &snapshot.artifacts {
    artifact_cli::display_summary(artifact)?;
  }
  Ok(())
}

pub(super) fn display_review_summary(review: &ReviewSummary) -> Result<()> {
  let status = match &review.evidence {
    Some(evidence) if evidence.merged => match &evidence.merge_commit {
      Some(commit) => format!("head {}  merged as {commit}", evidence.head_sha),
      None => format!("head {}  merged", evidence.head_sha),
    },
    Some(evidence) => {
      let state = if !evidence.open {
        "closed"
      } else if evidence.draft {
        "draft"
      } else {
        "open"
      };
      format!(
        "{state}  base {}  HEAD {}  CI {:?}",
        evidence.base_sha, evidence.head_sha, evidence.ci
      )
    }
    None => "awaiting review evidence".into(),
  };
  print_line(format_args!(
    "PR {} #{}  job {}  {status}  {} pending feedback",
    crate::terminal_text(&review.link.repository),
    review.link.number,
    review.job,
    review.pending_feedback
  ))?;
  display_failure_diagnostics(
    review
      .evidence
      .as_ref()
      .and_then(|evidence| evidence.failure_diagnostics.as_ref()),
  )?;
  for report in &review.reported_decisions {
    display_review_decision(report)?;
  }
  Ok(())
}

fn display_review_decision(report: &ReportedReviewDecision) -> Result<()> {
  print_line(format_args!(
    "  {} reported {} for epoch {}  HEAD {}",
    crate::terminal_text(&report.reported_by_name),
    report.decision.label(),
    report.epoch,
    report.head_sha,
  ))
}

pub(super) fn display_failure_diagnostics(diagnostics: Option<&super::reviews::FailureDiagnostics>) -> Result<()> {
  let Some(diagnostics) = diagnostics else { return Ok(()) };
  for check in &diagnostics.checks {
    print_line(format_args!(
      "  {}  {}",
      crate::terminal_text(&check.label),
      check.conclusion.as_str().replace('_', " "),
    ))?;
  }
  if diagnostics.omitted_count > 0 {
    print_line(format_args!(
      "  Additional failing checks {}",
      diagnostics.omitted_count
    ))?;
  }
  Ok(())
}

pub(super) fn display_historical_review(history: &HistoricalReview) -> Result<()> {
  display_review_history_link(&history.link)?;
  display_review_revision(&history.revision, history.current_epoch)?;
  for report in &history.reported_decisions {
    display_review_decision(report)?;
  }
  if let Some(discussion) = &history.discussion {
    discussion.display_comparison_notice()?;
  }
  if let Some(diff) = &history.diff {
    print_line(format_args!("{}", crate::terminal_text(diff)))?;
  }
  if let Some(discussion) = &history.discussion {
    discussion.display()?;
  }
  Ok(())
}

fn display_review_history_link(link: &SharedReviewLink) -> Result<()> {
  print_line(format_args!(
    "PR {} #{}  retained review evidence",
    crate::terminal_text(&link.repository),
    link.number
  ))
}

fn display_review_revision(revision: &ReviewRevision, current_epoch: u64) -> Result<()> {
  let selection = if revision.epoch == current_epoch {
    "current"
  } else {
    "historical"
  };
  let evidence = &revision.evidence;
  let state = if evidence.merged {
    "merged"
  } else if !evidence.open {
    "closed"
  } else if evidence.draft {
    "draft"
  } else {
    "open"
  };
  print_line(format_args!(
    "Epoch {}  {selection}  {state}  base {}  HEAD {}  CI {:?}",
    revision.epoch, evidence.base_sha, evidence.head_sha, evidence.ci
  ))?;
  if let Some(commit) = &evidence.merge_commit {
    print_line(format_args!("  Merge commit {commit}"))?;
  }
  display_failure_diagnostics(evidence.failure_diagnostics.as_ref())
}

#[derive(Clone, Copy)]
pub(super) enum StopRequest {
  Submit(Option<Uuid>),
  Status(Uuid),
}

impl StopRequest {
  pub(super) async fn run<F, R>(
    self,
    stops: &Stops,
    target: StopTarget,
    access: impl FnOnce() -> F,
    recheck: impl FnOnce() -> R,
  ) -> Result<ControlResult>
  where
    F: Future<Output = Result<(Managed, Receipt)>>,
    R: Future<Output = Result<()>>,
  {
    match self {
      Self::Submit(request_id) => stops.submit(target, request_id, |_| access(), recheck).await,
      Self::Status(request_id) => stops.status(target, request_id, access).await,
    }
  }

  pub(super) fn display(self, result: &ControlResult, json: bool) -> Result<()> {
    if json {
      print_json(result)?;
    } else {
      print_line(format_args!(
        "{:?}  {}  {}",
        result.status,
        result.request_id,
        crate::terminal_text(&result.message)
      ))?;
    }
    ensure!(
      matches!(self, Self::Status(_)) || matches!(result.status, ActionStatus::Accepted | ActionStatus::Pending),
      "Use stop-status with --request-id {} to inspect the original Stop",
      result.request_id,
    );
    Ok(())
  }
}

async fn worker_stop(
  action: StopRequest,
  stops: &Stops,
  local: &LocalJobReader<'_>,
  job: Uuid,
  json: bool,
) -> Result<()> {
  let (admission, run) = local.load(job).await?;
  let target = StopTarget::Worker {
    job,
    runner_id: admission.runner_id,
    creation: run.managed.as_ref().context(NotLocalRunner)?.daemon_request_id,
  };
  let result = action
    .run(
      stops,
      target,
      || LocalJobReader::existing_session(&run),
      || local.recheck(&run),
    )
    .await?;
  local.recheck(&run).await?;
  action.display(&result, json)
}

fn display_worker_answer(result: &ActionResult, json: bool) -> Result<()> {
  if json {
    print_json(result)
  } else {
    print_line(format_args!(
      "Human response  {:?}  request {}",
      result.status, result.request_id
    ))
  }
}

fn display_review(review: &Detail, json: bool) -> Result<()> {
  if json {
    return print_json(review);
  }
  crate::print_review(&review.snapshot, |checks| {
    if !review.checks_superseded {
      return crate::print_review_checks(checks);
    }
    let evidence = review
      .shared
      .evidence
      .as_ref()
      .context("Missing refreshed shared CI evidence")?;
    print_line(format_args!(
      "Shared CI {:?} at {}. Project CI changed while opening this review.",
      evidence.ci, evidence.head_sha
    ))?;
    display_failure_diagnostics(evidence.failure_diagnostics.as_ref())
  })?;
  for item in &review.shared.feedback {
    let historical = if item.epoch == review.shared.epoch {
      ""
    } else {
      "  previous review"
    };
    print_line(format_args!(
      "Feedback {}  {}  {:?}{historical}\n  {}",
      item.id,
      item.head_sha,
      item.delivery,
      crate::terminal_text(&item.note)
    ))?;
  }
  Ok(())
}

pub(super) fn display_job(job: &SharedJob, snapshot: Option<&ProjectSnapshot>) -> Result<()> {
  let owner = snapshot.and_then(|snapshot| snapshot.members.iter().find(|member| member.id == job.owner));
  let owner = owner.map_or_else(|| job.owner.to_string(), |member| member.name.clone());
  let report_stale = snapshot.is_some_and(|snapshot| snapshot.stale_job_reports.contains(&job.id));
  let location = format!(
    "{}  {}  {} against {} at {}",
    job.target.repository.as_deref().unwrap_or("local repository"),
    job.target.branch.as_deref().unwrap_or("detached"),
    job.target.head,
    job.target.base_ref,
    job.target.base_head,
  );
  let detail = match &job.observation {
    None if report_stale => "admitted  first worker report overdue".into(),
    None => "admitted".into(),
    Some(observation) => {
      let status = match observation.status {
        JobStatus::Starting => "starting",
        JobStatus::Running => "running",
        JobStatus::Idle => "idle",
        JobStatus::Stopping => "stopping",
        JobStatus::Stopped => "stopped",
        JobStatus::Failed => "failed",
        JobStatus::Unavailable => "unavailable",
      };
      let worktree = match observation.worktree {
        WorktreeStatus::Clean => "clean",
        WorktreeStatus::Dirty => "dirty",
        WorktreeStatus::Missing => "missing",
        WorktreeStatus::Unavailable => "unavailable",
        WorktreeStatus::Changed => "branch changed",
      };
      let age = job
        .observed_at
        .zip(super::unix_time().ok())
        .map(|(seen, now)| {
          let elapsed = now.saturating_sub(seen);
          if report_stale
            || (elapsed >= super::jobs::REPORT_TIMEOUT_SECONDS
              && !matches!(observation.status, JobStatus::Stopped | JobStatus::Failed))
          {
            format!("  last seen {elapsed}s ago")
          } else {
            format!("  seen {elapsed}s ago")
          }
        })
        .unwrap_or_default();
      let head = observation
        .head
        .as_deref()
        .filter(|head| *head != job.target.head)
        .map(|head| {
          if report_stale {
            format!("  last reported HEAD {head}")
          } else {
            format!("  current HEAD {head}")
          }
        })
        .unwrap_or_default();
      if report_stale {
        format!("worker report stale  last confirmed status {status}  last reported worktree {worktree}{head}{age}")
      } else {
        let attention = if observation.needs_input { "  needs input" } else { "" };
        format!("{status}  worktree {worktree}{attention}{head}{age}")
      }
    }
  };
  print_line(format_args!(
    "Job {}  {}  {owner}  {}  {detail}\n  {}",
    job.id,
    job.task,
    job.provider,
    crate::terminal_text(&location)
  ))?;
  if let Some(revision) = job.preparation_revision {
    print_line(format_args!("  Verified worktree publication {revision}"))?;
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use clap::Parser;

  const JOB: &str = "638436e7-c61d-493d-8256-9c50c2acda67";
  const REQUEST: &str = "090b2684-ada0-42f6-8585-2949c71e5ae1";

  fn project_command(arguments: &[&str]) -> Result<ProjectCommand, clap::Error> {
    let parsed = crate::Cli::try_parse_from(
      ["tokn-coordinator", "project"]
        .into_iter()
        .chain(arguments.iter().copied()),
    )?;
    let crate::Command::Project(project) = parsed.command else {
      unreachable!("the test parsed a project command");
    };
    Ok(project.command)
  }

  #[test]
  fn answer_status_requires_an_exact_request_and_accepts_trailing_json() {
    let expected_job = Uuid::parse_str(JOB).unwrap();
    let expected_request = Uuid::parse_str(REQUEST).unwrap();
    let parsed = crate::Cli::try_parse_from([
      "tokn-coordinator",
      "project",
      "answer-status",
      JOB,
      "--request-id",
      REQUEST,
      "--json",
    ])
    .unwrap();
    assert!(parsed.json);
    let crate::Command::Project(project) = parsed.command else {
      unreachable!("the test parsed a project command");
    };
    assert!(matches!(
      project.command,
      ProjectCommand::AnswerStatus { job, request_id } if job == expected_job && request_id == expected_request
    ));
    let missing_request = project_command(&["answer-status", JOB]).err().unwrap();
    assert_eq!(missing_request.kind(), clap::error::ErrorKind::MissingRequiredArgument);
    assert!(matches!(
      project_command(&["answer", JOB]).unwrap(),
      ProjectCommand::Answer { job, interactive: false } if job == expected_job
    ));
    assert!(matches!(
      project_command(&["answer", JOB, "--interactive"]).unwrap(),
      ProjectCommand::Answer { job, interactive: true } if job == expected_job
    ));
    assert!(project_command(&["answer", JOB, "--request-id", REQUEST]).is_err());
  }

  #[test]
  fn review_history_requires_a_selected_epoch_for_a_diff_or_inline_comments() {
    let expected_job = Uuid::parse_str(JOB).unwrap();
    assert!(matches!(
      project_command(&["review-history", JOB]).unwrap(),
      ProjectCommand::ReviewHistory { job, epoch: None, diff: false, comments: false } if job == expected_job
    ));
    assert!(matches!(
      project_command(&["review-history", JOB, "--epoch", "3"]).unwrap(),
      ProjectCommand::ReviewHistory { job, epoch: Some(3), diff: false, comments: false } if job == expected_job
    ));
    assert!(matches!(
      project_command(&["review-history", JOB, "--diff", "--epoch", "3"]).unwrap(),
      ProjectCommand::ReviewHistory { job, epoch: Some(3), diff: true, comments: false } if job == expected_job
    ));
    assert!(matches!(
      project_command(&["review-history", JOB, "--comments", "--epoch", "3"]).unwrap(),
      ProjectCommand::ReviewHistory { job, epoch: Some(3), diff: false, comments: true } if job == expected_job
    ));
    for flag in ["--diff", "--comments"] {
      let missing_epoch = project_command(&["review-history", JOB, flag]).err().unwrap();
      assert_eq!(missing_epoch.kind(), clap::error::ErrorKind::MissingRequiredArgument);
    }
  }

  #[test]
  fn feedback_accepts_an_exact_epoch_and_request_without_changing_legacy_flags() {
    let job = Uuid::parse_str(JOB).unwrap();
    let request = Uuid::parse_str(REQUEST).unwrap();
    let base = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let head = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let note = "Fixture review feedback";
    let legacy = [
      "feedback",
      JOB,
      "--expect-base",
      base,
      "--expect-head",
      head,
      "--note",
      note,
    ];
    assert!(matches!(
      project_command(&legacy).unwrap(),
      ProjectCommand::Feedback { job: selected, expect_base, expect_head, expect_epoch: None, note: submitted,
        request_id: None, route_to_worker: false }
        if selected == job && expect_base == base && expect_head == head && submitted == note
    ));
    let mut pinned = legacy.to_vec();
    pinned.extend(["--expect-epoch", "3", "--request-id", REQUEST, "--route-to-worker"]);
    assert!(matches!(
      project_command(&pinned).unwrap(),
      ProjectCommand::Feedback { job: selected, expect_epoch: Some(3), request_id: Some(id), route_to_worker: true, .. }
        if selected == job && id == request
    ));
    assert!(project_command(&[legacy.as_slice(), &["--expect-epoch", "0"]].concat()).is_err());

    assert!(matches!(
      project_command(&["feedback-status", JOB, "--request-id", REQUEST, "--json"]).unwrap(),
      ProjectCommand::FeedbackStatus { job: selected, request_id } if selected == job && request_id == request
    ));
    let missing = project_command(&["feedback-status", JOB]).err().unwrap();
    assert_eq!(missing.kind(), clap::error::ErrorKind::MissingRequiredArgument);
    assert!(project_command(&["feedback-status", JOB, "--request-id", "invalid-uuid"]).is_err());
  }

  #[test]
  fn feedback_recovery_requires_the_original_action_id() {
    const ACTION: &str = "789b0ccc-187d-4264-bef6-e95b98fcd994";
    let job = Uuid::parse_str(JOB).unwrap();
    let feedback = Uuid::parse_str(REQUEST).unwrap();
    let action = Uuid::parse_str(ACTION).unwrap();
    assert!(matches!(
      project_command(&["recover-feedback", JOB, REQUEST, "--action-id", ACTION, "--json"]).unwrap(),
      ProjectCommand::RecoverFeedback { job: selected, feedback: item, action_id }
        if selected == job && item == feedback && action_id == action
    ));
    let missing = project_command(&["recover-feedback", JOB, REQUEST]).err().unwrap();
    assert_eq!(missing.kind(), clap::error::ErrorKind::MissingRequiredArgument);
    assert!(project_command(&["recover-feedback", JOB, REQUEST, "--action-id", "invalid-uuid"]).is_err());
    assert!(matches!(
      project_command(&["deliver-feedback", JOB, REQUEST]).unwrap(),
      ProjectCommand::DeliverFeedback { job: selected, feedback: item, remote }
        if selected == job && item == feedback && remote == "origin"
    ));
    assert!(matches!(
      project_command(&["reconcile-feedback", JOB, REQUEST, "--action-id", ACTION, "--outcome", "not-sent"]).unwrap(),
      ProjectCommand::ReconcileFeedback { job: selected, feedback: item, action_id, outcome: Reconciled::NotSent }
        if selected == job && item == feedback && action_id == action
    ));
  }

  #[test]
  fn sharing_a_prepared_worktree_requires_a_private_receipt_id() {
    let request = Uuid::parse_str(REQUEST).unwrap();
    assert!(matches!(
      project_command(&["share-prepared-worktree", "fixture", "--request-id", REQUEST]).unwrap(),
      ProjectCommand::SharePreparedWorktree { task, request_id }
        if task == "fixture" && request_id == request
    ));
    assert!(project_command(&["share-prepared-worktree", "fixture"]).is_err());
  }

  #[test]
  fn ci_inspection_requires_a_review_pin_and_preserves_watch_commands() {
    let job = Uuid::parse_str(JOB).unwrap();
    let base = "b".repeat(40);
    let head = "c".repeat(40);
    let inspect = [
      "ci",
      "inspect",
      JOB,
      "--epoch",
      "2",
      "--expect-base",
      &base,
      "--expect-head",
      &head,
    ];
    assert!(matches!(
      project_command(&inspect).unwrap(),
      ProjectCommand::Ci(CiCommand::Inspect(_))
    ));
    assert!(matches!(
      project_command(&[inspect.as_slice(), &["--check-run", "4", "--json"]].concat()).unwrap(),
      ProjectCommand::Ci(CiCommand::Inspect(_))
    ));
    assert!(matches!(
      project_command(&["ci", "status", JOB]).unwrap(),
      ProjectCommand::Ci(CiCommand::Watch(ci_watch::WatchCommand::Status { job: selected })) if selected == job
    ));
    assert!(project_command(&inspect[..7]).is_err());
    assert!(project_command(&[inspect.as_slice(), &["--check-run", "4", "--status-id", "2"]].concat()).is_err());
  }

  #[test]
  fn worker_send_requires_exactly_one_input_source() {
    assert!(matches!(
      project_command(&["send", JOB, "--prompt", "worker message", "--delivery", "steer"]).unwrap(),
      ProjectCommand::Send { prompt: Some(prompt), stdin: false, delivery: Some(Delivery::Steer), request_id: None, .. }
        if prompt == "worker message"
    ));
    assert!(matches!(
      project_command(&["send", JOB, "--stdin", "--request-id", REQUEST]).unwrap(),
      ProjectCommand::Send { prompt: None, stdin: true, request_id: Some(id), .. }
        if id == Uuid::parse_str(REQUEST).unwrap()
    ));
    assert!(project_command(&["send", JOB]).is_err());
    assert!(project_command(&["send", JOB, "--stdin", "--prompt", "worker message"]).is_err());
  }

  #[test]
  fn worker_and_coordinator_stop_preserve_old_arguments_and_require_an_exact_lookup_id() {
    let job = Uuid::parse_str(JOB).unwrap();
    let request = Uuid::parse_str(REQUEST).unwrap();
    assert!(matches!(
      project_command(&["stop", JOB]).unwrap(),
      ProjectCommand::Stop { job: selected, request_id: None } if selected == job
    ));
    assert!(matches!(
      project_command(&["stop", JOB, "--request-id", REQUEST]).unwrap(),
      ProjectCommand::Stop { job: selected, request_id: Some(id) } if selected == job && id == request
    ));
    assert!(matches!(
      project_command(&["stop-status", JOB, "--request-id", REQUEST, "--json"]).unwrap(),
      ProjectCommand::StopStatus { job: selected, request_id } if selected == job && request_id == request
    ));
    assert!(matches!(
      project_command(&["coordinator", "stop"]).unwrap(),
      ProjectCommand::Coordinator(CoordinatorCommand::Stop { request_id: None })
    ));
    assert!(matches!(
      project_command(&["coordinator", "stop", "--request-id", REQUEST]).unwrap(),
      ProjectCommand::Coordinator(CoordinatorCommand::Stop { request_id: Some(id) }) if id == request
    ));
    assert!(matches!(
      project_command(&["coordinator", "stop-status", "--request-id", REQUEST, "--json"]).unwrap(),
      ProjectCommand::Coordinator(CoordinatorCommand::StopStatus { request_id }) if request_id == request
    ));
    for args in [["stop-status", JOB], ["coordinator", "stop-status"]] {
      let missing = project_command(&args).err().unwrap();
      assert_eq!(missing.kind(), clap::error::ErrorKind::MissingRequiredArgument);
    }
  }

  #[test]
  fn follow_up_status_accepts_exact_lookup_and_listing_without_input() {
    let request = Uuid::parse_str(REQUEST).unwrap();
    assert!(matches!(
      project_command(&["send-status", JOB, REQUEST]).unwrap(),
      ProjectCommand::SendStatus { request_id: Some(id), .. } if id == request
    ));
    assert!(matches!(
      project_command(&["send-status", JOB]).unwrap(),
      ProjectCommand::SendStatus { request_id: None, .. }
    ));
    assert!(matches!(
      project_command(&["coordinator", "send"]).unwrap(),
      ProjectCommand::Coordinator(CoordinatorCommand::Send {
        task: None,
        at: None,
        request_id: None
      })
    ));
    assert!(matches!(
      project_command(&["coordinator", "send", "--request-id", REQUEST]).unwrap(),
      ProjectCommand::Coordinator(CoordinatorCommand::Send { task: None, at: None, request_id: Some(id) }) if id == request
    ));
    assert!(matches!(
      project_command(&["coordinator", "send-status", REQUEST]).unwrap(),
      ProjectCommand::Coordinator(CoordinatorCommand::SendStatus { request_id: Some(id) }) if id == request
    ));
    assert!(matches!(
      project_command(&["coordinator", "send-status"]).unwrap(),
      ProjectCommand::Coordinator(CoordinatorCommand::SendStatus { request_id: None })
    ));
  }

  #[test]
  fn coordinator_task_and_board_revision_are_selected_together() {
    let request = Uuid::parse_str(REQUEST).unwrap();
    assert!(matches!(
      project_command(&["coordinator", "send", "--task", "selected", "--at", "17", "--request-id", REQUEST]).unwrap(),
      ProjectCommand::Coordinator(CoordinatorCommand::Send { task: Some(task), at: Some(17), request_id: Some(id) })
        if task == "selected" && id == request
    ));
    assert!(project_command(&["coordinator", "send", "--task", "selected"]).is_err());
    assert!(project_command(&["coordinator", "send", "--at", "17"]).is_err());
  }

  #[test]
  fn github_review_args_keep_submissions_compatible_and_recover_by_saved_id() {
    let base = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let head = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let request = Uuid::parse_str(REQUEST).unwrap();
    let mut arguments = vec![
      "review-action",
      JOB,
      "--expect-base",
      base,
      "--expect-head",
      head,
      "--event",
      "request-changes",
      "--note",
      "Fixture review note",
    ];
    assert!(matches!(
      project_command(&arguments).unwrap(),
      ProjectCommand::ReviewAction { expect_base, expect_head, event: ReviewEvent::RequestChanges, note: Some(note), request_id: None, .. }
        if expect_base == base && expect_head == head && note == "Fixture review note"
    ));
    arguments.extend(["--request-id", REQUEST]);
    assert!(matches!(
      project_command(&arguments).unwrap(),
      ProjectCommand::ReviewAction { request_id: Some(id), .. } if id == request
    ));
    assert!(project_command(&["review-action", JOB, "--request-id", REQUEST]).is_err());
    assert!(matches!(
      project_command(&["review-action-status", JOB]).unwrap(),
      ProjectCommand::ReviewActionStatus { request_id: None, .. }
    ));
    assert!(matches!(
      project_command(&["review-action-status", JOB, REQUEST]).unwrap(),
      ProjectCommand::ReviewActionStatus { request_id: Some(id), .. } if id == request
    ));
    assert!(matches!(
      project_command(&["share-review-decision", JOB, "--request-id", REQUEST]).unwrap(),
      ProjectCommand::ShareReviewDecision { request_id: id, .. } if id == request
    ));
    assert!(project_command(&["share-review-decision", JOB]).is_err());
  }

  #[test]
  fn merge_status_requires_the_job_and_reviewed_commit_pair() {
    let base = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let head = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    assert!(matches!(
      project_command(&["merge-status", JOB, "--expect-base", base, "--expect-head", head, "--json"]).unwrap(),
      ProjectCommand::MergeStatus { job, expect_base, expect_head }
        if job == Uuid::parse_str(JOB).unwrap() && expect_base == base && expect_head == head
    ));
    assert!(project_command(&["merge-status", "--expect-base", base, "--expect-head", head]).is_err());
    assert!(project_command(&["merge-status", JOB, "--expect-base", base]).is_err());
    assert!(project_command(&["merge-status", JOB, "--expect-head", head]).is_err());
  }
}
