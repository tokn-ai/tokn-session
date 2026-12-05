use super::{MODEL, configure_with_models, wait_idle};
use serde_json::{Value, json};
use std::{
  collections::BTreeSet,
  env, fs,
  path::{Path, PathBuf},
  sync::Mutex,
  time::Duration,
};
use tokn_interaction_tests::{ModelServer, ModelStep, ModelToolCall, TestResult};
use tokn_session_sdk::{
  Client, DeliveryMode, Error, ErrorKind, HistoryProvider, InputDeliveryStatus, Message, Provider, RuntimeProfileInput,
  Session, SessionControlAvailability, SessionControlRuntime, SessionQuery, SessionSnapshot,
  SessionSubagentCapabilities, Uuid,
  zcode::{
    ZCodeStockSubagentModels, ZCodeSubagentAttachment, ZCodeSubagentConfiguration, ZCodeSubagentModel,
    ZCodeSubagentProfile, ZCodeSubagentSource,
  },
};

const PROFILE: &str = "Offline ZCode subagent profiles";
const CUSTOM: &str = "fixture-review";
const EXPLORE: &str = "Explore";
const STOCK: &str = "general-purpose";
const DISK: &str = "fixture-disk";
const CUSTOM_MODEL: &str = "fixture-review-model";
const EXPLORE_MODEL: &str = "fixture-explore-model";
const STOCK_MODEL: &str = "fixture-stock-model";
const INITIAL_MARKER: &str = "FIXTURE_ZCODE_PROFILE_INITIAL";
const UPDATED_MARKER: &str = "FIXTURE_ZCODE_PROFILE_UPDATED";
const EXPLORE_MARKER: &str = "FIXTURE_ZCODE_PROFILE_EXPLORE";
const DISK_MARKER: &str = "FIXTURE_ZCODE_PROFILE_DISK";
const DISK_DESCRIPTION: &str = "Native fixture agent";
const MANAGED_DESCRIPTION: &str = "Managed fixture profile";
const QODER_ID: &str = "11111111-1111-4111-8111-111111111111";
const QODER_MESSAGE: &str = "Discover capabilities for this saved Qoder conversation.";

struct Probe {
  label: &'static str,
  prompt: &'static str,
  source: ZCodeSubagentSource,
  children: &'static [Child],
}

struct Child {
  profile: &'static str,
  model: &'static str,
  marker: Option<&'static str>,
  tools: &'static [&'static str],
  hides_bash: bool,
}

const fn configured(profile: &'static str, model: &'static str, marker: &'static str) -> Child {
  Child {
    profile,
    model,
    marker: Some(marker),
    tools: &["Read", "RespondToCoordinator"],
    hides_bash: true,
  }
}

const DISK_CHILD: Child = configured(DISK, MODEL, DISK_MARKER);
const UPDATED_CHILD: Child = configured(CUSTOM, EXPLORE_MODEL, UPDATED_MARKER);
const STOCK_EXPLORE: Child = Child {
  profile: EXPLORE,
  model: MODEL,
  marker: None,
  tools: &["Bash", "Read", "RespondToCoordinator"],
  hides_bash: false,
};
const INITIAL: Probe = Probe {
  label: "initial managed profiles",
  prompt: "Probe ZCode initial managed profiles.",
  source: ZCodeSubagentSource::Managed,
  children: &[
    configured(CUSTOM, CUSTOM_MODEL, INITIAL_MARKER),
    configured(EXPLORE, EXPLORE_MODEL, EXPLORE_MARKER),
    Child {
      profile: STOCK,
      model: STOCK_MODEL,
      marker: None,
      tools: &["Bash", "Read", "RespondToCoordinator"],
      hides_bash: false,
    },
  ],
};
const INHERITED: Probe = Probe {
  label: "native inheritance",
  prompt: "Probe ZCode native inheritance.",
  source: ZCodeSubagentSource::Inherit,
  children: &[DISK_CHILD],
};
const WARM: Probe = Probe {
  label: "warm update",
  prompt: "Probe ZCode warm profile update.",
  source: ZCodeSubagentSource::Managed,
  children: &[UPDATED_CHILD],
};
const BEFORE_COLD: Probe = Probe {
  label: "pending cold activation",
  prompt: "Probe ZCode inheritance before cold activation.",
  source: ZCodeSubagentSource::Inherit,
  children: &[DISK_CHILD],
};
const RECOVERED: Probe = Probe {
  label: "recovered managed profiles",
  prompt: "Probe ZCode recovered managed profiles.",
  source: ZCodeSubagentSource::Managed,
  children: &[UPDATED_CHILD],
};
const FALLBACK: Probe = Probe {
  label: "built-in fallback",
  prompt: "Probe ZCode explicit built-in fallback.",
  source: ZCodeSubagentSource::BuiltInOnly,
  children: &[STOCK_EXPLORE],
};
const BEFORE_RESTORE: Probe = Probe {
  label: "pending native inheritance",
  prompt: "Probe ZCode built-in fallback before restoration.",
  source: ZCodeSubagentSource::BuiltInOnly,
  children: &[STOCK_EXPLORE],
};
const RESTORED: Probe = Probe {
  label: "restored native inheritance",
  prompt: "Probe ZCode native inheritance after restoration.",
  source: ZCodeSubagentSource::Inherit,
  children: &[DISK_CHILD],
};
const PROBES: [&Probe; 8] = [
  &INITIAL,
  &INHERITED,
  &WARM,
  &BEFORE_COLD,
  &RECOVERED,
  &FALLBACK,
  &BEFORE_RESTORE,
  &RESTORED,
];

