use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use tokio::time::sleep;
use tokn_session_storage::{read_private_json, update_private_json};
use uuid::Uuid;

use crate::board::validate_slug;
use crate::managed::Managed;
use crate::project::peer_cli;
use crate::project::peer_exchange::PeerRequest;
use crate::project::transport::ProjectHttpError;
use crate::project::watch_process::{Lease, spawn_detached, try_lease, wait_for_lease};
use crate::project::{Credential, cli};
use crate::{print_json, print_line};

use super::peer_import::{self, RoutedDelivery, Status as ImportStatus};
use super::{BrokerContext, Operation, load, ready_for_follow_up, remember_receipt};

const MAX_ROUTE_BYTES: u64 = 8192;
const START_WINDOW: Duration = Duration::from_secs(5);
const EDIT_WINDOW: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Subcommand)]
pub(in crate::project) enum PeerRouteCommand {
  /// Accept one routed request from the named teammate about this task.
  Start {
    #[arg(long)]
    from: String,
    #[arg(long)]
    task: String,
  },
  /// Show this client's permission and selected delivery.
  Status,
  /// Withdraw permission for a new automatic delivery.
  Stop,
  #[command(hide = true)]
  Observe { generation: Uuid },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Scope {
  project: Uuid,
  recipient: Uuid,
  sender: Uuid,
  task: String,
  coordinator: Uuid,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Selection {
  request: Uuid,
  revision: u64,
}

impl Selection {
  fn of(request: &PeerRequest) -> Self {
    Self {
      request: request.id,
      revision: request.revision,
    }
  }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
  Starting,
  Watching,
  Inactive,
  NeedsReconcile,
  Delivered,
  NotSent,
  Stopped,
  AuthorizationEnded,
  LaunchFailed,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Record {
  scope: Scope,
  generation: Uuid,
  status: Status,
  selection: Option<Selection>,
  action_id: Option<Uuid>,
}

#[derive(Serialize)]
struct View<'a> {
  status: Status,
  sender: Option<Uuid>,
  task: Option<&'a str>,
  peer_request: Option<Uuid>,
  action_id: Option<Uuid>,
}

struct Files {
  directory: PathBuf,
  project: Uuid,
  recipient: Uuid,
}

impl Files {
  fn new(path: &Path, credential: &Credential) -> Result<Self> {
    Ok(Self {
      directory: path
        .parent()
        .context("Missing the private coordinator directory")?
        .to_owned(),
      project: credential.project_id,
      recipient: credential.member_id,
    })
  }

  fn read(&self) -> Result<Option<Record>> {
    let record: Option<Record> =
      read_private_json(&self.directory.join("peer-route.json"), MAX_ROUTE_BYTES).map_err(anyhow::Error::msg)?;
    if let Some(record) = &record {
      ensure!(
        record.scope.project == self.project
          && record.scope.recipient == self.recipient
          && record.scope.sender != self.recipient
          && !record.scope.sender.is_nil()
          && !record.scope.coordinator.is_nil()
          && !record.generation.is_nil()
          && record
            .selection
            .is_none_or(|selection| !selection.request.is_nil() && selection.revision != 0)
          && record
            .action_id
            .is_none_or(|action| !action.is_nil() && record.selection.is_some()),
        "This peer route has an invalid private binding"
      );
      validate_slug(&record.scope.task)?;
    }
    Ok(record)
  }

  fn save(&self, record: Record) -> Result<()> {
    update_private_json(&self.directory.join("peer-route.json"), MAX_ROUTE_BYTES, |_| Ok(record))
      .map_err(anyhow::Error::msg)?;
    Ok(())
  }

  async fn change(&self, generation: Uuid, change: impl FnOnce(&mut Record) -> bool) -> Result<bool> {
    let _edit = wait_for_lease(&self.directory.join("peer-route-state.lock"), EDIT_WINDOW).await?;
    let Some(mut record) = self.read()?.filter(|current| current.generation == generation) else {
      return Ok(false);
    };
    if !change(&mut record) {
      return Ok(false);
    }
    self.save(record)?;
    Ok(true)
  }

  fn claim(&self, generation: Uuid, selection: Selection) -> Result<Lease> {
    let edit = try_lease(&self.directory.join("peer-route-state.lock"))?.context("The peer route is changing")?;
    ensure!(
      self.read()?.is_some_and(|record| {
        record.generation == generation && record.status == Status::Watching && record.selection == Some(selection)
      }),
      "The peer route no longer authorizes this delivery"
    );
    Ok(edit)
  }

  async fn stop(&self) -> Result<()> {
    let _edit = wait_for_lease(&self.directory.join("peer-route-state.lock"), EDIT_WINDOW).await?;
    if let Some(mut record) = self.read()? {
      record.status = Status::Stopped;
      self.save(record)?;
    }
    Ok(())
  }

  fn observing(&self) -> Result<bool> {
    Ok(try_lease(&self.directory.join("peer-route-observer.lock"))?.is_none())
  }

  fn display(&self, json: bool) -> Result<()> {
    let record = self.read()?;
    let mut status = record.as_ref().map_or(Status::Stopped, |record| record.status);
    if status == Status::Watching && !self.observing()? {
      status = Status::Inactive;
    }
    if status == Status::Starting && try_lease(&self.directory.join("peer-route-start.lock"))?.is_some() {
      status = Status::Inactive;
    }
    let view = View {
      status,
      sender: record.as_ref().map(|record| record.scope.sender),
      task: record.as_ref().map(|record| record.scope.task.as_str()),
      peer_request: record
        .as_ref()
        .and_then(|record| record.selection.map(|selection| selection.request)),
      action_id: record.as_ref().and_then(|record| record.action_id),
    };
    if json {
      return print_json(&view);
    }
    let label = match status {
      Status::Starting => "starting",
      Status::Watching => "waiting for a routed request",
      Status::Inactive => "inactive",
      Status::NeedsReconcile => "delivery needs confirmation",
      Status::Delivered => "delivered",
      Status::NotSent => "not sent",
      Status::Stopped => "stopped",
      Status::AuthorizationEnded => "authorization ended",
      Status::LaunchFailed => "launch failed",
    };
    print_line(format_args!("Coordinator peer route  {label}"))?;
    if let (Some(task), Some(sender)) = (view.task, view.sender) {
      print_line(format_args!("Task {task}  sender {sender}"))?;
    }
    if let Some(request) = view.peer_request {
      print_line(format_args!("Peer request {request}"))?;
    }
    if let Some(action) = view.action_id {
      print_line(format_args!("Delivery action {action}"))?;
    }
    Ok(())
  }
}

pub(super) async fn run(command: PeerRouteCommand, path: &Path, context: &BrokerContext<'_>, json: bool) -> Result<()> {
  let files = Files::new(path, context.credential)?;
  match command {
    PeerRouteCommand::Start { from, task } => start(&files, path, context, &from, task).await?,
    PeerRouteCommand::Status => {}
    PeerRouteCommand::Stop => files.stop().await?,
    PeerRouteCommand::Observe { generation } => return observe(&files, path, context, generation).await,
  }
  files.display(json)
}

async fn start(files: &Files, path: &Path, context: &BrokerContext<'_>, from: &str, task: String) -> Result<()> {
  validate_slug(&task)?;
  let _start = wait_for_lease(&files.directory.join("peer-route-start.lock"), START_WINDOW).await?;
  let binding = load(path)?;
  ensure!(
    peer_import::routed_mode(&binding.source).is_some(),
    "Automatic peer delivery requires a Grok or OpenCode coordinator"
  );
  let snapshot = cli::snapshot(context.client, context.credential).await?;
  ensure!(
    snapshot.project_id == files.project
      && snapshot.members.iter().any(|member| member.id == files.recipient)
      && snapshot.tasks.iter().any(|entry| entry.id == task),
    "Choose a current task with this project's active profile"
  );
  let sender = snapshot
    .members
    .iter()
    .find(|member| member.name == from && member.id != files.recipient)
    .context("Choose a different, active project teammate as the sender")?
    .id;
  let scope = Scope {
    project: files.project,
    recipient: files.recipient,
    sender,
    task,
    coordinator: binding.request_id,
  };

  let previous = files.read()?;
  if let Some(record) = previous.as_ref().filter(|record| record.status != Status::Stopped) {
    ensure!(
      record.scope == scope,
      "Stop this peer route before arming a different authorization"
    );
    if matches!(
      record.status,
      Status::Delivered | Status::NotSent | Status::AuthorizationEnded
    ) || files.observing()?
    {
      return Ok(());
    }
  }
  if let Some(record) = previous.as_ref().filter(|record| record.status == Status::Stopped)
    && let Some(selection) = record.selection
    && let Some(delivery) =
      peer_import::recover_routed(path, record.scope.coordinator, selection.request, selection.revision).await?
  {
    ensure!(
      matches!(delivery.status, ImportStatus::Delivered | ImportStatus::NotSent),
      "Reconcile the previous peer delivery before arming another route"
    );
  }
  {
    let _operation = Operation::acquire(path)?;
    let daemon = Managed::existing().await?.context("The local Tokn daemon is offline")?;
    let receipt = ready_for_follow_up(&daemon, &binding).await?;
    remember_receipt(path, &receipt)?;
  }

  let generation = Uuid::new_v4();
  {
    let _edit = wait_for_lease(&files.directory.join("peer-route-state.lock"), EDIT_WINDOW).await?;
    let current = files.read()?;
    ensure!(
      current.as_ref().map(|record| (record.generation, record.status))
        == previous.as_ref().map(|record| (record.generation, record.status)),
      "The peer route changed while starting. Inspect its current status."
    );
    let resumed = current.filter(|record| record.status != Status::Stopped);
    files.save(Record {
      scope,
      generation,
      status: Status::Starting,
      selection: resumed.as_ref().and_then(|record| record.selection),
      action_id: resumed.and_then(|record| record.action_id),
    })?;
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
    return Err(error).context("Could not start the private coordinator peer route");
  }
  Ok(())
}

async fn launch(files: &Files, context: &BrokerContext<'_>, generation: Uuid) -> Result<()> {
  let mut child = Command::new(std::env::current_exe()?);
  child
    .arg("--state-dir")
    .arg(context.state_root)
    .arg("--tokn-session")
    .arg(context.tokn_session)
    .args(["project", "--port", &context.project_port.to_string(), "--profile"])
    .arg(context.profile)
    .args(["coordinator", "peer-route", "observe", &generation.to_string()])
    .current_dir(&files.directory);
  spawn_detached(child, START_WINDOW, || {
    Ok(
      files
        .read()?
        .is_none_or(|record| record.generation != generation || record.status != Status::Starting),
    )
  })
  .await
}

async fn observe(files: &Files, path: &Path, context: &BrokerContext<'_>, generation: Uuid) -> Result<()> {
  let _observer = wait_for_lease(&files.directory.join("peer-route-observer.lock"), START_WINDOW).await?;
  if !files
    .change(generation, |record| {
      if record.status != Status::Starting {
        return false;
      }
      record.status = Status::Watching;
      true
    })
    .await?
  {
    return Ok(());
  }
  while let Some(record) = files
    .read()?
    .filter(|record| record.generation == generation && record.status == Status::Watching)
  {
    let status = match progress(files, path, context, &record).await {
      Ok(Some(result)) => result,
      Err(error) if access_revoked(&error) => Progress::Ended,
      Ok(None) | Err(_) => {
        sleep(POLL_INTERVAL).await;
        continue;
      }
    };
    files
      .change(generation, |record| {
        let (status, action_id) = match status {
          Progress::Ended => (Status::AuthorizationEnded, None),
          Progress::Delivery(delivery) => {
            let status = match delivery.status {
              ImportStatus::Delivered => Status::Delivered,
              ImportStatus::NotSent => Status::NotSent,
              ImportStatus::Claimed | ImportStatus::Uncertain => Status::NeedsReconcile,
            };
            (status, Some(delivery.action_id))
          }
        };
        if record.status == Status::Watching {
          record.status = status;
        }
        if action_id.is_some() {
          record.action_id = action_id;
        }
        true
      })
      .await?;
    return Ok(());
  }
  Ok(())
}

enum Progress {
  Delivery(RoutedDelivery),
  Ended,
}

async fn progress(
  files: &Files,
  path: &Path,
  context: &BrokerContext<'_>,
  record: &Record,
) -> Result<Option<Progress>> {
  let scope = &record.scope;
  if load(path)?.request_id != scope.coordinator {
    return Ok(Some(Progress::Ended));
  }
  if let Some(selection) = record.selection
    && let Some(delivery) =
      peer_import::recover_routed(path, scope.coordinator, selection.request, selection.revision).await?
  {
    return Ok(Some(Progress::Delivery(delivery)));
  }

  let requests = peer_cli::routed(context.client, context.credential, scope.sender, &scope.task).await?;
  let request = match record.selection {
    Some(selection) => {
      let matched = requests.into_iter().find(|request| Selection::of(request) == selection);
      let Some(request) = matched else {
        return Ok(Some(Progress::Ended));
      };
      request
    }
    None => {
      let mut next = None;
      for request in requests {
        if let Some(delivery) =
          peer_import::recover_routed(path, scope.coordinator, request.id, request.revision).await?
          && matches!(delivery.status, ImportStatus::Delivered | ImportStatus::NotSent)
        {
          continue;
        }
        next = Some(request);
        break;
      }
      let Some(request) = next else { return Ok(None) };
      if !files
        .change(record.generation, |record| {
          if record.status != Status::Watching || record.selection.is_some() {
            return false;
          }
          record.selection = Some(Selection::of(&request));
          true
        })
        .await?
      {
        return Ok(None);
      }
      request
    }
  };
  let selection = Selection::of(&request);
  let delivery = peer_import::deliver_routed(path, context, &request, scope.coordinator, || {
    files.claim(record.generation, selection)
  })
  .await?;
  Ok(Some(Progress::Delivery(delivery)))
}

fn access_revoked(error: &anyhow::Error) -> bool {
  error
    .downcast_ref::<ProjectHttpError>()
    .is_some_and(|error| matches!(error.status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[tokio::test]
  async fn stopping_revokes_new_claims_and_preserves_the_selected_action() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let files = Files {
      directory: directory.path().to_owned(),
      project: Uuid::new_v4(),
      recipient: Uuid::new_v4(),
    };
    let generation = Uuid::new_v4();
    let selection = Selection {
      request: Uuid::new_v4(),
      revision: 1,
    };
    let action_id = Uuid::new_v4();
    files.save(Record {
      scope: Scope {
        project: files.project,
        recipient: files.recipient,
        sender: Uuid::new_v4(),
        task: "examples".into(),
        coordinator: Uuid::new_v4(),
      },
      generation,
      status: Status::Watching,
      selection: Some(selection),
      action_id: Some(action_id),
    })?;
    assert!(files.claim(Uuid::new_v4(), selection).is_err());
    drop(files.claim(generation, selection)?);
    files.stop().await?;
    assert!(files.claim(generation, selection).is_err());
    let stopped = files.read()?.unwrap();
    assert_eq!(stopped.status, Status::Stopped);
    assert_eq!(stopped.selection, Some(selection));
    assert_eq!(stopped.action_id, Some(action_id));
    Ok(())
  }
}
