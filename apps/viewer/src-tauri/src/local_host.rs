//! App-owned hosting reuses local trust, never installs a background service.
use crate::local_viewer::LocalViewer;
use serde::{Deserialize, Serialize};
use std::{
  future::Future,
  path::PathBuf,
  sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
  },
  time::Duration,
};
use tauri::{AppHandle, Emitter, Manager};
use tokio::{sync::Mutex as AsyncMutex, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tokn_session_hub::{
  connector::{self, ConnectorStatus, HostLease},
  host_setup::{self, HostOptions},
  onboarding::HostProfile,
};
use tokn_viewer_core::runtimes::{RuntimeExecutionKind, RuntimeInfo, RuntimeKind, RuntimeOwnership};

const HOST_HANDOFF_TIMEOUT: Duration = Duration::from_secs(5);
const HOST_HANDOFF_POLL: Duration = Duration::from_millis(100);

/// A connector holds a credential for one hosted endpoint. A skipped Desktop
/// event can reconnect to the same daemon, but replacing the daemon retires it.
async fn wait_for_daemon_exit(
  clients: &mut tokio::sync::watch::Receiver<Option<tokn_session_daemon::DaemonClient>>,
  expected: &tokn_session_daemon::DaemonClient,
) {
  loop {
    let current = clients.borrow_and_update().clone();
    if let Some(current) = current {
      if !current.same_instance(expected) || clients.changed().await.is_err() {
        return;
      }
    } else {
      if !matches!(tokn_session_daemon::discover().await, Ok(Some(current)) if current.same_instance(expected)) {
        return;
      }
      tokio::select! {
        result = clients.changed() => if result.is_err() { return; },
        _ = tokio::time::sleep(Duration::from_secs(1)) => {}
      }
    }
  }
}

async fn host_through_daemon(
  mut config: connector::ConnectorConfig,
  lease: HostLease,
  mut client: tokn_session_daemon::DaemonClient,
  mut clients: tokio::sync::watch::Receiver<Option<tokn_session_daemon::DaemonClient>>,
  shutdown: CancellationToken,
  status: connector::StatusSink,
) -> Result<(), String> {
  loop {
    let instance = shutdown.child_token();
    let connector = connector::run_owned(config.clone(), instance.clone(), &lease, Some(status.clone()));
    tokio::pin!(connector);
    tokio::select! {
      result = &mut connector => return result,
      _ = wait_for_daemon_exit(&mut clients, &client) => {
        instance.cancel();
        connector.await?;
      }
    }
    status(ConnectorStatus::Reconnecting {
      error: "Waiting for the local daemon to return".into(),
    });
    tokio::select! {
      biased;
      _ = shutdown.cancelled() => return Ok(()),
      result = async {
        let next = clients.wait_for(|candidate| candidate.is_some())
          .await.map_err(|_| "Local Viewer disconnected")?.clone().ok_or("Local Viewer disconnected")?;
        tokn_session_hub::daemon_host::bind(&mut config, &next).await?;
        Ok::<_, String>(next)
      } => client = result?,
    }
  }
}

#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HostPhase {
  #[default]
  Stopped,
  External,
  Background,
  Unavailable,
  Registering,
  Connecting,
  Online,
  Reconnecting,
  Error,
}
#[derive(Clone, Serialize)]
pub struct HostStatus {
  pub phase: HostPhase,
  pub hub_url: String,
  pub name: String,
  pub machine_address: Option<String>,
  pub machine_name: Option<String>,
  pub allow_control: bool,
  pub error: Option<String>,
  pub external_stop_supported: bool,
  pub external_remove_supported: bool,
  pub background_services: crate::external_host::BackgroundHosting,
}
impl Default for HostStatus {
  fn default() -> Self {
    Self {
      phase: HostPhase::Stopped,
      hub_url: String::new(),
      name: "This computer".into(),
      machine_address: None,
      machine_name: None,
      allow_control: false,
      error: None,
      external_stop_supported: false,
      external_remove_supported: false,
      background_services: Default::default(),
    }
  }
}
#[derive(Clone, Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub struct StartHostRequest {
  #[serde(default)]
  pub enrollment_code: Option<String>,
  pub hub_url: String,
  pub name: String,
  pub allow_control: bool,
  #[serde(default)]
  pub machine_name: Option<String>,
}
#[derive(Clone, Serialize)]
pub struct RpcRuntimeAccess {
  pub available: bool,
  pub enabled: bool,
  pub reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RpcRuntimeAccessRequest {
  pub enabled: bool,
}

struct RunningHost {
  shutdown: CancellationToken,
  task: JoinHandle<()>,
  instance_id: String,
  started_at_ms: i64,
  configuration: Option<StartHostRequest>,
}
impl RunningHost {
  async fn stop(mut self) {
    self.shutdown.cancel();
    if tokio::time::timeout(std::time::Duration::from_secs(3), &mut self.task)
      .await
      .is_err()
    {
      self.task.abort();
      let _ = (&mut self.task).await;
    }
  }
}
impl Drop for RunningHost {
  fn drop(&mut self) {
    self.shutdown.cancel();
    self.task.abort();
  }
}

pub struct LocalHost {
  state_dir: PathBuf,
  operation: AsyncMutex<Option<RunningHost>>,
  status: Arc<Mutex<HostStatus>>,
  closed: AtomicBool,
  closing: CancellationToken,
  pending_setup: Mutex<Option<CancellationToken>>,
}

struct SetupOperation<'a> {
  pending: &'a Mutex<Option<CancellationToken>>,
  cancellation: CancellationToken,
}
impl Drop for SetupOperation<'_> {
  fn drop(&mut self) {
    self.cancellation.cancel();
    self.pending.lock().unwrap().take();
  }
}