#[tokio::test]
#[ignore = "requires pinned ZCode CLI 0.18.0 in the network-disabled SDK Docker runner"]
async fn sdk_configures_zcode_subagent_profiles_across_recovery() -> TestResult {
  let root = PathBuf::from(env::var("TOKN_SDK_TEST_ROOT")?);
  let cli = PathBuf::from(env::var("TOKN_SDK_TEST_CLI")?);
  let project_dir = root.join("zcode-subagent-profiles");
  let disk_agent = project_dir.join(".zcode/agents").join(format!("{DISK}.md"));
  fs::create_dir_all(disk_agent.parent().ok_or("Missing disk profile directory")?)?;
  let disk_definition =
    format!("---\nname: {DISK}\ndescription: {DISK_DESCRIPTION}\ntools: Read\n---\n{DISK_MARKER}\n");
  fs::write(&disk_agent, &disk_definition)?;
  let model = scripted_model().await?;
  let mut profile = configure_with_models(
    &root,
    &project_dir,
    &model,
    &[MODEL, CUSTOM_MODEL, EXPLORE_MODEL, STOCK_MODEL],
    true,
  )?;
  profile.name = PROFILE.into();
  let trace = install_capability_trace(&root, &mut profile)?;
  let home = PathBuf::from(env::var("HOME")?);
  write_qoder_history(&home, &project_dir)?;
  let native_config = home.join(".zcode/cli/config.json");
  let native_config_before = fs::read(&native_config)?;
  let original = managed_configuration(INITIAL_MARKER, CUSTOM_MODEL);
  let updated = managed_configuration(UPDATED_MARKER, EXPLORE_MODEL);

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
    .ok_or("Missing ZCode subagent profile runtime")?;
  let managed_draft = client
    .prepare_session_using(
      &project,
      Provider::ZCode,
      Some(&profile.profile_id),
      Uuid::new_v4(),
      INITIAL.prompt,
    )
    .await?
    .with_initial_zcode_subagent_configuration(original.clone())?;
  let inherited_draft = client
    .prepare_session_using(
      &project,
      Provider::ZCode,
      Some(&profile.profile_id),
      Uuid::new_v4(),
      INHERITED.prompt,
    )
    .await?;

  let managed = client.create_session(&managed_draft).await?;
  let managed_binding = bound_session(&managed, observe(&managed, &model, &INITIAL).await?).await?;
  let initial = managed.zcode_subagent_configuration().await?;
  assert_eq!(initial.session_key, managed_binding.key);
  assert_eq!(initial.mode, ZCodeSubagentSource::Managed);
  assert_eq!(
    initial.agent_names.iter().map(String::as_str).collect::<BTreeSet<_>>(),
    BTreeSet::from([CUSTOM, EXPLORE])
  );
  assert_eq!(initial.attachment, attached(initial.revision, initial.revision));

  let inherited = client.create_session(&inherited_draft).await?;
  let inherited_binding = bound_session(&inherited, observe(&inherited, &model, &INHERITED).await?).await?;
  assert_eq!(inherited_binding.instance, managed_binding.instance);
  assert_ne!(inherited_binding.key, managed_binding.key);
  assert_ne!(inherited_binding.native_id, managed_binding.native_id);
  let inherited_config = inherited.zcode_subagent_configuration().await?;
  assert_eq!(inherited_config.mode, ZCodeSubagentSource::Inherit);

  let saved = managed.set_zcode_subagent_configuration(&initial, &updated).await?;
  assert_eq!(saved.revision, initial.revision + 1);
  assert_eq!(saved.attachment, attached(saved.revision, initial.revision));
  let stale = managed.set_zcode_subagent_configuration(&initial, &original).await;
  assert!(
    matches!(&stale, Err(Error::Interaction(error)) if error.kind == ErrorKind::Conflict),
    "ZCode accepted a stale profile edit: {stale:?}"
  );
  let same = managed.compare_zcode_subagent_configuration(&updated).await?;
  let different = managed.compare_zcode_subagent_configuration(&original).await?;
  assert_eq!(
    (&same.session_key, same.revision, same.matches_current),
    (&managed_binding.key, saved.revision, true)
  );
  assert_eq!(
    (&different.session_key, different.revision, different.matches_current),
    (&managed_binding.key, saved.revision, false)
  );

  let warm = send_and_observe(&managed, &model, &WARM).await?;
  assert_eq!(bound_session(&managed, warm).await?, managed_binding);
  let warm_config = managed.zcode_subagent_configuration().await?;
  assert_eq!(warm_config.attachment, attached(saved.revision, saved.revision));
  assert_eq!(inherited.zcode_subagent_configuration().await?, inherited_config);

  let fallback = inherited
    .set_zcode_subagent_configuration(&inherited_config, &ZCodeSubagentConfiguration::BuiltInOnly)
    .await?;
  assert_eq!(fallback.mode, ZCodeSubagentSource::BuiltInOnly);
  assert_eq!(fallback.revision, inherited_config.revision + 1);
  assert_eq!(
    fallback.attachment,
    ZCodeSubagentAttachment::RequiresColdActivation {
      active_revision: inherited_config.revision,
      delivered_revision: None,
    }
  );
  let the_fallback = inherited
    .compare_zcode_subagent_configuration(&ZCodeSubagentConfiguration::BuiltInOnly)
    .await?;
  let native_inheritance = inherited
    .compare_zcode_subagent_configuration(&ZCodeSubagentConfiguration::Inherit)
    .await?;
  assert_eq!(
    (the_fallback.revision, the_fallback.matches_current),
    (fallback.revision, true)
  );
  assert_eq!(
    (native_inheritance.revision, native_inheritance.matches_current),
    (fallback.revision, false)
  );
  let before_cold = send_and_observe(&inherited, &model, &BEFORE_COLD).await?;
  assert_eq!(bound_session(&inherited, before_cold).await?, inherited_binding);
  assert_eq!(managed.zcode_subagent_configuration().await?, warm_config);

  client.shutdown().await?;
  assert!(Client::connect().await?.is_none());
  drop((client, managed, inherited));
  let client = Client::connect_or_start(&cli).await?;
  let model_requests_before_recovery = model.requests().len();
  let managed = client
    .recover_session(&managed_draft, Some(&managed_binding.key))
    .await?
    .ok_or("Missing original managed session")?;
  let inherited = client
    .recover_session(&inherited_draft, Some(&inherited_binding.key))
    .await?
    .ok_or("Missing original inherited session")?;
  for (session, expected_revision, expected_mode) in [
    (&managed, saved.revision, ZCodeSubagentSource::Managed),
    (&inherited, fallback.revision, ZCodeSubagentSource::BuiltInOnly),
  ] {
    let recovered = session.zcode_subagent_configuration().await?;
    assert_eq!(
      (recovered.revision, recovered.mode, recovered.attachment),
      (expected_revision, expected_mode, ZCodeSubagentAttachment::Detached,)
    );
  }
  assert_eq!(managed.compare_zcode_subagent_configuration(&updated).await?, same);
  assert_eq!(
    inherited
      .compare_zcode_subagent_configuration(&ZCodeSubagentConfiguration::BuiltInOnly)
      .await?,
    the_fallback
  );
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  assert_eq!(model.requests().len(), model_requests_before_recovery);
  let (qoder, qoder_key) = read_qoder_history(&client).await?;
  let detached = zcode_capabilities(&inherited_binding.key, None);
  let other = SessionSubagentCapabilities {
    session_key: qoder_key,
    runtime: None,
    saved_configuration: SessionControlAvailability::Unsupported,
    list_children: SessionControlAvailability::Unsupported,
    cancel_child: SessionControlAvailability::Unsupported,
    child_interactions: SessionControlAvailability::Unsupported,
  };
  assert_passive_capabilities(&inherited, &detached, &model, &trace).await?;
  assert_passive_capabilities(&qoder, &other, &model, &trace).await?;
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  let detached_activity = activity(&model, &trace)?;

  let managed_attach = managed.attach().await?;
  let fallback_attach = inherited.attach().await?;
  assert_eq!(managed_attach.session_key, managed_binding.key);
  assert_eq!(fallback_attach.session_key, inherited_binding.key);
  assert_eq!(managed_attach.instance_id, fallback_attach.instance_id);
  assert_ne!(managed_attach.instance_id, managed_binding.instance);
  assert_eq!(
    managed.zcode_subagent_configuration().await?.attachment,
    attached(saved.revision, saved.revision)
  );
  assert_eq!(
    inherited.zcode_subagent_configuration().await?.attachment,
    attached(fallback.revision, fallback.revision)
  );
  let old_runtime = client
    .runtime_inventory()
    .await?
    .runtimes
    .into_iter()
    .find(|runtime| runtime.instance_id == fallback_attach.instance_id)
    .ok_or("Missing runtime for the built-in fallback session")?;
  let attached_activity = activity(&model, &trace)?;
  assert_eq!(attached_activity.launches, detached_activity.launches + 1);
  assert!(attached_activity.native_requests > detached_activity.native_requests);
  let attached_capabilities = zcode_capabilities(
    &inherited_binding.key,
    Some(SessionControlRuntime {
      runtime_id: old_runtime.runtime_id.clone(),
      instance_id: old_runtime.instance_id.clone(),
    }),
  );
  assert_passive_capabilities(&inherited, &attached_capabilities, &model, &trace).await?;

  let recovered = send_and_observe(&managed, &model, &RECOVERED).await?;
  let fallback_snapshot = send_and_observe(&inherited, &model, &FALLBACK).await?;
  assert_eq!(
    recovered.session_id.as_deref(),
    Some(managed_binding.native_id.as_str())
  );
  assert_eq!(
    fallback_snapshot.session_id.as_deref(),
    Some(inherited_binding.native_id.as_str())
  );

  let active_fallback = inherited.zcode_subagent_configuration().await?;
  let restored = inherited
    .set_zcode_subagent_configuration(&active_fallback, &ZCodeSubagentConfiguration::Inherit)
    .await?;
  assert_eq!(restored.mode, ZCodeSubagentSource::Inherit);
  assert_eq!(restored.revision, active_fallback.revision + 1);
  assert_eq!(
    restored.attachment,
    ZCodeSubagentAttachment::RequiresColdActivation {
      active_revision: active_fallback.revision,
      delivered_revision: Some(active_fallback.revision),
    }
  );
  let before_restore = send_and_observe(&inherited, &model, &BEFORE_RESTORE).await?;
  let before_restore = bound_session(&inherited, before_restore).await?;
  assert_eq!(before_restore.native_id, inherited_binding.native_id);
  assert_eq!(before_restore.instance, fallback_attach.instance_id);
  assert!(client.close_runtime(Uuid::new_v4(), &old_runtime).await?);
  assert_passive_capabilities(&inherited, &detached, &model, &trace).await?;
  assert!(client.runtime_inventory().await?.runtimes.is_empty());

  let restored_attach = inherited.attach().await?;
  assert_eq!(restored_attach.session_key, inherited_binding.key);
  assert_ne!(restored_attach.instance_id, fallback_attach.instance_id);
  let active_inheritance = inherited.zcode_subagent_configuration().await?;
  assert_eq!(active_inheritance.revision, restored.revision);
  assert_eq!(active_inheritance.mode, ZCodeSubagentSource::Inherit);
  assert_eq!(
    active_inheritance.attachment,
    ZCodeSubagentAttachment::Attached {
      active_revision: restored.revision,
      delivered_revision: None,
    }
  );
  let restored_snapshot = send_and_observe(&inherited, &model, &RESTORED).await?;
  assert_eq!(
    restored_snapshot.session_id.as_deref(),
    Some(inherited_binding.native_id.as_str())
  );

  client.shutdown().await?;
  assert!(Client::connect().await?.is_none());
  assert_eq!(fs::read(native_config)?, native_config_before);
  assert_eq!(fs::read_to_string(disk_agent)?, disk_definition);
  Ok(())
}

