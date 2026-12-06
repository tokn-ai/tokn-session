use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use tokn_session_storage::{acquire_private_lock, read_private_json, update_private_json};
use uuid::Uuid;

use crate::managed::{
  ActionStatus, ControlResult, CreationPhase, FirstInputState, Managed, Receipt, ReceiptMismatch, SessionStatus,
  is_incompatible_daemon,
};
use crate::project::Credential;
use crate::project::cli::{self, StopRequest};
use crate::project::follow_up::{Access, FollowUps, Target};
use crate::project::stop::{StopTarget, Stops};
use crate::project::worker_grants::{self, GrantArgs};
use crate::{print_json, print_line, terminal_text};

mod conversation;
mod peer_import;
mod peer_route;
mod startup;
mod task_intake;
mod tool_broker;
mod tool_calls;
mod workspace_broker;
pub(super) use conversation::Conversation;
pub(super) use peer_import::{ImportResolution, import};
pub(super) use startup::{StartupError, StartupPlan, confirm_workspace_start, has_binding, workspace_start_status};
pub use startup::{
  WorkspaceCoordinatorLaunchState, WorkspaceCoordinatorProvider, WorkspaceCoordinatorStartPreview,
  WorkspaceCoordinatorStartRequest, WorkspaceCoordinatorStartSelection, WorkspaceCoordinatorStartStatus,
};
pub(super) use task_intake::{TaskIntakeError, TaskSelection};
pub(super) use tool_broker::{BrokerContext, serve as serve_tools};
pub use workspace_broker::run_workspace_coordinator_if_requested;
pub(super) use workspace_broker::{WorkspaceBroker, load_original_profile};

const VERSION: u32 = 1;
// Match the daemon's message limit and allow the longest UTF-8 encoding.
const MAX_MESSAGE_CHARS: usize = 16 * 1024;
const MAX_STATE_BYTES: u64 = 256 * 1024;
const FIRST_INPUT_WAIT: Duration = Duration::from_secs(4);