impl LocalHost {
  pub fn new(state_dir: PathBuf) -> Self {
    Self {
      state_dir,
      operation: AsyncMutex::new(None),
      status: Arc::new(Mutex::new(HostStatus::default())),
      closed: AtomicBool::new(false),
      closing: CancellationToken::new(),
      pending_setup: Mutex::new(None),
    }
  }
  pub async fn status(&self) -> Result<HostStatus, String> {
    let Ok(running) = self.operation.try_lock() else {
      return Ok(self.status.lock().unwrap().clone());
    };
    let owned = running.is_some();
    drop(running);
    if owned {
      return Ok(self.status.lock().unwrap().clone());
    }
    detected_status(self.state_dir.clone()).await
  }

  pub async fn start(&self, app: AppHandle, request: StartHostRequest) -> Result<HostStatus, String> {
    let mut running = self
      .operation
      .try_lock()
      .map_err(|_| "A hosting operation is already in progress")?;
    let result = self.start_locked(app.clone(), request, &mut running).await;
    if let Err(error) = &result
      && running.is_none()
    {
      let mut status = self.status.lock().unwrap().clone();
      status.phase = HostPhase::Stopped;
      status.error = Some(error.clone());
      publish(&app, &self.status, status);
    }
    result
  }

  fn begin_setup(&self) -> Result<SetupOperation<'_>, String> {
    let mut pending = self.pending_setup.lock().unwrap();
    if pending.is_some() {
      return Err("A hosting operation is already in progress".into());
    }
    let cancellation = self.closing.child_token();
    *pending = Some(cancellation.clone());
    Ok(SetupOperation {
      pending: &self.pending_setup,
      cancellation,
    })
  }

  async fn start_locked(
    &self,
    app: AppHandle,
    mut request: StartHostRequest,
    running: &mut Option<RunningHost>,
  ) -> Result<HostStatus, String> {
    if self.closed.load(Ordering::Acquire) {
      return Err("App hosting is shutting down".into());
    }
    if running.is_some() {
      return Err("Stop app hosting before changing its settings".into());
    }
    let setup = self.begin_setup()?;
    let cancellation = &setup.cancellation;
    // Never copy a one-time secret into status or restart configuration.
    let enrollment_code = request.enrollment_code.take().map(zeroize::Zeroizing::new);
    let configuration = request.clone();
    let hub = tokn_hub_remote::canonical_hub(&request.hub_url)?;
    let state_dir = self.state_dir.clone();
    let path = state_dir.clone();
    let (lease, previous) = tokio::task::spawn_blocking(move || {
      let lease = HostLease::acquire(&path.join("host-enrollment.key"))?;
      let previous = HostProfile::load(&path.join("host.json"))?;
      Ok::<_, String>((lease, previous))
    })
    .await
    .map_err(|_| "Host ownership task failed")??;
    let background = crate::external_host::inspect(&state_dir, previous.as_ref()).await?;
    if background.has_loaded() || background.api.error.is_some() || background.connector.error.is_some() {
      return Err("Stop background hosting services, or resolve their status errors, before hosting in the app".into());
    }
    if let Some(profile) = &previous {
      if host_setup::existing_host_online(profile).await? {
        return Err("Another connector is already hosting this machine through its saved Hub. Stop that connector before hosting in the app.".into());
      }
    }
    if cancellation.is_cancelled() {
      return Err("Hosting setup canceled".into());
    }
    let path = state_dir.clone();
    let configured_hub = hub.clone();
    let insecure_loopback = hub.scheme() == "http";
    let prepared = tokio::task::spawn_blocking(move || {
      host_setup::prepare_host(HostOptions {
        hub: Some(configured_hub),
        name: Some(request.name),
        viewer_url: None,
        state_dir: path,
        viewer_token: None,
        allow_control: Some(request.allow_control),
        insecure_loopback,
        ice_servers: None,
      })
    })
    .await
    .map_err(|_| "Host setup task failed")??;
    let host_id = &prepared.config.host.host_id;
    let machine_name = configuration.machine_name.as_deref().filter(|name| !name.is_empty());
    let machine_address = if let Some(address) = &prepared.machine_address {
      if enrollment_code.is_some() {
        return Err("This machine already has a Hub assignment".into());
      }
      let saved_name = tokn_hub_client_core::address::parse_machine_address(address)?;
      if machine_name.is_some_and(|requested| requested != saved_name) {
        return Err("Use the machine name saved at enrollment".into());
      }
      address.clone()
    } else {
      let machine_name = machine_name
        .map(str::to_owned)
        .unwrap_or_else(|| host_setup::suggest_machine_name(&prepared.config.name, host_id));
      tokn_hub_client_core::address::parse_machine_address(&format!("private:{machine_name}"))?;
      publish(
        &app,
        &self.status,
        HostStatus {
          phase: HostPhase::Registering,
          hub_url: hub.origin().ascii_serialization(),
          name: prepared.config.name.clone(),
          machine_name: Some(machine_name.clone()),
          allow_control: prepared.config.allow_control,
          ..Default::default()
        },
      );

      let code = enrollment_code.ok_or("Enter a host enrollment code from Hub administration")?;
      if cancellation.is_cancelled() {
        return Err("Hosting setup canceled".into());
      }
      tokn_session_hub::private_host::enroll(&prepared.config, &machine_name, &code).await?
    };
    if cancellation.is_cancelled() {
      return Err("Hosting setup canceled".into());
    }
    let machine_name = tokn_hub_client_core::address::parse_machine_address(&machine_address)?.to_owned();
    let local = app.state::<LocalViewer>();
    let client = local.service(&app).await?;
    let clients = local.clients()?;
    let mut config = prepared.config;
    tokn_session_hub::daemon_host::bind(&mut config, &client).await?;
    if cancellation.is_cancelled() {
      return Err("Hosting setup canceled".into());
    }
    let status = HostStatus {
      phase: HostPhase::Connecting,
      hub_url: config.hub_url.origin().ascii_serialization(),
      name: config.name.clone(),
      machine_address: Some(machine_address),
      machine_name: Some(machine_name),
      allow_control: config.allow_control,
      error: None,
      external_stop_supported: false,
      external_remove_supported: false,
      background_services: Default::default(),
    };
    publish(&app, &self.status, status);
    let shutdown = CancellationToken::new();
    let callback_app = app.clone();
    let callback_state = self.status.clone();
    let callback_shutdown = shutdown.clone();
    let sink = Arc::new(move |connection| {
      if callback_shutdown.is_cancelled() {
        return;
      }
      let current = match connection {
        ConnectorStatus::Connecting => (HostPhase::Connecting, None),
        ConnectorStatus::Online => (HostPhase::Online, None),
        ConnectorStatus::Reconnecting { error } => (HostPhase::Reconnecting, Some(error)),
      };
      update_status(&callback_app, &callback_state, |status| {
        (status.phase, status.error) = current;
      });
    });
    let task_shutdown = shutdown.clone();
    let state = self.status.clone();
    let task_app = app.clone();
    let task = tokio::spawn(async move {
      let result = host_through_daemon(config, lease, client, clients, task_shutdown.clone(), sink).await;
      let stopped = task_shutdown.is_cancelled();
      task_shutdown.cancel();
      if !stopped {
        let error = result
          .err()
          .unwrap_or_else(|| "Host service stopped unexpectedly".into());
        update_status(&task_app, &state, |status| {
          status.phase = HostPhase::Error;
          status.error = Some(error);
        });
      }
    });
    *running = Some(RunningHost {
      shutdown,
      task,
      instance_id: uuid::Uuid::new_v4().to_string(),
      started_at_ms: crate::runtime_management::now_ms(),
      configuration: Some(configuration),
    });
    crate::runtime_management::changed(&app);
    Ok(self.status.lock().unwrap().clone())
  }

  pub async fn restart(&self, app: AppHandle, expected_instance_id: &str) -> Result<(), String> {
    let mut running = self.operation.lock().await;
    if self.closed.load(Ordering::Acquire) {
      return Err("App hosting is shutting down".into());
    }
    let host = running.as_ref().ok_or("Hosting is not owned by this viewer")?;
    let request = restart_configuration(host, expected_instance_id)?;
    // Capture the prior identity while its owned task and lease still exist.
    // Local task completion alone does not acknowledge remote deregistration.
    let path = self.state_dir.clone().join("host.json");
    let profile = tokio::task::spawn_blocking(move || HostProfile::load(&path))
      .await
      .map_err(|_| "Host configuration task failed")??
      .ok_or("The owned hosting configuration is unavailable")?;
    running.take().unwrap().stop().await;
    let result = async {
      wait_for_host_offline(
        || host_setup::existing_host_online(&profile),
        &self.closing,
        HOST_HANDOFF_TIMEOUT,
        HOST_HANDOFF_POLL,
      )
      .await?;
      self.start_locked(app.clone(), request, &mut running).await
    }
    .await;
    if let Err(error) = &result {
      let mut status = self.status.lock().unwrap().clone();
      status.phase = HostPhase::Error;
      status.error = Some(error.clone());
      publish(&app, &self.status, status);
    }
    result.map(|_| ())
  }

  pub async fn runtime_inventory(&self) -> Vec<RuntimeInfo> {
    let Ok(running) = self.operation.try_lock() else {
      return vec![hosting_runtime(self.status.lock().unwrap().clone(), None)];
    };
    if let Some(host) = running.as_ref() {
      return vec![hosting_runtime(self.status.lock().unwrap().clone(), Some(host))];
    }
    let observed = detected_status(self.state_dir.clone()).await;
    let status = observed.unwrap_or_else(|error| HostStatus {
      phase: HostPhase::Unavailable,
      error: Some(error),
      ..Default::default()
    });
    let mut runtimes = vec![hosting_runtime(status.clone(), None)];
    for (id, name, kind, service) in [
      (
        "background-api",
        "Background viewer API",
        RuntimeKind::BackgroundApi,
        &status.background_services.api,
      ),
      (
        "background-connector",
        "Background Hub connector",
        RuntimeKind::BackgroundConnector,
        &status.background_services.connector,
      ),
    ] {
      if service.registered || service.loaded || service.error.is_some() {
        runtimes.push(RuntimeInfo {
          runtime_id: id.into(),
          instance_id: format!("{id}:external"),
          name: name.into(),
          kind,
          execution_kind: RuntimeExecutionKind::External,
          ownership: RuntimeOwnership::External,
          status: if service.error.is_some() {
            "unavailable"
          } else if service.running {
            "running"
          } else if service.loaded {
            "loaded"
          } else {
            "stopped"
          }
          .into(),
          pid: None,
          started_at_ms: None,
          session_key: None,
          session_id: None,
          project_id: None,
          working_directory: None,
          endpoint: crate::runtime_management::public_endpoint(&status.hub_url),
          detail: Some(
            if service.verified {
              "Recognized OS service; managed outside this viewer"
            } else {
              "Unverified OS service registration"
            }
            .into(),
          ),
          last_error: service.error.clone(),
          can_restart: false,
          restart_disabled_reason: Some("Background services are managed outside this viewer".into()),
        });
      }
    }
    runtimes
  }
  pub async fn stop(&self, app: &AppHandle) -> Result<HostStatus, String> {
    if let Some(pending) = self.pending_setup.lock().unwrap().as_ref() {
      pending.cancel();
    }
    let mut running = self.operation.lock().await;
    if let Some(host) = running.take() {
      host.stop().await;
    }
    let mut status = self.status.lock().unwrap().clone();
    status.phase = HostPhase::Stopped;
    status.error = None;
    publish(app, &self.status, status.clone());
    Ok(status)
  }
  pub async fn stop_external(&self, app: &AppHandle) -> Result<HostStatus, String> {
    let running = self.operation.lock().await;
    if running.is_some() {
      return Err("Use Stop hosting for the connector owned by this app".into());
    }
    self.manage_background(app, false).await
  }
  pub async fn remove_external(&self, app: &AppHandle) -> Result<HostStatus, String> {
    let running = self.operation.lock().await;
    if running.is_some() {
      return Err("Stop app hosting before removing background service registrations".into());
    }
    self.manage_background(app, true).await
  }
  async fn manage_background(&self, app: &AppHandle, remove: bool) -> Result<HostStatus, String> {
    let state_dir = self.state_dir.clone();
    let observed = detected_status(state_dir.clone()).await?;
    if !(if remove {
      observed.external_remove_supported
    } else {
      observed.external_stop_supported
    }) {
      return Err(
        "Background hosting cannot be managed safely; refresh its status or stop unrecognized connectors manually"
          .into(),
      );
    }
    let path = state_dir.join("host.json");
    let profile = tokio::task::spawn_blocking(move || HostProfile::load(&path))
      .await
      .map_err(|_| "Host configuration task failed")??;
    let result = crate::external_host::manage(&state_dir, profile.as_ref(), remove).await;
    // Always publish observed partial progress, including a failed second stop
    // or removal. Never retain the old all-running view after one service stops.
    let mut status = detected_status(state_dir).await?;
    if let Err(error) = &result {
      status.error = Some(error.clone());
    }
    publish(app, &self.status, status.clone());
    result?;
    if status.background_services.has_loaded() {
      return Err("Background services are still loaded; refresh their status".into());
    }
    if remove && status.background_services.has_registered() {
      return Err("Background hosting registrations remain; refresh their status".into());
    }
    Ok(status)
  }
  /// Runtime administration is a host-local opt-in, independent of Hub trust.
  pub async fn rpc_runtime_access(&self) -> Result<RpcRuntimeAccess, String> {
    let directory = self.state_dir.clone();
    tokio::task::spawn_blocking(move || runtime_access(&directory))
      .await
      .map_err(|_| "Runtime access inspection failed")?
  }

  pub async fn set_rpc_runtime_access(&self, request: RpcRuntimeAccessRequest) -> Result<RpcRuntimeAccess, String> {
    let directory = self.state_dir.clone();
    tokio::task::spawn_blocking(move || {
      let current = runtime_access(&directory)?;
      if !current.available {
        return Err(current.reason.unwrap_or_else(|| "Configure hosting first".into()));
      }
      tokn_session_hub::onboarding::set_runtime_management_enabled(
        &directory.join("host-access.json"),
        request.enabled,
      )?;
      runtime_access(&directory)
    })
    .await
    .map_err(|_| "Runtime access update failed")?
  }

  pub async fn shutdown(&self, app: &AppHandle) {
    self.closed.store(true, Ordering::Release);
    self.closing.cancel();
    let _ = self.stop(app).await;
  }
}
fn runtime_access(directory: &std::path::Path) -> Result<RpcRuntimeAccess, String> {
  let Some(profile) = HostProfile::load(&directory.join("host.json"))? else {
    return Ok(RpcRuntimeAccess {
      available: false,
      enabled: false,
      reason: Some("Set up Host this computer before enabling remote runtime management".into()),
    });
  };
  Ok(RpcRuntimeAccess {
    available: true,
    enabled: tokn_session_hub::onboarding::runtime_management_enabled(&directory.join("host-access.json"))?,
    reason: (!profile.allow_control)
      .then(|| "Enable agent input in hosting settings to allow remote runtime management".into()),
  })
}