fn install_capability_trace(root: &Path, profile: &mut RuntimeProfileInput) -> TestResult<PathBuf> {
  let script = root.join("zcode-subagent-capability-trace.cjs");
  let trace = root.join("zcode-subagent-capability-trace.txt");
  fs::write(&script, include_str!("subagent_capability_trace.cjs"))?;
  fs::write(&trace, [])?;
  profile
    .environment
    .as_mut()
    .ok_or("Missing ZCode fixture environment")?
    .extend([
      ("NODE_OPTIONS".into(), format!("--require=\"{}\"", script.display())),
      (
        "TOKN_SDK_ZCODE_CAPABILITY_TRACE".into(),
        trace.to_string_lossy().into_owned(),
      ),
    ]);
  Ok(trace)
}

#[derive(Debug, Eq, PartialEq)]
struct Activity {
  model_requests: usize,
  native_requests: usize,
  launches: usize,
  version_probes: usize,
}

fn activity(model: &ModelServer, trace: &Path) -> TestResult<Activity> {
  let events = fs::read_to_string(trace)?;
  Ok(Activity {
    model_requests: model.requests().len(),
    native_requests: events.lines().filter(|event| event.starts_with("request ")).count(),
    launches: events.lines().filter(|event| *event == "launch").count(),
    version_probes: events.lines().filter(|event| *event == "version").count(),
  })
}

