use super::*;
use core_runtime::{
  CreateNativeSessionRequest, HistoryActivationError, NativeCreationError, RuntimeHandle, RuntimeOpenError,
};
use serde_json::Value;
use std::{collections::BTreeMap, ffi::OsString, path::Path, time::Duration};
use tokn_codex_adapter::{
  CodexAdapter, ManagedThreadConfig, ManagedThreadResumeError, ThreadResumeFailure, classify_thread_resume_failure,
};
use tokn_codex_protocol::rpc::{CodexDynamicTool, validate_codex_dynamic_tools};
use tokn_grok_protocol::subagents::GrokSubagent;
use tokn_interaction_core::creation::{ProviderCreationOptions, retained_native_input_guard};
use tokn_opencode_protocol::rpc::SessionToolDenials;
use tokn_session_tools::ToolLease;
use tokn_zcode_protocol::subagent_config::ZCodeSubagentConfiguration;

const CODEX_ARCHIVED: &str = "This Codex thread is archived. Unarchive it in Codex, then try again.";
const CODEX_ROLLOUT_NOT_FOUND: &str =
  "Codex could not find this thread in the selected runtime. Check that the runtime uses this thread's Codex home.";
const CODEX_PAGINATED_ROLLOUT_NOT_FOUND: &str = "Codex could not find this chat in the selected runtime. In Settings → Agent runtimes, use a Codex profile with this chat's original CODEX_HOME.";

#[derive(Clone)]
pub(super) enum Handle {
  Codex {
    adapter: Arc<CodexAdapter>,
    thread_settings: CodexThreadSettings,
    app_tools: Option<codex_app_tools::Store>,
  },
  Pi(Arc<tokn_pi_adapter::PiAdapter>),
  OpenCode(Arc<tokn_opencode_adapter::OpenCodeAdapter>),
  ZCode {
    adapter: Arc<tokn_zcode_adapter::ZCodeAdapter>,
    history_path: PathBuf,
    directory: PathBuf,
    configuration_directory: Option<PathBuf>,
  },
  Qoder {
    adapter: Arc<tokn_qoder_adapter::QoderAdapter>,
    history_root: PathBuf,
    directory: PathBuf,
  },
  Grok {
    adapter: Arc<tokn_grok_adapter::GrokAdapter>,
    history_root: PathBuf,
    directory: PathBuf,
    mcp_directory: Option<PathBuf>,
  },
  Dsh(Arc<tokn_dsh_adapter::DshAdapter>),
}

#[derive(Clone)]
pub(super) struct CodexThreadSettings {
  web_search_policy: CodexWebSearchPolicy,
  view_image_policy: CodexViewImagePolicy,
  mcp_servers: Arc<BTreeMap<String, Value>>,
}

impl CodexThreadSettings {
  fn config(&self) -> ManagedThreadConfig<'_> {
    ManagedThreadConfig {
      web_search_policy: self.web_search_policy,
      view_image_policy: self.view_image_policy,
      mcp_servers: Some(&self.mcp_servers),
      dynamic_tools: None,
      dynamic_tools_history: None,
    }
  }
}

struct InstalledHandle {
  handle: Handle,
  _lease: Arc<ToolLease>,
}

pub(super) fn concrete_handle(handle: &dyn RuntimeHandle) -> Option<&Handle> {
  let handle = handle as &dyn std::any::Any;
  handle.downcast_ref::<Handle>().or_else(|| {
    handle
      .downcast_ref::<InstalledHandle>()
      .map(|installed| &installed.handle)
  })
}

pub(super) fn zcode_adapter(handle: &dyn RuntimeHandle) -> Result<&tokn_zcode_adapter::ZCodeAdapter, InteractionError> {
  match concrete_handle(handle) {
    Some(Handle::ZCode { adapter, .. }) => Ok(adapter),
    _ => Err(InteractionError::unsupported(
      "The runtime cannot manage ZCode subagent settings",
    )),
  }
}

impl RuntimeHandle for InstalledHandle {
  fn adapter(&self) -> Arc<dyn InteractionAdapter> {
    self.handle.adapter()
  }

  fn reconcile_recovered_session<'a>(
    &'a self,
    binding: &'a core_runtime::SessionBinding,
  ) -> AdapterFuture<'a, Result<(), InteractionError>> {
    self.handle.reconcile_recovered_session(binding)
  }

  fn verify_resident_session<'a>(
    &'a self,
    target: &'a SessionTarget,
  ) -> AdapterFuture<'a, Result<(), InteractionError>> {
    self.handle.verify_resident_session(target)
  }

  fn inspect_zcode_mcp_activation<'a>(
    &'a self,
    target: &'a SessionTarget,
  ) -> AdapterFuture<'a, Result<u64, InteractionError>> {
    self.handle.inspect_zcode_mcp_activation(target)
  }

  fn apply_zcode_mcp_configuration<'a>(
    &'a self,
    target: &'a SessionTarget,
    expected_generation: u64,
    servers: &'a [McpServer],
  ) -> AdapterFuture<'a, Result<u64, InteractionError>> {
    self
      .handle
      .apply_zcode_mcp_configuration(target, expected_generation, servers)
  }

  fn verify_native_input_guard<'a>(
    &'a self,
    native_id: &'a str,
    expected: &'a [u8; 32],
  ) -> AdapterFuture<'a, Result<(), InteractionError>> {
    self.handle.verify_native_input_guard(native_id, expected)
  }

  fn bind_native<'a>(&'a self, id: &'a str) -> AdapterFuture<'a, Result<(), String>> {
    RuntimeHandle::bind_native(&self.handle, id)
  }

  fn bind_history<'a>(&'a self, key: &'a str, id: &'a str) -> AdapterFuture<'a, Result<(), HistoryActivationError>> {
    self.handle.bind_history(key, id)
  }

  fn queue_after_writer_conflict<'a>(
    &'a self,
    conflict: core_runtime::WriterConflict,
    key: &'a str,
    native_id: &'a str,
    request_id: &'a str,
    text: &'a str,
  ) -> AdapterFuture<'a, Result<(), InteractionError>> {
    self
      .handle
      .queue_after_writer_conflict(conflict, key, native_id, request_id, text)
  }

  fn create_native<'a>(
    &'a self,
    request: &'a core_runtime::CreateNativeSessionRequest,
  ) -> AdapterFuture<'a, Result<core_runtime::NativeSessionDescriptor, NativeCreationError>> {
    self.handle.create_native(request)
  }
}
impl Handle {
  pub(super) fn adapter(&self) -> Arc<dyn InteractionAdapter> {
    match self {
      Self::Codex { adapter, .. } => adapter.clone(),
      Self::Pi(adapter) => adapter.clone(),
      Self::OpenCode(adapter) => adapter.clone(),
      Self::ZCode { adapter, .. } => adapter.clone(),
      Self::Qoder { adapter, .. } => adapter.clone(),
      Self::Grok { adapter, .. } => adapter.clone(),
      Self::Dsh(adapter) => adapter.clone(),
    }
  }
  pub(super) async fn bind_native(&self, id: &str) -> Result<(), String> {
    if let Self::Codex {
      adapter,
      thread_settings,
      app_tools,
    } = self
    {
      let authorization = read_codex_app_tools(app_tools.as_ref(), id)
        .await
        .map_err(HistoryActivationError::into_message)?;
      bind_codex(adapter, id, None, thread_settings.config(), authorization.as_ref())
        .await
        .map_err(HistoryActivationError::into_message)?;
    }
    Ok(())
  }
}

fn codex_resume_error(id: &str, error: &InteractionError) -> HistoryActivationError {
  if error.kind == ErrorKind::Unsupported {
    // The adapter rejects an unsupported policy before sending a resume.
    return HistoryActivationError::NotActivated(error.message.clone());
  }
  match classify_thread_resume_failure(id, error) {
    ThreadResumeFailure::Archived => HistoryActivationError::NotActivated(CODEX_ARCHIVED.into()),
    ThreadResumeFailure::RolloutNotFound => HistoryActivationError::NotActivated(CODEX_ROLLOUT_NOT_FOUND.into()),
    ThreadResumeFailure::ActiveWriter => HistoryActivationError::ExternalWriter(
      "This thread already has an active Codex writer. Send plain text to queue it for that writer.".into(),
    ),
    ThreadResumeFailure::Other => {
      let message = match error.kind {
        ErrorKind::Unavailable => {
          "The Codex runtime became unavailable while opening this thread. Reconnect it and try again."
        }
        ErrorKind::Uncertain => {
          "Codex did not confirm it opened the selected thread. Reconnect the runtime before retrying."
        }
        _ => {
          "Codex rejected this thread before message delivery. Check that it opens in Codex and uses the selected runtime's Codex home."
        }
      };
      HistoryActivationError::Unconfirmed(message.into())
    }
  }
}

