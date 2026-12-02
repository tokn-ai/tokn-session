//! Local host software management. Mutations take a catalog ID and receipt,
//! never an executable path supplied by the client.
use tokn_session_tools::{InstallRequest, InstalledCopyRequest, ToolStore};

#[tauri::command]
pub async fn install_tool(request: InstallRequest) -> Result<(), String> {
  ToolStore::for_host()?.install(request.tool).await
}

#[tauri::command]
pub async fn update_tool(request: InstalledCopyRequest) -> Result<(), String> {
  request.update(&ToolStore::for_host()?).await
}

#[tauri::command]
pub async fn remove_tool(request: InstalledCopyRequest) -> Result<(), String> {
  tokio::task::spawn_blocking(move || request.remove(&ToolStore::for_host()?))
    .await
    .map_err(|_| "Tool removal worker stopped")?
}