fn update_status(app: &AppHandle, state: &Mutex<HostStatus>, change: impl FnOnce(&mut HostStatus)) -> HostStatus {
  let mut status = state.lock().unwrap();
  change(&mut status);
  let _ = app.emit("local-host-status", &*status);
  crate::runtime_management::changed(app);
  status.clone()
}

fn publish(app: &AppHandle, state: &Mutex<HostStatus>, status: HostStatus) {
  update_status(app, state, |current| *current = status);
}

fn hosting_runtime(status: HostStatus, owned: Option<&RunningHost>) -> RuntimeInfo {
  let external = owned.is_none() && matches!(status.phase, HostPhase::External | HostPhase::Background);
  RuntimeInfo {
    runtime_id: "hosting".into(),
    instance_id: owned
      .map(|host| host.instance_id.clone())
      .unwrap_or_else(|| "hosting:stopped".into()),
    name: "Hub hosting".into(),
    kind: RuntimeKind::Hosting,
    execution_kind: if external {
      RuntimeExecutionKind::External
    } else {
      RuntimeExecutionKind::Embedded
    },
    ownership: if external {
      RuntimeOwnership::External
    } else {
      RuntimeOwnership::Viewer
    },
    status: serde_json::to_value(&status.phase)
      .ok()
      .and_then(|value| value.as_str().map(str::to_owned))
      .unwrap_or_else(|| "unavailable".into()),
    pid: owned.map(|_| std::process::id()),
    started_at_ms: owned.map(|host| host.started_at_ms),
    session_key: None,
    session_id: None,
    project_id: None,
    working_directory: None,
    endpoint: crate::runtime_management::public_endpoint(&status.hub_url),
    detail: Some(
      if owned.is_some() {
        "The Desktop Hub connector stops when you quit the app"
      } else if external {
        "Hosting is owned outside this viewer"
      } else {
        "Start hosting from Machines to create an app-owned runtime"
      }
      .into(),
    ),
    last_error: status.error,
    can_restart: owned.is_some_and(|host| host.configuration.is_some()),
    restart_disabled_reason: owned
      .is_none()
      .then(|| "No hosting runtime is owned by this viewer".into()),
  }
}

