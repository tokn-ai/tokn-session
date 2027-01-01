//! Thin app bridge. The native client connects directly to Hub ciphertext routes.
use crate::native_remote::NativeRemote;
use serde_json::Value;
use tauri::{AppHandle, Emitter, State};
use tokn_hub_remote::{ClientStatus, ConnectionInfo, PresenceResult};

#[tauri::command(rename_all = "snake_case")]
pub async fn hub_client_status(state: State<'_, NativeRemote>, hub_url: String) -> Result<ClientStatus, String> {
  state.manager()?.status(&hub_url).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn hub_client_private(
  state: State<'_, NativeRemote>,
  hub_url: String,
  code: Option<String>,
  name: Option<String>,
  forget: Option<bool>,
) -> Result<tokn_hub_remote::PrivateAccess, String> {
  state
    .manager()?
    .private_access(&hub_url, code, name, forget.unwrap_or_default())
    .await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn hub_client_presence(
  state: State<'_, NativeRemote>,
  hub_url: String,
  host_ids: Vec<String>,
) -> Result<PresenceResult, String> {
  state.manager()?.presence(&hub_url, &host_ids).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn hub_client_open(
  app: AppHandle,
  state: State<'_, NativeRemote>,
  hub_url: String,
  host_id: String,
  host_public_key: Option<String>,
) -> Result<ConnectionInfo, String> {
  let sink = std::sync::Arc::new(move |event: &str, payload: Value| {
    #[cfg(desktop)]
    if matches!(event, "hub-client-runtime-changed" | "hub-client-transport") {
      crate::runtime_management::changed(&app);
    }
    let _ = app.emit(event, payload);
  });
  state
    .manager()?
    .open(&hub_url, &host_id, host_public_key.as_deref(), sink)
    .await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn hub_client_request(
  state: State<'_, NativeRemote>,
  connection_id: String,
  command: String,
  payload: Option<Value>,
) -> Result<Value, String> {
  state
    .manager()?
    .request(
      &connection_id,
      &command,
      payload.unwrap_or_else(|| serde_json::json!({})),
    )
    .await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn hub_client_listen(state: State<'_, NativeRemote>, connection_id: String) -> Result<(), String> {
  state.manager()?.listen(&connection_id).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn hub_client_close(state: State<'_, NativeRemote>, connection_id: String) -> Result<(), String> {
  state.manager()?.close(&connection_id).await;
  Ok(())
}
