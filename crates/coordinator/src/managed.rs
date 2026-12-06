use std::path::Path;

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use tokn_interaction_core::CoordinatorToolEndpoint;
use tokn_session_sdk::{
  Client, Events, Provider,
  viewer::{
    CreateProjectSessionRequest, ManagedSessionRequest, ManagedSessionSnapshot, SessionControlRequest, SessionTransport,
  },
};
use tokn_viewer_core::{live_output::SessionLiveOutputKind, model::SessionSummary};
use uuid::Uuid;

use crate::worktree::{self, WorktreeTarget};

mod attention;
mod control;
pub(crate) use attention::{
  ActionResult, ActionStatus, Answer, AnswerFingerprint, Attention, Interaction, InteractionKind, MAX_ANSWER_LENGTH,
  PermissionDecision, PiAnswer, PiDialog, Question, QuestionAnswer, RpcAnswer, verify_receipt,
};
pub(crate) use control::{ControlResult, Delivery, FollowUpFingerprints, follow_up_fingerprints};

pub(crate) use tokn_session_sdk::{CreationPhase, FirstInputState, ManagedSessionStatus as SessionStatus};

pub(crate) struct Managed(Client);

pub(crate) fn is_incompatible_daemon(error: &anyhow::Error) -> bool {
  error.chain().any(|cause| {
    matches!(
      cause.downcast_ref::<tokn_session_sdk::Error>(),
      Some(tokn_session_sdk::Error::IncompatibleDaemon { .. })
    )
  })
}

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

struct ConversationReceipt {
  receipt: Receipt,
  session: Option<SessionSummary>,
}

impl ConversationReceipt {
  fn from_snapshot(mut snapshot: ManagedSessionSnapshot) -> Result<Self> {
    let session = snapshot.session.take();
    Ok(Self {
      receipt: Receipt::try_from(snapshot)?,
      session,
    })
  }

  fn verified_history(mut self) -> Result<(Receipt, Option<SessionSummary>)> {
    if let Some(summary) = &mut self.session {
      if self.receipt.session_key.as_deref() != Some(summary.session_key.as_str())
        || self.receipt.session_id.as_deref() != Some(summary.session_id.as_str())
        || self.receipt.provider != summary.provider.as_str()
      {
        return Err(ReceiptMismatch("The daemon returned history for a different managed session".into()).into());
      }
      summary.is_running = matches!(self.receipt.status, SessionStatus::Running | SessionStatus::Stopping);
    }
    Ok((self.receipt, self.session))
  }
}

impl TryFrom<ManagedSessionSnapshot> for Receipt {
  type Error = anyhow::Error;

  fn try_from(snapshot: ManagedSessionSnapshot) -> Result<Self> {
    Ok(Self {
      revision: snapshot.revision,
      request_id: Uuid::parse_str(&snapshot.request_id).context("Invalid managed session request ID")?,
      project_id: snapshot.project_id,
      provider: snapshot.provider,
      status: snapshot.status,
      session_id: snapshot.session_id,
      session_key: snapshot.session_key,
      creation_phase: snapshot.creation_phase,
      creation_input_state: snapshot.creation_input_state,
      message: snapshot.message,
      last_turn_error: snapshot.last_turn_error,
    })
  }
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

impl Managed {
  pub(crate) fn from_client(client: Client) -> Self {
    Self(client)
  }

  pub(crate) async fn existing() -> Result<Option<Self>> {
    Ok(Client::connect().await?.map(Self))
  }

  pub(crate) async fn events(&self) -> Result<Events> {
    Ok(self.0.events().await?)
  }

