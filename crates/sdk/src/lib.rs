//! Typed client for the Tokn Viewer API.
//!
//! Create with a retained request ID, then use a session handle to recover the
//! managed session, send input, and answer the interactions it offers.

mod app_tools;
pub mod codex;
mod feed;
pub mod grok;
mod history;
pub use feed::*;
mod images;
mod interactions;
mod mcp;
mod observer;
pub mod opencode;
mod receipt;
mod runtime;
mod session;
mod subagents;
pub mod viewer;
pub mod zcode;

use std::{fmt, future::Future, path::Path, pin::Pin, sync::Arc};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokn_session_daemon::{DaemonClient, SDK_PROTOCOL_VERSION};
use tokn_viewer_core::workspace::{RegisterProjectRequest, SessionCreationOptionsRequest};

pub use app_tools::*;
pub use history::*;
pub use images::{ImageUpload, StagedImage};
pub use interactions::*;
pub use mcp::*;
pub use observer::{SessionObservation, SessionObserver};
pub use receipt::InputReceiptLookup;
pub use runtime::*;
pub use session::*;
pub use subagents::*;
pub use tokn_interaction_core::{
  DeliveryMode, ErrorKind, HiddenTools, InteractionError, InteractionKind, InteractionResponse, PermissionDecision,
  Provider, QuestionAnswer, QuestionItem, QuestionOption,
  admission::{InputDeliveryStatus, SubmitSessionInputResponse as InputReceipt},
  creation::{CreationPhase, FirstInputState},
  managed_sessions::{ManagedSessionDialog, ManagedSessionStatus},
  mcp_forms::{McpForm, McpFormChoice, McpFormField, McpFormFieldKind, McpFormResponse, McpFormValue},
};
pub use tokn_session_daemon::{DaemonError, HostedClient};
pub use tokn_viewer_core::workspace::{RegisteredProject as Project, SessionCreationOptions as LaunchOptions};
pub use uuid::Uuid;

#[derive(Debug)]
pub enum Error {
  Daemon(DaemonError),
  Interaction(InteractionError),
  Startup(String),
  IncompatibleDaemon {
    expected: u32,
    actual: Option<u32>,
  },
  InvalidRequest(String),
  InvalidResponse(String),
  Creation {
    request_id: Uuid,
    message: String,
    may_have_started: bool,
  },
  SessionNotReady,
}

impl fmt::Display for Error {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::Daemon(error) => error.fmt(f),
      Self::Interaction(error) => error.fmt(f),
      Self::Startup(message) | Self::InvalidRequest(message) | Self::InvalidResponse(message) => f.write_str(message),
      Self::IncompatibleDaemon {
        expected,
        actual: Some(actual),
      } => write!(
        f,
        "This Viewer API connection supports protocol {actual}. The SDK requires {expected}."
      ),
      Self::IncompatibleDaemon { expected, actual: None } => {
        write!(f, "The Viewer API connection does not expose protocol {expected}.")
      }
      Self::Creation { message, .. } => f.write_str(message),
      Self::SessionNotReady => f.write_str("The managed session has not published a verified native session key."),
    }
  }
}

impl std::error::Error for Error {
  fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
    match self {
      Self::Daemon(error) => Some(error),
      Self::Interaction(error) => Some(error),
      _ => None,
    }
  }
}

impl From<DaemonError> for Error {
  fn from(error: DaemonError) -> Self {
    Self::Daemon(error)
  }
}

impl From<InteractionError> for Error {
  fn from(error: InteractionError) -> Self {
    Self::Interaction(error)
  }
}

