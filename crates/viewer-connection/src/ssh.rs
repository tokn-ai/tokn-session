use crate::askpass::Askpass;
use crate::http::{HttpViewer, VerifyError};
use crate::{SshPrompt, ViewerEvent, release, remote, validate_alias};
use serde_json::Value;
use std::{
  ffi::OsStr,
  fs::File,
  mem::MaybeUninit,
  os::{
    fd::AsRawFd,
    unix::fs::{FileTypeExt, MetadataExt},
  },
  path::{Path, PathBuf},
  process::{ExitStatus, Stdio},
  sync::{Arc, Mutex},
  time::Duration,
};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tokn_session_storage::viewer_host::{MAX_ENDPOINT_BYTES, ViewerHostEndpoint};

const MASTER_TIMEOUT: Duration = Duration::from_secs(15);
const INTERACTIVE_TIMEOUT: Duration = Duration::from_secs(180);
const TERMINAL_SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
const BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(35);
const FORWARD_TIMEOUT: Duration = Duration::from_secs(5);
const INSTALL_TIMEOUT: Duration = Duration::from_secs(180);
const STDERR_LIMIT: u64 = 8192;

#[derive(Clone)]
pub struct SshViewer(Arc<Inner>);

struct Inner {
  alias: String,
  instance_id: String,
  http: HttpViewer,
  closed: CancellationToken,
  tunnel: Mutex<Option<Tunnel>>,
}

impl SshViewer {
  /// Resolve the alias with OpenSSH, ensure a remote service, and authenticate
  /// the viewer endpoint before returning a usable connection.
  pub async fn connect(alias: &str) -> Result<Self, String> {
    validate_alias(alias)?;
    let ssh = OsStr::new("ssh");
    let mut tunnel = Tunnel::spawn(ssh, alias, private_socket_dir()?, Authentication::Batch)?;
    tunnel.wait_ready(MASTER_TIMEOUT).await?;
    Self::from_tunnel(alias, ssh, tunnel).await
  }

  /// Let OpenSSH use its normal terminal prompts when the caller has a TTY.
  pub async fn connect_terminal(alias: &str) -> Result<Self, String> {
    let Some(terminal) = ForegroundTerminal::open() else {
      return Self::connect(alias).await;
    };
    validate_alias(alias)?;
    let ssh = OsStr::new("ssh");
    let mut tunnel = Tunnel::spawn(ssh, alias, private_socket_dir()?, Authentication::Terminal)?;
    if let Err(error) = tunnel.wait_ready(INTERACTIVE_TIMEOUT).await {
      tunnel.cancel_terminal(&terminal).await;
      return Err(error);
    }
    Self::from_tunnel(alias, ssh, tunnel).await
  }

  pub async fn connect_with_prompt<F, R>(alias: &str, prompt: F) -> Result<Self, String>
  where
    F: Fn(SshPrompt) -> R + Send + Sync,
    R: Future<Output = Result<String, String>> + Send,
  {
    validate_alias(alias)?;
    let ssh = OsStr::new("ssh");
    let sockets = private_socket_dir()?;
    let askpass = Askpass::bind(sockets.path().join("ask"))?;
    let mut tunnel = Tunnel::spawn(ssh, alias, sockets, Authentication::Askpass(&askpass))?;
    tokio::select! {
      result = tunnel.wait_ready(INTERACTIVE_TIMEOUT) => result?,
      result = askpass.serve(prompt) => return Err(result.err().unwrap_or_else(|| "SSH authentication was interrupted".into())),
    }
    drop(askpass);
    Self::from_tunnel(alias, ssh, tunnel).await
  }

  async fn from_tunnel(alias: &str, ssh: &OsStr, tunnel: Tunnel) -> Result<Self, String> {
    Self::from_tunnel_with(alias, ssh, tunnel, |target| release::download(target)).await
  }