fn zcode_capabilities(session_key: &str, runtime: Option<SessionControlRuntime>) -> SessionSubagentCapabilities {
  let live = if runtime.is_some() {
    SessionControlAvailability::Available
  } else {
    SessionControlAvailability::NeedsAttachment
  };
  SessionSubagentCapabilities {
    session_key: session_key.into(),
    runtime,
    saved_configuration: SessionControlAvailability::Available,
    list_children: live,
    cancel_child: live,
    child_interactions: SessionControlAvailability::Unsupported,
  }
}

async fn assert_passive_capabilities(
  session: &Session,
  expected: &SessionSubagentCapabilities,
  model: &ModelServer,
  trace: &Path,
) -> TestResult {
  let before = activity(model, trace)?;
  let observed = session.subagent_capabilities().await?;
  assert_eq!(&observed, expected);
  assert_eq!(activity(model, trace)?, before);
  Ok(())
}

fn write_qoder_history(home: &Path, project: &Path) -> TestResult {
  let history = home.join(".qoder/projects/subagent-capabilities");
  fs::create_dir_all(&history)?;
  let row = json!({
    "uuid": "synthetic-qoder-user",
    "parentUuid": null,
    "isSidechain": false,
    "cwd": project,
    "sessionId": QODER_ID,
    "timestamp": "2026-01-01T00:00:00Z",
    "type": "user",
    "message": {"role": "user", "content": QODER_MESSAGE}
  });
  fs::write(history.join(format!("{QODER_ID}.jsonl")), format!("{row}\n"))?;
  Ok(())
}