type RemoteResponse = Pin<Box<dyn Future<Output = Result<Value, DaemonError>> + Send>>;
type RemoteRequest = dyn Fn(&'static str, Value) -> RemoteResponse + Send + Sync;

#[derive(Clone)]
enum Connection {
  Local(DaemonClient),
  Remote(Arc<RemoteRequest>),
}

#[derive(Deserialize)]
struct ViewerApiInfo {
  protocol_version: u32,
}

/// A version-checked local or remote Viewer API connection.
/// Dropping this handle leaves managed agents running.
#[derive(Clone)]
pub struct Client {
  connection: Connection,
}

impl Client {
  /// Discover and verify the running per-user daemon without starting it.
  pub async fn connect() -> Result<Option<Self>, Error> {
    match tokn_session_daemon::discover().await.map_err(Error::Startup)? {
      Some(daemon) => Self::from_daemon(daemon).await.map(Some),
      None => Ok(None),
    }
  }

  /// Reuse the running daemon, or launch the chosen Tokn Session CLI on demand.
  /// The executable path applies only when starting a new daemon.
  pub async fn connect_or_start(executable: &Path) -> Result<Self, Error> {
    let daemon = tokn_session_daemon::ensure_with_executable(executable)
      .await
      .map_err(Error::Startup)?;
    Self::from_daemon(daemon).await
  }

  /// Verify a local connection that the caller has already discovered.
  pub async fn from_daemon(daemon: DaemonClient) -> Result<Self, Error> {
    Self::verified(Connection::Local(daemon)).await
  }

  /// Verify a connection using the hosted Viewer API credential.
  pub async fn from_hosted(hosted: HostedClient) -> Result<Self, Error> {
    Self::connect_remote(move |command, payload| {
      let hosted = hosted.clone();
      async move { hosted.call_checked(command, payload).await }
    })
    .await
  }

  /// Use an authenticated Viewer connection to one selected remote host.
  ///
  /// Dispatch each command once and keep the connection bound to the same
  /// machine. Report a lost response as `DaemonError::DeliveryUnknown` and
  /// a rejected command as `DaemonError::Rejected`. The SDK checks the API
  /// version through this connection before returning.
  pub async fn connect_remote<F, R>(request: F) -> Result<Self, Error>
  where
    F: Fn(&'static str, Value) -> R + Send + Sync + 'static,
    R: Future<Output = Result<Value, DaemonError>> + Send + 'static,
  {
    let request = Arc::new(move |command, payload| -> RemoteResponse { Box::pin(request(command, payload)) });
    Self::verified(Connection::Remote(request)).await
  }

  async fn verified(connection: Connection) -> Result<Self, Error> {
    let client = Self { connection };
    let actual = match client.command::<ViewerApiInfo>("sdk_info", json!({})).await {
      Ok(info) => Some(info.protocol_version),
      Err(Error::Daemon(DaemonError::Rejected { status: 404, .. })) => None,
      Err(error) => return Err(error),
    };
    if actual != Some(SDK_PROTOCOL_VERSION) {
      return Err(Error::IncompatibleDaemon {
        expected: SDK_PROTOCOL_VERSION,
        actual,
      });
    }
    Ok(client)
  }

  fn local_daemon(&self) -> Result<&DaemonClient, Error> {
    match &self.connection {
      Connection::Local(daemon) => Ok(daemon),
      Connection::Remote(_) => Err(Error::InvalidRequest(
        "This operation requires a local Viewer API connection.".into(),
      )),
    }
  }

  /// Shut down this instance and its owned runtimes.
  pub async fn shutdown(&self) -> Result<(), Error> {
    Ok(self.local_daemon()?.shutdown().await?)
  }

  /// Resolve and register this exact folder through the daemon.
  pub async fn register_project(&self, folder: &Path) -> Result<Project, Error> {
    let folder = std::path::absolute(folder).map_err(|error| Error::InvalidRequest(error.to_string()))?;
    let folder = folder
      .to_str()
      .filter(|folder| !folder.is_empty())
      .ok_or_else(|| Error::InvalidRequest("A nonempty UTF-8 project path is required.".into()))?;
    self
      .viewer()
      .register_project(RegisterProjectRequest {
        folder_path: folder.into(),
        name: None,
      })
      .await
  }

  /// Read creation availability and current runtime plans for an existing project.
  pub async fn launch_options(&self, project: &Project) -> Result<LaunchOptions, Error> {
    let options: LaunchOptions = self
      .viewer()
      .get_session_creation_options(SessionCreationOptionsRequest {
        project_id: project.project_id.clone(),
      })
      .await?;
    if options.project_id != project.project_id {
      return Err(Error::InvalidResponse(
        "The daemon returned plans for a different project.".into(),
      ));
    }
    Ok(options)
  }

  /// Listen to the local Viewer API event stream for managed changes.
  /// After a disconnect, reconnect and refresh authoritative session state.
  pub async fn events(&self) -> Result<Events, Error> {
    Ok(Events::new(self.local_daemon()?.event_stream().await?))
  }

  pub(crate) async fn request<R: DeserializeOwned>(
    &self,
    command: &'static str,
    request: impl Serialize,
  ) -> Result<R, Error> {
    let request = serde_json::to_value(request).map_err(|error| Error::InvalidRequest(error.to_string()))?;
    self.command(command, json!({ "request": request })).await
  }

  pub(crate) async fn command<R: DeserializeOwned>(&self, command: &'static str, payload: Value) -> Result<R, Error> {
    match &self.connection {
      Connection::Local(daemon) => Ok(daemon.call_checked(command, payload).await?),
      Connection::Remote(request) => serde_json::from_value(request(command, payload).await?)
        .map_err(|_| DaemonError::DeliveryUnknown("Invalid JSON response from the Viewer API".into()).into()),
    }
  }
}