async fn read_codex_app_tools(
  store: Option<&codex_app_tools::Store>,
  native_id: &str,
) -> Result<Option<codex_app_tools::Authorization>, HistoryActivationError> {
  let Some(store) = store.cloned() else { return Ok(None) };
  let native_id = native_id.to_owned();
  tokio::task::spawn_blocking(move || store.read(&native_id))
    .await
    .map_err(|_| HistoryActivationError::NotActivated("Could not read private Codex app tool authorization".into()))?
    .map_err(HistoryActivationError::NotActivated)
}

async fn bind_codex<'a>(
  adapter: &CodexAdapter,
  id: &str,
  history_key: Option<&str>,
  managed: ManagedThreadConfig<'a>,
  app_tools: Option<&'a codex_app_tools::Authorization>,
) -> Result<(), HistoryActivationError> {
  let needs_cwd = adapter.has_managed_subagents()
    || managed.mcp_servers.is_some_and(|servers| !servers.is_empty())
    || app_tools.is_some();
  if app_tools.is_some() && (history_key.is_none() || adapter.descriptor().ownership != Ownership::Managed) {
    return Err(HistoryActivationError::NotActivated(
      "Codex app tools require an exact verified history and managed runtime".into(),
    ));
  }
  let verified_history = if let Some(key) = history_key.filter(|_| needs_cwd) {
    let (history, cwd) = verified_codex_history(key, id, false)
      .await
      .map_err(HistoryActivationError::NotActivated)?;
    let cwd = cwd.ok_or_else(|| {
      HistoryActivationError::NotActivated("Could not verify the Codex thread working directory".into())
    })?;
    Some((history, cwd))
  } else {
    None
  };
  let verified_cwd = verified_history.as_ref().map(|(_, cwd)| cwd.as_path());
  let managed = if let (Some(authorization), Some((history, cwd))) = (app_tools, &verified_history) {
    ManagedThreadConfig {
      dynamic_tools: Some(
        authorization
          .tools_for(cwd, history)
          .map_err(HistoryActivationError::NotActivated)?,
      ),
      dynamic_tools_history: Some(history),
      ..managed
    }
  } else {
    managed
  };
  let error = match adapter
    .resume_thread_with_managed_config(id, verified_cwd, None, managed)
    .await
  {
    Ok(_) => return Ok(()),
    Err(ManagedThreadResumeError::NotActivated(error)) => {
      return Err(HistoryActivationError::NotActivated(error.message));
    }
    Err(ManagedThreadResumeError::Native(error)) => error,
  };
  if let Some(key) = history_key
    && adapter.descriptor().ownership == Ownership::Managed
    && classify_thread_resume_failure(id, &error) == ThreadResumeFailure::RolloutNotFound
  {
    // The native lookup definitively rejected this ID. A local app server may
    // recover a verified legacy rollout without selecting another runtime.
    let (path, rollout_cwd) = verified_codex_history(key, id, true)
      .await
      .map_err(HistoryActivationError::NotActivated)?;
    if needs_cwd && rollout_cwd.as_deref() != verified_cwd {
      return Err(HistoryActivationError::NotActivated(
        "The selected Codex history changed. Refresh the conversation.".into(),
      ));
    }
    let managed = if let Some(authorization) = app_tools {
      let cwd = rollout_cwd.as_deref().ok_or_else(|| {
        HistoryActivationError::NotActivated("Could not verify the Codex app tool working directory".into())
      })?;
      ManagedThreadConfig {
        dynamic_tools: Some(
          authorization
            .tools_for(cwd, &path)
            .map_err(HistoryActivationError::NotActivated)?,
        ),
        dynamic_tools_history: Some(&path),
        ..managed
      }
    } else {
      managed
    };
    let legacy_cwd = if managed.view_image_policy.is_inherited() {
      verified_cwd
    } else {
      rollout_cwd.as_deref()
    };
    adapter
      .resume_thread_with_managed_config(id, legacy_cwd, Some(&path), managed)
      .await
      .map_err(|error| match error {
        ManagedThreadResumeError::NotActivated(error) => HistoryActivationError::NotActivated(error.message),
        ManagedThreadResumeError::Native(error) => codex_resume_error(id, &error),
      })?;
    return Ok(());
  }
  Err(codex_resume_error(id, &error))
}

async fn verified_codex_history(key: &str, id: &str, legacy_only: bool) -> Result<(PathBuf, Option<PathBuf>), String> {
  let locator = crate::model::decode_session_key(key).map_err(|_| "Could not verify the selected Codex history")?;
  if locator.provider != crate::model::ViewerProvider::Codex || locator.session_id != id {
    return Err("The selected history does not match the Codex thread".into());
  }
  tokio::task::spawn_blocking(move || {
    let path = tokn_session_codex::resolve_rollout_path(&locator.source_path)
      .canonicalize()
      .map_err(|_| "The selected Codex history is unavailable. Refresh the conversation.")?;
    if path
      .ancestors()
      .any(|ancestor| ancestor.file_name().is_some_and(|name| name == "archived_sessions"))
    {
      return Err(CODEX_ARCHIVED);
    }
    if legacy_only && path.extension().is_none_or(|extension| extension != "jsonl") {
      return Err(CODEX_ROLLOUT_NOT_FOUND);
    }
    let header = tokn_session_codex::history_header(&path)
      .map_err(|_| "Could not verify the selected Codex history. Refresh the conversation.")?;
    let metadata = &header.native()["payload"];
    if metadata["id"].as_str() != Some(locator.session_id.as_str()) {
      return Err("The selected Codex history changed. Refresh the conversation.");
    }
    // Paginated histories use a thread store that resolves native IDs in
    // its own Codex home even when an explicit rollout path is supplied.
    if legacy_only {
      match &metadata["history_mode"] {
        Value::Null => {}
        Value::String(mode) if mode == "legacy" => {}
        Value::String(mode) if mode == "paginated" => return Err(CODEX_PAGINATED_ROLLOUT_NOT_FOUND),
        _ => return Err(CODEX_ROLLOUT_NOT_FOUND),
      }
    }
    let cwd = metadata["cwd"]
      .as_str()
      .map(PathBuf::from)
      .filter(|path| path.is_absolute());
    Ok((path, cwd))
  })
  .await
  .map_err(|_| "Could not verify the selected Codex history".to_owned())?
  .map_err(str::to_owned)
}

fn env(profile: &RpcResolvedProfile) -> BTreeMap<OsString, OsString> {
  profile
    .environment
    .iter()
    .map(|(key, value)| (key.into(), value.into()))
    .collect()
}
fn path(profile: &RpcResolvedProfile) -> Result<PathBuf, String> {
  profile
    .profile
    .executable
    .as_ref()
    .map(PathBuf::from)
    .ok_or_else(|| "Runtime executable is missing".into())
}
fn cwd(profile: &RpcResolvedProfile) -> Result<PathBuf, String> {
  profile
    .profile
    .working_directory
    .as_ref()
    .map(PathBuf::from)
    .ok_or_else(|| "Runtime working directory is missing".into())
}
fn endpoint(profile: &RpcResolvedProfile) -> Result<&str, String> {
  profile
    .profile
    .endpoint
    .as_deref()
    .ok_or_else(|| "Runtime endpoint is missing".into())
}
fn bearer(profile: &RpcResolvedProfile) -> Option<&str> {
  if let RpcCredentials::Bearer { token } = &profile.credentials {
    Some(token)
  } else {
    None
  }
}

enum LaunchPurpose {
  Runtime(Option<crate::CodexHumanCommandReviewer>),
  Metadata,
}

async fn open(
  id: &str,
  profile: &RpcResolvedProfile,
  purpose: LaunchPurpose,
  session_configuration_directory: Option<PathBuf>,
  grok_subagents: &[GrokSubagent],
) -> Result<Handle, RuntimeOpenError> {
  if profile.profile.provider == Provider::Grok {
    let grok_mcp_directory = session_configuration_directory.as_deref().map(session_mcp::directory);
    return open_grok(id, profile, grok_mcp_directory, grok_subagents).await;
  }
  if profile.profile.provider == Provider::Codex {
    let reviewer = match purpose {
      LaunchPurpose::Runtime(reviewer) => reviewer,
      LaunchPurpose::Metadata => None,
    };
    return open_codex(id, profile, reviewer, session_configuration_directory).await;
  }
  open_other_provider(
    id,
    profile,
    session_configuration_directory,
    matches!(purpose, LaunchPurpose::Metadata),
  )
  .await
  .map_err(RuntimeOpenError::unconfirmed)
}

