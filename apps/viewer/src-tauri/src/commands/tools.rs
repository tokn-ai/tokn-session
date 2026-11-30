//! Local host software management. Mutations take a catalog ID and receipt,
//! never an executable path supplied by the client.
use tokn_session_tools::{InstallRequest, InstalledCopyRequest, ToolInventory, ToolStore, host_inventory};
use tokn_viewer_core::rpc_profiles::RpcProfileStore;

#[tauri::command]
pub async fn get_tool_inventory() -> Result<ToolInventory, String> {
  tokio::task::spawn_blocking(|| host_inventory(&RpcProfileStore::local_executables()?))
    .await
    .map_err(|_| "Tool inventory worker stopped")?
}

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