fn restart_configuration(host: &RunningHost, expected_instance_id: &str) -> Result<StartHostRequest, String> {
  if host.instance_id != expected_instance_id {
    return Err("Hosting instance changed; refresh runtimes before restarting".into());
  }
  host
    .configuration
    .clone()
    .ok_or_else(|| "Hosting cannot be restarted safely".into())
}

/// A stopped local connector can remain briefly registered at the Hub until
/// the remote socket task observes EOF. Only owned restart uses this handoff;
/// the normal start path still performs every competing-owner check.
async fn wait_for_host_offline<P, F>(
  mut probe: P,
  closing: &CancellationToken,
  timeout: Duration,
  poll_interval: Duration,
) -> Result<(), String>
where
  P: FnMut() -> F,
  F: Future<Output = Result<bool, String>>,
{
  let handoff = async {
    loop {
      if !probe().await? {
        return Ok::<(), String>(());
      }
      tokio::time::sleep(poll_interval).await;
    }
  };
  tokio::select! {
    biased;
    _ = closing.cancelled() => Err("App hosting is shutting down".into()),
    result = tokio::time::timeout(timeout, handoff) => result
      .map_err(|_| "The previous connector is still visible at the Hub; refresh hosting before retrying".to_string())?
      .map_err(|error| format!("Could not confirm the previous connector stopped: {error}")),
  }
}
async fn detected_status(path: PathBuf) -> Result<HostStatus, String> {
  let read_path = path.clone();
  let (mut status, profile, held) = tokio::task::spawn_blocking(move || {
    let path = read_path;
    let profile = HostProfile::load(&path.join("host.json"))?;
    let status = profile_status(&path, profile.as_ref())?;
    let held = HostLease::is_held(&path.join("host-enrollment.key"))?;
    Ok::<_, String>((status, profile, held))
  })
  .await
  .map_err(|_| "Host status task failed")??;
  status.background_services = crate::external_host::inspect(&path, profile.as_ref()).await?;
  status.external_stop_supported = status.background_services.stop_supported();
  status.external_remove_supported = status.background_services.remove_supported();
  if held || status.background_services.connector.loaded {
    status.phase = HostPhase::External;
  } else if status.background_services.api.loaded {
    status.phase = HostPhase::Background;
  } else if status.machine_address.is_some()
    && let Some(profile) = &profile
  {
    match host_setup::existing_host_online(profile).await {
      Ok(true) => status.phase = HostPhase::External,
      Ok(false) => {}
      Err(error) => {
        status.phase = HostPhase::Unavailable;
        status.error = Some(error);
      }
    }
  }
  // A manual/unknown connector may depend on the registered API. Do not
  // advertise a whole-unit stop that would leave that connector alive.
  if matches!(status.phase, HostPhase::External) && !status.background_services.connector.loaded {
    status.external_stop_supported = false;
    status.external_remove_supported = false;
  }
  if !status.background_services.has_loaded()
    && let Some(error) = status
      .background_services
      .api
      .error
      .as_ref()
      .or(status.background_services.connector.error.as_ref())
  {
    status.phase = HostPhase::Unavailable;
    status.error = Some(error.clone());
  }
  Ok(status)
}