async fn read_qoder_history(client: &Client) -> TestResult<(Session, String)> {
  let query = SessionQuery {
    providers: vec![HistoryProvider::Qoder],
    ..Default::default()
  };
  let entry = tokio::time::timeout(Duration::from_secs(20), async {
    loop {
      let page = client.list_sessions(&query, None, 8).await?;
      if let Some(entry) = page.sessions.into_iter().find(|entry| entry.session_id == QODER_ID) {
        return Ok::<_, Error>(entry);
      }
      tokio::time::sleep(Duration::from_millis(100)).await;
    }
  })
  .await
  .map_err(|_| "The SDK session index did not register the synthetic Qoder session")??;
  let session = client.session_by_key(entry.session_key.clone());
  assert!(
    session
      .history(None, 8)
      .await?
      .events
      .iter()
      .any(|event| event.role.as_deref() == Some("user") && event.summary.contains(QODER_MESSAGE))
  );
  Ok((session, entry.session_key))
}

fn managed_configuration(marker: &str, model: &str) -> ZCodeSubagentConfiguration {
  let selection = |model_id: &str| ZCodeSubagentModel {
    provider_id: "fixture".into(),
    model_id: model_id.into(),
    reasoning_level: Some("disabled".into()),
  };
  ZCodeSubagentConfiguration::Managed {
    profiles: [(CUSTOM, marker, model), (EXPLORE, EXPLORE_MARKER, EXPLORE_MODEL)]
      .into_iter()
      .map(|(name, instructions, model)| ZCodeSubagentProfile {
        name: name.into(),
        description: format!("{MANAGED_DESCRIPTION} {name}"),
        instructions: instructions.into(),
        model: Some(selection(model)),
        tools: Some(vec!["Read".into()]),
      })
      .collect(),
    stock_models: ZCodeStockSubagentModels {
      explore: Some(selection(STOCK_MODEL)),
      general_purpose: Some(selection(STOCK_MODEL)),
    },
  }
}

