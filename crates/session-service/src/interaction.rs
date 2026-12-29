//! Explicit session actions. Action targets and retained receipts are separate
//! from the reader's generation and published history.
use crate::SessionService;
use std::{future::Future, path::PathBuf, pin::Pin};
pub use tokn_interaction_core::admission::{
  InputDeliveryStatus, SessionInputReceiptLookup, SubmitSessionInputRequest, SubmitSessionInputResponse,
};
pub use tokn_interaction_core::session_supervisor::SessionTransport;
use tokn_interaction_core::{
  Provider as RuntimeProvider,
  admission::InputBroker,
  managed_sessions::{Admission, DeliveryError},
  session_supervisor::SessionIdentity,
};
use tokn_session_core::Provider;
use tokn_session_source::identity::SessionLocator;

pub(crate) mod callbacks;
mod control;
mod input;
mod questions;
pub use callbacks::{Audience, CallbackHost};
pub use control::{BoundAction, BoundInputRequest, CancelRoute, ControlHost, LiveHost, TurnTarget};
pub use input::{InputHost, InputPlan, InputReply};
use tokn_interaction_core::runtime::SessionBinding;

use serde::{Deserialize, Serialize};
use tokn_interaction_core::mcp_forms::McpForm;
use tokn_interaction_core::{InteractionKind, InteractionResponse, PermissionDecision, QuestionItem};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionInteractionsRequest {
  pub session_key: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionInteraction {
  pub interaction_id: String,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub child_session_id: Option<String>,
  pub kind: InteractionKind,
  pub title: String,
  pub details: Option<String>,
  pub questions: Vec<QuestionItem>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub mcp_form: Option<McpForm>,
  pub permission_decisions: Vec<PermissionDecision>,
  pub response_pending: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionInteractions {
  pub session_key: String,
  pub runtime_id: Option<String>,
  pub instance_id: Option<String>,
  pub interactions: Vec<SessionInteraction>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RespondSessionInteractionRequest {
  pub session_key: String,
  pub request_id: String,
  pub runtime_id: String,
  pub instance_id: String,
  pub interaction_id: String,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub child_session_id: Option<String>,
  pub response: InteractionResponse,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SessionInputStatusRequest {
  pub session_key: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SessionInputStatus {
  pub available: bool,
  pub message: String,
  pub max_length: usize,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub delivery_modes: Option<Vec<tokn_interaction_core::DeliveryMode>>,
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub per_input_tool_visibility: bool,
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub resume_required: bool,
  pub images_available: bool,
  pub images_stageable: bool,
  pub max_images: usize,
  pub max_image_bytes: usize,
  pub max_total_image_bytes: usize,
  pub image_mime_types: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionControlRequest {
  pub session_key: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SetSessionControlRequest {
  pub request_id: String,
  pub session_key: String,
  pub transport: SessionTransport,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CancelSessionTurnRequest {
  pub target: TurnTarget,
  pub request_id: String,
  pub session_key: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SessionControlStatus {
  pub session_key: String,
  pub provider: Provider,
  pub transport: SessionTransport,
  pub can_select: bool,
  /// Absent when the host cannot verify an interruptible binding.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub cancel_target: Option<TurnTarget>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub is_running: Option<bool>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub live_output: Option<crate::live_output::SessionLiveOutput>,
  pub available: bool,
  pub message: String,
  pub runtime_id: Option<String>,
  pub instance_id: Option<String>,
}

#[derive(Clone, Debug)]
pub struct InputTarget {
  pub provider: Provider,
  pub session_id: String,
  pub session_file: PathBuf,
}

impl From<SessionLocator> for InputTarget {
  fn from(locator: SessionLocator) -> Self {
    Self {
      provider: locator.provider,
      session_id: locator.session_id,
      session_file: locator.source_path,
    }
  }
}

impl InputTarget {
  pub fn identity(&self) -> String {
    // Client keys can have equivalent encodings. Codex ownership is by thread
    // ID; Pi ownership is by the catalog's exact session file and ID.
    if self.provider == Provider::Codex {
      serde_json::json!([self.provider.as_str(), self.session_id]).to_string()
    } else {
      serde_json::json!([self.provider.as_str(), self.session_id, self.session_file]).to_string()
    }
  }
}

/// Constructed only from a freshly verified host catalog/header, never client
/// launch paths or native identities. Inspection does not activate this target.
pub struct VerifiedSession {
  pub session_key: String,
  pub input: InputTarget,
  pub cwd: PathBuf,
}

impl VerifiedSession {
  pub fn provider(&self) -> Result<RuntimeProvider, String> {
    match self.input.provider {
      Provider::Codex => Ok(RuntimeProvider::Codex),
      Provider::Pi => Ok(RuntimeProvider::Pi),
      Provider::OpenCode => Ok(RuntimeProvider::OpenCode),
      Provider::ZCode => Ok(RuntimeProvider::ZCode),
      Provider::Qoder => Ok(RuntimeProvider::Qoder),
      Provider::Grok => Ok(RuntimeProvider::Grok),
      Provider::Dsh => Ok(RuntimeProvider::Dsh),
      _ => Err("This provider has no live RPC adapter".into()),
    }
  }

  fn matches(&self, binding: &SessionBinding) -> bool {
    binding.session_key == self.session_key
      && binding.target.session_id.as_deref() == Some(self.input.session_id.as_str())
  }

  pub fn core_identity(&self) -> Result<SessionIdentity, String> {
    Ok(SessionIdentity {
      scope: self.identity(),
      provider: self.provider()?,
      native_id: self.input.session_id.clone(),
    })
  }

  pub fn runtime_descriptor(&self) -> Result<tokn_interaction_core::runtime_plan::VerifiedSessionDescriptor, String> {
    tokn_interaction_core::runtime_plan::VerifiedSessionDescriptor::from_verified_history(
      self.provider()?,
      tokn_interaction_core::runtime::NativeSessionDescriptor {
        native_id: self.input.session_id.clone(),
        working_directory: self.cwd.clone(),
        history_path: Some(self.input.session_file.clone()),
      },
    )
  }

  pub fn identity(&self) -> String {
    serde_json::json!([self.input.provider.as_str(), self.input.session_id]).to_string()
  }
}

/// Resolving a key for display never constructs a control target. The host
/// verifies membership, native identity, root/child policy and working folder.
pub enum ControlInspection {
  Ready(VerifiedSession),
  ReadOnly(SessionControlStatus),
}

impl ControlInspection {
  pub fn require_control(self) -> Result<VerifiedSession, String> {
    match self {
      Self::Ready(target) => Ok(target),
      Self::ReadOnly(status) => Err(status.message),
    }
  }
}

pub type Dispatch = Pin<Box<dyn Future<Output = Result<Admission, DeliveryError>> + Send + 'static>>;

/// Only a trusted host implements this port. Verification and capability
/// inspection must never start, attach or resume an agent.
pub trait SessionHost: Sync {
  fn authorize(&self) -> Result<(), String>;
  fn broker(&self) -> &InputBroker;
  fn inspect(&self, key: String) -> impl Future<Output = Result<ControlInspection, String>> + Send;
}

impl<H: SessionHost, P> SessionService<H, P> {
  fn authorize(&self) -> Result<(), String> {
    if self.session_scope.is_some() {
      return Err("Managed sessions are unavailable in a session share".into());
    }
    self.host.authorize()
  }

  async fn inspect(&self, key: String) -> Result<ControlInspection, String> {
    self.authorize()?;
    let locator = tokn_session_source::identity::decode_session_key(&key)?;
    let inspection = self.host.inspect(key).await?;
    let canonical = tokn_session_source::identity::encode_session_key(&locator)?;
    match &inspection {
      ControlInspection::Ready(target)
        if target.session_key == canonical
          && target.input.provider == locator.provider
          && target.input.session_id == locator.session_id
          && target.input.session_file == locator.source_path => {}
      ControlInspection::ReadOnly(status) if status.session_key == canonical && status.provider == locator.provider => {
      }
      _ => return Err("Session verification resolved a different target".into()),
    }
    Ok(inspection)
  }

  pub async fn control_target(&self, key: String) -> Result<VerifiedSession, String> {
    self.inspect(key).await?.require_control()
  }
}

fn not_sent(request_id: String, message: impl Into<String>) -> SubmitSessionInputResponse {
  SubmitSessionInputResponse {
    request_id,
    status: InputDeliveryStatus::NotSent,
    message: message.into(),
    model_result: None,
  }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct QuestionTarget {
  pub runtime_id: String,
  pub instance_id: String,
  pub interaction_id: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionQuestionStatusRequest {
  pub session_key: String,
  pub question_request_id: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SessionQuestionStatus {
  /// A native callback must be answered on the observed runtime activation.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub target: Option<QuestionTarget>,
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub secret_question_ids: Vec<String>,
  pub available: bool,
  pub message: String,
  pub question_ids: Vec<String>,
  pub max_length: usize,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionQuestionAnswer {
  pub question_id: String,
  pub option_index: Option<usize>,
  pub text: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SubmitSessionQuestionAnswersRequest {
  pub target: Option<QuestionTarget>,
  pub session_key: String,
  pub question_request_id: String,
  pub request_id: String,
  pub answers: Vec<SessionQuestionAnswer>,
}

#[cfg(test)]
mod tests;
