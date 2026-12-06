mod commands;
mod device_preferences;
#[cfg(desktop)]
mod external_host;
#[cfg(desktop)]
mod hub_passkey;
#[cfg(all(desktop, any(target_os = "linux", target_os = "macos", windows)))]
mod human_command;
#[cfg(desktop)]
mod local_host;
#[cfg(desktop)]
mod local_viewer;
mod native_remote;
#[cfg(desktop)]
mod runtime_management;
#[cfg(desktop)]
mod ssh_viewer;
#[cfg(desktop)]
mod translation;
#[cfg(desktop)]
use tauri::Manager;
#[cfg(desktop)]
pub use tokn_session_relay::stdio as relay_child;
#[cfg(desktop)]
pub use tokn_viewer_core::{model, relay, service};

#[cfg(desktop)]
pub fn run() {
  let builder = tauri::Builder::default().plugin(tauri_plugin_opener::init());
  #[cfg(any(target_os = "macos", windows))]
  let builder = builder.plugin(tauri_plugin_dialog::init());
  builder
    .setup(|app| {
      app.manage(local_viewer::LocalViewer::default());
      let paths = tokn_session_storage::SessionPaths::discover()?;
      app.manage(local_host::LocalHost::unified(paths.clone()));
      app.manage(native_remote::NativeRemote::new(
        paths.clone(),
        app.path().app_config_dir()?.join("hub-client"),
      ));
      app.manage(commands::hub_account::DesktopHubAccount::new(
        app.path().app_config_dir()?.join("hub-client"),
      )?);
      app.manage(device_preferences::DevicePreferences::default());
      app.manage(hub_passkey::PasskeyCallbacks::default());
      app.manage(runtime_management::RuntimeRestartBroker::default());
      app.manage(ssh_viewer::SshConnections::default());
      app.manage(commands::dashboard::DashboardConnections::default());
      #[cfg(any(target_os = "linux", target_os = "macos", windows))]
      match human_command::listen(app.handle(), &paths) {
        Ok(guard) => {
          app.manage(guard);
        }
        Err(error) => eprintln!("Native Codex approval is unavailable: {error}"),
      }
      Ok(())
    })
    .invoke_handler(tauri::generate_handler![
      commands::local::initialize_local_viewer,
      commands::preferences::initialize_device_preferences,
      commands::preferences::write_viewer_preferences,
      commands::preferences::write_machine_preferences,
      commands::host::local_host_status,
      commands::host::local_host_start,
      commands::host::local_host_stop,
      commands::host::local_host_rename,
      commands::host::local_host_open_login,
      commands::host::local_host_stop_external,
      commands::host::local_host_remove_external,
      commands::host::local_host_pairing,
      commands::host::get_rpc_runtime_access,
      commands::host::set_rpc_runtime_access,
      commands::hub::hub_client_status,
      commands::hub::hub_client_resolve,
      commands::hub::hub_client_presence,
      commands::hub::hub_client_discover,
      commands::hub::hub_client_remember_metadata,
      commands::hub::hub_client_pair,
      commands::hub::hub_client_open,
      commands::hub::hub_client_request,
      commands::hub::hub_client_listen,
      commands::hub::hub_client_close,
      commands::hub::hub_client_forget,
      commands::hub::hub_client_auth_start,
      commands::hub::hub_client_auth_finish,
      commands::hub::hub_client_auth_cancel,
      commands::hub::hub_client_passkey_credential,
      commands::hub_account::hub_account_status,
      commands::hub_account::hub_account_machines,
      commands::hub_account::hub_account_login_start,
      commands::hub_account::hub_account_login_poll,
      commands::hub_account::hub_account_login_cancel,
      commands::hub_account::hub_account_login_open,
      commands::hub_account::hub_account_logout,
      commands::local::list_sessions,
      commands::local::open_session_list,
      commands::local::renew_session_lists,
      commands::local::release_session_list,
      commands::local::list_registered_projects,
      commands::dashboard::swarm_open,
      commands::dashboard::swarm_watch,
      commands::dashboard::dispatch::swarm_preview_dispatch,
      commands::dashboard::dispatch::swarm_confirm_dispatch,
      commands::dashboard::dispatch::swarm_dispatch_status,
      commands::dashboard::coordinator::swarm_private_coordinator,
      commands::dashboard::coordinator::swarm_preview_coordinator_start,
      commands::dashboard::coordinator::swarm_confirm_coordinator_start,
      commands::dashboard::coordinator::swarm_coordinator_start_status,
      commands::dashboard::coordinator::swarm_send_coordinator_task,
      commands::dashboard::coordinator::swarm_coordinator_task_status,
      commands::dashboard::coordinator::conversation::swarm_observe_coordinator_conversation,
      commands::dashboard::coordinator::conversation::swarm_cancel_coordinator_conversation_observation,
      commands::dashboard::coordinator::conversation::swarm_coordinator_interactions,
      commands::dashboard::coordinator::conversation::swarm_respond_coordinator_interaction,
      commands::dashboard::swarm_inspect_worktree,
      commands::dashboard::swarm_review_history,
      commands::dashboard::swarm_inspect_review,
      commands::dashboard::review_action::swarm_preview_review_action,
      commands::dashboard::review_action::swarm_confirm_review_action,
      commands::dashboard::review_action::swarm_review_action_status,
      commands::dashboard::integration_completion::swarm_preview_integration_completion,
      commands::dashboard::integration_completion::swarm_confirm_integration_completion,
      commands::dashboard::integration_completion::swarm_integration_completion_status,
      commands::dashboard::swarm_send_review_feedback,
      commands::dashboard::swarm_review_feedback_status,
      commands::dashboard::swarm_cancel_review_read,
      commands::dashboard::swarm_close,
      commands::local::get_session_creation_options,
      commands::local::list_session_creation_models,
      commands::local::register_project,
      commands::local::create_project_session,
      commands::local::get_managed_session,
      commands::local::stop_managed_session,
      commands::local::resume_managed_session,
      commands::local::respond_managed_session_dialog,
      commands::local::list_session_children,
      commands::local::subscribe_background_updates,
      commands::local::renew_background_subscriptions,
      commands::local::load_event_page,
      commands::local::open_session,
      commands::local::release_session,
      commands::local::load_session_details,
      commands::local::inspect_session_event,
      commands::local::renew_session_subscriptions,
      commands::local::update_session_view,
      commands::local::load_event_detail,
      commands::local::load_trajectory_event_page,
      commands::local::acknowledge_session_attention,
      commands::local::get_session_index_progress,
      commands::local::retry_session_index,
      commands::local::load_session_image,
      commands::local::upload_image_chunk,
      commands::local::release_image_upload,
      commands::local::get_session_model_status,
      commands::local::list_session_models,
      commands::local::get_session_input_status,
      commands::local::prepare_session_input_receipt,
      commands::local::submit_session_input,
      commands::local::lookup_session_input_receipt,
      commands::local::get_session_question_status,
      commands::local::submit_session_question_answers,
      commands::local::get_session_control,
      commands::local::list_session_interactions,
      commands::local::respond_session_interaction,
      commands::local::set_session_control,
      commands::local::cancel_session_turn,
      commands::local::get_relay_status,
      commands::local::get_machine_settings,
      commands::local::get_tool_inventory,
      commands::tools::install_tool,
      commands::tools::update_tool,
      commands::tools::remove_tool,
      commands::local::get_rpc_runtime_profiles,
      commands::local::validate_rpc_runtime_profile,
      commands::local::save_rpc_runtime_profile,
      commands::local::delete_rpc_runtime_profile,
      commands::local::list_rpc_runtimes,
      commands::local::start_rpc_runtime,
      commands::local::close_rpc_runtime,
      commands::local::restart_rpc_session_worker,
      commands::runtimes::list_viewer_runtimes,
      commands::runtimes::restart_viewer_runtime,
      ssh_viewer::ssh_viewer_supported,
      ssh_viewer::ssh_viewer_open,
      ssh_viewer::ssh_viewer_answer,
      ssh_viewer::ssh_viewer_request,
      ssh_viewer::ssh_viewer_listen,
      ssh_viewer::ssh_viewer_close,
      commands::local::configure_relay,
      commands::translation::get_translation_status,
      commands::translation::translate_text,
      commands::translation::cancel_translation,
      commands::translation::open_translation_settings,
    ])
    .on_window_event(|window, event| {
      if matches!(event, tauri::WindowEvent::Destroyed)
        && let Some(dashboard) = window.try_state::<commands::dashboard::DashboardConnections>()
      {
        dashboard.close_window(window.label());
      }
    })
    .build(tauri::generate_context!())
    .expect("error while building tokn session viewer")
    .run(|app, event| {
      if matches!(event, tauri::RunEvent::Exit) {
        app.state::<ssh_viewer::SshConnections>().shutdown();
        app.state::<commands::dashboard::DashboardConnections>().close_all();
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        if let Some(reviewer) = app.try_state::<human_command::DesktopReview>() {
          reviewer.close();
        }
        app.state::<runtime_management::RuntimeRestartBroker>().close();
        tauri::async_runtime::block_on(app.state::<local_host::LocalHost>().shutdown(app));
        tauri::async_runtime::block_on(app.state::<local_viewer::LocalViewer>().shutdown());
        tauri::async_runtime::block_on(app.state::<native_remote::NativeRemote>().shutdown());
        tauri::async_runtime::block_on(app.state::<hub_passkey::PasskeyCallbacks>().cancel_all());
        app.state::<commands::hub_account::DesktopHubAccount>().cancel();
      }
    });
}