async fn open_codex(
  id: &str,
  profile: &RpcResolvedProfile,
  reviewer: Option<crate::CodexHumanCommandReviewer>,
  session_configuration_directory: Option<PathBuf>,
) -> Result<Handle, RuntimeOpenError> {
  let has_roles = !profile.codex_subagents.is_empty();
  let has_view_image_policy = !profile.profile.codex_view_image_policy.is_inherited();
  if has_view_image_policy && profile.profile.mode != RpcRuntimeMode::Managed {
    return Err(RuntimeOpenError::not_started(
      "The Codex view_image policy requires a managed Codex runtime profile",
    ));
  }
  let preserves_cleanup = has_roles || has_view_image_policy;
  let preparation_error = |message| RuntimeOpenError {
    message,
    cleanup_confirmed: preserves_cleanup,
  };
  let options = tokn_codex_adapter::EndpointOptions::new(id);
  let adapter = if profile.profile.mode == RpcRuntimeMode::Managed {
    let launch = tokn_codex_adapter::LaunchOptions {
      executable: path(profile).map_err(preparation_error)?,
      working_directory: cwd(profile).map_err(preparation_error)?,
      arguments: profile.profile.arguments.iter().map(OsString::from).collect(),
      environment: env(profile),
    };
    CodexAdapter::spawn_with_subagents_and_cleanup(options, launch, reviewer, &profile.codex_subagents)
      .await
      .map_err(|error| RuntimeOpenError {
        message: error.error.to_string(),
        cleanup_confirmed: preserves_cleanup && error.cleanup_confirmed,
      })?
  } else if profile.profile.mode == RpcRuntimeMode::CodexDaemon {
    profile.validate_launch_ready().map_err(RuntimeOpenError::not_started)?;
    #[cfg(unix)]
    {
      CodexAdapter::connect_cli_daemon(
        options,
        &path(profile).map_err(RuntimeOpenError::not_started)?,
        &cwd(profile).map_err(RuntimeOpenError::not_started)?,
      )
      .await
      .map_err(|error| RuntimeOpenError::not_started(error.message))?
    }
    #[cfg(not(unix))]
    return Err(RuntimeOpenError::not_started(
      "The shared Codex daemon requires a Unix host",
    ));
  } else {
    if has_roles {
      return Err(RuntimeOpenError::not_started(
        "Managed Codex subagent roles require a locally managed app-server",
      ));
    }
    CodexAdapter::connect(
      options,
      endpoint(profile).map_err(RuntimeOpenError::unconfirmed)?,
      bearer(profile),
    )
    .await
    .map_err(|error| RuntimeOpenError::unconfirmed(error.to_string()))?
  };
  Ok(Handle::Codex {
    adapter: Arc::new(adapter),
    thread_settings: CodexThreadSettings {
      web_search_policy: profile.profile.codex_web_search_policy,
      view_image_policy: profile.profile.codex_view_image_policy,
      mcp_servers: Arc::new(profile.codex_mcp_servers.clone()),
    },
    app_tools: session_configuration_directory
      .map(|directory| codex_app_tools::Store::new(directory, profile.profile.profile_id.clone())),
  })
}

async fn open_other_provider(
  id: &str,
  profile: &RpcResolvedProfile,
  session_configuration_directory: Option<PathBuf>,
  metadata_only: bool,
) -> Result<Handle, String> {
  let owned = profile.profile.mode == RpcRuntimeMode::Managed;
  let result = match profile.profile.provider {
    Provider::Codex => unreachable!("Codex startup preserves managed role cleanup evidence"),
    Provider::Pi => tokn_pi_adapter::PiAdapter::spawn(
      tokn_pi_adapter::EndpointOptions::new(id),
      tokn_pi_adapter::LaunchOptions {
        executable: path(profile)?,
        working_directory: cwd(profile)?,
        arguments: profile.profile.arguments.iter().map(OsString::from).collect(),
        environment: env(profile),
        session_file: None,
      },
    )
    .await
    .map(|adapter| Handle::Pi(Arc::new(adapter))),
    Provider::OpenCode => {
      let adapter = if owned {
        tokn_opencode_adapter::OpenCodeAdapter::launch(tokn_opencode_adapter::LaunchOptions {
          runtime_id: id.into(),
          executable: path(profile)?,
          directory: cwd(profile)?.to_string_lossy().into(),
          port: 0,
          environment: profile.environment.clone(),
        })
        .await
      } else {
        tokn_opencode_adapter::OpenCodeAdapter::connect(tokn_opencode_adapter::ConnectionOptions {
          runtime_id: id.into(),
          endpoint: endpoint(profile)?.into(),
          directory: cwd(profile)?.to_string_lossy().into(),
          workspace_id: None,
          credentials: match &profile.credentials {
            RpcCredentials::Basic { username, password } => Some(tokn_opencode_adapter::Credentials {
              username: username.clone(),
              password: password.clone(),
            }),
            _ => None,
          },
        })
        .await
      };
      adapter.map(|adapter| Handle::OpenCode(Arc::new(adapter)))
    }
    Provider::ZCode => {
      if !owned {
        return Err("ZCode requires a managed stdio runtime".into());
      }
      let history_path = tokn_session_zcode::ZCodeSessionSource::new(None).database_path()?;
      let directory = cwd(profile)?;
      let options = tokn_zcode_adapter::LaunchOptions {
        runtime_id: id.into(),
        executable: path(profile)?,
        arguments: profile.profile.arguments.clone(),
        directory: directory.clone(),
        environment: profile.environment.clone(),
        history_path: history_path.clone(),
      };
      let adapter = if metadata_only {
        tokn_zcode_adapter::ZCodeAdapter::launch_for_metadata(options).await
      } else {
        tokn_zcode_adapter::ZCodeAdapter::launch(options).await
      };
      adapter.map(|adapter| Handle::ZCode {
        adapter: Arc::new(adapter),
        history_path,
        directory,
        configuration_directory: session_configuration_directory,
      })
    }
    Provider::Qoder => {
      if !owned {
        return Err("Qoder requires a managed ACP runtime".into());
      }
      let history_root = tokn_session_qoder::QoderSessionSource::new(None).session_root()?;
      let environment = qoder_environment(profile, &history_root)?;
      let directory = cwd(profile)?
        .canonicalize()
        .map_err(|_| "Qoder project folder is unavailable")?;
      tokn_qoder_adapter::QoderAdapter::launch(tokn_qoder_adapter::LaunchOptions {
        runtime_id: id.into(),
        executable: path(profile)?,
        arguments: profile.profile.arguments.clone(),
        directory: directory.clone(),
        environment,
      })
      .await
      .map(|adapter| Handle::Qoder {
        adapter: Arc::new(adapter),
        history_root,
        directory,
      })
    }
    Provider::Grok => unreachable!("Grok startup preserves its native cleanup result"),
    Provider::Dsh => {
      let adapter = if owned {
        let mut options = tokn_dsh_adapter::ManagedOptions::new(cwd(profile)?);
        options.program = path(profile)?;
        options.runtime_id = id.into();
        options.env = profile.environment.clone();
        tokn_dsh_adapter::DshAdapter::launch(options).await
      } else {
        let mut options = tokn_dsh_adapter::ApiProxyConfig::new(endpoint(profile)?);
        options.runtime_id = id.into();
        options.bearer_token = bearer(profile).map(str::to_owned);
        options.connect_timeout = Duration::from_secs(5);
        tokn_dsh_adapter::DshAdapter::attach(options).await
      };
      adapter.map(|adapter| Handle::Dsh(Arc::new(adapter)))
    }
  };
  result.map_err(|error| error.to_string())
}