  async fn from_tunnel_with<F, R>(alias: &str, ssh: &OsStr, tunnel: Tunnel, download: F) -> Result<Self, String>
  where
    F: FnOnce(&'static str) -> R + Send,
    R: Future<Output = Result<release::DownloadedServer, String>> + Send,
  {
    // A running supervisor can belong to Desktop and have no separate
    // installed server binary. Check its authenticated identity first.
    if let Some(endpoint) = tunnel.registration(ssh, alias).await? {
      let socket = tunnel.forward(ssh, alias, endpoint.port, "run").await?;
      let http = HttpViewer::unix(&socket, &endpoint.token)?;
      match http.verify(&endpoint.instance_id).await {
        Ok(()) => return Ok(Self::connected(alias, tunnel, endpoint, http)),
        Err(error @ VerifyError::Incompatible { .. }) => return Err(error.to_string()),
        Err(VerifyError::Unavailable(_)) => tunnel.cancel_forward(ssh, alias, endpoint.port, "run").await?,
      }
    }
    let endpoint = tunnel.bootstrap(ssh, alias, download).await?;
    let socket = tunnel.forward(ssh, alias, endpoint.port, "api").await?;
    let http = HttpViewer::unix(&socket, &endpoint.token)?;
    http
      .verify(&endpoint.instance_id)
      .await
      .map_err(|error| error.to_string())?;
    Ok(Self::connected(alias, tunnel, endpoint, http))
  }

  fn connected(alias: &str, tunnel: Tunnel, endpoint: ViewerHostEndpoint, http: HttpViewer) -> Self {
    Self(Arc::new(Inner {
      alias: alias.to_owned(),
      instance_id: endpoint.instance_id,
      http,
      closed: CancellationToken::new(),
      tunnel: Mutex::new(Some(tunnel)),
    }))
  }

  pub fn alias(&self) -> &str {
    &self.0.alias
  }

  pub fn instance_id(&self) -> &str {
    &self.0.instance_id
  }

  pub async fn request(&self, command: &str, payload: Value) -> Result<Value, String> {
    tokio::select! {
      biased;
      _ = self.0.closed.cancelled() => Err("SSH connection closed".into()),
      result = self.0.http.request(command, payload) => result,
    }
  }

  /// Deliver one scoped SSE connection, beginning with `ready`. A lost
  /// stream returns an error. The connection owner can open a replacement and
  /// resynchronize state without replaying viewer commands.
  pub async fn subscribe(
    &self,
    subscription_prefix: &str,
    handler: impl FnMut(ViewerEvent) -> Result<(), String> + Send,
    cancel: CancellationToken,
  ) -> Result<(), String> {
    tokio::select! {
      biased;
      _ = self.0.closed.cancelled() => Ok(()),
      _ = cancel.cancelled() => Ok(()),
      result = self.0.http.subscribe(subscription_prefix, handler) => result,
    }
  }

  pub fn close(&self) {
    self.0.closed.cancel();
    let tunnel = self
      .0
      .tunnel
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner())
      .take();
    drop(tunnel);
  }
}

fn read_endpoint(bytes: &[u8]) -> Result<ViewerHostEndpoint, String> {
  let endpoint: ViewerHostEndpoint =
    serde_json::from_slice(bytes).map_err(|_| "The remote Tokn bootstrap returned an invalid endpoint")?;
  endpoint
    .validate()
    .map_err(|_| "The remote Tokn bootstrap returned an unsupported endpoint")?;
  Ok(endpoint)
}

enum BootstrapReply {
  Endpoint(ViewerHostEndpoint),
  Install(&'static str),
}

fn read_bootstrap_reply(bytes: &[u8]) -> Result<BootstrapReply, String> {
  match bytes.strip_prefix(b"install\n") {
    Some(platform) => remote::release_target(platform).map(BootstrapReply::Install),
    None => read_endpoint(bytes).map(BootstrapReply::Endpoint),
  }
}

struct Tunnel {
  child: Child,
  diagnostics: Option<JoinHandle<Result<Vec<u8>, String>>>,
  owns_process_group: bool,
  sockets: tempfile::TempDir,
}

enum Authentication<'a> {
  Batch,
  Terminal,
  Askpass(&'a Askpass),
}

struct ForegroundTerminal {
  tty: File,
  settings: libc::termios,
}

impl ForegroundTerminal {
  fn open() -> Option<Self> {
    let tty = File::open("/dev/tty").ok()?;
    let mut settings = MaybeUninit::uninit();
    let fd = tty.as_raw_fd();
    // Save the terminal modes before OpenSSH can switch off echo.
    unsafe {
      if libc::tcgetpgrp(fd) != libc::getpgrp() || libc::tcgetattr(fd, settings.as_mut_ptr()) != 0 {
        return None;
      }
      Some(Self {
        tty,
        settings: settings.assume_init(),
      })
    }
  }