fn attached(active_revision: u64, delivered_revision: u64) -> ZCodeSubagentAttachment {
  ZCodeSubagentAttachment::Attached {
    active_revision,
    delivered_revision: Some(delivered_revision),
  }
}

#[derive(Debug, Eq, PartialEq)]
struct Binding {
  key: String,
  native_id: String,
  instance: String,
}

async fn bound_session(session: &Session, snapshot: SessionSnapshot) -> TestResult<Binding> {
  Ok(Binding {
    key: snapshot.session_key.ok_or("Missing ZCode session key")?,
    native_id: snapshot.session_id.ok_or("Missing native ZCode session ID")?,
    instance: session
      .control_status()
      .await?
      .instance_id
      .ok_or("Missing ZCode app-server instance")?,
  })
}

async fn scripted_model() -> TestResult<ModelServer> {
  let launched = Mutex::new(BTreeSet::new());
  ModelServer::start_with_request_override(Vec::new(), move |request| {
    if let Some(agent) = agent_tool(request)
      && let Some((phase, probe)) = PROBES
        .iter()
        .enumerate()
        .find(|(_, probe)| has_current_user(request, probe.prompt))
      && launched.lock().unwrap().insert(phase)
    {
      let accepts_background = agent["parameters"]["properties"].get("run_in_background").is_some();
      return Some(ModelStep::ToolCalls(
        probe
          .children
          .iter()
          .enumerate()
          .map(|(index, child)| {
            let mut arguments = json!({
              "description": format!("Verify fixture profile {}", child.profile),
              "prompt": child_prompt(probe, child),
              "subagent_type": child.profile,
            });
            if accepts_background {
              arguments["run_in_background"] = json!(true);
            }
            ModelToolCall {
              id: Some(format!("call_zcode_profile_{phase}_{index}")),
              namespace: None,
              name: "Agent".into(),
              arguments,
            }
          })
          .collect(),
      ));
    }
    Some(ModelStep::text("The local ZCode fixture inference finished."))
  })
  .await
}

fn agent_tool(request: &Value) -> Option<&Value> {
  request["tools"]
    .as_array()?
    .iter()
    .map(|tool| &tool["function"])
    .find(|tool| tool["name"] == "Agent")
}

fn child_prompt(probe: &Probe, child: &Child) -> String {
  format!("Verify fixture child {} during {}.", child.profile, probe.label)
}

fn has_current_user(request: &Value, prompt: &str) -> bool {
  request["messages"]
    .as_array()
    .and_then(|messages| messages.iter().rfind(|message| message["role"] == "user"))
    .is_some_and(|message| message["content"].to_string().contains(prompt))
}