async fn open_grok(
  id: &str,
  profile: &RpcResolvedProfile,
  mcp_directory: Option<PathBuf>,
  subagents: &[GrokSubagent],
) -> Result<Handle, RuntimeOpenError> {
  if profile.profile.mode != RpcRuntimeMode::Managed {
    return Err(RuntimeOpenError::not_started(
      "Grok Build requires a managed ACP runtime",
    ));
  }
  let history_root = tokn_session_grok::GrokSessionSource::new(None)
    .session_root()
    .map_err(RuntimeOpenError::not_started)?;
  let directory = cwd(profile)
    .map_err(RuntimeOpenError::not_started)?
    .canonicalize()
    .map_err(|_| RuntimeOpenError::not_started("Grok Build project folder is unavailable"))?;
  let home = history_root
    .parent()
    .filter(|path| path.is_absolute())
    .ok_or_else(|| RuntimeOpenError::not_started("Grok Build history needs an absolute home directory"))?;
  if let Some(configured) = profile.environment.get("GROK_HOME") {
    let configured = Path::new(configured);
    if !configured.is_absolute()
      || configured.canonicalize().unwrap_or_else(|_| configured.to_owned())
        != home.canonicalize().unwrap_or_else(|_| home.to_owned())
    {
      return Err(RuntimeOpenError::not_started(
        "This Grok Build runtime configuration uses a different history directory",
      ));
    }
  }
  let mut environment = profile.environment.clone();
  environment.insert(
    "GROK_HOME".into(),
    home
      .to_str()
      .ok_or_else(|| RuntimeOpenError::not_started("Grok Build home is not UTF-8"))?
      .into(),
  );
  let adapter = tokn_grok_adapter::GrokAdapter::launch_with_extensions_and_cleanup(
    tokn_grok_adapter::LaunchOptions {
      runtime_id: id.into(),
      executable: path(profile).map_err(RuntimeOpenError::not_started)?,
      arguments: profile.profile.arguments.clone(),
      directory: directory.clone(),
      environment,
    },
    profile.profile.grok_web_policy,
    subagents,
  )
  .await
  .map_err(|error| RuntimeOpenError {
    message: error.error.message,
    cleanup_confirmed: error.cleanup_confirmed,
  })?;
  Ok(Handle::Grok {
    adapter: Arc::new(adapter),
    history_root,
    directory,
    mcp_directory,
  })
}

async fn grok_attachment_configuration(
  key: &str,
  native_id: &str,
  history_root: &Path,
  directory: &Path,
  configuration_directory: Option<&Path>,
) -> Result<session_mcp::AttachmentConfiguration, String> {
  let locator = crate::model::decode_session_key(key)?;
  if locator.provider != crate::model::ViewerProvider::Grok || locator.session_id != native_id {
    return Err("The selected history does not match the Grok Build session".into());
  }
  let root = history_root.to_owned();
  let directory = directory.to_owned();
  let native_id = native_id.to_owned();
  let configuration = configuration_directory.map(Path::to_owned);
  tokio::task::spawn_blocking(move || {
    tokn_session_grok::verify_session_path(&root, &directory, &native_id, &locator.source_path)?;
    let Some(configuration) = configuration else {
      return Ok(session_mcp::AttachmentConfiguration::default());
    };
    let expected = tokn_session_grok::session_path(&root, &directory, &native_id)?;
    session_mcp::load(&configuration, &native_id, &expected)
  })
  .await
  .map_err(|_| "Could not verify Grok Build history".to_owned())?
}

fn qoder_environment(profile: &RpcResolvedProfile, history_root: &Path) -> Result<BTreeMap<String, String>, String> {
  if crate::rpc_profiles::qoder_storage_override(&profile.profile.arguments) {
    return Err("The host owns Qoder ACP, session, project and history options; --config-dir and session-control arguments are unavailable".into());
  }
  let config = history_root
    .parent()
    .filter(|path| path.is_absolute())
    .ok_or("Qoder history needs an absolute configuration directory")?;
  let expected = config.canonicalize().unwrap_or_else(|_| config.to_path_buf());
  if let Some(configured) = profile.environment.get("QODER_CONFIG_DIR") {
    let configured = PathBuf::from(configured);
    if !configured.is_absolute() || configured.canonicalize().unwrap_or(configured) != expected {
      return Err("This Qoder runtime configuration uses a different history directory".into());
    }
  }
  let mut environment = profile.environment.clone();
  environment.insert("QODER_CONFIG_DIR".into(), config.to_string_lossy().into_owned());
  Ok(environment)
}

fn qoder_history_path(root: &Path, directory: &Path, native_id: &str) -> Result<PathBuf, InteractionError> {
  if native_id.is_empty()
    || native_id.len() > 128
    || !native_id
      .bytes()
      .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
  {
    return Err(InteractionError::uncertain(
      "Qoder returned an invalid native session identity",
    ));
  }
  let directory = directory
    .to_str()
    .ok_or_else(|| InteractionError::invalid("Qoder project path must be valid UTF-8"))?;
  Ok(
    root
      .join(tokn_session_qoder::project_identifier(directory))
      .join(format!("{native_id}.jsonl")),
  )
}

fn verify_qoder_history(path: &Path, root: &Path, directory: &Path, native_id: &str) -> Result<(), String> {
  let root = root.canonicalize().map_err(|_| "Qoder history source is unavailable")?;
  let actual = path.canonicalize().map_err(|_| "Qoder history file is unavailable")?;
  let expected = qoder_history_path(&root, directory, native_id).map_err(|error| error.message)?;
  if actual != expected || !actual.starts_with(&root) {
    return Err("The Qoder runtime uses a different history source or project".into());
  }
  let header = tokn_session_qoder::read_session_header_exact(&actual, native_id)?;
  if header.parent_session_id.is_some()
    || header
      .cwd
      .as_deref()
      .and_then(|cwd| Path::new(cwd).canonicalize().ok())
      .as_deref()
      != Some(directory)
  {
    return Err("The Qoder history does not match its native root session and project".into());
  }
  Ok(())
}

fn verify_zcode_history_identity(
  key: &str,
  native_id: &str,
  history_path: &Path,
  directory: &Path,
) -> Result<zcode_session_identity::Identity, InteractionError> {
  let locator = crate::model::decode_session_key(key).map_err(InteractionError::invalid)?;
  if locator.provider != crate::model::ViewerProvider::ZCode || locator.session_id != native_id {
    return Err(InteractionError::invalid(
      "The selected history does not match the ZCode session",
    ));
  }
  let identity = zcode_session_identity::Identity::verified(native_id, &locator.source_path, directory)?;
  identity.verify_database(history_path)?;
  Ok(identity)
}

pub(super) fn redact_error(_error: &str, profile: &RpcResolvedProfile) -> String {
  // Native diagnostics can quote encoded credentials or inherited environment
  // values. A public error must not depend on matching literal secret strings.
  if profile.profile.mode == RpcRuntimeMode::CodexDaemon {
    return "Could not connect to the Codex CLI daemon. Check `codex app-server daemon start` on this host or choose a private managed Codex profile.".into();
  }
  format!(
    "Could not start or connect {:?}. Validate this host's executable, folder, endpoint, authentication, and agent configuration.",
    profile.profile.provider
  )
}

