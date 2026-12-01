//! Private command-line access to the desktop's own runtime supervisor.
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rand::{RngCore, rngs::OsRng};
use std::{
  net::TcpListener,
  sync::{Arc, Mutex},
};
use tauri::{AppHandle, Manager};
use tokio_util::sync::CancellationToken;
use tokn_session_storage::{SessionPaths, runtime_control::RuntimeControlRegistration};

#[derive(Default)]
pub struct LocalRuntimeControl {
  shutdown: CancellationToken,
  publication: Arc<Mutex<Option<RuntimeControlRegistration>>>,
}

impl LocalRuntimeControl {
  pub fn start(app: AppHandle, paths: &SessionPaths) -> Result<Self, String> {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).map_err(|error| error.to_string())?;
    listener.set_nonblocking(true).map_err(|error| error.to_string())?;
    let port = listener.local_addr().map_err(|error| error.to_string())?.port();
    let mut secret = [0; 32];
    OsRng.try_fill_bytes(&mut secret).map_err(|error| error.to_string())?;
    let token = URL_SAFE_NO_PAD.encode(secret);
    let publication = RuntimeControlRegistration::publish(paths, port, token.clone())?;
    let shutdown = CancellationToken::new();
    let router = tokn_viewer_api::runtime_control::local_router(token, shutdown.clone(), move || {
      let app = app.clone();
      async move { app.state::<crate::local_viewer::LocalViewer>().service(&app).await }
    });
    let finish = shutdown.clone();
    let publication = Arc::new(Mutex::new(Some(publication)));
    let server_publication = publication.clone();
    tauri::async_runtime::spawn(async move {
      let serve = async {
        let listener = tokio::net::TcpListener::from_std(listener)?;
        axum::serve(listener, router)
          .with_graceful_shutdown(finish.cancelled_owned())
          .await
      };
      if let Err(error) = serve.await {
        eprintln!("Desktop runtime control listener stopped: {error}");
      }
      server_publication
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .take();
    });
    Ok(Self { shutdown, publication })
  }

  pub fn close(&self) {
    self.shutdown.cancel();
    self
      .publication
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .take();
  }
}

impl Drop for LocalRuntimeControl {
  fn drop(&mut self) {
    self.close();
  }
}
