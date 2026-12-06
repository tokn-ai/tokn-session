use std::path::Path;

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokn_session_daemon::DaemonClient;
use tokn_viewer_core::model::SessionSummary;
use uuid::Uuid;

use crate::worktree::{self, WorktreeTarget};

mod attention;
mod control;
pub(crate) use attention::{
  ActionResult, ActionStatus, Answer, AnswerFingerprint, Attention, Interaction, InteractionKind, MAX_ANSWER_LENGTH,
  PermissionDecision, PiAnswer, PiDialog, Question, QuestionAnswer, RpcAnswer, verify_receipt,
};
pub(crate) use control::{ControlResult, Delivery, follow_up_fingerprint};

pub(crate) struct Managed(DaemonClient);

#[derive(Debug)]
pub(crate) struct ReceiptMismatch(pub(crate) String);

impl std::fmt::Display for ReceiptMismatch {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    formatter.write_str(&self.0)
  }
}

impl std::error::Error for ReceiptMismatch {}

#[derive(Debug)]
pub(crate) struct DispatchTargetChanged;

impl std::fmt::Display for DispatchTargetChanged {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    formatter.write_str("The checkout or base changed before dispatch; preview the target again")
  }
}

impl std::error::Error for DispatchTargetChanged {}

/// The local daemon's creation receipt, excluding the embedded history summary.
/// The session ID may be reserved before creation. Only a session key identifies
/// history that the daemon has verified.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Receipt {
  pub(crate) revision: u64,
  pub(crate) request_id: Uuid,
  pub(crate) project_id: String,
  pub(crate) provider: String,
  pub(crate) status: SessionStatus,
  pub(crate) session_id: Option<String>,
  pub(crate) session_key: Option<String>,
  pub(crate) creation_phase: Option<CreationPhase>,
  pub(crate) creation_input_state: Option<FirstInputState>,
  pub(crate) message: Option<String>,
  pub(crate) last_turn_error: Option<String>,
}

#[derive(Deserialize)]
struct ConversationReceipt {
  #[serde(flatten)]
  receipt: Receipt,
  session: Option<SessionSummary>,
}