impl core_runtime::RuntimeHandle for Handle {
  fn queue_after_writer_conflict<'a>(
    &'a self,
    conflict: core_runtime::WriterConflict,
    key: &'a str,
    native_id: &'a str,
    request_id: &'a str,
    text: &'a str,
  ) -> AdapterFuture<'a, Result<(), InteractionError>> {
    Box::pin(async move {
      let Self::Codex {
        adapter,
        thread_settings,
        app_tools,
      } = self
      else {
        return Err(InteractionError::unsupported(
          "This runtime cannot queue for the existing writer",
        ));
      };
      if !adapter.is_local_app_server() {
        return Err(InteractionError::unsupported(
          "Queuing for another Codex writer requires a local CLI daemon or private process",
        ));
      }
      let authorization = read_codex_app_tools(app_tools.as_ref(), native_id)
        .await
        .map_err(|error| InteractionError::unavailable(error.into_message()))?;
      if authorization.is_some()
        || adapter.has_managed_subagents()
        || !thread_settings.web_search_policy.is_inherited()
        || !thread_settings.view_image_policy.is_inherited()
        || !thread_settings.mcp_servers.is_empty()
      {
        return Err(InteractionError::unsupported(
          "The existing Codex writer cannot use this Tokn runtime's thread settings",
        ));
      }
      let (history, _) = verified_codex_history(key, native_id, false)
        .await
        .map_err(InteractionError::unavailable)?;
      adapter
        .queue_after_writer_conflict(
          conflict,
          native_id,
          &history,
          request_id,
          &MessageInput {
            text: text.into(),
            ..Default::default()
          },
        )
        .await
    })
  }

  fn adapter(&self) -> Arc<dyn InteractionAdapter> {
    Handle::adapter(self)
  }

  fn reconcile_recovered_session<'a>(
    &'a self,
    binding: &'a core_runtime::SessionBinding,
  ) -> AdapterFuture<'a, Result<(), InteractionError>> {
    Box::pin(async move {
      let Self::ZCode {
        adapter,
        history_path,
        directory,
        configuration_directory: Some(storage),
      } = self
      else {
        return Ok(());
      };
      let native_id = binding
        .target
        .session_id
        .as_ref()
        .ok_or_else(|| InteractionError::invalid("ZCode recovery requires an exact native session"))?
        .clone();
      let key = binding.session_key.clone();
      let (history_path, directory, storage) = (history_path.clone(), directory.clone(), storage.clone());
      let saved = tokio::task::spawn_blocking(move || {
        let identity = verify_zcode_history_identity(&key, &native_id, &history_path, &directory)?;
        zcode_subagent_config::load(&storage, &identity)
      })
      .await
      .map_err(|_| InteractionError::unavailable("Could not read the saved ZCode subagent settings"))??;
      let inherited = saved.configuration == ZCodeSubagentConfiguration::Inherit;
      if saved.revision == 0 && inherited {
        return Ok(());
      }
      match adapter.publish_session_subagent_configuration(&binding.target, saved.revision, &saved.configuration) {
        Ok(_) => Ok(()),
        Err(error) if inherited && error.kind == ErrorKind::Unsupported => Ok(()),
        Err(error) => Err(error),
      }
    })
  }

  fn verify_resident_session<'a>(
    &'a self,
    target: &'a SessionTarget,
  ) -> AdapterFuture<'a, Result<(), InteractionError>> {
    Box::pin(async move {
      match self {
        Self::Codex { adapter, .. } => adapter.verify_resident_session(target).await,
        Self::ZCode { adapter, .. } => adapter.verify_resident_session(target).await,
        _ => Err(InteractionError::unsupported(
          "This runtime cannot verify a resident session after event overflow",
        )),
      }
    })
  }

  fn inspect_zcode_mcp_activation<'a>(
    &'a self,
    target: &'a SessionTarget,
  ) -> AdapterFuture<'a, Result<u64, InteractionError>> {
    Box::pin(async move {
      let Self::ZCode { adapter, .. } = self else {
        return Err(InteractionError::unsupported(
          "This runtime cannot inspect a ZCode MCP activation",
        ));
      };
      adapter.inspect_session_mcp_activation(target).await
    })
  }

  fn apply_zcode_mcp_configuration<'a>(
    &'a self,
    target: &'a SessionTarget,
    expected_generation: u64,
    servers: &'a [McpServer],
  ) -> AdapterFuture<'a, Result<u64, InteractionError>> {
    Box::pin(async move {
      let Self::ZCode { adapter, .. } = self else {
        return Err(InteractionError::unsupported(
          "This runtime cannot apply ZCode session MCP configuration",
        ));
      };
      adapter
        .apply_session_mcp_configuration(target, expected_generation, servers)
        .await
    })
  }

  fn verify_native_input_guard<'a>(
    &'a self,
    native_id: &'a str,
    expected: &'a [u8; 32],
  ) -> AdapterFuture<'a, Result<(), InteractionError>> {
    Box::pin(async move {
      let Self::OpenCode(adapter) = self else {
        return Err(InteractionError::unsupported(
          "This runtime cannot verify the saved OpenCode tool denials",
        ));
      };
      adapter.verify_session_tool_denials(native_id, expected).await
    })
  }

  fn create_native<'a>(
    &'a self,
    request: &'a core_runtime::CreateNativeSessionRequest,
  ) -> AdapterFuture<'a, Result<core_runtime::NativeSessionDescriptor, NativeCreationError>> {
    Box::pin(async move {
      if !request.initial_mcp_servers.is_empty() && !matches!(self, Self::Grok { .. } | Self::ZCode { .. }) {
        return Err(InteractionError::unsupported("This provider does not accept initial session MCP servers").into());
      }
      if request.provider_options.is_some()
        && !matches!(
          self,
          Self::Codex { .. } | Self::OpenCode(_) | Self::Grok { .. } | Self::ZCode { .. }
        )
      {
        return Err(InteractionError::unsupported("This provider does not accept session creation extensions").into());
      }
      let (native_id, working_directory, history_path) = match self {
        Self::Codex {
          adapter,
          thread_settings,
          app_tools,
        } => {
          let mut managed = thread_settings.config();
          let authorization = if let Some(options) = &request.provider_options {
            if adapter.descriptor().ownership != Ownership::Managed {
              return Err(InteractionError::unsupported("Codex app tools require a managed app-server").into());
            }
            let store = app_tools
              .clone()
              .ok_or_else(|| InteractionError::unavailable("Codex app tools require private daemon storage"))?;
            let tools: Vec<CodexDynamicTool> = options.decode()?;
            if tools.is_empty() {
              return Err(InteractionError::invalid("Codex app tools require at least one definition").into());
            }
            validate_codex_dynamic_tools(&tools).map_err(InteractionError::invalid)?;
            Some((store, tools))
          } else {
            None
          };
          managed.dynamic_tools = authorization.as_ref().map(|(_, tools)| tools.as_slice());
          let created = adapter
            .create_thread_with_managed_config(
              tokn_codex_adapter::ThreadOptions {
                cwd: Some(request.working_directory.clone()),
                model: request.model.as_ref().map(|model| model.model_id.clone()),
                model_provider: request.model.as_ref().and_then(|model| model.model_provider.clone()),
                ephemeral: Some(false),
                ..Default::default()
              },
              managed,
            )
            .await?;
          let native_id = created
            .target
            .session_id
            .ok_or_else(|| InteractionError::uncertain("Codex omitted the created thread ID"))?;
          if let Some((store, tools)) = authorization {
            let (id, cwd, history) = (
              native_id.clone(),
              created.working_directory.clone(),
              created.history_path.clone(),
            );
            let history = history
              .ok_or_else(|| InteractionError::uncertain("Codex omitted the app tool thread's history location"))?;
            let saved = tokio::task::spawn_blocking(move || store.save_initial(&id, &cwd, &history, tools)).await;
            if !matches!(saved, Ok(Ok(()))) {
              return Err(
                InteractionError::uncertain("Could not retain Codex app tool authorization before the first prompt")
                  .into(),
              );
            }
          }
          (native_id, created.working_directory, created.history_path)
        }
        Self::OpenCode(adapter) => {
          let id = request
            .native_id
            .as_deref()
            .ok_or_else(|| InteractionError::invalid("OpenCode creation requires a reserved ID"))
            .map_err(NativeCreationError::NotDispatched)?;
          let created = if let Some(options) = &request.provider_options {
            let denials: SessionToolDenials = options.decode().map_err(NativeCreationError::NotDispatched)?;
            if !denials.is_empty() {
              adapter
                .require_session_tool_denials()
                .map_err(NativeCreationError::NotDispatched)?;
            }
            adapter
              .create_session_with_id_and_tool_denials(id, None, request.model.clone(), &denials)
              .await?
          } else {
            adapter.create_session_with_id(id, None, request.model.clone()).await?
          };
          (
            created
              .target
              .session_id
              .ok_or_else(|| InteractionError::uncertain("OpenCode omitted the created session ID"))?,
            created.working_directory,
            None,
          )
        }
        Self::ZCode {
          adapter,
          history_path,
          directory,
          configuration_directory,
        } => {
          let id = request
            .native_id
            .as_deref()
            .ok_or_else(|| InteractionError::invalid("ZCode creation requires a reserved ID"))
            .map_err(NativeCreationError::NotDispatched)?;
          let subagents = request
            .provider_options
            .as_ref()
            .map(ProviderCreationOptions::decode::<ZCodeSubagentConfiguration>)
            .transpose()
            .map_err(NativeCreationError::NotDispatched)?
            .map(zcode_subagent_config::canonicalize)
            .transpose()
            .map_err(NativeCreationError::NotDispatched)?;
          let created = if request.initial_mcp_servers.is_empty() && subagents.is_none() {
            adapter.create_session_with_id(id, request.model.clone()).await?
          } else {
            if !request.initial_mcp_servers.is_empty() {
              validate_zcode_mcp_servers(&request.initial_mcp_servers).map_err(NativeCreationError::NotDispatched)?;
              adapter
                .require_session_mcp_replacement()
                .map_err(NativeCreationError::NotDispatched)?;
            }
            if subagents.is_some() {
              adapter
                .require_session_subagent_configuration()
                .map_err(NativeCreationError::NotDispatched)?;
            }
            let storage = configuration_directory
              .clone()
              .ok_or_else(|| {
                InteractionError::unavailable("ZCode session configuration requires private daemon storage")
              })
              .map_err(NativeCreationError::NotDispatched)?;
            let (native_id, database, cwd, runtime_cwd, servers, saved_subagents) = (
              id.to_owned(),
              history_path.clone(),
              request.working_directory.clone(),
              directory.clone(),
              request.initial_mcp_servers.clone(),
              subagents.clone(),
            );
            tokio::task::spawn_blocking(move || {
              let identity = zcode_session_identity::Identity::verified(&native_id, &database, &cwd)?;
              identity.verify_directory(&runtime_cwd)?;
              if !servers.is_empty() {
                zcode_session_mcp::save_initial(&storage, identity.clone(), servers)?;
              }
              if let Some(configuration) = saved_subagents {
                zcode_subagent_config::save_initial(&storage, identity, configuration)?;
              }
              Ok::<_, InteractionError>(())
            })
            .await
            .unwrap_or_else(|_| {
              Err(InteractionError::unavailable(
                "Could not save the initial ZCode session configuration",
              ))
            })
            .map_err(NativeCreationError::NotDispatched)?;
            adapter
              .create_session_with_id_and_extensions(
                id,
                request.model.clone(),
                &request.initial_mcp_servers,
                0,
                subagents.as_ref().unwrap_or(&ZCodeSubagentConfiguration::Inherit),
              )
              .await?
          };
          (
            created
              .target
              .session_id
              .ok_or_else(|| InteractionError::uncertain("ZCode omitted the created session ID"))?,
            created.working_directory,
            None,
          )
        }
        Self::Qoder {
          adapter, history_root, ..
        } => {
          let created = adapter.create_session(request.model.clone()).await?;
          let native_id = created
            .target
            .session_id
            .ok_or_else(|| InteractionError::uncertain("Qoder omitted the created session ID"))?;
          let history_path = qoder_history_path(history_root, &created.working_directory, &native_id)?;
          (native_id, created.working_directory, Some(history_path))
        }
        Self::Grok {
          adapter,
          history_root,
          mcp_directory,
          ..
        } => {
          let subagents: Vec<GrokSubagent> = request
            .provider_options
            .as_ref()
            .map(|options| options.decode())
            .transpose()?
            .unwrap_or_default();
          let config_directory = if request.initial_mcp_servers.is_empty() && subagents.is_empty() {
            None
          } else {
            Some(mcp_directory.clone().ok_or_else(|| {
              InteractionError::unavailable("Grok session extensions require a private daemon configuration directory")
            })?)
          };
          let created = adapter
            .create_session_with_extensions(request.model.clone(), &request.initial_mcp_servers, &subagents)
            .await?;
          let native_id = created
            .target
            .session_id
            .ok_or_else(|| InteractionError::uncertain("Grok Build omitted the created session ID"))?;
          let history_path = tokn_session_grok::session_path(history_root, &created.working_directory, &native_id)
            .map_err(|_| {
              InteractionError::uncertain("Grok Build returned a session outside the expected history layout")
            })?;
          if created.working_directory != request.working_directory {
            return Err(InteractionError::uncertain("Grok Build returned a session for a different project").into());
          }
          if let Some(configuration) = config_directory {
            let id = native_id.clone();
            let path = history_path.clone();
            let servers = request.initial_mcp_servers.clone();
            let saved = tokio::task::spawn_blocking(move || {
              session_mcp::save_initial(&configuration, &id, &path, servers, subagents)
            })
            .await;
            if !matches!(saved, Ok(Ok(()))) {
              return Err(InteractionError::uncertain(
                "Grok created a session but its private configuration could not be saved. Its first message was not sent.",
              ).into());
            }
          }
          (native_id, created.working_directory, Some(history_path))
        }
        Self::Dsh(adapter) => {
          if request.model.is_some() {
            return Err(InteractionError::unsupported("DSH uses its default model for new sessions").into());
          }
          let id = request
            .native_id
            .clone()
            .ok_or_else(|| InteractionError::invalid("DSH creation requires a reserved ID"))?;
          let created = adapter
            .create_session(tokn_dsh_adapter::CreateSessionOptions {
              session_id: id,
              working_directory: request.working_directory.clone(),
              agent_preset: None,
            })
            .await?;
          (
            created
              .target
              .session_id
              .ok_or_else(|| InteractionError::uncertain("DSH omitted the created session ID"))?,
            created.working_directory,
            None,
          )
        }
        Self::Pi(_) => {
          return Err(InteractionError::unsupported("Create Pi sessions through its managed-session driver").into());
        }
      };
      Ok(core_runtime::NativeSessionDescriptor {
        native_id,
        working_directory,
        history_path,
      })
    })
  }

  fn bind_native<'a>(&'a self, id: &'a str) -> AdapterFuture<'a, Result<(), String>> {
    Box::pin(Handle::bind_native(self, id))
  }

  fn bind_history<'a>(&'a self, key: &'a str, id: &'a str) -> AdapterFuture<'a, Result<(), HistoryActivationError>> {
    Box::pin(async move {
      if let Self::Codex {
        adapter,
        thread_settings,
        app_tools,
      } = self
      {
        let authorization = read_codex_app_tools(app_tools.as_ref(), id).await?;
        return bind_codex(adapter, id, Some(key), thread_settings.config(), authorization.as_ref()).await;
      }
      if let Self::Qoder {
        adapter,
        history_root,
        directory,
      } = self
      {
        let locator = crate::model::decode_session_key(key)?;
        if locator.provider != crate::model::ViewerProvider::Qoder || locator.session_id != id {
          return Err("The selected history does not match the Qoder session".into());
        }
        let root = history_root.clone();
        let directory = directory.clone();
        let native_id = id.to_owned();
        tokio::task::spawn_blocking(move || verify_qoder_history(&locator.source_path, &root, &directory, &native_id))
          .await
          .map_err(|_| "Could not verify Qoder history")??;
        adapter.resume_session(id).await.map_err(|error| error.message)?;
        return Ok(());
      }
      if let Self::Grok {
        adapter,
        history_root,
        directory,
        mcp_directory,
      } = self
      {
        let config = grok_attachment_configuration(key, id, history_root, directory, mcp_directory.as_deref())
          .await
          .map_err(HistoryActivationError::NotActivated)?;
        adapter
          .validate_startup_subagents(&config.subagents)
          .map_err(|error| HistoryActivationError::NotActivated(error.message))?;
        adapter
          .resume_session_with_extensions(id, config.servers.as_deref(), &config.subagents)
          .await
          .map_err(|error| HistoryActivationError::Unconfirmed(error.message))?;
        return Ok(());
      }
      let Self::ZCode {
        adapter,
        history_path,
        directory,
        configuration_directory,
      } = self
      else {
        return Handle::bind_native(self, id)
          .await
          .map_err(HistoryActivationError::Unconfirmed);
      };
      let (key, native_id) = (key.to_owned(), id.to_owned());
      let (history_path, directory, configuration_directory) =
        (history_path.clone(), directory.clone(), configuration_directory.clone());
      let (servers, subagents) = tokio::task::spawn_blocking(move || {
        let identity = verify_zcode_history_identity(&key, &native_id, &history_path, &directory)?;
        match configuration_directory {
          Some(storage) => Ok((
            zcode_session_mcp::load(&storage, &identity)?,
            zcode_subagent_config::load(&storage, &identity)?,
          )),
          None => Ok::<_, InteractionError>((Vec::new(), zcode_subagent_config::Saved::default())),
        }
      })
      .await
      .map_err(|_| HistoryActivationError::NotActivated("Could not verify the ZCode session configuration".into()))?
      .map_err(|error| HistoryActivationError::NotActivated(error.message))?;
      if servers.is_empty() && subagents.revision == 0 && subagents.configuration == ZCodeSubagentConfiguration::Inherit
      {
        adapter.resume_session(id).await.map_err(|error| error.message)?;
      } else {
        adapter
          .resume_session_with_extensions(id, &servers, subagents.revision, &subagents.configuration)
          .await
          .map_err(|error| {
            if error.kind == ErrorKind::Uncertain {
              HistoryActivationError::Unconfirmed(error.message)
            } else {
              HistoryActivationError::NotActivated(error.message)
            }
          })?;
      }
      Ok(())
    })
  }
}