#[cfg(test)]
fn saved_status(path: &std::path::Path) -> Result<HostStatus, String> {
  profile_status(path, HostProfile::load(&path.join("host.json"))?.as_ref())
}
fn profile_status(path: &std::path::Path, profile: Option<&HostProfile>) -> Result<HostStatus, String> {
  let Some(profile) = profile else {
    return Ok(HostStatus::default());
  };

  let machine_address = tokn_session_hub::private_host::saved_address(path, &profile.hub_url, &profile.host_id)?;
  let machine_name = match machine_address.as_deref() {
    Some(address) => tokn_hub_client_core::address::parse_machine_address(address)?.to_owned(),
    None => host_setup::suggest_machine_name(&profile.name, &profile.host_id),
  };
  Ok(HostStatus {
    hub_url: profile.hub_url.clone(),
    name: profile.name.clone(),
    machine_address,
    machine_name: Some(machine_name),
    allow_control: profile.allow_control,
    ..HostStatus::default()
  })
}
#[cfg(test)]
mod tests {
  use super::*;

  #[tokio::test]
  async fn setup_cancellation_keeps_status_responsive_and_releases_admission() {
    let directory = tempfile::tempdir().unwrap();
    let host = LocalHost::new(directory.path().to_owned());
    let _operation = host.operation.lock().await;
    let setup = host.begin_setup().unwrap();
    assert!(host.begin_setup().is_err());
    host.status.lock().unwrap().phase = HostPhase::Registering;
    let status = tokio::time::timeout(Duration::from_millis(100), host.status())
      .await
      .unwrap()
      .unwrap();
    assert!(matches!(status.phase, HostPhase::Registering));
    let cancellation = setup.cancellation.clone();
    host.pending_setup.lock().unwrap().as_ref().unwrap().cancel();
    assert!(cancellation.is_cancelled());
    drop(setup);
    assert!(host.pending_setup.lock().unwrap().is_none());
    assert!(host.begin_setup().is_ok());
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
  }