  pub(crate) async fn connect(tokn_session: &Path) -> Result<Self> {
    Ok(Self(Client::connect_or_start(tokn_session).await?))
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
    coordinator_tools: Option<CoordinatorToolEndpoint>,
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
    coordinator_tools: Option<CoordinatorToolEndpoint>,
    verify_target: impl AsyncFnOnce(&str) -> Result<()>,
  ) -> Result<Receipt> {
    let provider = match source {
      "opencode" => Provider::OpenCode,
      "codex" => Provider::Codex,
      "pi" => Provider::Pi,
      "zcode" => Provider::ZCode,
      "qoder" => Provider::Qoder,
      "grok" => Provider::Grok,
      "dsh" => Provider::Dsh,
      _ => bail!("Unsupported managed agent provider {source}"),
    };
    // Use the daemon's canonical registration for this exact folder.
    let folder_path = checked_folder(folder)?;
    let project = self.0.register_project(folder).await?;
    ensure!(
      project.available && project.folder_path == folder_path,
      "The daemon did not register the exact agent working directory"
    );

    // The project binds this ID to the immutable dispatch intent before admission.
    // Recover an existing receipt even if the current runtime plan has changed.
    if let Some(receipt) = self.status(request_id).await? {
      return matching_receipt(receipt, request_id, &project.project_id, source);
    }

    let options = self.0.launch_options(&project).await?;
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
    let receipt = self
      .0
      .viewer()
      .create_project_session(CreateProjectSessionRequest {
        request_id: request_id.to_string(),
        project_id: project.project_id.clone(),
        provider,
        prompt: prompt.into(),
        image_ids: Vec::new(),
        runtime_profile_id: None,
        runtime_revision: None,
        runtime_plan_id: option.runtime_plan_id,
        model: None,
        coordinator_tools,
      })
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
    matching_receipt(Receipt::try_from(receipt)?, request_id, &project.project_id, source)
  }

  pub(crate) async fn status(&self, request_id: Uuid) -> Result<Option<Receipt>> {
    self
      .managed_snapshot(request_id)
      .await?
      .map(Receipt::try_from)
      .transpose()
  }

  pub(crate) async fn conversation(&self, request_id: Uuid) -> Result<Option<(Receipt, Option<SessionSummary>)>> {
    let Some(response) = self.managed_snapshot(request_id).await? else {
      return Ok(None);
    };
    ConversationReceipt::from_snapshot(response)?
      .verified_history()
      .map(Some)
  }

  async fn managed_snapshot(&self, request_id: Uuid) -> Result<Option<ManagedSessionSnapshot>> {
    let snapshot = self
      .0
      .viewer()
      .get_managed_session(ManagedSessionRequest {
        request_id: Some(request_id.to_string()),
        session_key: None,
      })
      .await?;
    if snapshot
      .as_ref()
      .is_some_and(|receipt| Uuid::parse_str(&receipt.request_id).ok() != Some(request_id))
    {
      return Err(ReceiptMismatch("The daemon returned a receipt for a different dispatch request".into()).into());
    }
    Ok(snapshot)
  }

  pub(crate) async fn live(&self, receipt: &Receipt) -> Result<Option<Live>> {
    let Some(session_key) = receipt.session_key.as_deref() else {
      return Ok(None);
    };
    let live = self
      .0
      .viewer()
      .get_session_control(SessionControlRequest {
        session_key: session_key.into(),
      })
      .await?;
    ensure!(
      live.session_key == session_key && live.provider.as_str() == receipt.provider,
      "The daemon returned control state for a different session"
    );
    Ok(Some(Live {
      session_key: live.session_key,
      provider: live.provider.as_str().into(),
      transport: match live.transport {
        SessionTransport::Rpc => "rpc",
        SessionTransport::Desktop => "desktop",
      }
      .into(),
      can_cancel: live.can_cancel,
      is_running: live.is_running,
      available: live.available,
      message: live.message,
      live_output: live.live_output.map(|output| LiveOutput {
        parts: output
          .parts
          .into_iter()
          .filter_map(|part| {
            let kind = match part.kind {
              SessionLiveOutputKind::Text => "text",
              SessionLiveOutputKind::Tool => "tool",
              SessionLiveOutputKind::Reasoning => return None,
            };
            Some(LivePart {
              kind: kind.into(),
              text: part.text,
              status: part.status,
            })
          })
          .collect(),
        truncated: output.truncated,
      }),
    }))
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
  use serde_json::json;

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
    let decode = |value| ConversationReceipt::from_snapshot(serde_json::from_value(value).unwrap()).unwrap();
    let mut idle = response.clone();
    idle["session"]["is_running"] = true.into();
    let (_, summary) = decode(idle).verified_history().unwrap();
    assert!(!summary.unwrap().is_running);

    let mut running = response.clone();
    running["status"] = "running".into();
    let (_, summary) = decode(running).verified_history().unwrap();
    assert!(summary.unwrap().is_running);

    let mut pending = response.clone();
    pending["session"] = serde_json::Value::Null;
    let (_, summary) = decode(pending).verified_history().unwrap();
    assert!(summary.is_none());
    for (field, other_value) in [
      ("session_key", "different-history-key"),
      ("session_id", "another-native-id"),
      ("provider", "grok"),
    ] {
      let mut different = response.clone();
      different["session"][field] = other_value.into();
      let error = decode(different).verified_history().unwrap_err();
      assert!(error.is::<ReceiptMismatch>());
    }
  }
}