impl Host {
  async fn open_installed(
    &self,
    runtime_id: &str,
    profile: &RpcResolvedProfile,
    purpose: LaunchPurpose,
    grok_subagents: Vec<GrokSubagent>,
  ) -> Result<Arc<dyn RuntimeHandle>, RuntimeOpenError> {
    let lease = match (&self.resolver.tool_store, profile.profile.mode) {
      (Some(store), RpcRuntimeMode::Managed | RpcRuntimeMode::CodexDaemon) => {
        let store = store.clone();
        let executable = path(profile).map_err(RuntimeOpenError::not_started)?;
        let tool = discovery::tool_id(profile.profile.provider);
        tokio::task::spawn_blocking(move || store.acquire(tool, &executable))
          .await
          .map_err(|_| RuntimeOpenError::not_started("Could not verify the selected tool installation"))?
          .map_err(RuntimeOpenError::not_started)?
      }
      _ => None,
    };
    let Some(lease) = lease.map(Arc::new) else {
      return open(
        runtime_id,
        profile,
        purpose,
        self.session_configuration_directory.clone(),
        &grok_subagents,
      )
      .await
      .map(|handle| Arc::new(handle) as Arc<dyn RuntimeHandle>);
    };

    let id = runtime_id.to_owned();
    let profile = profile.clone();
    let session_configuration_directory = self.session_configuration_directory.clone();
    let reservations = self.uncertain_tool_leases.clone();
    let (send, receive) = tokio::sync::oneshot::channel();
    let (accept, accepted) = tokio::sync::oneshot::channel();
    // A cancelled catalog request cannot release the binary before startup or
    // reaping completes. Keep ownership until the receiving task accepts it.
    tokio::spawn(async move {
      let retain = || {
        reservations
          .lock()
          .unwrap_or_else(|error| error.into_inner())
          .push(lease.clone());
      };
      match open(&id, &profile, purpose, session_configuration_directory, &grok_subagents).await {
        Ok(handle) => {
          let pinned = Arc::new(InstalledHandle {
            handle,
            _lease: lease.clone(),
          });
          if send.send(Ok(pinned.clone())).is_ok() && accepted.await.is_ok() {
            return;
          }
          if pinned.adapter().close().await.is_err() {
            retain();
          }
        }
        Err(error) => {
          if !error.cleanup_confirmed {
            retain();
          }
          let _ = send.send(Err(error));
        }
      }
    });
    let handle = receive
      .await
      .map_err(|_| RuntimeOpenError::unconfirmed("Tool runtime startup was interrupted"))??;
    let _ = accept.send(());
    Ok(handle)
  }
}