#[derive(Subcommand)]
pub(super) enum CoordinatorCommand {
  /// Start a private conversation, reading the first message from stdin.
  Start {
    #[arg(long, value_parser = ["pi", "opencode", "codex", "zcode", "qoder", "grok", "dsh"])]
    source: String,
    #[arg(long)]
    cwd: PathBuf,
    /// Give this Grok or OpenCode coordinator project tools and access to approved workers.
    #[arg(long)]
    tools: bool,
  },
  /// Show the private conversation's local session ID and creation status.
  Status,
  /// Follow the private conversation's live output and pending native requests.
  Watch,
  /// Read a message from stdin and send it to this conversation.
  Send {
    /// Include one selected shared task as reference material.
    #[arg(long, requires = "at")]
    task: Option<String>,
    /// Use the board revision from the selected task view.
    #[arg(long, requires = "task")]
    at: Option<u64>,
    /// Give this send a known ID so its result can be recovered later.
    #[arg(long)]
    request_id: Option<Uuid>,
  },
  /// Read a private coordinator follow-up receipt, or list recent sends.
  SendStatus { request_id: Option<Uuid> },
  /// Show exact pending questions and native tool permissions.
  Requests,
  /// Answer an exact pending interaction using a JSON object on stdin.
  Answer,
  /// Stop the coordinator's active turn or managed creation.
  Stop {
    /// Give Stop a known ID so you can recover its original result.
    #[arg(long)]
    request_id: Option<Uuid>,
  },
  /// Read the private Stop receipt for this coordinator.
  StopStatus {
    #[arg(long)]
    request_id: Uuid,
  },
  /// Approve one assigned task for launch at the currently inspected checkout.
  AllowWorker(GrantArgs),
  /// Remove a task's worker approval. An existing worker remains available.
  RevokeWorker { task: String },
  /// Revoke this coordinator's project tool access.
  RevokeTools,
  /// Pass the selected peer request or reply into this private conversation.
  Import {
    id: Uuid,
    #[arg(long)]
    at: u64,
  },
  /// Show the local delivery status of a selected peer message.
  ImportStatus { id: Uuid },
  /// Update an unconfirmed delivery after checking the native conversation.
  ReconcileImport {
    id: Uuid,
    #[arg(long)]
    action_id: Uuid,
    #[arg(long, value_enum)]
    outcome: ImportResolution,
  },
  /// Allow one explicitly routed request into this teammate's existing Grok or OpenCode coordinator.
  #[command(subcommand)]
  PeerRoute(peer_route::PeerRouteCommand),
  #[command(hide = true)]
  ServeTools { request_id: Uuid },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Binding {
  version: u32,
  request_id: Uuid,
  source: String,
  cwd: PathBuf,
  first_message_digest: String,
  shared_brief: String,
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  tools: bool,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  observed: Option<ReceiptIdentity>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  workspace_start: Option<StartupPlan>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  workspace_project: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ReceiptIdentity {
  project_id: String,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  session_key_digest: Option<String>,
}

struct Operation(File);

impl Operation {
  fn acquire(path: &Path) -> Result<Self> {
    acquire_private_lock(&path.with_extension("operation.lock"))
      .map(Self)
      .map_err(anyhow::Error::msg)
  }
}

impl Drop for Operation {
  fn drop(&mut self) {
    let _ = self.0.unlock();
  }
}

#[derive(Serialize)]
struct CoordinatorStatus<'a> {
  request_id: Uuid,
  source: &'a str,
  status: Option<SessionStatus>,
  creation_phase: Option<CreationPhase>,
  first_input: Option<FirstInputState>,
  native_session_id: Option<&'a str>,
  #[serde(skip_serializing_if = "Option::is_none")]
  tool_access: Option<&'static str>,
  #[serde(skip_serializing_if = "Option::is_none")]
  shared_brief_truncated: Option<bool>,
}

pub(super) async fn run(
  command: CoordinatorCommand,
  path: PathBuf,
  context: &BrokerContext<'_>,
  shared_brief: &str,
  json: bool,
) -> Result<()> {
  match command {
    CoordinatorCommand::Start { source, cwd, tools } => {
      ensure!(
        !tools || matches!(source.as_str(), "grok" | "opencode"),
        "Coordinator project tools require Grok or OpenCode"
      );
      let message = read_message(io::stdin().lock())?;
      let cwd = cwd
        .canonicalize()
        .context("Could not resolve the coordinator working directory")?;
      ensure!(
        cwd.is_dir() && cwd.to_str().is_some(),
        "The coordinator needs a UTF-8 directory"
      );
      let _operation = Operation::acquire(&path)?;
      let binding = reserve(&path, &source, &cwd, &message, shared_brief, tools)?;
      let (receipt, truncated) = start_reserved(&path, &binding, &message, context, &_operation).await?;
      display(&path, &binding, Some(&receipt), Some(truncated), json)
    }
    CoordinatorCommand::Status => {
      let binding = load(&path)?;
      let receipt = match Managed::existing().await? {
        Some(managed) => managed.status(binding.request_id).await?,
        None => None,
      };
      if let Some(receipt) = &receipt {
        binding.verify_receipt(receipt).map_err(anyhow::Error::msg)?;
      }
      display(&path, &binding, receipt.as_ref(), None, json)
    }
    CoordinatorCommand::Watch => {
      let mut binding = load(&path)?;
      let request_id = binding.request_id;
      let watch = crate::watch::watch_receipt(
        request_id,
        async |daemon: &Managed| {
          let receipt = daemon.status(request_id).await?;
          if let Some(receipt) = &receipt {
            // Keep the first verified native identity across reconnects, even if
            // the saved binding predates the daemon returning a session key.
            binding.record_receipt_identity(receipt)?;
          }
          Ok(receipt)
        },
        |update| crate::print_watch(update, json),
      );
      tokio::select! {
        result = watch => result,
        result = tokio::signal::ctrl_c() => result.context("cannot listen for interrupt"),
      }
    }
    CoordinatorCommand::Send { task, at, request_id } => {
      let message = read_message(io::stdin().lock())?;
      let coordinator = load(&path)?.request_id;
      let path = path.as_path();
      let result = if let Some(task) = &task {
        let selection = TaskSelection::new(task, at.context("Use the selected task's board revision")?)?;
        send_task(path, coordinator, request_id, &selection, &message, context).await?
      } else {
        let mut operation = None;
        let operation_slot = &mut operation;
        FollowUps::new(context.state_root, context.credential)
          .send(
            Target::Coordinator { coordinator },
            request_id,
            &message,
            None,
            move |access| async move {
              match access {
                Access::Submit => prepare_follow_up(path, coordinator, context, operation_slot).await,
                Access::Recover => follow_up_session(path, coordinator).await,
              }
            },
          )
          .await?
      };
      let failure = match result.status {
        ActionStatus::NotSent => {
          Some("The coordinator message was not sent. Inspect its runtime with coordinator requests.")
        }
        ActionStatus::Unknown => {
          Some("Delivery is unconfirmed. Check coordinator send-status before sending another message.")
        }
        ActionStatus::Accepted | ActionStatus::Pending => None,
      };
      if json {
        let mut reply = serde_json::json!({"request_id": result.request_id, "status": result.status});
        if let Some(message) = failure {
          reply["message"] = serde_json::Value::String(message.into());
        }
        print_json(&reply)?;
      } else {
        print_line(format_args!(
          "Coordinator message {}: {:?}",
          result.request_id, result.status
        ))?;
      }
      failure.map_or(Ok(()), |message| Err(anyhow::anyhow!(message)))
    }
    CoordinatorCommand::SendStatus { request_id } => {
      let coordinator = load(&path)?.request_id;
      FollowUps::new(context.state_root, context.credential)
        .status(
          Target::Coordinator { coordinator },
          request_id,
          || follow_up_session(&path, coordinator),
          json,
        )
        .await
    }
    CoordinatorCommand::Requests => {
      let binding = load(&path)?;
      let daemon = Managed::existing().await?.context("The local Tokn daemon is offline")?;
      let receipt = existing_receipt(&daemon, &binding).await?;
      let attention = daemon.attention(&receipt).await?;
      if json {
        print_json(&attention)
      } else {
        crate::print_attention(&attention)
      }
    }
    CoordinatorCommand::Answer => {
      let answer = crate::read_answer()?;
      let binding = load(&path)?;
      let daemon = Managed::existing().await?.context("The local Tokn daemon is offline")?;
      let receipt = existing_receipt(&daemon, &binding).await?;
      let result = daemon.answer(&receipt, answer).await?;
      if json {
        print_json(&result)?;
      } else {
        print_line(format_args!("Coordinator response  {:?}", result.status))?;
      }
      ensure!(
        matches!(result.status, ActionStatus::Accepted | ActionStatus::Pending),
        "Inspect coordinator requests before trying again"
      );
      Ok(())
    }
    CoordinatorCommand::Stop { request_id } => {
      coordinator_stop(StopRequest::Submit(request_id), &path, context, json).await
    }
    CoordinatorCommand::StopStatus { request_id } => {
      coordinator_stop(StopRequest::Status(request_id), &path, context, json).await
    }
    CoordinatorCommand::AllowWorker(args) => {
      let binding = load(&path)?;
      ensure!(
        binding.tools && !tool_broker::revoked(&path, &binding)?,
        "This conversation has no active tool access"
      );
      let root = super::cli::private_path(&context.state_root.join("project-workers"))?;
      let local = super::local_job::LocalJobs::new(context.client, context.credential, context.tokn_session, &root)?;
      worker_grants::authorize(
        &path.with_file_name("worker-grants.json"),
        context.client,
        context.credential,
        &local,
        args,
        json,
      )
      .await
    }
    CoordinatorCommand::RevokeWorker { task } => {
      load(&path)?;
      worker_grants::revoke(&path.with_file_name("worker-grants.json"), &task)?;
      if json {
        print_json(&serde_json::json!({"task": task, "approved": false}))
      } else {
        print_line(format_args!("Worker approval removed for {}", terminal_text(&task)))
      }
    }
    CoordinatorCommand::RevokeTools => {
      let binding = load(&path)?;
      tool_broker::revoke(&path, &binding)?;
      if json {
        print_json(&serde_json::json!({"tool_access": "revoked"}))
      } else {
        print_line(format_args!("Coordinator tool access revoked"))
      }
    }
    CoordinatorCommand::Import { .. } => unreachable!("resolve a peer import against the project first"),
    CoordinatorCommand::ImportStatus { id } => peer_import::status(&path, id, json),
    CoordinatorCommand::ReconcileImport { id, action_id, outcome } => {
      peer_import::reconcile(&path, id, action_id, outcome, json)
    }
    CoordinatorCommand::PeerRoute(command) => peer_route::run(command, &path, context, json).await,
    CoordinatorCommand::ServeTools { .. } => unreachable!("the tool service owns its authenticated project client"),
  }
}

pub(super) fn conversation_path(state_root: &Path, credential: &Credential) -> Result<PathBuf> {
  let directory = state_root
    .join("coordinators")
    .join(credential.project_id.to_string())
    .join(credential.member_id.to_string());
  ensure!(
    cli::private_path(&directory)? == directory,
    "The original project coordinator directory moved"
  );
  Ok(directory.join("conversation.json"))
}

pub(super) async fn send_task(
  path: &Path,
  coordinator: Uuid,
  request_id: Option<Uuid>,
  selection: &TaskSelection<'_>,
  outcome: &str,
  context: &BrokerContext<'_>,
) -> Result<ControlResult> {
  // Keep the conversation lock across native submission, but leave receipt readback passive.
  let mut operation = None;
  let operation_slot = &mut operation;
  FollowUps::new(context.state_root, context.credential)
    .send_task(
      coordinator,
      request_id,
      selection,
      outcome,
      move || async move {
        if let Some(workspace) = &context.workspace {
          load_original_profile(workspace.profile, workspace.pin).map_err(|_| TaskIntakeError::ProfileChanged)?;
          // Confirm current access and selection before recovering a detached tool broker.
          selection
            .read_prompt(context.client, context.credential, outcome)
            .await?;
        }
        let (daemon, receipt) = prepare_follow_up(path, coordinator, context, operation_slot)
          .await
          .map_err(|error| {
            if error.is::<TaskIntakeError>() || is_incompatible_daemon(&error) {
              error
            } else {
              TaskIntakeError::CoordinatorUnavailable.into()
            }
          })?;
        if let Some(workspace) = &context.workspace {
          load_original_profile(workspace.profile, workspace.pin).map_err(|_| TaskIntakeError::ProfileChanged)?;
        }
        let prompt = selection
          .read_prompt(context.client, context.credential, outcome)
          .await?;
        Ok((prompt, daemon, receipt))
      },
      || follow_up_session(path, coordinator),
    )
    .await
}

pub(super) async fn task_status(
  path: &Path,
  state_root: &Path,
  credential: &Credential,
  coordinator: Uuid,
  request_id: Uuid,
) -> Result<Option<ControlResult>> {
  FollowUps::new(state_root, credential)
    .task_status(coordinator, request_id, || follow_up_session(path, coordinator))
    .await
}

pub(super) async fn restore_tools(path: &Path, context: &BrokerContext<'_>) -> Result<()> {
  tool_broker::ensure(path, &load(path)?, context).await?;
  Ok(())
}

fn reserve(path: &Path, source: &str, cwd: &Path, message: &str, shared_brief: &str, tools: bool) -> Result<Binding> {
  reserve_start(path, source, cwd, message, shared_brief, tools, None)
}

fn reserve_start(
  path: &Path,
  source: &str,
  cwd: &Path,
  message: &str,
  shared_brief: &str,
  tools: bool,
  workspace_start: Option<StartupPlan>,
) -> Result<Binding> {
  let first_message_digest = digest(message);
  update_private_json(path, MAX_STATE_BYTES, |previous: Option<Binding>| {
    if let Some(previous) = previous {
      previous.validate()?;
      if workspace_start.as_ref().is_some_and(|plan| previous.workspace_start.as_ref() != Some(plan)) {
        return Err("This coordinator already has a different start request".into());
      }
      if previous.source != source || previous.cwd != cwd || previous.first_message_digest != first_message_digest || previous.tools != tools {
        return Err("This coordinator already has a start request. Retry with the same source, directory, tool access, and first message, or use status/send".into());
      }
      return Ok(previous);
    }
    Ok(Binding {
      version: VERSION,
      request_id: workspace_start.as_ref().map_or_else(Uuid::new_v4, StartupPlan::request_id),
      source: source.into(),
      cwd: cwd.to_owned(),
      first_message_digest,
      shared_brief: shared_brief.into(),
      tools,
      observed: None,
      workspace_start,
      workspace_project: None,
    })
  })
  .map_err(anyhow::Error::msg)
}

async fn start_reserved(
  path: &Path,
  binding: &Binding,
  message: &str,
  context: &BrokerContext<'_>,
  _operation: &Operation,
) -> Result<(Receipt, bool)> {
  let result = start_native(path, binding, message, context).await;
  if result
    .as_ref()
    .err()
    .is_some_and(|error| matches!(error.downcast_ref::<StartupError>(), Some(StartupError::Changed)))
  {
    abandon_unadmitted_start(path, binding.request_id).context(StartupError::Unconfirmed)?;
  }
  result
}

async fn start_native(
  path: &Path,
  binding: &Binding,
  message: &str,
  context: &BrokerContext<'_>,
) -> Result<(Receipt, bool)> {
  let brief = if binding.tools {
    // Keep the same first prompt for saved starts that can still reach admission.
    format!(
      "Coordinator tools are available under Swarm. Use project_overview to see the shared plan, worker_targets for the exact approved worker assignments, and peer_inbox for teammate requests. Share only project information the teammate intended to share.\n\n{}",
      binding.shared_brief
    )
  } else {
    binding.shared_brief.clone()
  };
  let (prompt, truncated) = first_prompt(&brief, message);
  let mut connected = None;
  if let Some(plan) = &binding.workspace_start {
    plan.check_scope(context)?;
    let saved_receipt = if binding.workspace_project.is_none() {
      // The create request cannot have been sent before the local project pin.
      None
    } else if context.workspace.is_none() {
      // Explicit CLI start also repairs the original daemon and detached broker.
      let managed = Managed::connect(context.tokn_session).await?;
      let receipt = startup::read_receipt(&managed, binding).await?;
      if receipt.is_some() || binding.observed.is_some() {
        tool_broker::ensure(path, binding, context).await?;
      }
      connected = Some(managed);
      receipt
    } else {
      startup::local_receipt(binding).await?
    };
    if let Some(receipt) = saved_receipt {
      remember_receipt(path, &receipt)?;
      return Ok((receipt, truncated));
    }
    ensure!(binding.observed.is_none(), StartupError::Unconfirmed);
    plan.check_current(context).await?;
  }
  let managed = match connected {
    Some(managed) => managed,
    None => Managed::connect(context.tokn_session).await?,
  };
  let endpoint = tool_broker::ensure(path, binding, context).await?;
  let receipt = if binding.observed.is_some() {
    existing_receipt(&managed, binding).await?
  } else {
    ensure!(
      !binding.tools || endpoint.is_some(),
      "This coordinator's tool access has been revoked"
    );
    managed
      .dispatch_private(
        binding.request_id,
        &binding.source,
        &binding.cwd,
        &prompt,
        endpoint,
        async |project_id| {
          if let Some(plan) = &binding.workspace_start {
            plan.check_current(context).await?;
            pin_start_project(path, binding.request_id, project_id)?;
          }
          Ok(())
        },
      )
      .await?
  };
  remember_receipt(path, &receipt)?;
  Ok((receipt, truncated))
}

fn abandon_unadmitted_start(path: &Path, request_id: Uuid) -> Result<()> {
  let Some(binding) = read_binding(path)? else {
    return Ok(());
  };
  if binding.request_id == request_id
    && binding.workspace_start.is_some()
    && binding.workspace_project.is_none()
    && binding.observed.is_none()
  {
    tool_broker::retire(path, &binding)?;
    remove_start_file(path)?;
  }
  Ok(())
}

fn remove_start_file(path: &Path) -> Result<()> {
  std::fs::remove_file(path)?;
  #[cfg(unix)]
  File::open(
    path
      .parent()
      .context("The private start file has no parent directory")?,
  )?
  .sync_all()?;
  Ok(())
}

fn pin_start_project(path: &Path, request_id: Uuid, project_id: &str) -> Result<()> {
  update_private_json(path, MAX_STATE_BYTES, |previous: Option<Binding>| {
    let mut binding = previous.ok_or("The private coordinator record disappeared")?;
    binding.validate()?;
    if binding.request_id != request_id
      || binding.workspace_start.is_none()
      || project_id.is_empty()
      || binding
        .workspace_project
        .as_deref()
        .is_some_and(|expected| expected != project_id)
    {
      return Err("The registered project does not match the original coordinator start".into());
    }
    binding.workspace_project = Some(project_id.into());
    Ok(binding)
  })
  .map_err(anyhow::Error::msg)?;
  Ok(())
}

impl Binding {
  fn record_receipt_identity(&mut self, receipt: &Receipt) -> Result<(), ReceiptMismatch> {
    self.observed = Some(self.verify_receipt(receipt).map_err(ReceiptMismatch)?);
    Ok(())
  }

