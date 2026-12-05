//! Exercise the pinned ZCode app-server through the public SDK without egress.

#[path = "sdk_zcode/initial_hidden_tools.rs"]
mod initial_hidden_tools;
#[path = "sdk_zcode/live_subagents.rs"]
mod live_subagents;
#[path = "sdk_zcode/mcp_form.rs"]
mod mcp_form;
#[path = "sdk_zcode/mcp_isolation.rs"]
mod mcp_isolation;
#[path = "sdk_zcode/subagent_profiles.rs"]
mod subagent_profiles;
#[cfg(unix)]
#[path = "sdk_zcode/version_recovery.rs"]
mod version_recovery;

use serde_json::{Value, json};
use std::{
  collections::BTreeSet,
  env, fs,
  path::{Path, PathBuf},
  time::Duration,
};
use tokn_interaction_tests::{ModelServer, ModelStep, TestResult};
use tokn_session_sdk::{
  Client, DeliveryMode, InputDeliveryStatus, InputReceiptLookup, ManagedSessionStatus, Message, Provider, RuntimeMode,
  RuntimeProfileInput, Session, SessionSnapshot, Uuid,
};

const PROFILE: &str = "Offline ZCode tool visibility";
const MODEL: &str = "fixture-local-model";
const INITIAL: &str = "Initialize the local tool visibility fixture.";
const ACTIVE: &str = "Hold the active local fixture turn open.";
const HIDDEN: &str = "Process the queued input with fewer tools.";
const RESTORED: &str = "Process the next ordinary input with restored tools.";

#[tokio::test]
#[ignore = "requires pinned ZCode CLI 0.18.0 in the network-disabled SDK Docker runner"]
async fn sdk_hides_zcode_tools_for_one_queued_input() -> TestResult {
  let root = PathBuf::from(env::var("TOKN_SDK_TEST_ROOT")?);
  let cli = PathBuf::from(env::var("TOKN_SDK_TEST_CLI")?);
  let project_dir = root.join("zcode-tool-visibility");
  fs::create_dir(&project_dir)?;
  let (held_response, gate) = ModelStep::gated_text("The active fixture turn is complete.");
  let model = ModelServer::start_with_request_override(
    vec![
      ModelStep::text("The fixture is ready."),
      held_response,
      ModelStep::text("The masked follow-up finished."),
      ModelStep::text("The ordinary follow-up finished."),
    ],
    |request| (!is_foreground(request)).then(|| ModelStep::text("ZCode fixture")),
  )
  .await?;
  let profile = configure(&root, &project_dir, &model)?;

  assert!(Client::connect().await?.is_none());
  let client = Client::connect_or_start(&cli).await?;
  let project = client.register_project(&project_dir).await?;
  let profiles = client
    .save_runtime_profile(client.runtime_profiles().await?.revision, profile)
    .await?;
  let profile = profiles
    .profiles
    .iter()
    .find(|profile| profile.name == PROFILE)
    .ok_or("Missing ZCode profile")?;
  let draft = client
    .prepare_session_using(
      &project,
      Provider::ZCode,
      Some(&profile.profile_id),
      Uuid::new_v4(),
      INITIAL,
    )
    .await?;
  let session = client.create_session(&draft).await?;
  let initial_tools = wait_for_tools(&session, &model, 1, INITIAL).await?;
  let original = wait_idle(&session).await?;
  let key = original.session_key.ok_or("Missing ZCode session key")?;
  let id = original.session_id.ok_or("Missing native ZCode session ID")?;
  let instance = session
    .control_status()
    .await?
    .instance_id
    .ok_or("Missing live ZCode instance")?;

  let active = Message::new(Uuid::new_v4(), ACTIVE).with_delivery(DeliveryMode::Queue);
  session.begin_send(&active).await?;
  let baseline = wait_for_tools(&session, &model, 2, ACTIVE).await?;
  assert_eq!(baseline, initial_tools);
  assert!(
    ["Read", "WebFetch", "Write"]
      .iter()
      .all(|name| baseline.contains(*name))
  );
  let control = session.control_status().await?;
  assert_eq!(
    control.is_running,
    Some(true),
    "The native turn was not active: {control:?}"
  );
  let status = session.input_status().await?;
  assert!(
    status.per_input_tool_visibility,
    "ZCode did not advertise the capability: {status:?}"
  );
  assert!(
    status
      .delivery_modes
      .is_some_and(|modes| modes.contains(&DeliveryMode::Queue))
  );

  let request_id = Uuid::new_v4();
  let masked = Message::new(request_id, HIDDEN)
    .with_delivery(DeliveryMode::Queue)
    .with_hidden_tools(["WebFetch", "Read"])?;
  let lookup = session.prepare_input_receipt(&masked).await?;
  assert_eq!(
    session.lookup_input_receipt(&lookup).await?.status,
    InputDeliveryStatus::Unknown
  );
  let submission = session.begin_send(&masked).await?;
  assert!(
    matches!(
      submission.status,
      InputDeliveryStatus::Pending | InputDeliveryStatus::Accepted
    ),
    "{submission:?}"
  );
  wait_for_acceptance(&session, &lookup).await?;
  let reordered = masked.clone().with_hidden_tools(["Read", "WebFetch"])?;
  assert_eq!(session.send(&reordered).await?.status, InputDeliveryStatus::Accepted);

  let changed = masked.clone().with_hidden_tools(["Read"])?;
  let changed_lookup = session.prepare_input_receipt(&changed).await?;
  assert_eq!(
    session.lookup_input_receipt(&changed_lookup).await?.status,
    InputDeliveryStatus::Unknown
  );
  let conflict = session.send(&changed).await?;
  assert_eq!(conflict.status, InputDeliveryStatus::NotSent, "{conflict:?}");
  assert!(conflict.message.contains("different message"), "{conflict:?}");
  assert_eq!(
    foreground_count(&model),
    2,
    "The masked input reached the model while the preceding turn was held"
  );

  gate.release();
  let hidden = wait_for_tools(&session, &model, 3, HIDDEN).await?;
  let expected_hidden: BTreeSet<_> = baseline
    .iter()
    .filter(|name| *name != "Read" && *name != "WebFetch")
    .cloned()
    .collect();
  assert_eq!(hidden, expected_hidden);
  wait_idle(&session).await?;

  let ordinary = Message::new(Uuid::new_v4(), RESTORED).with_delivery(DeliveryMode::Queue);
  let accepted = session.send(&ordinary).await?;
  assert_eq!(accepted.status, InputDeliveryStatus::Accepted, "{accepted:?}");
  assert_eq!(wait_for_tools(&session, &model, 4, RESTORED).await?, baseline);
  let final_snapshot = wait_idle(&session).await?;
  assert_eq!(final_snapshot.session_key.as_deref(), Some(key.as_str()));
  assert_eq!(final_snapshot.session_id.as_deref(), Some(id.as_str()));
  assert_eq!(
    session.control_status().await?.instance_id.as_deref(),
    Some(instance.as_str())
  );
  assert_eq!(foreground_count(&model), 4, "An exact retry duplicated a model prompt");
  client.shutdown().await?;
  assert!(Client::connect().await?.is_none());
  Ok(())
}