impl core_runtime::RuntimeHost for Host {
  type Profile = RpcResolvedProfile;

  fn resolve_profile(&self, profile_id: &str, revision: u64) -> Result<Self::Profile, String> {
    self.resolver.resolve_profile(profile_id, revision)
  }

  fn describe(&self, profile: &Self::Profile) -> core_runtime::ProfileDescriptor {
    core_runtime::ProfileDescriptor {
      profile_id: profile.profile.profile_id.clone(),
      revision: profile.revision,
      name: profile.profile.name.clone(),
      provider: profile.profile.provider,
      ownership: profile.profile.mode.ownership(),
    }
  }

  fn detach_on_disconnect(&self, profile: &Self::Profile) -> bool {
    profile.profile.provider == Provider::Codex && profile.profile.mode == RpcRuntimeMode::CodexDaemon
  }

  fn validate_launch_ready(&self, profile: &Self::Profile) -> Result<(), String> {
    profile.validate_launch_ready()
  }

  fn validate_creation_model(&self, profile: &Self::Profile, model: &ModelIdentity) -> Result<(), InteractionError> {
    match profile.profile.provider {
      Provider::Codex => Ok(()),
      Provider::OpenCode if model.model_provider.is_some() => Ok(()),
      Provider::OpenCode => Err(InteractionError::invalid(
        "OpenCode model selection requires its provider identity",
      )),
      Provider::ZCode if model.model_provider.is_some() => Ok(()),
      Provider::ZCode => Err(InteractionError::invalid(
        "ZCode model selection requires its provider identity",
      )),
      Provider::Qoder if model.model_provider.is_none() => Ok(()),
      Provider::Qoder => Err(InteractionError::invalid(
        "Qoder model selection uses its native model identity",
      )),
      Provider::Grok if model.model_provider.is_none() => Ok(()),
      Provider::Grok => Err(InteractionError::invalid(
        "Grok Build model selection uses its native model identity",
      )),
      _ => Err(InteractionError::unsupported(
        "This runtime uses its default model for new sessions",
      )),
    }
  }

  fn creation_launch_partition(
    &self,
    provider: Provider,
    request: &CreateNativeSessionRequest,
  ) -> Result<Option<ProviderCreationOptions>, InteractionError> {
    if matches!(provider, Provider::OpenCode | Provider::Codex) {
      // Native tool denials and app tools belong to individual threads in the shared server.
      return Ok(None);
    }
    if provider == Provider::ZCode {
      if request.provider_options.is_some() && self.session_configuration_directory.is_none() {
        return Err(InteractionError::unavailable(
          "ZCode subagent settings require a private daemon configuration directory",
        ));
      }
      return Ok(None);
    }
    if request.provider_options.is_some() && provider != Provider::Grok {
      return Err(InteractionError::unsupported(
        "This provider does not accept session launch options",
      ));
    }
    if request.provider_options.is_some() && self.session_configuration_directory.is_none() {
      return Err(InteractionError::unavailable(
        "Grok session extensions require a private daemon configuration directory",
      ));
    }
    Ok(request.provider_options.clone())
  }

