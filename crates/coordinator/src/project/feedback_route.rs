use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Command as Process;
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use clap::Subcommand;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use tokio::time::sleep;
use tokn_session_storage::{read_private_json, update_private_json};
use uuid::Uuid;

use crate::{print_json, print_line, terminal_text};

use super::local_job::LocalJobs;
use super::review_job::{AutoGate, FeedbackRoute, ReviewJobs, RouteChanged, RouteWaiting};
use super::reviews::{DeliveryOutcome, FeedbackDelivery, FeedbackView, ProjectReview};
use super::transport::{Client, ProjectHttpError};
use super::watch_process::{spawn_detached, try_lease, wait_for_lease};
use super::{Credential, cli};

const MAX_RECORD_BYTES: u64 = 32 * 1024;
const MAX_OUTCOME_BYTES: u64 = 1024;
const START_WINDOW: Duration = Duration::from_secs(5);
const EDIT_WINDOW: Duration = Duration::from_secs(2);
const STOP_CHECK: Duration = Duration::from_millis(250);
const POLL_INTERVAL: Duration = Duration::from_secs(10);
const FIRST_RETRY: Duration = Duration::from_secs(2);
const MAX_RETRY: Duration = Duration::from_secs(30);

#[derive(Subcommand)]
pub(super) enum FeedbackRouteCommand {
  /// Allow one marked note from this teammate to reach the original worker.
  Start {
    job: Uuid,
    #[arg(long)]
    from: String,
    #[arg(long)]
    expect_base: String,
    #[arg(long)]
    expect_head: String,
    #[arg(long, default_value = "origin")]
    remote: String,
  },
  /// Show the local authorization and its selected delivery.
  Status { job: Uuid },
  /// Withdraw permission to claim or submit feedback.
  Stop { job: Uuid },
  #[command(hide = true)]
  Observe { job: Uuid, generation: Uuid },
}

