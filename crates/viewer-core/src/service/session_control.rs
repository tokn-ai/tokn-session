use super::rpc_runtimes::OPENCODE_READ_ONLY;
use super::*;
use crate::session_supervisor::{
  CancelSessionTurnRequest, SessionControlRequest, SessionControlStatus, SessionTransport, SetSessionControlRequest,
  VerifiedSession,
};
use crate::{input::InputTarget, model::SubmitSessionInputResponse};

use tokn_session_service::interaction::ControlInspection;

impl ViewerService {
  pub(super) fn verified_control_target(&self, key: &str) -> Result<VerifiedSession, String> {
    self.inspect_control_target(key)?.require_control()
  }

  fn inspect_control_target(&self, key: &str) -> Result<ControlInspection, String> {
    self.check_managed_workspace()?;
    let locator = decode_session_key(key)?;
    let canonical = encode_session_key(&locator)?;
    // A newly created session may precede the first provider scan.
    let header = if (locator.provider == ViewerProvider::Pi && self.sessions.managed.input_status(&canonical).is_some())
      || self
        .sessions
        .creations
        .get()
        .and_then(|manager| manager.as_ref().ok())
        .is_some_and(|manager| {
          manager
            .list()
            .iter()
            .any(|receipt| receipt.session_key.as_deref() == Some(&canonical))
        }) {
      if !locator.source_path.is_absolute() {
        return Err("Managed session history must have an absolute path".into());
      }
      self
        .repository
        .session_header_exact(locator.provider, &locator.source_path, &locator.session_id)
        .map_err(|_| "Session history is unavailable")?
    } else {
      self.indexed_input_header(&locator)?
    };
    self.inspect_input_header(canonical, locator, header)
  }

  /// Inspect one verified header. Reads can describe a read-only history, but
  /// every operation that can act on a session requires a VerifiedSession.
  pub(super) fn inspect_input_header(
    &self,
    session_key: String,
    locator: SessionLocator,
    header: SessionHeader,
  ) -> Result<ControlInspection, String> {
    if header.id != locator.session_id {
      return Err("The selected session file has changed. Refresh the session list.".into());
    }
    if locator.provider == ViewerProvider::OpenCode && !self.opencode_control_supported(&locator)? {
      return Ok(ControlInspection::ReadOnly(SessionControlStatus {
        session_key,
        provider: ViewerProvider::OpenCode,
        transport: SessionTransport::Rpc,
        can_select: false,
        cancel_target: None,
        is_running: None,
        live_output: None,
        available: false,
        message: OPENCODE_READ_ONLY.into(),
        runtime_id: None,
        instance_id: None,
      }));
    }
    if locator.provider == ViewerProvider::Dsh
      && (header.parent_session_id.is_some() || header.agent_role.as_deref() == Some("subagent"))
    {
      return Err("Control DSH subagents through their parent session".into());
    }
    if locator.provider == ViewerProvider::Grok && !tokn_session_grok::is_root_session(&header) {
      return Err("Grok Build only supports direct control of independent sessions".into());
    }
    if locator.provider == ViewerProvider::ZCode && !input::zcode_is_directly_controllable(&header)
      || locator.provider == ViewerProvider::Qoder && header.parent_session_id.is_some()
    {
      return Err(format!(
        "Control {:?} subagents through their parent session",
        locator.provider
      ));
    }
    if locator.provider == ViewerProvider::Codex && !input::codex_is_directly_controllable(&header) {
      return Err(
        "Codex subagents receive messages through their parent task. Select the parent task to send a message.".into(),
      );
    }
    let cwd = header
      .cwd
      .map(PathBuf::from)
      .filter(|path| path.is_absolute())
      // Some older histories have no working directory. Existing Desktop/Pi
      // controls can still work; RPC activation requires its verified folder.
      .unwrap_or_default();
    Ok(ControlInspection::Ready(VerifiedSession {
      session_key,
      input: InputTarget {
        provider: locator.provider,
        session_id: locator.session_id,
        session_file: locator.source_path,
      },
      cwd,
    }))
  }

  pub(super) async fn inspect_control(&self, key: String) -> Result<ControlInspection, String> {
    let service = self.clone();
    tokio::task::spawn_blocking(move || service.inspect_control_target(&key))
      .await
      .map_err(|_| "Could not verify session control target".to_string())?
  }

  pub(super) async fn control_target(&self, key: String) -> Result<VerifiedSession, String> {
    self.session_service().control_target(key).await
  }

  pub async fn get_session_control(&self, request: SessionControlRequest) -> Result<SessionControlStatus, String> {
    self.session_service().control(request.session_key).await
  }

  pub async fn set_session_control(&self, request: SetSessionControlRequest) -> Result<SessionControlStatus, String> {
    let service = self.clone();
    // Releasing an idle binding and saving a preference must finish even
    // when the requesting client disconnects.
    tokio::spawn(async move { service.session_service().set_control(request).await })
      .await
      .map_err(|_| "Session transport change was interrupted. Refresh its state.".to_string())?
  }

  pub(super) async fn select_transport(
    &self,
    target: &VerifiedSession,
    request: &SetSessionControlRequest,
  ) -> Result<(), String> {
    // Desktop has no native idle proof through follower IPC.
    if self.sessions.transport(target).await? == SessionTransport::Desktop
      && self
        .session_index
        .session(&index_session_key(&decode_session_key(&target.session_key)?)?)
        .map_err(|error| error.to_string())?
        .is_some_and(|row| {
          ActivitySummary::parse(row.attention_marker.as_deref()).is_some_and(|activity| activity.running)
        })
    {
      return Err("Wait for Codex Desktop to finish this session before switching transport".into());
    }
    self.sessions.set_transport(target, request, &self.input_broker).await
  }

  pub async fn cancel_session_turn(
    &self,
    request: CancelSessionTurnRequest,
  ) -> Result<SubmitSessionInputResponse, String> {
    self.session_service().interrupt(request).await
  }
}