  fn verify_session_input<'a>(
    &'a self,
    runtime: &'a core_runtime::RuntimeInfo,
    handle: &'a dyn RuntimeHandle,
    target: &'a SessionTarget,
    session_key: Option<&'a str>,
  ) -> AdapterFuture<'a, Result<(), InteractionError>> {
    Box::pin(async move {
      if runtime.provider != Provider::OpenCode {
        return Ok(());
      }
      let native_id = target
        .session_id
        .as_deref()
        .ok_or_else(|| InteractionError::invalid("OpenCode input requires an exact native session"))?;
      let guard = {
        let native_id = native_id.to_owned();
        let session_key = session_key.map(str::to_owned);
        let profile_id = runtime.profile_id.clone();
        let path = self.creation_path.clone();
        let creations = self.creations.upgrade();
        tokio::task::spawn_blocking(move || {
          if let Some(path) = path {
            retained_native_input_guard(
              &path,
              Provider::OpenCode,
              &native_id,
              session_key.as_deref(),
              &profile_id,
            )
          } else if let Some(manager) = creations.as_ref().and_then(|slot| slot.get()) {
            manager.as_ref().map_err(Clone::clone)?.retained_native_input_guard(
              Provider::OpenCode,
              &native_id,
              session_key.as_deref(),
              &profile_id,
            )
          } else {
            Ok(None)
          }
        })
        .await
        .map_err(|_| InteractionError::unavailable("Could not check the saved OpenCode tool denials"))?
        .map_err(InteractionError::unavailable)?
      };
      if let Some(expected) = guard {
        handle.verify_native_input_guard(native_id, &expected).await?;
      }
      Ok(())
    })
  }

  fn history_launch_partition<'a>(
    &'a self,
    key: &'a str,
    provider: Provider,
    native_id: &'a str,
    cwd: &'a Path,
  ) -> AdapterFuture<'a, Result<Option<ProviderCreationOptions>, String>> {
    Box::pin(async move {
      if provider != Provider::Grok {
        return Ok(None);
      }
      let root = tokn_session_grok::GrokSessionSource::new(None).session_root()?;
      let grok_mcp_directory = self
        .session_configuration_directory
        .as_deref()
        .map(session_mcp::directory);
      let config = grok_attachment_configuration(key, native_id, &root, cwd, grok_mcp_directory.as_deref()).await?;
      if config.subagents.is_empty() {
        return Ok(None);
      }
      // Session creation and the saved configuration both order definitions
      // by name, so equal sets choose the same process partition.
      ProviderCreationOptions::encode(&config.subagents)
        .map(Some)
        .map_err(|error| error.message)
    })
  }

  fn select_profile<'a>(
    &'a self,
    provider: Provider,
    cwd: &'a std::path::Path,
  ) -> AdapterFuture<'a, Result<(String, u64), String>> {
    Box::pin(async move {
      let resolver = self.resolver.clone();
      let cwd = cwd.to_path_buf();
      let plan = tokio::task::spawn_blocking(move || resolver.resolve_plan(provider, &cwd, None))
        .await
        .map_err(|_| "Could not resolve the local runtime")??;
      let selection = plan.shared_runtime_selection()?;
      Ok((selection.profile_id, selection.expected_revision))
    })
  }

  fn open<'a>(
    &'a self,
    runtime_id: &'a str,
    profile: &'a Self::Profile,
  ) -> AdapterFuture<'a, Result<Arc<dyn core_runtime::RuntimeHandle>, String>> {
    Box::pin(async move {
      self
        .open_installed(
          runtime_id,
          profile,
          LaunchPurpose::Runtime(self.codex_human_command_reviewer.clone()),
          Vec::new(),
        )
        .await
        .map_err(|error| error.message)
    })
  }

  fn open_metadata<'a>(
    &'a self,
    runtime_id: &'a str,
    profile: &'a Self::Profile,
  ) -> AdapterFuture<'a, Result<Arc<dyn core_runtime::RuntimeHandle>, String>> {
    Box::pin(async move {
      self
        .open_installed(runtime_id, profile, LaunchPurpose::Metadata, Vec::new())
        .await
        .map_err(|error| error.message)
    })
  }

  fn open_with_cleanup<'a>(
    &'a self,
    runtime_id: &'a str,
    profile: &'a Self::Profile,
    metadata_only: bool,
  ) -> AdapterFuture<'a, Result<Arc<dyn RuntimeHandle>, RuntimeOpenError>> {
    let purpose = if metadata_only {
      LaunchPurpose::Metadata
    } else {
      LaunchPurpose::Runtime(self.codex_human_command_reviewer.clone())
    };
    Box::pin(self.open_installed(runtime_id, profile, purpose, Vec::new()))
  }

  fn open_partitioned_with_cleanup<'a>(
    &'a self,
    runtime_id: &'a str,
    profile: &'a Self::Profile,
    partition: &'a ProviderCreationOptions,
  ) -> AdapterFuture<'a, Result<Arc<dyn RuntimeHandle>, RuntimeOpenError>> {
    Box::pin(async move {
      if profile.profile.provider != Provider::Grok || profile.profile.mode != RpcRuntimeMode::Managed {
        return Err(RuntimeOpenError::not_started(
          "This profile does not support session launch options",
        ));
      }
      let definitions: Vec<GrokSubagent> = partition
        .decode()
        .map_err(|error| RuntimeOpenError::not_started(error.message))?;
      if definitions.is_empty() {
        return Err(RuntimeOpenError::not_started(
          "A private Grok runtime requires subagent definitions",
        ));
      }
      self
        .open_installed(runtime_id, profile, LaunchPurpose::Runtime(None), definitions)
        .await
    })
  }

  fn redact_error(&self, error: &str, profile: &Self::Profile) -> String {
    redact_error(error, profile)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn profile(directory: &Path) -> RpcResolvedProfile {
    RpcResolvedProfile {
      revision: 1,
      profile: RpcRuntimeProfile {
        profile_id: uuid::Uuid::new_v4().to_string(),
        name: "Qoder fixture".into(),
        provider: Provider::Qoder,
        mode: RpcRuntimeMode::Managed,
        executable: Some("/fixture/qodercli".into()),
        arguments: Vec::new(),
        working_directory: Some(directory.to_string_lossy().into_owned()),
        endpoint: None,
        environment_keys: Vec::new(),
        credential_kind: None,
        grok_web_policy: GrokWebPolicy::Inherit,
        codex_web_search_policy: CodexWebSearchPolicy::Inherit,
        codex_view_image_policy: CodexViewImagePolicy::Inherit,
        codex_mcp_servers: Vec::new(),
        codex_subagent_names: Vec::new(),
        is_default: false,
      },
      environment: BTreeMap::new(),
      credentials: RpcCredentials::None,
      codex_mcp_servers: BTreeMap::new(),
      codex_subagents: Vec::new(),
    }
  }

  #[tokio::test]
  async fn codex_role_launch_preparation_leaves_no_unconfirmed_runtime() {
    let directory = tempfile::tempdir().unwrap();
    let mut profile = profile(directory.path());
    profile.profile.provider = Provider::Codex;
    profile.codex_subagents = vec![tokn_codex_protocol::rpc::CodexSubagent {
      name: "../invalid".into(),
      description: "Private fixture description".into(),
      developer_instructions: "Private fixture instructions".into(),
    }];
    let failure = open("fixture-runtime", &profile, LaunchPurpose::Runtime(None), None, &[])
      .await
      .err()
      .unwrap();
    assert!(failure.cleanup_confirmed);
    assert!(failure.message.contains("role names"));
    assert!(!failure.message.contains("Private fixture"));

    profile.codex_subagents.clear();
    profile.profile.executable = None;
    let inherited = open("fixture-runtime", &profile, LaunchPurpose::Runtime(None), None, &[])
      .await
      .err()
      .unwrap();
    assert!(!inherited.cleanup_confirmed);
  }

  #[tokio::test]
  async fn codex_view_image_policy_requires_owned_launch_and_preserves_cleanup() {
    let directory = tempfile::tempdir().unwrap();
    let mut profile = profile(directory.path());
    profile.profile.provider = Provider::Codex;
    profile.profile.codex_view_image_policy = CodexViewImagePolicy::Disabled;
    profile.profile.mode = RpcRuntimeMode::Attached;
    let attached = open("fixture-runtime", &profile, LaunchPurpose::Runtime(None), None, &[])
      .await
      .err()
      .unwrap();
    assert!(attached.cleanup_confirmed);
    assert!(attached.message.contains("requires a managed Codex runtime profile"));

    profile.profile.mode = RpcRuntimeMode::Managed;
    profile.profile.executable = None;
    let missing_launch_path = open("fixture-runtime", &profile, LaunchPurpose::Runtime(None), None, &[])
      .await
      .err()
      .unwrap();
    assert!(missing_launch_path.cleanup_confirmed);
  }

  #[test]
  fn qoder_launch_cannot_redirect_native_history_through_environment_or_arguments() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("config/projects");
    std::fs::create_dir_all(&root).unwrap();
    let mut profile = profile(directory.path());
    let environment = qoder_environment(&profile, &root).unwrap();
    assert_eq!(
      environment["QODER_CONFIG_DIR"],
      root.parent().unwrap().to_string_lossy()
    );
    profile.environment = environment;
    assert!(qoder_environment(&profile, &root).is_ok());
    for arguments in [
      vec!["--config-dir".into(), "/another/config".into()],
      vec!["--config-dir=/another/config".into()],
    ] {
      profile.profile.arguments = arguments;
      assert!(qoder_environment(&profile, &root).unwrap_err().contains("--config-dir"));
    }
    profile.profile.arguments.clear();
    for argument in [
      "--resume=other",
      "--continue",
      "--worktree",
      "--remote-session=other",
      "--session-id=other",
      "--acp=false",
      "-rfixture",
      "-p",
    ] {
      profile.profile.arguments = vec![argument.into()];
      assert!(qoder_environment(&profile, &root).is_err(), "{argument}");
    }
    profile.profile.arguments.clear();
    profile.environment.insert(
      "QODER_CONFIG_DIR".into(),
      directory.path().join("other").to_string_lossy().into_owned(),
    );
    assert!(
      qoder_environment(&profile, &root)
        .unwrap_err()
        .contains("different history")
    );
  }

  #[test]
  fn qoder_binding_requires_exact_root_transcript_identity_project_and_storage() {
    let directory = tempfile::tempdir().unwrap();
    let project = directory.path().join("project");
    std::fs::create_dir(&project).unwrap();
    let project = project.canonicalize().unwrap();
    let root = directory.path().join("config/projects");
    let id = "11111111-1111-4111-8111-111111111111";
    let history = qoder_history_path(&root, &project, id).unwrap();
    std::fs::create_dir_all(history.parent().unwrap()).unwrap();
    let rows = include_str!("../../tests/fixtures/qoder/root_session.jsonl")
      .lines()
      .map(|line| {
        let mut row: serde_json::Value = serde_json::from_str(line).unwrap();
        row["cwd"] = serde_json::json!(project);
        row.to_string()
      })
      .collect::<Vec<_>>()
      .join("\n")
      + "\n";
    std::fs::write(&history, &rows).unwrap();
    assert!(verify_qoder_history(&history, &root, &project, id).is_ok());
    assert!(verify_qoder_history(&history, &root, &project, "another-session").is_err());
    assert!(verify_qoder_history(&history, &root, directory.path(), id).is_err());
    let outside = directory.path().join(format!("{id}.jsonl"));
    std::fs::write(&outside, &rows).unwrap();
    assert!(verify_qoder_history(&outside, &root, &project, id).is_err());
    assert!(qoder_history_path(&root, &project, "../other").is_err());
    #[cfg(unix)]
    {
      std::fs::remove_file(&history).unwrap();
      std::os::unix::fs::symlink(&outside, &history).unwrap();
      assert!(verify_qoder_history(&history, &root, &project, id).is_err());
    }
  }
}
