#[cfg(not(unix))]
pub async fn run() -> Result<(), String> {
  Err("Tokn SSH hosting requires a Unix machine".into())
}

#[cfg(unix)]
pub use unix::run;

#[cfg(unix)]
mod unix {
  use std::{
    io::{self, Write},
    os::unix::process::CommandExt,
    process::{Child, Command, Stdio},
    time::Duration,
  };
  use tokio::time::{Instant, sleep};
  use tokn_session_storage::{
    SessionPaths,
    viewer_host::{self, MAX_ENDPOINT_BYTES, ViewerHostEndpoint, ViewerHostHealth},
  };

  const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

  pub async fn run() -> Result<(), String> {
    let paths = SessionPaths::discover()?;
    let endpoint = ensure_owner(&paths).await?;
    let response = serde_json::to_string(&endpoint).map_err(|_| "Could not encode the private viewer endpoint")?;
    writeln!(io::stdout().lock(), "{response}").map_err(|_| "Could not return the private viewer endpoint".into())
  }

  async fn ensure_owner(paths: &SessionPaths) -> Result<ViewerHostEndpoint, String> {
    let client = reqwest::Client::builder()
      .no_proxy()
      .redirect(reqwest::redirect::Policy::none())
      .timeout(Duration::from_secs(1))
      .build()
      .map_err(|_| "Could not initialize private viewer readiness checks")?;
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    let mut gate = None;
    let mut launched: Option<Child> = None;
    loop {
      if viewer_host::owner_active(paths)? {
        if let Some(endpoint) = viewer_host::read(paths)?
          && ready(&client, &endpoint).await
        {
          return Ok(endpoint);
        }
      } else {
        if gate.is_none() {
          gate = viewer_host::try_start(paths)?;
        }
        if gate.is_some() {
          if let Some(child) = &mut launched {
            if let Some(status) = child
              .try_wait()
              .map_err(|_| "Could not check the new Tokn viewer process")?
              && !status.success()
            {
              return Err(format!(
                "Tokn viewer exited during startup ({status}). Run tokn-viewer-api ssh-serve to check the error."
              ));
            }
          } else {
            launched = Some(spawn_owner()?);
          }
        }
      }
      if Instant::now() >= deadline {
        return Err("The private Tokn viewer did not become ready within 30 seconds".into());
      }
      sleep(Duration::from_millis(100)).await;
    }
  }

  async fn ready(client: &reqwest::Client, endpoint: &ViewerHostEndpoint) -> bool {
    let Ok(mut response) = client
      .get(format!("http://127.0.0.1:{}/api/v1/health", endpoint.port))
      .bearer_auth(&endpoint.token)
      .send()
      .await
    else {
      return false;
    };
    if !response.status().is_success() {
      return false;
    }
    let mut bytes = Vec::new();
    loop {
      match response.chunk().await {
        Ok(Some(chunk)) if bytes.len() + chunk.len() <= MAX_ENDPOINT_BYTES as usize => bytes.extend_from_slice(&chunk),
        Ok(None) => break,
        _ => return false,
      }
    }
    // Bootstrap proves which supervisor is ready. The connecting client
    // decides whether it can speak that supervisor's protocol.
    serde_json::from_slice::<ViewerHostHealth>(&bytes)
      .is_ok_and(|health| health.version > 0 && health.instance_id == endpoint.instance_id)
  }

  fn spawn_owner() -> Result<Child, String> {
    let executable =
      std::env::current_exe().map_err(|_| "Could not resolve the installed Tokn viewer API executable")?;
    let mut command = Command::new(executable);
    command
      .arg("ssh-serve")
      .stdin(Stdio::null())
      .stdout(Stdio::null())
      .stderr(Stdio::null());
    // The supervisor has its own session and no SSH stdin, stdout, or stderr.
    // setsid and last_os_error are safe between fork and exec.
    unsafe {
      command.pre_exec(|| {
        if libc::setsid() < 0 {
          Err(io::Error::last_os_error())
        } else {
          Ok(())
        }
      });
    }
    command
      .spawn()
      .map_err(|error| format!("Could not start the private Tokn viewer ({error})"))
  }
}