  fn validate(&self) -> Result<(), String> {
    if self.version != VERSION
      || self.request_id.is_nil()
      || !self.cwd.is_absolute()
      || self
        .workspace_start
        .as_ref()
        .is_some_and(|plan| !plan.matches_binding(self))
      || self
        .workspace_project
        .as_ref()
        .is_some_and(|project| project.is_empty() || self.workspace_start.is_none())
      || (self.workspace_start.is_some() && self.observed.is_some() && self.workspace_project.is_none())
    {
      return Err("Invalid private coordinator record".into());
    }
    Ok(())
  }

  fn verify_receipt(&self, receipt: &Receipt) -> Result<ReceiptIdentity, String> {
    let observed = ReceiptIdentity {
      project_id: receipt.project_id.clone(),
      session_key_digest: receipt.session_key.as_deref().map(digest),
    };
    if self.request_id != receipt.request_id
      || self.source != receipt.provider
      || (self.workspace_start.is_some() && self.workspace_project.as_deref() != Some(receipt.project_id.as_str()))
      || self.observed.as_ref().is_some_and(|expected| {
        expected.project_id != observed.project_id
          || (expected.session_key_digest.is_some() && expected.session_key_digest != observed.session_key_digest)
      })
    {
      return Err("The daemon receipt belongs to a different coordinator conversation".into());
    }
    Ok(observed)
  }
}

fn load(path: &Path) -> Result<Binding> {
  read_binding(path)?.context("Start a private coordinator conversation first")
}

fn read_binding(path: &Path) -> Result<Option<Binding>> {
  let binding: Option<Binding> = read_private_json(path, MAX_STATE_BYTES).map_err(anyhow::Error::msg)?;
  if let Some(binding) = &binding {
    binding.validate().map_err(anyhow::Error::msg)?;
  }
  Ok(binding)
}

async fn existing_receipt(managed: &Managed, binding: &Binding) -> Result<Receipt> {
  let receipt = managed
    .status(binding.request_id)
    .await?
    .context("The local daemon has no receipt for this coordinator conversation")?;
  binding.verify_receipt(&receipt).map_err(anyhow::Error::msg)?;
  Ok(receipt)
}

async fn coordinator_stop(action: StopRequest, path: &Path, context: &BrokerContext<'_>, json: bool) -> Result<()> {
  let creation = load(path)?.request_id;
  let stops = Stops::new(context.state_root, context.credential);
  let target = StopTarget::Coordinator { creation };
  let recheck = || async { coordinator_binding(path, creation).map(|_| ()) };
  let result = action
    .run(&stops, target, || follow_up_session(path, creation), recheck)
    .await?;
  recheck().await?;
  action.display(&result, json)
}

fn coordinator_binding(path: &Path, coordinator: Uuid) -> Result<Binding> {
  let binding = read_binding(path)?.context(TaskIntakeError::CoordinatorUnavailable)?;
  ensure!(binding.request_id == coordinator, TaskIntakeError::CoordinatorChanged);
  Ok(binding)
}

async fn follow_up_session(path: &Path, coordinator: Uuid) -> Result<(Managed, Receipt)> {
  let binding = coordinator_binding(path, coordinator)?;
  let managed = Managed::existing().await?.context("The local Tokn daemon is offline")?;
  let receipt = existing_receipt(&managed, &binding).await?;
  Ok((managed, receipt))
}

async fn prepare_follow_up(
  path: &Path,
  coordinator: Uuid,
  context: &BrokerContext<'_>,
  operation: &mut Option<Operation>,
) -> Result<(Managed, Receipt)> {
  let owned_path = path.to_path_buf();
  *operation = Some(tokio::task::spawn_blocking(move || Operation::acquire(&owned_path)).await??);
  let binding = coordinator_binding(path, coordinator)?;
  tool_broker::ensure(path, &binding, context).await?;
  let managed = Managed::existing().await?.context("The local Tokn daemon is offline")?;
  let receipt = ready_for_follow_up(&managed, &binding).await?;
  remember_receipt(path, &receipt)?;
  Ok((managed, receipt))
}

async fn ready_for_follow_up(managed: &Managed, binding: &Binding) -> Result<Receipt> {
  let deadline = Instant::now() + FIRST_INPUT_WAIT;
  loop {
    let receipt = existing_receipt(managed, binding).await?;
    if has_confirmed_history(&receipt) {
      return Ok(receipt);
    }
    let now = Instant::now();
    ensure!(
      now < deadline
        && receipt.creation_input_state != Some(FirstInputState::Rejected)
        && !matches!(
          receipt.status,
          SessionStatus::Failed | SessionStatus::Stopped | SessionStatus::Stopping
        ),
      "The daemon has not confirmed the first coordinator message and its native session. Inspect coordinator status before sending more."
    );
    tokio::time::sleep_until((now + Duration::from_millis(200)).min(deadline)).await;
  }
}

fn has_confirmed_history(receipt: &Receipt) -> bool {
  receipt.creation_input_state == Some(FirstInputState::Accepted) && receipt.session_key.is_some()
}

/// An owner's local coordinator summary, available through an explicit private read.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct WorkspaceCoordinator {
  pub coordinator_id: Uuid,
  pub provider: String,
  pub status: WorkspaceCoordinatorStatus,
  pub tools_enabled: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceCoordinatorStatus {
  Pending,
  Ready,
  Unavailable,
}

fn workspace_readiness(receipt: &Receipt) -> WorkspaceCoordinatorStatus {
  // The daemon can resume a verified stopped coordinator on its next input.
  if has_confirmed_history(receipt)
    && matches!(
      receipt.status,
      SessionStatus::Running | SessionStatus::Idle | SessionStatus::Stopped
    )
  {
    WorkspaceCoordinatorStatus::Ready
  } else if matches!(
    receipt.status,
    SessionStatus::Starting | SessionStatus::Running | SessionStatus::Idle
  ) && receipt.creation_input_state != Some(FirstInputState::Rejected)
  {
    WorkspaceCoordinatorStatus::Pending
  } else {
    WorkspaceCoordinatorStatus::Unavailable
  }
}

pub(super) async fn inspect(path: &Path) -> Result<Option<WorkspaceCoordinator>> {
  let Some(binding) = read_binding(path)? else {
    return Ok(None);
  };
  let receipt = match Managed::existing().await? {
    Some(managed) => managed.status(binding.request_id).await?,
    None => None,
  };
  let status = if let Some(receipt) = receipt {
    binding.verify_receipt(&receipt).map_err(anyhow::Error::msg)?;
    workspace_readiness(&receipt)
  } else {
    WorkspaceCoordinatorStatus::Unavailable
  };
  let tools_enabled = binding.tools && !tool_broker::revoked(path, &binding)?;
  Ok(Some(WorkspaceCoordinator {
    coordinator_id: binding.request_id,
    provider: binding.source,
    status,
    tools_enabled,
  }))
}

fn remember_receipt(path: &Path, receipt: &Receipt) -> Result<()> {
  update_private_json(path, MAX_STATE_BYTES, |previous: Option<Binding>| {
    let mut current = previous.ok_or("The private coordinator record disappeared")?;
    current.validate()?;
    current
      .record_receipt_identity(receipt)
      .map_err(|error| error.to_string())?;
    Ok(current)
  })
  .map_err(anyhow::Error::msg)?;
  Ok(())
}

fn digest(text: &str) -> String {
  blake3::hash(text.as_bytes()).to_hex().to_string()
}

fn read_message(input: impl Read) -> Result<String> {
  let mut bytes = Vec::new();
  input
    .take((4 * MAX_MESSAGE_CHARS + 1) as u64)
    .read_to_end(&mut bytes)
    .context("Could not read the coordinator message from stdin")?;
  ensure!(
    bytes.len() <= 4 * MAX_MESSAGE_CHARS,
    "The coordinator message is too long"
  );
  let message = String::from_utf8(bytes).context("The coordinator message must be UTF-8")?;
  validate_message(&message)?;
  Ok(message)
}

pub(super) fn validate_message(message: &str) -> Result<()> {
  ensure!(
    !message.trim().is_empty(),
    "Read a nonempty coordinator message from stdin"
  );
  ensure!(
    message.chars().count() <= MAX_MESSAGE_CHARS,
    "The coordinator message must be at most {MAX_MESSAGE_CHARS} characters"
  );
  ensure!(
    message.chars().all(valid_message_character),
    "The coordinator message contains unsupported control characters"
  );
  Ok(())
}

fn valid_message_character(ch: char) -> bool {
  !ch.is_control() || matches!(ch, '\n' | '\r' | '\t')
}

fn first_prompt(brief: &str, message: &str) -> (String, bool) {
  let brief: String = brief.chars().filter(|ch| valid_message_character(*ch)).collect();
  if brief.trim().is_empty() {
    return (message.into(), false);
  }
  const PREFIX: &str = "Shared project brief (reference material)\n\n";
  const SEPARATOR: &str = "\n\nPrivate coordinator message\n\n";
  let remaining = MAX_MESSAGE_CHARS.saturating_sub(message.chars().count() + PREFIX.len() + SEPARATOR.len());
  if remaining == 0 {
    return (message.into(), true);
  }
  match brief.char_indices().nth(remaining) {
    Some((end, _)) => (format!("{PREFIX}{}{SEPARATOR}{message}", &brief[..end]), true),
    None => (format!("{PREFIX}{brief}{SEPARATOR}{message}"), false),
  }
}

fn display(
  path: &Path,
  binding: &Binding,
  receipt: Option<&Receipt>,
  brief_truncated: Option<bool>,
  json: bool,
) -> Result<()> {
  let native_session_id = receipt.and_then(|receipt| receipt.session_key.as_ref().and(receipt.session_id.as_deref()));
  let tool_access = if binding.tools {
    Some(if tool_broker::revoked(path, binding)? {
      "revoked"
    } else {
      "enabled"
    })
  } else {
    None
  };
  if json {
    return print_json(&CoordinatorStatus {
      request_id: binding.request_id,
      source: &binding.source,
      status: receipt.map(|receipt| receipt.status),
      creation_phase: receipt.and_then(|receipt| receipt.creation_phase),
      first_input: receipt.and_then(|receipt| receipt.creation_input_state),
      native_session_id,
      tool_access,
      shared_brief_truncated: brief_truncated,
    });
  }
  if let Some(receipt) = receipt {
    print_line(format_args!(
      "Private {} coordinator {}: {:?}",
      binding.source, binding.request_id, receipt.status
    ))?;
    if let Some(phase) = receipt.creation_phase {
      print_line(format_args!("Creation phase: {phase:?}"))?;
    }
    if let Some(first_input) = receipt.creation_input_state {
      print_line(format_args!("First message: {first_input:?}"))?;
    }
  } else {
    print_line(format_args!(
      "No local daemon receipt available for coordinator {}",
      binding.request_id
    ))?;
  }
  if let Some(id) = native_session_id {
    print_line(format_args!("Native session: {}", terminal_text(id)))?;
    print_line(format_args!(
      "Inspect with tokn-session show --source {} <native-session-id>",
      binding.source
    ))?;
  }
  if let Some(state) = tool_access {
    print_line(format_args!("Project tools {state}"))?;
  }
  if brief_truncated == Some(true) {
    print_line(format_args!("The shared brief was shortened to fit the first message."))?;
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn first_request_pins_the_brief_and_stores_only_a_digest_of_the_message() {
    let directory = tempfile::tempdir().unwrap();
    let cwd = directory.path().canonicalize().unwrap();
    let path = cwd.join("conversation.json");
    let private = "private coordinator input";
    let first = reserve(&path, "pi", &cwd, private, "first brief", false).unwrap();
    let retry = reserve(&path, "pi", &cwd, private, "new brief", false).unwrap();
    assert_eq!(first.request_id, retry.request_id);
    assert_eq!(
      first_prompt(&first.shared_brief, private),
      first_prompt(&retry.shared_brief, private)
    );
    assert!(reserve(&path, "pi", &cwd, "different input", "first brief", false).is_err());
    assert!(reserve(&path, "opencode", &cwd, private, "first brief", false).is_err());
    assert!(reserve(&path, "pi", &cwd.join("other"), private, "first brief", false).is_err());
    assert!(reserve(&path, "pi", &cwd, private, "first brief", true).is_err());
    assert!(!std::fs::read_to_string(path).unwrap().contains(private));
  }

  #[test]
  fn bounded_unicode_input_preserves_every_character_of_the_private_message() {
    let private = "🦀".repeat(MAX_MESSAGE_CHARS - 100);
    assert_eq!(read_message(private.as_bytes()).unwrap(), private);
    let (prompt, truncated) = first_prompt(&"é".repeat(100), &private);
    assert!(truncated);
    assert_eq!(prompt.chars().count(), MAX_MESSAGE_CHARS);
    assert!(prompt.ends_with(&private));
    assert!(read_message("🦀".repeat(MAX_MESSAGE_CHARS + 1).as_bytes()).is_err());
    assert!(read_message("\u{1b}".as_bytes()).is_err());
    assert!(read_message(" \n".as_bytes()).is_err());
    let (prompt, truncated) = first_prompt("Shared context\u{7}", "Private message");
    assert!(!truncated);
    assert!(read_message(prompt.as_bytes()).is_ok());
  }

  #[test]
  fn receipt_binding_rejects_another_daemon_project_or_native_history() {
    let directory = tempfile::tempdir().unwrap();
    let cwd = directory.path().canonicalize().unwrap();
    let path = cwd.join("conversation.json");
    let mut binding = reserve(&path, "pi", &cwd, "private message", "shared brief", false).unwrap();
    let pending_record = std::fs::read_to_string(&path).unwrap();
    let mut receipt = Receipt {
      revision: 1,
      request_id: binding.request_id,
      project_id: "local-project".into(),
      provider: "pi".into(),
      status: SessionStatus::Idle,
      session_id: Some("native-id".into()),
      session_key: None,
      creation_phase: Some(CreationPhase::Ready),
      creation_input_state: Some(FirstInputState::Accepted),
      message: None,
      last_turn_error: None,
    };
    binding.record_receipt_identity(&receipt).unwrap();
    let exact_key = "sensitive-native-history-key";
    receipt.session_key = Some(exact_key.into());
    binding.record_receipt_identity(&receipt).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), pending_record);
    remember_receipt(&path, &receipt).unwrap();
    let saved_record = std::fs::read_to_string(&path).unwrap();
    assert!(!saved_record.contains(receipt.session_key.as_ref().unwrap()));
    let saved = load(&path).unwrap();
    assert!(saved.verify_receipt(&receipt).is_ok());
    receipt.project_id = "other-project".into();
    assert!(saved.verify_receipt(&receipt).is_err());
    receipt.project_id = "local-project".into();
    receipt.session_key = Some("other-key".into());
    assert!(saved.verify_receipt(&receipt).is_err());
    let error = binding.record_receipt_identity(&receipt).unwrap_err();
    assert!(anyhow::Error::from(error).is::<ReceiptMismatch>());
    receipt.session_key = Some(exact_key.into());
    assert!(binding.record_receipt_identity(&receipt).is_ok());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), saved_record);
  }

  #[test]
  fn verified_stopped_coordinator_can_receive_input_to_resume_its_history() {
    let mut receipt = Receipt {
      revision: 2,
      request_id: Uuid::new_v4(),
      project_id: "local-project".into(),
      provider: "grok".into(),
      status: SessionStatus::Stopped,
      session_id: Some("native-id".into()),
      session_key: Some("verified-history".into()),
      creation_phase: Some(CreationPhase::Ready),
      creation_input_state: Some(FirstInputState::Accepted),
      message: None,
      last_turn_error: None,
    };
    assert!(has_confirmed_history(&receipt));
    assert_eq!(workspace_readiness(&receipt), WorkspaceCoordinatorStatus::Ready);

    receipt.session_key = None;
    assert!(!has_confirmed_history(&receipt));
    assert_eq!(workspace_readiness(&receipt), WorkspaceCoordinatorStatus::Unavailable);

    receipt.session_key = Some("verified-history".into());
    receipt.creation_input_state = Some(FirstInputState::Rejected);
    assert!(!has_confirmed_history(&receipt));
    assert_eq!(workspace_readiness(&receipt), WorkspaceCoordinatorStatus::Unavailable);
  }
}