  fn restore(&self) {
    let fd = self.tty.as_raw_fd();
    unsafe {
      if libc::tcgetpgrp(fd) == libc::getpgrp() {
        libc::tcsetattr(fd, libc::TCSAFLUSH, &self.settings);
      }
    }
  }
}

impl Tunnel {
  fn spawn(
    ssh: &OsStr,
    alias: &str,
    sockets: tempfile::TempDir,
    authentication: Authentication<'_>,
  ) -> Result<Self, String> {
    let control = sockets.path().join("ctl");
    let control_path = socket_path(&control)?;
    let mut command = ssh_command(ssh);
    // OpenSSH has to be in the terminal foreground group for readpassphrase
    // to read from the controlling terminal. Other masters own a group so
    // canceling a connection also stops any proxy or askpass children.
    let owns_process_group = !matches!(authentication, Authentication::Terminal);
    if owns_process_group {
      command.process_group(0);
    }
    match authentication {
      Authentication::Batch => {
        command.args(["-o", "BatchMode=yes"]);
      }
      Authentication::Terminal => {
        command.args(["-o", "BatchMode=no"]).stderr(Stdio::inherit());
      }
      Authentication::Askpass(askpass) => {
        command.args(["-o", "BatchMode=no"]);
        askpass.configure(&mut command);
      }
    }
    let mut child = command
      .args([
        "-M",
        "-N",
        "-T",
        "-o",
        "ClearAllForwardings=yes",
        "-S",
        control_path,
        "--",
        alias,
      ])
      .stdout(Stdio::null())
      .spawn()
      .map_err(|_| "Could not start OpenSSH. Install the system SSH client and try again.")?;
    let diagnostics = child
      .stderr
      .take()
      .map(|stderr| tokio::spawn(read_limited(stderr, STDERR_LIMIT)));
    Ok(Self {
      child,
      diagnostics,
      owns_process_group,
      sockets,
    })
  }

  async fn wait_ready(&mut self, timeout: Duration) -> Result<(), String> {
    tokio::time::timeout(timeout, self.poll_ready())
      .await
      .map_err(|_| "Timed out connecting to the SSH alias")?
  }

  async fn cancel_terminal(&mut self, terminal: &ForegroundTerminal) {
    if let Some(pid) = self.child.id().and_then(|pid| i32::try_from(pid).ok()) {
      // Give readpassphrase time to restore echo and OpenSSH time to close
      // any proxy child before falling back to a forced shutdown.
      unsafe { libc::kill(pid, libc::SIGTERM) };
      if !matches!(
        tokio::time::timeout(TERMINAL_SHUTDOWN_GRACE, self.child.wait()).await,
        Ok(Ok(_))
      ) {
        let _ = self.child.kill().await;
        terminal.restore();
      }
    }
  }

  async fn poll_ready(&mut self) -> Result<(), String> {
    let control = self.sockets.path().join("ctl");
    loop {
      if self
        .child
        .try_wait()
        .map_err(|_| "Could not inspect the OpenSSH process")?
        .is_some()
      {
        let diagnostics = if let Some(task) = &mut self.diagnostics {
          tokio::time::timeout(Duration::from_millis(250), task)
            .await
            .ok()
            .and_then(Result::ok)
            .and_then(Result::ok)
            .unwrap_or_default()
        } else {
          Vec::new()
        };
        return Err(ssh_failure(&diagnostics, "Could not open the SSH connection"));
      }
      if std::fs::symlink_metadata(&control).is_ok_and(|metadata| metadata.file_type().is_socket()) {
        return Ok(());
      }
      tokio::time::sleep(Duration::from_millis(25)).await;
    }
  }

  fn remote_command(&self, ssh: &OsStr, alias: &str, program: String) -> Result<Command, String> {
    let mut command = self.multiplex(ssh)?;
    command
      .args(["-T", "-o", "ClearAllForwardings=yes", "--", alias])
      .arg(program);
    Ok(command)
  }