fn configure(root: &Path, project_dir: &Path, model: &ModelServer) -> TestResult<RuntimeProfileInput> {
  configure_with_models(root, project_dir, model, &[MODEL], false)
}

fn install_native_trace(root: &Path, profile: &mut RuntimeProfileInput, record_inputs: bool) -> TestResult<PathBuf> {
  let script = root.join("zcode-native-trace.cjs");
  let trace = root.join("zcode-native-trace.txt");
  fs::write(&script, include_str!("sdk_zcode/native_trace.cjs"))?;
  fs::write(&trace, [])?;
  profile
    .environment
    .as_mut()
    .ok_or("Missing ZCode fixture environment")?
    .extend([
      ("NODE_OPTIONS".into(), format!("--require=\"{}\"", script.display())),
      (
        "TOKN_SDK_ZCODE_NATIVE_TRACE".into(),
        trace.to_string_lossy().into_owned(),
      ),
      (
        "TOKN_SDK_ZCODE_TRACE_INPUTS".into(),
        if record_inputs { "1" } else { "0" }.into(),
      ),
    ]);
  Ok(trace)
}

fn configure_with_models(
  root: &Path,
  project_dir: &Path,
  model: &ModelServer,
  model_ids: &[&str],
  subagents_enabled: bool,
) -> TestResult<RuntimeProfileInput> {
  let home = PathBuf::from(env::var("HOME")?);
  let config = home.join(".zcode/cli");
  fs::create_dir_all(&config)?;
  let mut native_config = json!({
    "features": {"mcp": false, "subagent": subagents_enabled, "memory": false, "skill": false},
    "memory": {"use": false}, "plugins": {"enabled": false},
    "skills": {"enabled": false}, "hooks": {"enabled": false},
  });
  if subagents_enabled {
    native_config["permission"] = json!({
      "mode": "build", "allowedTools": [], "disallowedTools": [], "autoApproveHighRisk": false,
    });
  }
  fs::write(config.join("config.json"), serde_json::to_vec(&native_config)?)?;
  let builtin = root.join("builtin.json");
  fs::write(
    &builtin,
    serde_json::to_vec(&json!({"schemaVersion": 1, "revision": 1, "config": {
      "providerConfigRules": {"templateRules": [], "providerRules": []},
      "modelConfigRules": {
        "modelRules": [{"modelMatch": ".*", "config": {
          "enabled": true,
          "properties": {
            "contextWindow": 1_000_000, "requiresMfjsToolSchema": false,
            "inputFormat": {"supportsText": true, "supportsImage": false, "supportsVideo": false,
              "supportsAudio": false, "supportsPdf": false},
            "outputFormat": {"supportsText": true}, "supportsToolCall": true,
            "supportsJsonSchemaOutput": false, "supportsNativeWebSearch": false,
            "supportsMidConversationSystem": false,
          },
          "optionSpecs": {
            "reasoningLevel": {"values": ["disabled"], "map": "{}"},
            "maxOutputTokens": {"max": 8192, "map": "{'max_tokens': maxOutputTokens}"},
          },
        }}],
        "modelApiRules": [], "providerSiteRules": [], "templateModelRules": [], "builtinProviderModelRules": [],
      },
    }}))?,
  )?;
  let personal = root.join("personal.json");
  fs::write(
    &personal,
    serde_json::to_vec(&json!({"schemaVersion": 1, "config": {
      "providerConfigRules": {"providerRules": [{
        "providerId": "fixture", "providerName": "Local synthetic provider",
        "config": {
          "group": "standard-personal", "access": {"type": "api-key", "apiKey": "offline-fixture-placeholder"},
          "api": {"type": "openai-chat-completions", "baseUrl": model.url()}, "personalModelIds": model_ids,
        },
      }]},
      "modelConfigRules": {"providerModelRules": [], "manualProviderModelRules": []},
      "defaultModelSelection": {"providerId": "fixture", "modelId": MODEL},
    }}))?,
  )?;
  Ok(RuntimeProfileInput {
    profile_id: None,
    name: PROFILE.into(),
    provider: Provider::ZCode,
    mode: RuntimeMode::Managed,
    executable: Some(env::var("TOKN_SDK_TEST_ZCODE_NODE")?),
    arguments: vec![env::var("TOKN_SDK_TEST_ZCODE_ENTRY")?],
    working_directory: Some(project_dir.to_string_lossy().into_owned()),
    endpoint: None,
    environment: Some(
      [
        (
          "ZCODE_BUILTIN_PROVIDER_CONFIG_FILE".into(),
          builtin.to_string_lossy().into_owned(),
        ),
        (
          "ZCODE_PERSONAL_PROVIDER_CONFIG_FILE".into(),
          personal.to_string_lossy().into_owned(),
        ),
        ("ZCODE_MODEL_TELEMETRY_ENABLED".into(), "false".into()),
      ]
      .into(),
    ),
    credentials: None,
    is_default: true,
  })
}