pub(super) struct Context<'a> {
  pub(super) client: &'a Client,
  pub(super) credential: &'a Credential,
  pub(super) profile_dir: &'a Path,
  pub(super) state_root: &'a Path,
  pub(super) tokn_session: &'a Path,
  pub(super) port: u16,
  pub(super) json: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Scope {
  project: Uuid,
  owner: Uuid,
  job: Uuid,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Request {
  reviewer_name: String,
  base_sha: String,
  head_sha: String,
  remote: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Record {
  scope: Scope,
  request: Request,
  route: FeedbackRoute,
  generation: Uuid,
  status: Status,
  stop_requested: bool,
  selection: Option<Selection>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Selection {
  feedback_id: Uuid,
  action_id: Uuid,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Outcome {
  scope: Scope,
  selection: Selection,
  result: DeliveryOutcome,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
  Starting,
  Watching,
  Delivering,
  NeedsReconcile,
  Inactive,
  Stopped,
  AuthorizationEnded,
  Delivered,
  NotSent,
  LaunchFailed,
}

impl Status {
  fn settled(self) -> bool {
    matches!(self, Self::Delivered | Self::NotSent)
  }

  fn label(self) -> &'static str {
    match self {
      Self::Starting => "starting",
      Self::Watching => "watching for one opted-in note",
      Self::Delivering => "delivering the selected note",
      Self::NeedsReconcile => "awaiting reconciliation",
      Self::Inactive => "inactive",
      Self::Stopped => "stopped",
      Self::AuthorizationEnded => "authorization ended",
      Self::Delivered => "delivered",
      Self::NotSent => "not sent",
      Self::LaunchFailed => "launch failed",
    }
  }
}

#[derive(Debug, Serialize)]
struct StatusView<'a> {
  job: Uuid,
  status: Status,
  reviewer: Option<Uuid>,
  reviewer_name: Option<&'a str>,
  epoch: Option<u64>,
  base_sha: Option<&'a str>,
  head_sha: Option<&'a str>,
  feedback_id: Option<Uuid>,
  action_id: Option<Uuid>,
  outcome: Option<DeliveryOutcome>,
  stop_requested: bool,
}

struct Files {
  directory: PathBuf,
  scope: Scope,
}

pub(super) async fn run(command: FeedbackRouteCommand, context: Context<'_>) -> Result<()> {
  let job = match &command {
    FeedbackRouteCommand::Start { job, .. }
    | FeedbackRouteCommand::Status { job }
    | FeedbackRouteCommand::Stop { job }
    | FeedbackRouteCommand::Observe { job, .. } => *job,
  };
  ensure!(!job.is_nil(), "Choose a valid linked job ID");
  let files = Files::new(
    context.state_root,
    Scope {
      project: context.credential.project_id,
      owner: context.credential.member_id,
      job,
    },
  )?;
  let reviews = ReviewJobs::new(context.client, context.credential);
  let local = || {
    let root = cli::private_path(&context.state_root.join("project-workers"))?;
    LocalJobs::new(context.client, context.credential, context.tokn_session, &root)
  };

  match command {
    FeedbackRouteCommand::Start {
      from,
      expect_base,
      expect_head,
      remote,
      ..
    } => {
      let request = Request {
        reviewer_name: from,
        base_sha: expect_base,
        head_sha: expect_head,
        remote,
      };
      start(&files, &reviews, &local()?, &context, request).await?;
    }
    FeedbackRouteCommand::Status { .. } => {}
    FeedbackRouteCommand::Stop { .. } => files.stop().await?,
    FeedbackRouteCommand::Observe { generation, .. } => {
      return observe(&files, &reviews, &local()?, generation).await;
    }
  }
  display(&files, context.json)
}

impl Files {
  fn new(root: &Path, scope: Scope) -> Result<Self> {
    let directory = cli::private_path(
      &root
        .join("feedback-routes")
        .join(scope.project.to_string())
        .join(scope.owner.to_string())
        .join(scope.job.to_string()),
    )?;
    Ok(Self { scope, directory })
  }

  fn read(&self) -> Result<Option<Record>> {
    let record: Option<Record> =
      read_private_json(&self.directory.join("route.json"), MAX_RECORD_BYTES).map_err(anyhow::Error::msg)?;
    if let Some(record) = &record {
      ensure!(
        record.scope == self.scope
          && record.route.job == self.scope.job
          && record.route.base_sha == record.request.base_sha
          && record.route.head_sha == record.request.head_sha
          && !record.generation.is_nil()
          && record
            .selection
            .is_none_or(|selected| !selected.feedback_id.is_nil() && !selected.action_id.is_nil()),
        "The private feedback route has an invalid binding"
      );
    }
    Ok(record)
  }

  fn save(&self, record: Record) -> Result<()> {
    update_private_json(&self.directory.join("route.json"), MAX_RECORD_BYTES, |_| Ok(record))
      .map_err(anyhow::Error::msg)?;
    Ok(())
  }

  async fn change(&self, generation: Uuid, update: impl FnOnce(&mut Record) -> bool) -> Result<bool> {
    let _edit = wait_for_lease(&self.directory.join("state.lock"), EDIT_WINDOW).await?;
    let Some(mut record) = self.read()?.filter(|record| record.generation == generation) else {
      return Ok(false);
    };
    if !update(&mut record) {
      return Ok(false);
    }
    self.save(record)?;
    Ok(true)
  }

  async fn stop(&self) -> Result<()> {
    if self.read()?.is_none() {
      return Ok(());
    }
    let _edit = wait_for_lease(&self.directory.join("state.lock"), EDIT_WINDOW).await?;
    if let Some(mut record) = self
      .read()?
      .filter(|record| !record.stop_requested && !record.status.settled())
    {
      record.stop_requested = true;
      if record.selection.is_none() {
        record.status = Status::Stopped;
      }
      self.save(record)?;
    }
    Ok(())
  }

  fn armed(&self, generation: Uuid) -> Result<bool> {
    Ok(
      self
        .read()?
        .is_some_and(|record| record.generation == generation && !record.stop_requested),
    )
  }

  async fn select(&self, generation: Uuid, feedback_id: Uuid) -> Result<Option<Selection>> {
    let selected = Selection {
      feedback_id,
      action_id: Uuid::new_v4(),
    };
    let saved = self
      .change(generation, |record| {
        if record.stop_requested || record.status != Status::Watching || record.selection.is_some() {
          return false;
        }
        record.selection = Some(selected);
        record.status = Status::Delivering;
        true
      })
      .await?;
    Ok(saved.then_some(selected))
  }

  async fn discard_unclaimed(&self, generation: Uuid, selection: Selection, ended: bool) -> Result<bool> {
    self
      .change(generation, |record| {
        if record.selection != Some(selection) {
          return false;
        }
        record.selection = None;
        record.status = if record.stop_requested {
          Status::Stopped
        } else if ended {
          Status::AuthorizationEnded
        } else {
          Status::Watching
        };
        true
      })
      .await
  }

  fn gate(&self, generation: Uuid, selection: Selection, event: AutoGate) -> Result<()> {
    let record = self.read()?.context("The private feedback route disappeared")?;
    ensure!(
      record.generation == generation && record.selection == Some(selection),
      "The private feedback route or selected action changed"
    );
    match event {
      AutoGate::Claim | AutoGate::Submit => {
        ensure!(!record.stop_requested, "The owner stopped this feedback route");
        Ok(())
      }
      AutoGate::Outcome(result) => self.remember_outcome(selection, result),
    }
  }

  fn remember_outcome(&self, selection: Selection, result: DeliveryOutcome) -> Result<()> {
    let path = self.outcome_path(selection);
    update_private_json(&path, MAX_OUTCOME_BYTES, |previous: Option<Outcome>| {
      if let Some(previous) = previous {
        if previous.scope != self.scope
          || previous.selection != selection
          || (previous.result != result && previous.result != DeliveryOutcome::Uncertain)
        {
          return Err("The native feedback outcome differs from its saved record".into());
        }
        if previous.result == result {
          return Ok(previous);
        }
      }
      Ok(Outcome {
        scope: self.scope,
        selection,
        result,
      })
    })
    .map_err(anyhow::Error::msg)?;
    Ok(())
  }

  fn outcome(&self, selection: Selection) -> Result<Option<DeliveryOutcome>> {
    let outcome: Option<Outcome> =
      read_private_json(&self.outcome_path(selection), MAX_OUTCOME_BYTES).map_err(anyhow::Error::msg)?;
    if let Some(outcome) = outcome {
      ensure!(
        outcome.scope == self.scope && outcome.selection == selection,
        "The native feedback outcome belongs to a different action"
      );
      return Ok(Some(outcome.result));
    }
    Ok(None)
  }

  fn outcome_path(&self, selection: Selection) -> PathBuf {
    self.directory.join(format!("outcome-{}.json", selection.action_id))
  }

  fn active_process(&self, record: &Record) -> Result<bool> {
    let lease = if record.status == Status::Starting {
      "start.lock"
    } else {
      "observer.lock"
    };
    Ok(try_lease(&self.directory.join(lease))?.is_none())
  }
}

async fn start(
  files: &Files,
  reviews: &ReviewJobs<'_>,
  local: &LocalJobs<'_>,
  context: &Context<'_>,
  request: Request,
) -> Result<()> {
  let _start = wait_for_lease(&files.directory.join("start.lock"), START_WINDOW).await?;
  let previous = files.read()?;
  if let Some(record) = &previous
    && (record.status == Status::Watching || record.selection.is_some_and(|_| !record.status.settled()))
  {
    ensure!(
      record.request == request,
      "Stop the active route and reconcile its selected note before arming a different authorization"
    );
    // Even after Stop, the current observer may still have a result to save.
    if try_lease(&files.directory.join("observer.lock"))?.is_none() {
      return Ok(());
    }
  }

  let recovering = previous
    .as_ref()
    .is_some_and(|record| record.selection.is_some() && !record.status.settled());
  let mut new = if let Some(previous) = previous.filter(|_| recovering) {
    previous
  } else {
    let snapshot = cli::snapshot(context.client, context.credential).await?;
    ensure!(
      snapshot.project_id == files.scope.project,
      "The project host returned a different project"
    );
    let reviewer = snapshot
      .members
      .iter()
      .find(|member| member.name == request.reviewer_name)
      .context("Choose an active teammate as the named reviewer")?
      .id;
    ensure!(
      reviewer != files.scope.owner,
      "Choose a reviewer other than the worker owner"
    );
    let epoch = snapshot
      .reviews
      .iter()
      .find(|review| review.job == files.scope.job)
      .context("Link a pull request to the job before authorizing feedback")?
      .epoch;
    let route = reviews
      .pin_feedback_route(
        local,
        files.scope.job,
        reviewer,
        epoch,
        &request.base_sha,
        &request.head_sha,
        &request.remote,
      )
      .await?;
    Record {
      scope: files.scope,
      request,
      route,
      generation: Uuid::nil(),
      status: Status::Starting,
      stop_requested: false,
      selection: None,
    }
  };

  let generation = Uuid::new_v4();
  {
    let _edit = wait_for_lease(&files.directory.join("state.lock"), EDIT_WINDOW).await?;
    if recovering {
      let current = files
        .read()?
        .context("The private feedback route disappeared during recovery")?;
      ensure!(
        current.selection == new.selection,
        "The selected feedback changed during recovery"
      );
      if current.status.settled() {
        return Ok(());
      }
    }
    new.generation = generation;
    new.status = Status::Starting;
    new.stop_requested = false;
    files.save(new)?;
  }
  if let Err(error) = launch(files, context, generation).await {
    files
      .change(generation, |record| {
        if record.status != Status::Starting {
          return false;
        }
        record.status = Status::LaunchFailed;
        true
      })
      .await?;
    return Err(error);
  }
  Ok(())
}

async fn launch(files: &Files, context: &Context<'_>, generation: Uuid) -> Result<()> {
  let tokn_session = if context.tokn_session.components().count() == 1 && !context.tokn_session.is_absolute() {
    context.tokn_session.to_path_buf()
  } else {
    std::path::absolute(context.tokn_session)?
  };
  let mut process = Process::new(std::env::current_exe()?);
  process
    .arg("--state-dir")
    .arg(std::path::absolute(context.state_root)?)
    .arg("--tokn-session")
    .arg(tokn_session)
    .args(["project", "--port", &context.port.to_string(), "--profile"])
    .arg(std::path::absolute(context.profile_dir)?)
    .args([
      "feedback-route",
      "observe",
      &files.scope.job.to_string(),
      &generation.to_string(),
    ])
    .current_dir(&files.directory);
  spawn_detached(process, START_WINDOW, || {
    Ok(
      files
        .read()?
        .is_none_or(|record| record.generation != generation || record.status != Status::Starting),
    )
  })
  .await
}

async fn observe(files: &Files, reviews: &ReviewJobs<'_>, local: &LocalJobs<'_>, generation: Uuid) -> Result<()> {
  let Some(lease) = while_armed(
    files,
    generation,
    wait_for_lease(&files.directory.join("observer.lock"), START_WINDOW),
  )
  .await?
  else {
    return Ok(());
  };
  let _observer = lease?;
  let Some(record) = files
    .read()?
    .filter(|record| record.generation == generation && record.status == Status::Starting)
  else {
    return Ok(());
  };
  if !files
    .change(generation, |record| {
      if record.stop_requested {
        return false;
      }
      record.status = if record.selection.is_some() {
        Status::NeedsReconcile
      } else {
        Status::Watching
      };
      true
    })
    .await?
  {
    return Ok(());
  }

  if let Some(selection) = record.selection {
    return reconcile(files, reviews, local, &record.route, generation, selection, false).await;
  }

  let mut retry = FIRST_RETRY;
  let mut retry_feedback = None;
  loop {
    let Some(result) = while_armed(files, generation, reviews.observe_feedback_route(local, &record.route)).await?
    else {
      return Ok(());
    };
    let delay = match result {
      Ok(review) => {
        if let Some(feedback_id) = candidate(&record.route, &review, retry_feedback) {
          let Some(selection) = files.select(generation, feedback_id).await? else {
            return Ok(());
          };
          // Never cancel a claimed submission or its final report on Stop.
          let mut claim_opened = false;
          let delivery = reviews
            .deliver_auto(
              local,
              &record.route,
              selection.feedback_id,
              selection.action_id,
              |event| {
                files.gate(generation, selection, event)?;
                if matches!(event, AutoGate::Claim) {
                  claim_opened = true;
                }
                Ok(())
              },
            )
            .await;
          let ended = delivery.as_ref().err().is_some_and(authorization_ended);
          if !claim_opened {
            // Only this live invocation can prove that it never issued a
            // claim. Any inherited selection goes directly to reconciliation.
            if !files.discard_unclaimed(generation, selection, ended).await? || ended {
              return Ok(());
            }
            retry_feedback = Some(feedback_id);
            if while_armed(files, generation, sleep(backoff(&mut retry)))
              .await?
              .is_none()
            {
              return Ok(());
            }
            continue;
          }
          if let Ok(feedback) = &delivery
            && settle(files, generation, selection, feedback).await?
          {
            return Ok(());
          }
          return reconcile(files, reviews, local, &record.route, generation, selection, ended).await;
        }
        retry = FIRST_RETRY;
        POLL_INTERVAL
      }
      Err(error) if authorization_ended(&error) => {
        set_status(files, generation, Status::AuthorizationEnded).await?;
        return Ok(());
      }
      Err(error) if error.is::<RouteWaiting>() => POLL_INTERVAL,
      Err(_) => backoff(&mut retry),
    };
    if while_armed(files, generation, sleep(delay)).await?.is_none() {
      return Ok(());
    }
  }
}

fn candidate(route: &FeedbackRoute, review: &ProjectReview, retry_feedback: Option<Uuid>) -> Option<Uuid> {
  if route.link != review.link || route.epoch != review.epoch {
    return None;
  }
  review
    .feedback
    .iter()
    .find(|feedback| {
      feedback.route_to_worker
        && retry_feedback.is_none_or(|id| feedback.id == id)
        && feedback.author == route.reviewer
        && feedback.epoch == route.epoch
        && feedback.base_sha == route.base_sha
        && feedback.head_sha == route.head_sha
        && feedback.delivery == FeedbackDelivery::Pending
    })
    .map(|feedback| feedback.id)
}

async fn reconcile(
  files: &Files,
  reviews: &ReviewJobs<'_>,
  local: &LocalJobs<'_>,
  route: &FeedbackRoute,
  generation: Uuid,
  selection: Selection,
  authorization_ended_before_recovery: bool,
) -> Result<()> {
  let mut retry = FIRST_RETRY;
  loop {
    let result = reviews
      .recover_auto(
        local,
        route,
        selection.feedback_id,
        selection.action_id,
        files.outcome(selection)?,
      )
      .await;
    match result {
      Ok(feedback) if settle(files, generation, selection, &feedback).await? => return Ok(()),
      Err(error) if authorization_ended(&error) => {
        set_status(files, generation, Status::AuthorizationEnded).await?;
        return Ok(());
      }
      _ => {}
    }
    let known = files
      .outcome(selection)?
      .is_some_and(|result| result != DeliveryOutcome::Uncertain);
    if authorization_ended_before_recovery && !known {
      set_status(files, generation, Status::AuthorizationEnded).await?;
      return Ok(());
    }
    if !set_status(files, generation, Status::NeedsReconcile).await? {
      return Ok(());
    }
    // Let a known outcome reach the host after reconnect, even after Stop.
    let wait = sleep(backoff(&mut retry));
    if known {
      wait.await;
    } else if while_armed(files, generation, wait).await?.is_none() {
      return Ok(());
    }
  }
}

async fn settle(files: &Files, generation: Uuid, selection: Selection, feedback: &FeedbackView) -> Result<bool> {
  ensure!(
    feedback.id == selection.feedback_id,
    "The project host reported a different feedback item"
  );
  let (status, result) = match feedback.delivery {
    FeedbackDelivery::Delivered { action_id } if action_id == selection.action_id => {
      (Status::Delivered, DeliveryOutcome::Delivered)
    }
    FeedbackDelivery::NotSent { action_id } if action_id == selection.action_id => {
      (Status::NotSent, DeliveryOutcome::NotSent)
    }
    _ => return Ok(false),
  };
  files.remember_outcome(selection, result)?;
  set_status(files, generation, status).await?;
  Ok(true)
}

async fn set_status(files: &Files, generation: Uuid, status: Status) -> Result<bool> {
  files
    .change(generation, |record| {
      if record.stop_requested && record.selection.is_none() {
        return false;
      }
      record.status = status;
      true
    })
    .await
}

fn authorization_ended(error: &anyhow::Error) -> bool {
  error.is::<RouteChanged>()
    || error
      .downcast_ref::<ProjectHttpError>()
      .is_some_and(|error| matches!(error.status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN))
}

fn backoff(retry: &mut Duration) -> Duration {
  let wait = *retry;
  *retry = (wait * 2).min(MAX_RETRY);
  wait
}

async fn while_armed<T>(files: &Files, generation: Uuid, work: impl Future<Output = T>) -> Result<Option<T>> {
  tokio::pin!(work);
  loop {
    if !files.armed(generation)? {
      return Ok(None);
    }
    tokio::select! {
      _ = sleep(STOP_CHECK) => {}
      result = &mut work => return Ok(files.armed(generation)?.then_some(result)),
    }
  }
}

fn display(files: &Files, json: bool) -> Result<()> {
  let record = files.read()?;
  let selection = record.as_ref().and_then(|record| record.selection);
  let mut status = record.as_ref().map_or(Status::Stopped, |record| record.status);
  if let Some(record) = &record {
    if matches!(status, Status::Starting | Status::Watching) && !files.active_process(record)? {
      status = Status::Inactive;
    } else if status == Status::Delivering && !files.active_process(record)? {
      status = Status::NeedsReconcile;
    }
  }
  let view = StatusView {
    job: files.scope.job,
    status,
    reviewer: record.as_ref().map(|record| record.route.reviewer),
    reviewer_name: record.as_ref().map(|record| record.request.reviewer_name.as_str()),
    epoch: record.as_ref().map(|record| record.route.epoch),
    base_sha: record.as_ref().map(|record| record.route.base_sha.as_str()),
    head_sha: record.as_ref().map(|record| record.route.head_sha.as_str()),
    feedback_id: selection.map(|selection| selection.feedback_id),
    action_id: selection.map(|selection| selection.action_id),
    outcome: selection
      .map(|selection| files.outcome(selection))
      .transpose()?
      .flatten(),
    stop_requested: record.as_ref().is_some_and(|record| record.stop_requested),
  };
  if json {
    return print_json(&view);
  }
  print_line(format_args!(
    "Feedback route for {} is {}",
    view.job,
    view.status.label()
  ))?;
  if let Some(record) = &record {
    print_line(format_args!(
      "Reviewer {}  PR {} #{}  base {}  HEAD {}",
      terminal_text(&record.request.reviewer_name),
      terminal_text(&record.route.link.repository),
      record.route.link.number,
      record.route.base_sha,
      record.route.head_sha
    ))?;
  }
  if let Some(selection) = selection {
    print_line(format_args!(
      "Feedback {}  action {}",
      selection.feedback_id, selection.action_id
    ))?;
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  fn record(directory: &Path) -> Result<(Files, Record)> {
    let scope = Scope {
      project: Uuid::new_v4(),
      owner: Uuid::new_v4(),
      job: Uuid::new_v4(),
    };
    let request = Request {
      reviewer_name: "reviewer".into(),
      base_sha: "a".repeat(40),
      head_sha: "b".repeat(40),
      remote: "origin".into(),
    };
    let route = serde_json::from_value(json!({
      "job": scope.job,
      "reviewer": Uuid::new_v4(),
      "epoch": 3,
      "base_sha": request.base_sha,
      "head_sha": request.head_sha,
      "link": {
        "repository_id": 5, "repository": "fixture-org/fixture-repo", "number": 7,
        "base_branch": "dev", "head_branch": "feature"
      },
      "project": scope.project,
      "owner": scope.owner,
      "runner": Uuid::new_v4(),
      "task": "fixture",
      "handoffs": 0,
      "daemon_request": Uuid::new_v4(),
      "session_digest": "c".repeat(64),
      "target": {
        "worktree": "fixture", "git_common_dir": "fixture/.git", "branch": "feature",
        "head": request.head_sha, "base_ref": "refs/heads/dev", "base_head": request.base_sha, "dirty": false
      },
      "remote": request.remote
    }))?;
    Ok((
      Files::new(directory, scope)?,
      Record {
        scope,
        request,
        route,
        generation: Uuid::new_v4(),
        status: Status::Watching,
        stop_requested: false,
        selection: None,
      },
    ))
  }

  fn feedback(route: &FeedbackRoute) -> FeedbackView {
    FeedbackView {
      id: Uuid::new_v4(),
      author: route.reviewer,
      epoch: route.epoch,
      base_sha: route.base_sha.clone(),
      head_sha: route.head_sha.clone(),
      revision: 1,
      note: "Update the fixture".into(),
      route_to_worker: true,
      delivery: FeedbackDelivery::Pending,
    }
  }

  #[test]
  fn filters_for_the_exact_author_opt_in_and_review_epoch() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (_, record) = record(temp.path())?;
    let route = &record.route;
    let mut review = ProjectReview {
      link: route.link.clone(),
      revision: 4,
      epoch: route.epoch,
      evidence: None,
      feedback: vec![
        FeedbackView {
          author: Uuid::new_v4(),
          ..feedback(route)
        },
        FeedbackView {
          route_to_worker: false,
          ..feedback(route)
        },
        FeedbackView {
          epoch: route.epoch - 1,
          ..feedback(route)
        },
        FeedbackView {
          head_sha: "d".repeat(40),
          ..feedback(route)
        },
        FeedbackView {
          delivery: FeedbackDelivery::NotSent {
            action_id: Uuid::new_v4(),
          },
          ..feedback(route)
        },
      ],
    };
    assert_eq!(candidate(route, &review, None), None);
    let selected = feedback(route);
    review.feedback.extend([selected.clone(), feedback(route)]);
    assert_eq!(candidate(route, &review, None), Some(selected.id));
    assert_eq!(candidate(route, &review, Some(selected.id)), Some(selected.id));
    assert_eq!(candidate(route, &review, Some(Uuid::new_v4())), None);
    review.epoch += 1;
    assert_eq!(candidate(route, &review, None), None);
    Ok(())
  }

  #[tokio::test]
  async fn a_proven_preclaim_failure_can_release_the_selection() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (files, record) = record(temp.path())?;
    let generation = record.generation;
    let item = Uuid::new_v4();
    files.save(record)?;
    let first = files.select(generation, item).await?.unwrap();
    assert!(!files.discard_unclaimed(Uuid::new_v4(), first, false).await?);
    assert!(files.discard_unclaimed(generation, first, false).await?);
    let next = files.select(generation, item).await?.unwrap();
    assert_ne!(next.action_id, first.action_id);
    files.stop().await?;
    assert!(files.discard_unclaimed(generation, next, false).await?);
    let record = files.read()?.unwrap();
    assert_eq!(record.status, Status::Stopped);
    assert_eq!(record.selection, None);
    assert!(files.select(generation, item).await?.is_none());
    Ok(())
  }

  #[tokio::test]
  async fn stop_fences_new_sends_but_preserves_exact_outcome_recovery() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (files, record) = record(temp.path())?;
    let generation = record.generation;
    let feedback = feedback(&record.route);
    files.save(record)?;
    let selected = files.select(generation, feedback.id).await?.unwrap();
    assert!(files.select(generation, Uuid::new_v4()).await?.is_none());
    assert_eq!(files.read()?.unwrap().selection, Some(selected));
    files.gate(generation, selected, AutoGate::Claim)?;
    files.stop().await?;
    assert!(files.gate(generation, selected, AutoGate::Submit).is_err());
    files.gate(generation, selected, AutoGate::Outcome(DeliveryOutcome::Uncertain))?;
    let reopened = Files::new(temp.path(), files.scope)?;
    assert_eq!(reopened.outcome(selected)?, Some(DeliveryOutcome::Uncertain));
    let other = FeedbackView {
      delivery: FeedbackDelivery::Delivered {
        action_id: Uuid::new_v4(),
      },
      ..feedback.clone()
    };
    assert!(!settle(&reopened, generation, selected, &other).await?);
    let confirmed = FeedbackView {
      delivery: FeedbackDelivery::Delivered {
        action_id: selected.action_id,
      },
      ..feedback
    };
    assert!(settle(&reopened, generation, selected, &confirmed).await?);
    assert_eq!(reopened.outcome(selected)?, Some(DeliveryOutcome::Delivered));
    let persisted = reopened.read()?.unwrap();
    assert_eq!(persisted.status, Status::Delivered);
    assert!(persisted.stop_requested);
    assert!(reopened.remember_outcome(selected, DeliveryOutcome::NotSent).is_err());
    Ok(())
  }
}