  #[tokio::test]
  async fn runtime_access_inspection_requires_existing_host_setup() {
    let directory = tempfile::tempdir().unwrap();
    let host = LocalHost::new(directory.path().to_owned());
    let access = host.rpc_runtime_access().await.unwrap();
    assert!(!access.available);
    assert!(!access.enabled);
    assert!(
      host
        .set_rpc_runtime_access(RpcRuntimeAccessRequest { enabled: true })
        .await
        .is_err()
    );
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
  }

  fn setup(path: &std::path::Path) -> host_setup::PreparedHost {
    host_setup::prepare_host(HostOptions {
      hub: Some(url::Url::parse("https://hub.example").unwrap()),
      name: Some("Test machine".into()),
      viewer_url: None,
      state_dir: path.to_owned(),
      viewer_token: None,
      allow_control: Some(false),
      insecure_loopback: false,
      ice_servers: None,
    })
    .unwrap()
  }

  fn save_enrollment(path: &std::path::Path, profile: &HostProfile) {
    let identity = tokn_session_hub::secure::NoiseIdentity::load(&path.join("host-noise.key")).unwrap();
    tokn_session_hub::onboarding::save_configuration(
      &path.join("host-enrollment.json"),
      &serde_json::json!({
        "hub_origin":tokn_session_hub::onboarding::canonical_hub(&profile.hub_url.parse().unwrap()).unwrap(),
        "host_id":profile.host_id,
        "host_public_key":identity.public_key(),
        "machine_address":"private:workstation",
      }),
    )
    .unwrap();
  }

