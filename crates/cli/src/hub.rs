//! Keep Hub profiles and QR rendering in the separately installed Hub CLI.
use std::{env, path::Path, process::Command};
use tokn_session_storage::find_executable;

pub fn qr(options: &[String]) -> Result<(), String> {
  let name = format!("tokn-session-hub{}", env::consts::EXE_SUFFIX);
  let hub = env::current_exe()
    .ok()
    .and_then(|exe| find_executable(&exe.with_file_name(&name), None))
    .or_else(|| find_executable(Path::new(&name), env::var_os("PATH").as_deref()))
    .ok_or("Install tokn-session-hub next to tokn-session or on PATH to display a Hub QR code")?;

  // Inherit the terminal so the renderer can choose the right contrast.
  let status = Command::new(hub)
    .arg("qr")
    .args(options)
    .status()
    .map_err(|error| format!("Could not start tokn-session-hub: {error}"))?;
  if !status.success() {
    // The Hub has already printed the diagnostic.
    std::process::exit(status.code().unwrap_or(1));
  }
  Ok(())
}
