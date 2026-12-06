// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
  tokn_viewer_connection::run_ssh_askpass_if_requested();
  #[cfg(desktop)]
  {
    tokn_session_viewer::relay_child::run_if_requested();
    if let Some(result) = tokn_coordinator::run_workspace_observer_if_requested() {
      if let Err(error) = result {
        eprintln!("Tokn worker observer could not run: {error}");
        std::process::exit(1);
      }
      return;
    }
    if let Some(result) = tokn_coordinator::run_workspace_coordinator_if_requested() {
      if let Err(error) = result {
        eprintln!("Tokn coordinator broker could not run: {error}");
        std::process::exit(1);
      }
      return;
    }
    if std::env::args_os().skip(1).eq(["daemon"]) {
      if let Err(error) = tauri::async_runtime::block_on(tokn_session_daemon::serve_from_desktop()) {
        eprintln!("Tokn daemon could not run: {error}");
        std::process::exit(1);
      }
      return;
    }
  }
  tokn_session_viewer::run()
}
