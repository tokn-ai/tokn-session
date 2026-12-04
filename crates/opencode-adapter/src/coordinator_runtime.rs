use std::{
  collections::BTreeMap,
  ffi::OsString,
  fs::{self, File},
  io::{self, Read},
  path::{Path, PathBuf},
  process::Stdio,
  time::Duration,
};

use serde_json::{Map, Value, json};
use tempfile::TempDir;
use tokn_interaction_core::InteractionError;
use tokn_opencode_protocol::rpc::Envelope;

use crate::{COORDINATOR_BRIDGE_ARG, COORDINATOR_BRIDGE_ENV, CoordinatorBridgeConfig, LaunchOptions, Transport};

pub(super) const VERSION: &str = "2.3.2";
const MAX_CONFIG_BYTES: usize = 128 * 1024;

pub(super) struct CoordinatorRuntime {
  pub(super) native_id: String,
  pub(super) agent: String,
  server: String,
  pub(super) environment: BTreeMap<OsString, OsString>,
  _private_home: TempDir,
}

impl CoordinatorRuntime {
  pub(super) fn prepare(
    options: &LaunchOptions,
    bridge: CoordinatorBridgeConfig,
    executable: &Path,
    database: &Path,
  ) -> Result<Self, InteractionError> {
    let id = bridge
      .native_id
      .strip_prefix("ses_")
      .and_then(|id| uuid::Uuid::parse_str(id).ok())
      .filter(|id| !id.is_nil() && format!("ses_{id}") == bridge.native_id)
      .ok_or_else(|| InteractionError::invalid("Invalid reserved OpenCode coordinator session"))?;
    bridge.endpoint.validate().map_err(InteractionError::invalid)?;
    if !options.executable.is_absolute()
      || !executable.is_absolute()
      || !executable.is_file()
      || !database.is_absolute()
    {
      return Err(InteractionError::invalid(
        "OpenCode coordinator tools require absolute native executable, bridge and history paths",
      ));
    }
    check_machine_config().map_err(|_| {
      InteractionError::unsupported("OpenCode coordinator tools cannot isolate the machine-wide configuration")
    })?;
    let configured = |key: &str| {
      options
        .environment
        .get(key)
        .map(OsString::from)
        .or_else(|| std::env::var_os(key))
        .filter(|value| !value.is_empty())
    };
    let home = configured("HOME")
      .or_else(|| configured("USERPROFILE"))
      .map(PathBuf::from);
    let config = configured("OPENCODE_CONFIG_DIR").map(PathBuf::from).or_else(|| {
      configured("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|path| path.join(".config")))
        .map(|path| path.join("opencode"))
    });
    let explicit = configured("OPENCODE_CONFIG").map(PathBuf::from);
    let inline = configured("OPENCODE_CONFIG_CONTENT");
    let mut model = model_config(config.as_deref(), explicit.as_deref(), inline.as_deref())
      .map_err(|_| InteractionError::invalid("Could not read safe OpenCode coordinator model settings"))?;
    let agent = format!("tokn_swarm_{}", id.simple());
    // OpenCode can persist native "always allow" for a concrete action across
    // server restarts. Give each connection its own tool action namespace.
    let server = format!("swarm_{}", uuid::Uuid::new_v4().simple());
    let config = configuration(&mut model, &agent, &server, executable, &bridge)?;

    let private_home = tempfile::Builder::new()
      .prefix("tokn-opencode-coordinator-")
      .tempdir()
      .map_err(|_| InteractionError::unavailable("Could not isolate OpenCode coordinator configuration"))?;
    let private_path = private_home.path();
    let mut environment: BTreeMap<OsString, OsString> = std::env::vars_os()
      .chain(
        options
          .environment
          .iter()
          .map(|(key, value)| (key.into(), value.into())),
      )
      .filter(|(key, _)| key.to_str().is_some_and(model_environment))
      .collect();
    // Keep native credentials and the standard history database available to
    // the same daemon history index while isolating settings and plugins.
    if let Some(data) = configured("XDG_DATA_HOME")
      .map(PathBuf::from)
      .or_else(|| home.map(|home| home.join(".local/share")))
      .filter(|path| path.is_absolute())
    {
      environment.insert("XDG_DATA_HOME".into(), data.into_os_string());
    }
    environment.extend([
      ("HOME".into(), private_path.as_os_str().into()),
      ("USERPROFILE".into(), private_path.as_os_str().into()),
      ("OPENCODE_TEST_HOME".into(), private_path.as_os_str().into()),
      (
        "XDG_CONFIG_HOME".into(),
        private_path.join("xdg-config").into_os_string(),
      ),
      ("XDG_CACHE_HOME".into(), private_path.join("cache").into_os_string()),
      ("XDG_STATE_HOME".into(), private_path.join("state").into_os_string()),
      (
        "OPENCODE_CONFIG_DIR".into(),
        private_path.join("config").into_os_string(),
      ),
      ("OPENCODE_CONFIG_CONTENT".into(), config.into()),
      ("OPENCODE_DB".into(), database.as_os_str().into()),
    ]);
    for key in [
      "OPENCODE_CONFIG_PROJECT_DISABLE",
      "OPENCODE_DISABLE_PROJECT_CONFIG",
      "OPENCODE_DISABLE_CLAUDE_CODE",
      "OPENCODE_DISABLE_AUTOUPDATE",
      "OPENCODE_FILEWATCHER_DISABLE",
    ] {
      environment.insert(key.into(), "1".into());
    }
    Ok(Self {
      native_id: bridge.native_id,
      agent,
      server,
      environment,
      _private_home: private_home,
    })
  }

  pub(super) fn working_directory(&self) -> &Path {
    self._private_home.path()
  }

  pub(super) async fn verify_tools(&self, transport: &Transport) -> Result<(), InteractionError> {
    use tokio::time::{sleep, timeout};

    timeout(Duration::from_secs(10), async {
      loop {
        let servers: Envelope<Vec<Value>> = transport.json(&["api", "mcp"]).await?;
        match servers.data.as_slice() {
          [server] if server["name"] == self.server && server["status"]["status"] == "connected" => return Ok(()),
          [server] if server["name"] == self.server && server["status"]["status"] == "pending" => {}
          [] => {}
          _ => {
            return Err(InteractionError::unavailable(
              "Could not verify the scoped OpenCode coordinator tool server",
            ));
          }
        }
        sleep(Duration::from_millis(100)).await;
      }
    })
    .await
    .map_err(|_| InteractionError::unavailable("The scoped OpenCode coordinator tool server did not connect"))?
  }

  pub(super) async fn verify_saved_permissions(&self, transport: &Transport) -> Result<(), InteractionError> {
    let saved: Envelope<Vec<Value>> = transport.json(&["api", "permission", "saved"]).await?;
    let prefix = format!("{}_", self.server);
    if saved.data.iter().any(|entry| {
      entry["action"]
        .as_str()
        .is_none_or(|action| saved_action_overlaps(action, &prefix))
    }) {
      return Err(InteractionError::unsupported(
        "A saved OpenCode permission could bypass the coordinator's per-use approval",
      ));
    }
    Ok(())
  }
}

fn saved_action_overlaps(action: &str, scoped_prefix: &str) -> bool {
  let action = action.to_ascii_lowercase();
  match action.find(['*', '?']) {
    Some(wildcard) => scoped_prefix.starts_with(&action[..wildcard]) || action[..wildcard].starts_with(scoped_prefix),
    None => action.starts_with(scoped_prefix),
  }
}

pub(super) async fn verify_binary(executable: &Path, runtime: &CoordinatorRuntime) -> Result<(), InteractionError> {
  let mut command = tokio::process::Command::new(executable);
  let mut child = command
    .arg("--version")
    .current_dir(runtime.working_directory())
    .env_clear()
    .envs(
      runtime
        .environment
        .iter()
        .filter(|(key, _)| matches!(key.to_str(), Some("PATH" | "HOME" | "USERPROFILE"))),
    )
    .stdin(Stdio::null())
    .stderr(Stdio::null())
    .stdout(Stdio::piped())
    .kill_on_drop(true)
    .spawn()
    .map_err(|_| InteractionError::unavailable("Could not verify the OpenCode coordinator executable"))?;
  use tokio::io::AsyncReadExt;
  let result = tokio::time::timeout(Duration::from_secs(5), async {
    let mut response = Vec::new();
    child.stdout.take()?.take(256).read_to_end(&mut response).await.ok()?;
    child.wait().await.ok()?.success().then_some(())?;
    let response = std::str::from_utf8(&response).ok()?.trim();
    let version = response.strip_prefix("opencode ").unwrap_or(response);
    (version.strip_prefix('v').unwrap_or(version) == VERSION).then_some(())
  })
  .await;
  if !matches!(result, Ok(Some(()))) {
    return Err(InteractionError::unsupported(
      "This OpenCode version has not been verified for scoped coordinator tools",
    ));
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use tokn_interaction_core::CoordinatorToolEndpoint;

  #[test]
  fn saved_approval_overlap_is_conservative_for_the_random_namespace() {
    let prefix = "swarm_c0ffee_";
    for pattern in ["*", "swar?", "swarm_*", "swarm_c0ffee_*", "swarm_c0ffee_route_peer"] {
      assert!(saved_action_overlaps(pattern, prefix), "{pattern}");
    }
    for pattern in ["swarm_route_peer", "swarm_beef_*", "shell", "read", "other_*"] {
      assert!(!saved_action_overlaps(pattern, prefix), "{pattern}");
    }
  }

  #[test]
  fn scoped_config_copies_model_settings_without_inherited_tools_or_permissions() {
    let mut models = Map::new();
    merge_model(
      &mut models,
      r#"{
        // Leave non-model settings out of the isolated runtime.
        "model": "local/fixture",
        "permission": {"*":"allow"},
        "mcp": {"unrelated":{"type":"local"}},
        "agents": {"unrelated":{"mode":"primary"}},
        "plugin": ["unrelated"],
        "provider": {"local":{"npm":"@ai-sdk/openai-compatible","options":{"baseURL":"https://model.invalid/v1/"}}},
      }"#,
    )
    .unwrap();
    let bridge = CoordinatorBridgeConfig {
      endpoint: CoordinatorToolEndpoint {
        port: 7,
        token: "a".repeat(64),
        certificate_der: vec![0x30, 0, 0, 0],
      },
      native_id: crate::new_session_id(),
    };
    let config: Value = serde_json::from_str(
      &configuration(&mut models, "test_agent", "swarm_fixture", Path::new("/tool"), &bridge).unwrap(),
    )
    .unwrap();
    assert_eq!(config["model"], "local/fixture");
    assert_eq!(
      config["provider"]["local"]["options"]["baseURL"],
      "https://model.invalid/v1/"
    );
    assert!(config.get("permission").is_none());
    assert!(config.get("plugin").is_none());
    assert!(config["agents"].get("unrelated").is_none());
    assert_eq!(config["mcp"]["servers"].as_object().unwrap().len(), 1);
    assert_eq!(config["permissions"][1]["action"], "swarm_fixture_*");
    assert_eq!(config["permissions"][1]["effect"], "ask");
    let record = &config["mcp"]["servers"]["swarm_fixture"];
    assert_eq!(record["command"], json!(["/tool", COORDINATOR_BRIDGE_ARG]));
    assert!(
      record["environment"][COORDINATOR_BRIDGE_ENV]
        .as_str()
        .unwrap()
        .contains(&bridge.native_id)
    );
    assert!(
      merge_model(
        &mut models,
        r#"{"providers":{"unsafe":{"package":"unverified-package"}}}"#
      )
      .is_err()
    );
    assert!(!model_environment("OPENCODE_CONFIG"));
    assert!(!model_environment("NODE_OPTIONS"));
    assert!(!model_environment(COORDINATOR_BRIDGE_ENV));
  }
}

fn configuration(
  model: &mut Map<String, Value>,
  agent: &str,
  server: &str,
  executable: &Path,
  bridge: &CoordinatorBridgeConfig,
) -> Result<String, InteractionError> {
  let executable = executable
    .to_str()
    .ok_or_else(|| InteractionError::invalid("The OpenCode coordinator bridge path must be UTF-8"))?;
  let bridge =
    serde_json::to_string(bridge).map_err(|_| InteractionError::invalid("Invalid OpenCode coordinator scope"))?;
  let permissions = json!([
    {"action": "*", "resource": "*", "effect": "deny"},
    {"action": format!("{server}_*"), "resource": "*", "effect": "ask"}
  ]);
  model.insert("default_agent".into(), json!(agent));
  model.insert(
    "agents".into(),
    json!({(agent): {"mode": "primary", "description": "Swarm project coordinator", "permissions": permissions}}),
  );
  model.insert("permissions".into(), permissions);
  model.insert(
    "policies".into(),
    json!([
      {"action": "plugin.use", "resource": "*", "effect": "deny"},
      {"action": "skill.use", "resource": "*", "effect": "deny"},
      {"action": "mcp.use", "resource": "*", "effect": "deny"},
      {"action": "mcp.use", "resource": server, "effect": "allow"}
    ]),
  );
  model.insert(
    "mcp".into(),
    json!({"servers":{(server):{
      "type":"local", "command":[executable, COORDINATOR_BRIDGE_ARG], "codemode":false,
      "environment":{(COORDINATOR_BRIDGE_ENV):bridge}
    }}}),
  );
  serde_json::to_string(&model).map_err(|_| InteractionError::invalid("Invalid isolated OpenCode configuration"))
}

fn model_environment(key: &str) -> bool {
  matches!(
    key,
    "PATH"
      | "SYSTEMROOT"
      | "SYSTEMDRIVE"
      | "LANG"
      | "LC_ALL"
      | "LC_CTYPE"
      | "SSL_CERT_FILE"
      | "SSL_CERT_DIR"
      | "HTTP_PROXY"
      | "HTTPS_PROXY"
      | "ALL_PROXY"
      | "NO_PROXY"
      | "http_proxy"
      | "https_proxy"
      | "all_proxy"
      | "no_proxy"
      | "OPENCODE_MODELS_PATH"
      | "OPENCODE_MODELS_URL"
      | "OPENCODE_DISABLE_MODELS_FETCH"
      | "AWS_PROFILE"
      | "AWS_REGION"
      | "AWS_DEFAULT_REGION"
      | "GOOGLE_APPLICATION_CREDENTIALS"
      | "GOOGLE_CLOUD_PROJECT"
  ) || key.ends_with("_API_KEY")
    || matches!(key, "AWS_ACCESS_KEY_ID" | "AWS_SECRET_ACCESS_KEY" | "AWS_SESSION_TOKEN")
}

fn model_config(
  directory: Option<&Path>,
  explicit: Option<&Path>,
  inline: Option<&std::ffi::OsStr>,
) -> io::Result<Map<String, Value>> {
  let mut model = Map::new();
  if let Some(directory) = directory {
    for name in ["opencode.json", "opencode.jsonc"] {
      let path = directory.join(name);
      if path.try_exists()? {
        merge_model(&mut model, &read_config(&path)?)?;
      }
    }
  }
  if let Some(path) = explicit {
    merge_model(&mut model, &read_config(path)?)?;
  }
  if let Some(text) = inline {
    let text = text
      .to_str()
      .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Non-UTF-8 model configuration"))?;
    merge_model(&mut model, text)?;
  }
  Ok(model)
}

fn read_config(path: &Path) -> io::Result<String> {
  if !path.is_absolute() || !path.is_file() {
    return Err(io::Error::new(
      io::ErrorKind::InvalidInput,
      "Invalid model configuration file",
    ));
  }
  let mut text = String::new();
  File::open(path)?
    .take((MAX_CONFIG_BYTES + 1) as u64)
    .read_to_string(&mut text)?;
  Ok(text)
}

fn merge_model(model: &mut Map<String, Value>, text: &str) -> io::Result<()> {
  if text.len() > MAX_CONFIG_BYTES {
    return Err(io::Error::new(
      io::ErrorKind::InvalidData,
      "Model configuration is too large",
    ));
  }
  let mut config: Map<String, Value> = serde_json::from_slice(&jsonc(text.as_bytes()))?;
  for key in ["model", "small_model", "enabled_providers", "disabled_providers"] {
    if let Some(value) = config.remove(key) {
      model.insert(key.into(), value);
    }
  }
  for key in ["provider", "providers"] {
    if let Some(providers) = config.remove(key) {
      let providers = providers
        .as_object()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Invalid model providers"))?;
      for settings in providers.values() {
        for key in ["npm", "package"] {
          if let Some(package) = settings.get(key)
            && !matches!(
              package.as_str(),
              Some(
                "@ai-sdk/openai-compatible"
                  | "@ai-sdk/openai"
                  | "@ai-sdk/anthropic"
                  | "@ai-sdk/google"
                  | "@opencode/ai/providers/openai-compatible"
              )
            )
          {
            return Err(io::Error::new(
              io::ErrorKind::InvalidData,
              "Unverified model provider package",
            ));
          }
        }
      }
      let merged = model
        .entry(key)
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .expect("only model provider objects are merged");
      merged.extend(providers.clone());
    }
  }
  Ok(())
}

fn jsonc(input: &[u8]) -> Vec<u8> {
  let mut output = Vec::with_capacity(input.len());
  let mut pos = 0;
  let mut trailing = None;
  while let Some(&byte) = input.get(pos) {
    match byte {
      b'"' => {
        trailing = None;
        let start = pos;
        pos += 1;
        while let Some(&byte) = input.get(pos) {
          pos += 1;
          match byte {
            b'"' => break,
            b'\\' if pos < input.len() => pos += 1,
            _ => {}
          }
        }
        output.extend_from_slice(&input[start..pos]);
        continue;
      }
      b'/' if input.get(pos + 1) == Some(&b'/') => {
        pos += 2;
        while input.get(pos).is_some_and(|&byte| byte != b'\n') {
          pos += 1;
        }
        output.push(b' ');
        continue;
      }
      b'/' if input.get(pos + 1) == Some(&b'*') => {
        if let Some(end) = input[pos + 2..].windows(2).position(|part| part == b"*/") {
          pos += end + 4;
          output.push(b' ');
          continue;
        }
      }
      b']' | b'}' => {
        if let Some(index) = trailing.take() {
          output[index] = b' ';
        }
      }
      b',' => trailing = Some(output.len()),
      _ if byte.is_ascii_whitespace() => {}
      _ => trailing = None,
    }
    output.push(byte);
    pos += 1;
  }
  output
}

fn check_machine_config() -> io::Result<()> {
  let mut directories = vec![PathBuf::from("/etc/opencode")];
  if cfg!(target_os = "macos") {
    directories.push(PathBuf::from("/Library/Application Support/opencode"));
    let preferences = Path::new("/Library/Managed Preferences");
    let mut candidates = vec![preferences.join("ai.opencode.managed.plist")];
    if let Some(user) = std::env::var_os("USER") {
      candidates.push(preferences.join(user).join("ai.opencode.managed.plist"));
    }
    for candidate in candidates {
      if candidate.try_exists()? {
        return Err(io::Error::new(
          io::ErrorKind::PermissionDenied,
          "Managed OpenCode preferences exist",
        ));
      }
    }
  }
  if cfg!(windows) {
    let program_data = std::env::var_os("ProgramData").unwrap_or_else(|| r"C:\ProgramData".into());
    directories.push(PathBuf::from(program_data).join("opencode"));
  }
  for directory in directories {
    for name in [
      "opencode.json",
      "opencode.jsonc",
      "agent",
      "agents",
      "command",
      "commands",
      "plugin",
      "plugins",
      "skill",
      "skills",
      "tool",
      "tools",
      "AGENTS.md",
    ] {
      let path = directory.join(name);
      match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_dir() && fs::read_dir(path)?.next().transpose()?.is_none() => {}
        Ok(_) => {
          return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Machine-wide OpenCode settings exist",
          ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
      }
    }
  }
  Ok(())
}