fn is_foreground(request: &Value) -> bool {
  request["tools"].as_array().is_some_and(|tools| !tools.is_empty())
}

fn foreground_count(model: &ModelServer) -> usize {
  model.requests().iter().filter(|request| is_foreground(request)).count()
}

async fn wait_for_tools(
  session: &Session,
  model: &ModelServer,
  phase: usize,
  prompt: &str,
) -> TestResult<BTreeSet<String>> {
  match wait_for_foreground_tools(model, phase, prompt).await {
    Ok(tools) => Ok(tools),
    Err(error) => Err(format!("{error}; session: {:?}", session.snapshot().await?).into()),
  }
}

async fn wait_for_foreground_tools(model: &ModelServer, phase: usize, prompt: &str) -> TestResult<BTreeSet<String>> {
  let request = tokio::time::timeout(Duration::from_secs(35), async {
    loop {
      if let Some(request) = model.requests().into_iter().filter(is_foreground).nth(phase - 1) {
        return request;
      }
      tokio::time::sleep(Duration::from_millis(50)).await;
    }
  })
  .await
  .map_err(|_| format!("No ZCode model turn {phase} ({prompt:?})"))?;
  let user = request["messages"]
    .as_array()
    .and_then(|messages| messages.iter().rfind(|message| message["role"] == "user"))
    .ok_or("ZCode sent no user message")?;
  assert!(
    user["content"].to_string().contains(prompt),
    "Unexpected ZCode model turn {phase}: {user}"
  );
  assert_eq!(request["model"], MODEL);
  request["tools"]
    .as_array()
    .unwrap()
    .iter()
    .map(|tool| {
      tool["function"]["name"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| "ZCode model request omitted a tool name".into())
    })
    .collect()
}

async fn wait_for_acceptance(session: &Session, lookup: &InputReceiptLookup) -> TestResult {
  tokio::time::timeout(Duration::from_secs(20), async {
    loop {
      let receipt = session.lookup_input_receipt(lookup).await?;
      match receipt.status {
        InputDeliveryStatus::Accepted => return Ok(()),
        InputDeliveryStatus::Pending => tokio::time::sleep(Duration::from_millis(50)).await,
        _ => return Err(format!("ZCode did not admit the masked queue input: {receipt:?}").into()),
      }
    }
  })
  .await
  .map_err(|_| "No ZCode queue admission while the active response was held")?
}

async fn wait_idle(session: &Session) -> TestResult<SessionSnapshot> {
  tokio::time::timeout(Duration::from_secs(35), async {
    loop {
      if let Some(snapshot) = session.snapshot().await? {
        if snapshot.status == ManagedSessionStatus::Failed || snapshot.last_turn_error.is_some() {
          return Err(format!("ZCode fixture session failed: {snapshot:?}").into());
        }
        if snapshot.status == ManagedSessionStatus::Idle
          && snapshot.session_key.is_some()
          && session.control_status().await?.is_running == Some(false)
        {
          return Ok(snapshot);
        }
      }
      tokio::time::sleep(Duration::from_millis(50)).await;
    }
  })
  .await
  .map_err(|_| "ZCode fixture never became idle")?
}