  #[test]
  fn inspecting_unconfigured_host_does_not_create_state() {
    let directory = tempfile::tempdir().unwrap();
    assert!(saved_status(directory.path()).unwrap().machine_address.is_none());
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
  }

  #[tokio::test]
  async fn external_lock_is_detected_without_contacting_hub_or_changing_state() {
    let directory = tempfile::tempdir().unwrap();
    setup(directory.path());
    let path = directory.path().join("host.json");
    let before = std::fs::read(&path).unwrap();
    let _lease = HostLease::acquire(&directory.path().join("host-enrollment.key")).unwrap();
    let status = detected_status(directory.path().to_owned()).await.unwrap();
    assert!(matches!(status.phase, HostPhase::External));
    assert!(status.error.is_none());
    assert_eq!(std::fs::read(&path).unwrap(), before);
  }
  #[tokio::test]
  async fn only_claimed_hosts_probe_the_secure_route_for_presence() {
    use axum::{Router, extract::WebSocketUpgrade, http::StatusCode, response::IntoResponse, routing::get};
    use std::sync::atomic::AtomicU8;
    let directory = tempfile::tempdir().unwrap();
    setup(directory.path());
    let path = directory.path().join("host.json");
    let mut profile = HostProfile::load(&path).unwrap().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    profile.hub_url = format!("http://{}", listener.local_addr().unwrap());
    profile.insecure_loopback = true;
    tokn_session_hub::onboarding::save_configuration(&path, &profile).unwrap();
    let mode = Arc::new(AtomicU8::new(1));
    let state = mode.clone();
    let router = Router::new().route(
      &format!("/hub/v1/secure/{}", profile.host_id),
      get(move |socket: WebSocketUpgrade| {
        let mode = state.load(Ordering::Acquire);
        async move {
          match mode {
            1 => socket.on_upgrade(|_socket| async {}).into_response(),
            0 => (
              StatusCode::BAD_GATEWAY,
              axum::Json(serde_json::json!({"error": "Host is offline"})),
            )
              .into_response(),
            _ => StatusCode::SERVICE_UNAVAILABLE.into_response(),
          }
        }
      }),
    );
    let task = tokio::spawn(async move {
      axum::serve(listener, router).await.unwrap();
    });
    let unclaimed = detected_status(directory.path().to_owned()).await.unwrap();
    assert!(matches!(unclaimed.phase, HostPhase::Stopped));
    assert!(unclaimed.machine_address.is_none());
    save_enrollment(directory.path(), &profile);
    let claimed = detected_status(directory.path().to_owned()).await.unwrap();
    assert_eq!(claimed.machine_address.as_deref(), Some("private:workstation"));
    assert!(matches!(claimed.phase, HostPhase::External));
    mode.store(0, Ordering::Release);
    assert!(matches!(
      detected_status(directory.path().to_owned()).await.unwrap().phase,
      HostPhase::Stopped
    ));
    mode.store(2, Ordering::Release);
    let unavailable = detected_status(directory.path().to_owned()).await.unwrap();
    assert!(matches!(unavailable.phase, HostPhase::Unavailable));
    assert!(unavailable.error.is_some());
    task.abort();
  }
  #[tokio::test]
  async fn unconfigured_status_inspection_does_not_create_state() {
    let directory = tempfile::tempdir().unwrap();
    let status = detected_status(directory.path().to_owned()).await.unwrap();
    assert!(matches!(status.phase, HostPhase::Stopped));
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
  }
  #[tokio::test]
  async fn unconfigured_runtime_inventory_is_read_only_and_cannot_restart() {
    let directory = tempfile::tempdir().unwrap();
    let local = LocalHost::new(directory.path().to_owned());
    let runtimes = local.runtime_inventory().await;
    assert_eq!(runtimes.len(), 1);
    assert_eq!(runtimes[0].runtime_id, "hosting");
    assert_eq!(runtimes[0].status, "stopped");
    assert!(!runtimes[0].can_restart);
    assert!(runtimes[0].endpoint.is_none());
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    assert!(local.operation.lock().await.is_none());
  }
  #[tokio::test]
  async fn restart_capability_requires_the_owned_instance_and_reuses_its_configuration() {
    let host = RunningHost {
      shutdown: CancellationToken::new(),
      task: tokio::spawn(std::future::pending()),
      instance_id: "owned-instance".into(),
      started_at_ms: 42,
      configuration: Some(StartHostRequest {
        enrollment_code: None,
        hub_url: "https://hub.example".into(),
        name: "Existing host".into(),
        allow_control: false,
        machine_name: None,
      }),
    };
    assert!(
      restart_configuration(&host, "stale-instance")
        .unwrap_err()
        .contains("instance changed")
    );
    let configuration = restart_configuration(&host, "owned-instance").unwrap();
    assert_eq!(configuration.hub_url, "https://hub.example");
    assert_eq!(configuration.name, "Existing host");
    assert!(!configuration.allow_control);
    let row = hosting_runtime(HostStatus::default(), Some(&host));
    assert_eq!(row.instance_id, "owned-instance");
    assert_eq!(row.started_at_ms, Some(42));
    assert!(row.can_restart);
    let external = hosting_runtime(
      HostStatus {
        phase: HostPhase::External,
        ..Default::default()
      },
      None,
    );
    assert_eq!(external.ownership, RuntimeOwnership::External);
    assert!(!external.can_restart);
    assert!(external.pid.is_none());
  }
  #[tokio::test]
  async fn owned_restart_handoff_waits_until_the_previous_connector_is_offline() {
    use std::sync::atomic::AtomicUsize;
    let calls = AtomicUsize::new(0);
    wait_for_host_offline(
      || std::future::ready(Ok(calls.fetch_add(1, Ordering::SeqCst) == 0)),
      &CancellationToken::new(),
      Duration::from_millis(200),
      Duration::from_millis(1),
    )
    .await
    .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2);
  }
  #[tokio::test]
  async fn owned_restart_handoff_rejects_a_connector_that_remains_online() {
    let error = wait_for_host_offline(
      || std::future::ready(Ok(true)),
      &CancellationToken::new(),
      Duration::from_millis(20),
      Duration::from_millis(1),
    )
    .await
    .unwrap_err();
    assert!(error.contains("still visible at the Hub"));
  }
  #[tokio::test]
  async fn owned_restart_handoff_propagates_probe_errors_without_treating_them_as_offline() {
    let error = wait_for_host_offline(
      || std::future::ready(Err("Hub unavailable".into())),
      &CancellationToken::new(),
      Duration::from_millis(200),
      Duration::from_millis(1),
    )
    .await
    .unwrap_err();
    assert!(error.contains("Hub unavailable"));
  }
  #[tokio::test]
  async fn owned_restart_handoff_cancels_an_in_flight_probe_when_the_app_closes() {
    let closing = CancellationToken::new();
    let entered = Arc::new(tokio::sync::Notify::new());
    let waiting = {
      let (closing, entered) = (closing.clone(), entered.clone());
      tokio::spawn(async move {
        wait_for_host_offline(
          || {
            entered.notify_one();
            std::future::pending::<Result<bool, String>>()
          },
          &closing,
          Duration::from_secs(60),
          Duration::from_millis(1),
        )
        .await
      })
    };
    entered.notified().await;
    closing.cancel();
    let error = tokio::time::timeout(Duration::from_secs(1), waiting)
      .await
      .unwrap()
      .unwrap()
      .unwrap_err();
    assert!(error.contains("shutting down"));
    assert!(
      wait_for_host_offline(
        || async { panic!("a closed app must not probe") },
        &closing,
        Duration::from_millis(200),
        Duration::from_millis(1),
      )
      .await
      .unwrap_err()
      .contains("shutting down")
    );
  }
  #[tokio::test]
  async fn stopping_owned_host_releases_its_port_and_process_lease() {
    let directory = tempfile::tempdir().unwrap();
    let key = directory.path().join("host-enrollment.key");
    assert!(!HostLease::is_held(&key).unwrap());
    let lease = HostLease::acquire(&key).unwrap();
    assert!(HostLease::is_held(&key).unwrap());
    assert!(HostLease::acquire(&key).is_err());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let shutdown = CancellationToken::new();
    let cancel = shutdown.clone();
    let task = tokio::spawn(async move {
      let _lease = lease;
      let _listener = listener;
      cancel.cancelled().await;
    });
    RunningHost {
      shutdown,
      task,
      instance_id: "test".into(),
      started_at_ms: 0,
      configuration: None,
    }
    .stop()
    .await;
    assert!(!HostLease::is_held(&key).unwrap());
    assert!(HostLease::acquire(&key).is_ok());
    assert!(tokio::net::TcpListener::bind(address).await.is_ok());
  }
}