fn offered_profiles(request: &Value) -> TestResult<BTreeSet<&str>> {
  const INITIAL: &str = "Available agent types for the Agent tool:";
  const ADDED: &str = "New agent types are now available for the Agent tool:";
  const REMOVED: &str = "The following agent types are no longer available:";

  let entries = request["messages"]
    .as_array()
    .ok_or("ZCode omitted the model messages")?;
  let mut profiles = BTreeSet::new();
  // This fixture disables mid-conversation system mode. ZCode sends additions
  // and removals as standalone reminders in user messages or text parts.
  for entry in entries.iter().filter(|entry| entry["role"] == "user") {
    let content = &entry["content"];
    let parts = content
      .as_array()
      .into_iter()
      .flatten()
      .filter(|part| part["type"] == "text")
      .filter_map(|part| part["text"].as_str());
    for text in content.as_str().into_iter().chain(parts) {
      let Some(body) = text
        .strip_prefix("<system-reminder>\n")
        .and_then(|text| text.strip_suffix("\n</system-reminder>"))
      else {
        continue;
      };
      if !matches!(body.lines().next(), Some(INITIAL | ADDED | REMOVED)) {
        continue;
      }
      for section in body.split("\n\n") {
        let mut lines = section.lines();
        let heading = lines.next();
        let rows = lines.map_while(|line| line.strip_prefix("- "));
        match heading {
          Some(INITIAL | ADDED) => {
            if heading == Some(INITIAL) {
              profiles.clear();
            }
            profiles.extend(rows.filter_map(|row| row.split_once(": ").map(|(name, _)| name)));
          }
          Some(REMOVED) => {
            for name in rows {
              profiles.remove(name);
            }
          }
          _ => {}
        }
      }
    }
  }
  Ok(profiles)
}

async fn send_and_observe(session: &Session, model: &ModelServer, probe: &Probe) -> TestResult<SessionSnapshot> {
  let input = Message::new(Uuid::new_v4(), probe.prompt).with_delivery(DeliveryMode::Queue);
  let receipt = session.send(&input).await?;
  assert_eq!(receipt.status, InputDeliveryStatus::Accepted, "{receipt:?}");
  observe(session, model, probe).await
}

async fn observe(session: &Session, model: &ModelServer, probe: &Probe) -> TestResult<SessionSnapshot> {
  let prompts: Vec<_> = probe.children.iter().map(|child| child_prompt(probe, child)).collect();
  let (parent, child_requests) = tokio::time::timeout(Duration::from_secs(30), async {
    loop {
      let calls = model.requests();
      if let Some(parent) = calls
        .iter()
        .find(|call| has_current_user(call, probe.prompt) && agent_tool(call).is_some())
        && let Some(requests) = prompts
          .iter()
          .map(|prompt| calls.iter().find(|call| has_current_user(call, prompt)).cloned())
          .collect::<Option<Vec<_>>>()
      {
        return (parent.clone(), requests);
      }
      tokio::time::sleep(Duration::from_millis(50)).await;
    }
  })
  .await
  .map_err(|_| format!("Missing child model requests for {:?}", probe.prompt))?;

  assert_eq!(parent["model"], MODEL);
  let offered = offered_profiles(&parent)?;
  assert!(
    offered.contains(EXPLORE) && offered.contains(STOCK),
    "Stock profiles at {}: {offered:?}",
    probe.prompt
  );
  assert_eq!(
    offered.contains(DISK),
    probe.source == ZCodeSubagentSource::Inherit,
    "Disk profile visibility at {}: {offered:?}",
    probe.prompt
  );
  assert_eq!(
    offered.contains(CUSTOM),
    probe.source == ZCodeSubagentSource::Managed,
    "Managed profile visibility at {}: {offered:?}",
    probe.prompt
  );
  for (child, request) in probe.children.iter().zip(child_requests) {
    assert_eq!(request["model"], child.model, "{} at {}", child.profile, probe.prompt);
    let messages = request["messages"].to_string();
    for marker in [INITIAL_MARKER, UPDATED_MARKER, EXPLORE_MARKER, DISK_MARKER] {
      assert_eq!(
        messages.contains(marker),
        child.marker == Some(marker),
        "{marker} for {} at {}",
        child.profile,
        probe.prompt
      );
    }
    let tools: BTreeSet<_> = request["tools"]
      .as_array()
      .ok_or("ZCode child omitted its tool list")?
      .iter()
      .filter_map(|tool| tool["function"]["name"].as_str())
      .collect();
    for required in child.tools {
      assert!(
        tools.contains(required),
        "{} at {} is missing {required}: {tools:?}",
        child.profile,
        probe.prompt
      );
    }
    if child.hides_bash {
      assert!(
        !tools.contains("Bash"),
        "{} at {} exposed Bash",
        child.profile,
        probe.prompt
      );
    }
  }

  tokio::time::timeout(Duration::from_secs(30), async {
    loop {
      let snapshot = wait_idle(session).await?;
      if session.subagents().await?.active().is_empty() {
        return Ok(snapshot);
      }
      tokio::time::sleep(Duration::from_millis(50)).await;
    }
  })
  .await
  .map_err(|_| format!("Children did not finish for {:?}", probe.prompt))?
}
