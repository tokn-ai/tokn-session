//! Full private viewer API registered by the process that owns the supervisor.
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rand::{RngCore, rngs::OsRng};
use std::net::Ipv4Addr;
use tokio::{net::TcpListener, sync::broadcast};
use tokio_util::sync::CancellationToken;
use tokn_session_storage::{
  SessionPaths,
  viewer_host::{BOOTSTRAP_VERSION, ViewerHostEndpoint, ViewerHostOwner},
};
use tokn_viewer_core::{ViewerService, runtime::ViewerEvent};

/// Keeps exclusive ownership until dropped, including after serving ends.
pub struct PrivateViewerHost {
  owner: ViewerHostOwner,
  listener: Option<TcpListener>,
  endpoint: ViewerHostEndpoint,
}

impl PrivateViewerHost {
  /// Bind a private IPv4 loopback API for the default per-user workspace.
  /// Another compatible publisher may already hold the ownership lease.
  pub async fn bind(paths: &SessionPaths) -> Result<Option<Self>, String> {
    if !cfg!(unix) {
      return Ok(None);
    }
    let Some(owner) = ViewerHostOwner::try_claim(paths)? else {
      return Ok(None);
    };
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
      .await
      .map_err(|error| format!("Could not bind private viewer API ({error})"))?;
    let port = listener.local_addr().map_err(|error| error.to_string())?.port();
    let mut secret = [0; 32];
    OsRng
      .try_fill_bytes(&mut secret)
      .map_err(|_| "Could not generate private viewer API credentials")?;
    Ok(Some(Self {
      owner,
      listener: Some(listener),
      endpoint: ViewerHostEndpoint {
        version: BOOTSTRAP_VERSION,
        port,
        token: URL_SAFE_NO_PAD.encode(secret),
        instance_id: uuid::Uuid::new_v4().to_string(),
      },
    }))
  }

  /// Serve the same supervisor used by the owner. The ready endpoint is
  /// withdrawn as soon as serving ends; the lease remains until self drops.
  pub async fn serve(
    &mut self,
    service: ViewerService,
    events: broadcast::Sender<ViewerEvent>,
    shutdown: CancellationToken,
  ) -> Result<(), String> {
    let listener = self.listener.take().ok_or("Private viewer API is already serving")?;
    if shutdown.is_cancelled() {
      return Ok(());
    }
    let router = super::router_with_instance(
      service,
      events,
      Some(self.endpoint.token.clone()),
      vec![],
      shutdown.clone(),
      Some(self.endpoint.instance_id.clone()),
    );
    self.owner.publish(&self.endpoint)?;
    let result = axum::serve(listener, router)
      .with_graceful_shutdown(shutdown.cancelled_owned())
      .await
      .map_err(|error| format!("Private viewer API stopped ({error})"));
    self.owner.withdraw();
    result
  }
}