  async fn registration(&self, ssh: &OsStr, alias: &str) -> Result<Option<ViewerHostEndpoint>, String> {
    let command = self.remote_command(ssh, alias, remote::registration())?;
    let reply = capture(command, FORWARD_TIMEOUT, MAX_ENDPOINT_BYTES).await?;
    if !reply.status.success() {
      return Err("Could not inspect the private Tokn service on the SSH host".into());
    }
    match reply.stdout.as_slice() {
      [] => Ok(None),
      bytes => read_endpoint(bytes).map(Some),
    }
  }

  async fn bootstrap<F, R>(&self, ssh: &OsStr, alias: &str, download: F) -> Result<ViewerHostEndpoint, String>
  where
    F: FnOnce(&'static str) -> R,
    R: Future<Output = Result<release::DownloadedServer, String>>,
  {
    let target = match self.bootstrap_once(ssh, alias).await? {
      BootstrapReply::Endpoint(endpoint) => return Ok(endpoint),
      BootstrapReply::Install(target) => target,
    };
    let server = download(target).await?;
    self.install(ssh, alias, server.path(), server.sha256()).await?;
    match self.bootstrap_once(ssh, alias).await? {
      BootstrapReply::Endpoint(endpoint) => Ok(endpoint),
      BootstrapReply::Install(_) => Err("The installed Tokn server could not run on the SSH host".into()),
    }
  }

  async fn bootstrap_once(&self, ssh: &OsStr, alias: &str) -> Result<BootstrapReply, String> {
    let command = self.remote_command(ssh, alias, remote::bootstrap())?;
    let reply = capture(command, BOOTSTRAP_TIMEOUT, MAX_ENDPOINT_BYTES).await?;
    if !reply.status.success() {
      return Err("The remote Tokn service could not start or report its running supervisor".into());
    }
    read_bootstrap_reply(&reply.stdout)
  }

  async fn install(&self, ssh: &OsStr, alias: &str, path: &Path, digest: &str) -> Result<(), String> {
    let mut command = self.remote_command(ssh, alias, remote::install(digest))?;
    let input = File::open(path).map_err(|_| "Could not open the verified Tokn server for upload")?;
    command.stdin(input);
    let reply = capture(command, INSTALL_TIMEOUT, MAX_ENDPOINT_BYTES).await?;
    match reply.status.code() {
      Some(0) => Ok(()),
      Some(71) => Err("The remote host needs sha256sum or shasum to verify the Tokn server".into()),
      Some(72) => Err("The remote account has a conflicting file in Tokn's SSH server directory".into()),
      Some(73) => Err("The uploaded Tokn server failed SHA-256 verification on the remote host".into()),
      _ => Err("Could not install Tokn in the remote account's private directory".into()),
    }
  }

  async fn forward(&self, ssh: &OsStr, alias: &str, port: u16, name: &str) -> Result<PathBuf, String> {
    let socket = self.sockets.path().join(name);
    self.change_forward(ssh, alias, port, &socket, "forward").await?;
    if !std::fs::symlink_metadata(&socket).is_ok_and(|metadata| metadata.file_type().is_socket()) {
      return Err("OpenSSH did not open the private viewer socket".into());
    }
    Ok(socket)
  }

  async fn cancel_forward(&self, ssh: &OsStr, alias: &str, port: u16, name: &str) -> Result<(), String> {
    self
      .change_forward(ssh, alias, port, &self.sockets.path().join(name), "cancel")
      .await
  }

  async fn change_forward(
    &self,
    ssh: &OsStr,
    alias: &str,
    port: u16,
    socket: &Path,
    operation: &str,
  ) -> Result<(), String> {
    let target = format!("{}:127.0.0.1:{port}", socket_path(socket)?);
    let mut command = self.multiplex(ssh)?;
    command.args([
      "-o",
      "ClearAllForwardings=no",
      "-o",
      "ExitOnForwardFailure=yes",
      "-O",
      operation,
      "-L",
      &target,
      "--",
      alias,
    ]);
    let reply = capture(command, FORWARD_TIMEOUT, MAX_ENDPOINT_BYTES).await?;
    if !reply.status.success() {
      return Err(ssh_failure(
        &reply.stderr,
        "Could not forward the private Tokn endpoint through SSH",
      ));
    }
    Ok(())
  }

  fn multiplex(&self, ssh: &OsStr) -> Result<Command, String> {
    let control = self.sockets.path().join("ctl");
    let mut command = ssh_command(ssh);
    // A second SSH session could connect to a different host if DNS or the
    // alias configuration changes. Fail closed if this master cannot be used.
    // The master already read SSH configuration. A fresh config read could
    // send unrelated LocalForward or RemoteForward entries to the master.
    command.args([
      "-o",
      "BatchMode=yes",
      "-F",
      "/dev/null",
      "-S",
      socket_path(&control)?,
      "-o",
      "ControlMaster=no",
      "-o",
      "ProxyCommand=false",
    ]);
    Ok(command)
  }
}

impl Drop for Tunnel {
  fn drop(&mut self) {
    if self.owns_process_group
      && let Some(pid) = self.child.id().and_then(|pid| i32::try_from(pid).ok())
    {
      // The unreaped child leads a process group created for this connection.
      // Stop helpers such as ProxyJump along with the master when closing it.
      unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
    if let Some(task) = &self.diagnostics {
      task.abort();
    }
  }
}

fn private_socket_dir() -> Result<tempfile::TempDir, String> {
  let root = std::env::temp_dir();
  let root = if socket_path(&root.join("tokn-ssh-XXXXXX/ctl")).is_ok() {
    root.as_path()
  } else {
    let short = Path::new("/tmp");
    if !short
      .metadata()
      .is_ok_and(|entry| entry.is_dir() && entry.uid() == 0 && entry.mode() & 0o1000 != 0)
    {
      return Err("The temporary directory path is not suitable for an OpenSSH control socket".into());
    }
    short
  };
  tempfile::Builder::new()
    .prefix("tokn-ssh-")
    .tempdir_in(root)
    .map_err(|_| "Could not create a private directory for the SSH connection".into())
}

fn socket_path(path: &Path) -> Result<&str, String> {
  if let Some(path) = path.to_str() {
    // OpenSSH appends its own suffix when creating a control socket. Leave
    // room under macOS's 104-byte Unix-domain socket path limit.
    if path.starts_with('/') && path.len() <= 80 && !path.contains([':', '%']) {
      return Ok(path);
    }
  }
  Err("The temporary directory path is not suitable for an OpenSSH control socket".into())
}

fn ssh_command(ssh: &OsStr) -> Command {
  let mut command = Command::new(ssh);
  command
    .args([
      "-o",
      "StrictHostKeyChecking=yes",
      "-o",
      "ForwardAgent=no",
      "-o",
      "ForwardX11=no",
      "-o",
      "PermitLocalCommand=no",
      "-o",
      "RemoteCommand=none",
      "-o",
      "ForkAfterAuthentication=no",
      "-o",
      "ControlPersist=no",
      "-o",
      "UpdateHostKeys=no",
      "-o",
      "ConnectTimeout=10",
      "-o",
      "ServerAliveInterval=15",
      "-o",
      "ServerAliveCountMax=2",
      "-o",
      "EscapeChar=none",
      "-o",
      "RequestTTY=no",
      "-o",
      "Tunnel=no",
      "-o",
      "StreamLocalBindUnlink=no",
      "-o",
      "StreamLocalBindMask=0177",
    ])
    .env_remove("SSH_ASKPASS")
    .env("SSH_ASKPASS_REQUIRE", "never")
    .kill_on_drop(true)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
  command
}

struct Output {
  status: ExitStatus,
  stdout: Vec<u8>,
  stderr: Vec<u8>,
}

async fn capture(mut command: Command, timeout: Duration, limit: u64) -> Result<Output, String> {
  let mut child = command.spawn().map_err(|_| "Could not start an OpenSSH channel")?;
  let stdout = child.stdout.take().ok_or("Could not capture OpenSSH output")?;
  let stderr = child.stderr.take().ok_or("Could not capture OpenSSH diagnostics")?;
  let (status, stdout, stderr) = tokio::time::timeout(timeout, async {
    tokio::try_join!(
      async { child.wait().await.map_err(|_| "Could not wait for OpenSSH".to_string()) },
      read_limited(stdout, limit),
      read_limited(stderr, STDERR_LIMIT),
    )
  })
  .await
  .map_err(|_| "An OpenSSH channel did not respond in time")??;
  Ok(Output { status, stdout, stderr })
}

async fn read_limited(reader: impl AsyncRead + Unpin, limit: u64) -> Result<Vec<u8>, String> {
  let mut bytes = Vec::new();
  reader
    .take(limit + 1)
    .read_to_end(&mut bytes)
    .await
    .map_err(|_| "Could not read OpenSSH output")?;
  if bytes.len() as u64 > limit {
    return Err("An OpenSSH channel exceeded its output limit".into());
  }
  Ok(bytes)
}

fn ssh_failure(stderr: &[u8], fallback: &str) -> String {
  let stderr = String::from_utf8_lossy(stderr);
  if stderr.contains("Host key verification failed") || stderr.contains("REMOTE HOST IDENTIFICATION HAS CHANGED") {
    "OpenSSH could not verify the host key. Review the SSH alias in your terminal before reconnecting.".into()
  } else if stderr.contains("Permission denied") {
    "OpenSSH rejected the login. Check the SSH alias and your credentials, then reconnect.".into()
  } else if stderr.contains("Could not resolve hostname") {
    "OpenSSH could not resolve the SSH alias".into()
  } else if stderr.contains("Connection refused") || stderr.contains("No route to host") {
    "OpenSSH could not reach the remote machine".into()
  } else {
    fallback.into()
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  #[tokio::test]
  #[ignore = "requires a disposable SSH host and a compatible server binary for that host"]
  async fn provisions_and_reuses_verified_server_over_openssh() {
    let alias = std::env::var("TOKN_TEST_SSH_ALIAS").unwrap();
    let binary = std::env::var_os("TOKN_TEST_SSH_SERVER").unwrap();
    validate_alias(&alias).unwrap();
    let ssh = OsStr::new("ssh");
    let mut tunnel = Tunnel::spawn(ssh, &alias, private_socket_dir().unwrap(), Authentication::Batch).unwrap();
    tunnel.wait_ready(MASTER_TIMEOUT).await.unwrap();
    let mut uploaded = false;
    let viewer = SshViewer::from_tunnel_with(&alias, ssh, tunnel, |_| {
      uploaded = true;
      std::future::ready(release::DownloadedServer::test_fixture(Path::new(&binary)))
    })
    .await
    .unwrap();
    assert!(
      uploaded,
      "the fixture must start without an installed or running server"
    );
    viewer.request("list_rpc_runtimes", json!({})).await.unwrap();
    let instance = viewer.instance_id().to_owned();
    viewer.close();
    let reopened = SshViewer::connect(&alias).await.unwrap();
    assert_eq!(reopened.instance_id(), instance);
    reopened.close();
  }

  #[test]
  fn remote_endpoint_shape_is_validated_without_echoing_secrets() {
    let mut response = json!({
      "version": 1,
      "port": 31337,
      "token": "x".repeat(43),
      "instance_id": "99cb5bf6-ba48-4581-be7b-85f7abfc2d42",
    });
    let valid = read_endpoint(response.to_string().as_bytes()).unwrap();
    assert_eq!(valid.port, 31337);
    response["port"] = json!(0);
    let secret = response["token"].as_str().unwrap();
    assert!(
      !read_endpoint(response.to_string().as_bytes())
        .err()
        .unwrap()
        .contains(secret)
    );
  }

  #[test]
  fn ssh_diagnostics_do_not_forward_untrusted_text() {
    let fallback = "Could not start the remote service";
    assert_eq!(ssh_failure(b"token: never-print-this", fallback), fallback);
    assert!(ssh_failure(b"Host key verification failed.", fallback).contains("host key"));
  }

  #[test]
  fn control_path_is_safe_to_use_as_an_openssh_argument() {
    assert!(socket_path(Path::new("/tmp/tokn-test/ctl")).is_ok());
    for path in ["relative/ctl", "/tmp/folder:name/ctl", "/tmp/%r/ctl"] {
      assert!(socket_path(Path::new(path)).is_err(), "{path}");
    }
  }
}