impl ConversationReceipt {
  fn verified_history(mut self) -> Result<(Receipt, Option<SessionSummary>)> {
    if let Some(summary) = &mut self.session {
      ensure!(
        self.receipt.session_key.as_deref() == Some(summary.session_key.as_str())
          && self.receipt.session_id.as_deref() == Some(summary.session_id.as_str())
          && self.receipt.provider == summary.provider.as_str(),
        "The daemon returned history for a different managed session"
      );
      summary.is_running = matches!(self.receipt.status, SessionStatus::Running | SessionStatus::Stopping);
    }
    Ok((self.receipt, self.session))
  }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SessionStatus {
  Starting,
  Running,
  Idle,
  Stopping,
  Stopped,
  Failed,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CreationPhase {
  Admitted,
  NativeCreateUncertain,
  NativeKnown,
  FirstInputUncertain,
  HistoryPending,
  Ready,
  Failed,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FirstInputState {
  NotAttempted,
  Uncertain,
  Accepted,
  Rejected,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Live {
  pub(crate) session_key: String,
  pub(crate) provider: String,
  pub(crate) transport: String,
  pub(crate) can_cancel: bool,
  pub(crate) is_running: Option<bool>,
  pub(crate) available: bool,
  pub(crate) message: String,
  pub(crate) live_output: Option<LiveOutput>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct LiveOutput {
  pub(crate) parts: Vec<LivePart>,
  pub(crate) truncated: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct LivePart {
  pub(crate) kind: String,
  pub(crate) text: String,
  pub(crate) status: Option<String>,
}

#[derive(Deserialize)]
struct RegisteredProject {
  project_id: String,
  folder_path: String,
  available: bool,
}

#[derive(Deserialize)]
struct CreationOptions {
  project_id: String,
  providers: Vec<ProviderOption>,
}

#[derive(Deserialize)]
struct ProviderOption {
  provider: String,
  available: bool,
  reason: Option<String>,
  runtime_plan_id: Option<String>,
}

#[derive(Deserialize)]
struct CreationError {
  message: String,
  may_have_started: bool,
}

impl Managed {
  pub(crate) async fn existing() -> Result<Option<Self>> {
    tokn_session_daemon::discover()
      .await
      .map(|client| client.map(Self))
      .map_err(anyhow::Error::msg)
  }

  pub(crate) async fn events(&self) -> Result<tokn_session_daemon::DaemonEvents> {
    self.0.event_stream().await.map_err(anyhow::Error::msg)
  }

  pub(crate) async fn connect(tokn_session: &Path) -> Result<Self> {
    tokn_session_daemon::ensure_with_executable(tokn_session)
      .await
      .map(Self)
      .map_err(anyhow::Error::msg)
  }

  pub(crate) async fn dispatch(
    &self,
    request_id: Uuid,
    source: &str,
    target: &WorktreeTarget,
    prompt: &str,
    check: impl AsyncFnOnce(&WorktreeTarget) -> Result<()>,
  ) -> Result<Receipt> {
    self
      .create_in(request_id, source, &target.worktree, prompt, None, async |_| {
        let current = worktree::inspect(&target.worktree, &target.base_ref).context(DispatchTargetChanged)?;
        ensure!(target.same_anchors(&current), DispatchTargetChanged);
        check(&current).await
      })
      .await
  }

  pub(crate) async fn dispatch_private(
    &self,
    request_id: Uuid,
    source: &str,
    cwd: &Path,
    prompt: &str,
    coordinator_tools: Option<Value>,
    verify_target: impl AsyncFnOnce(&str) -> Result<()>,
  ) -> Result<Receipt> {
    self
      .create_in(request_id, source, cwd, prompt, coordinator_tools, async |project_id| {
        checked_folder(cwd)?;
        verify_target(project_id).await
      })
      .await
  }

  async fn create_in(
    &self,
    request_id: Uuid,
    source: &str,
    folder: &Path,
    prompt: &str,
    coordinator_tools: Option<Value>,
    verify_target: impl AsyncFnOnce(&str) -> Result<()>,
  ) -> Result<Receipt> {
    let provider = match source {
      "opencode" => "open_code",
      "codex" | "pi" | "zcode" | "qoder" | "grok" | "dsh" => source,
      _ => bail!("Unsupported managed agent provider {source}"),
    };
    // Use the daemon's canonical registration for this exact folder.
    let folder_path = checked_folder(folder)?;
    let project: RegisteredProject = self
      .request("register_project", json!({"folder_path": folder_path}))
      .await?;
    ensure!(
      project.available && project.folder_path == folder_path,
      "The daemon did not register the exact agent working directory"
    );

    // The project binds this ID to the immutable dispatch intent before admission.
    // Recover an existing receipt even if the current runtime plan has changed.
    if let Some(receipt) = self.status(request_id).await? {
      return matching_receipt(receipt, request_id, &project.project_id, source);
    }

    let options: CreationOptions = self
      .request(
        "get_session_creation_options",
        json!({"project_id": project.project_id}),
      )
      .await?;
    ensure!(
      options.project_id == project.project_id,
      "The daemon returned a different project"
    );
    let option = options
      .providers
      .into_iter()
      .find(|option| option.provider == provider)
      .with_context(|| format!("The daemon does not offer {source} for this project"))?;
    if !option.available {
      bail!(
        "{}",
        option
          .reason
          .unwrap_or_else(|| format!("{source} is unavailable for this project"))
      );
    }

    verify_target(&project.project_id).await?;
    let mut request = json!({
      "request_id": request_id, "project_id": project.project_id, "provider": provider,
      "runtime_plan_id": option.runtime_plan_id, "prompt": prompt,
    });
    if let Some(tools) = coordinator_tools {
      request["coordinator_tools"] = tools;
    }
    let receipt: std::result::Result<Receipt, CreationError> = self
      .request("create_project_session", request)
      .await
      .with_context(|| format!("Could not confirm dispatch {request_id}. Check its status before retrying"))?;
    let receipt = receipt.map_err(|error| {
      if error.may_have_started {
        anyhow!(
          "{}. Check the status of dispatch {request_id} before retrying",
          error.message
        )
      } else {
        anyhow!("{}", error.message)
      }
    })?;
    matching_receipt(receipt, request_id, &project.project_id, source)
  }

  pub(crate) async fn status(&self, request_id: Uuid) -> Result<Option<Receipt>> {
    let receipt: Option<Receipt> = self.managed_receipt(request_id).await?;
    if receipt.as_ref().is_some_and(|receipt| receipt.request_id != request_id) {
      return Err(ReceiptMismatch("The daemon returned a receipt for a different dispatch request".into()).into());
    }
    Ok(receipt)
  }

  pub(crate) async fn conversation(&self, request_id: Uuid) -> Result<Option<(Receipt, Option<SessionSummary>)>> {
    let Some(response): Option<ConversationReceipt> = self.managed_receipt(request_id).await? else {
      return Ok(None);
    };
    response.verified_history().map(Some)
  }

  async fn managed_receipt<T: DeserializeOwned>(&self, request_id: Uuid) -> Result<Option<T>> {
    self
      .request("get_managed_session", json!({"request_id": request_id}))
      .await
  }

  pub(crate) async fn live(&self, receipt: &Receipt) -> Result<Option<Live>> {
    let Some(session_key) = receipt.session_key.as_deref() else {
      return Ok(None);
    };
    let mut live: Live = self
      .request("get_session_control", json!({"session_key": session_key}))
      .await?;
    ensure!(
      live.session_key == session_key && live.provider == receipt.provider,
      "The daemon returned control state for a different session"
    );
    if let Some(output) = &mut live.live_output {
      output
        .parts
        .retain(|part| matches!(part.kind.as_str(), "text" | "tool"));
    }
    Ok(Some(live))
  }

  async fn request<T: DeserializeOwned>(&self, command: &str, request: Value) -> Result<T> {
    self
      .0
      .call(command, json!({"request": request}))
      .await
      .map_err(anyhow::Error::msg)
  }
}

fn checked_folder(folder: &Path) -> Result<&str> {
  let resolved = folder
    .canonicalize()
    .context("Could not resolve the agent working directory")?;
  ensure!(
    resolved == folder && resolved.is_dir(),
    "The saved agent working directory has moved"
  );
  folder.to_str().context("The agent working directory must be UTF-8")
}

fn matching_receipt(receipt: Receipt, request_id: Uuid, project_id: &str, provider: &str) -> Result<Receipt> {
  ensure!(
    receipt.request_id == request_id && receipt.project_id == project_id && receipt.provider == provider,
    "The daemon returned a dispatch receipt for a different request, project, or provider"
  );
  Ok(receipt)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn managed_conversation_accepts_only_summary_for_the_receipt_history() {
    let response = json!({
      "revision": 5,
      "request_id": Uuid::new_v4(),
      "project_id": "local-project",
      "provider": "opencode",
      "status": "idle",
      "session_key": "verified-history-key",
      "session_id": "native-id",
      "session": {
        "session_key": "verified-history-key",
        "session_id": "native-id",
        "provider": "opencode",
        "is_subagent": false,
        "child_count": 0,
        "has_unread": false,
        "has_unread_descendant": false,
        "unread_final_count": 0,
        "unread_descendant_count": 0,
        "is_running": false,
        "has_running_descendant": false,
        "question_attention": {"required_count": 0, "available_count": 0},
      },
    });
    let decode = |value| serde_json::from_value::<ConversationReceipt>(value).unwrap();
    let mut idle = response.clone();
    idle["session"]["is_running"] = true.into();
    let (_, summary) = decode(idle).verified_history().unwrap();
    assert!(!summary.unwrap().is_running);

    let mut running = response.clone();
    running["status"] = "running".into();
    let (_, summary) = decode(running).verified_history().unwrap();
    assert!(summary.unwrap().is_running);

    let mut pending = response.clone();
    pending["session"] = Value::Null;
    let (_, summary) = decode(pending).verified_history().unwrap();
    assert!(summary.is_none());
    for (field, other_value) in [
      ("session_key", "different-history-key"),
      ("session_id", "another-native-id"),
      ("provider", "grok"),
    ] {
      let mut different = response.clone();
      different["session"][field] = other_value.into();
      assert!(decode(different).verified_history().is_err());
    }
  }
}
