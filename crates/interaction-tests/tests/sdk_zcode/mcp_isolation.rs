use super::{configure, foreground_count, is_foreground, wait_for_tools, wait_idle};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
  collections::BTreeSet,
  env, fs,
  path::{Path, PathBuf},
  time::Duration,
};
use tokn_interaction_tests::{ModelServer, ModelStep, TestResult};
use tokn_session_sdk::{
  Client, DeliveryMode, InputDeliveryStatus, McpServer, McpTransport, Message, Provider, Session, Uuid,
};

#[path = "mcp_live_apply.rs"]
mod live_apply;
#[path = "mcp_overflow_recovery.rs"]
mod overflow_recovery;

const PROFILE: &str = "Offline ZCode session MCP";
const SIBLING_BOOT: &str = "Initialize the sibling with the inherited tools.";
const SIBLING_CATALOG: &str = "Inspect the ready inherited sibling catalog.";
const MANAGED_BOOT: &str = "Initialize the session with the custom tool.";
const MANAGED_CATALOG: &str = "Inspect the ready managed catalog.";
const SIBLING_AFTER: &str = "Inspect the sibling again after installing the replacement.";
const RESUMED_CATALOG: &str = "Inspect the catalog on the resumed session.";
const LIVE_AFTER_CLEAR: &str = "Inspect the live catalog after saving inheritance.";
const RESTORED_CATALOG: &str = "Inspect inherited tools after cold activation.";
const INHERITED_TOOLS: [&str; 2] = ["mcp__shared__baseline", "mcp__unrelated__additional"];
const MANAGED_TOOLS: [&str; 1] = ["mcp__shared__custom"];

#[tokio::test]
#[ignore = "requires pinned ZCode CLI 0.18.0 in the network-disabled SDK Docker runner"]
async fn sdk_restores_zcode_mcp_inheritance_on_cold_attach() -> TestResult {
  let root = PathBuf::from(env::var("TOKN_SDK_TEST_ROOT")?);
  let cli = PathBuf::from(env::var("TOKN_SDK_TEST_CLI")?);
  let project_dir = root.join("zcode-session-mcp");
  fs::create_dir(&project_dir)?;
  let model = ModelServer::start_with_request_override(
    (0..8)
      .map(|_| ModelStep::text("Local ZCode catalog fixture result."))
      .collect(),
    |request| (!is_foreground(request)).then(|| ModelStep::text("ZCode catalog fixture")),
  )
  .await?;
  let mut profile = configure(&root, &project_dir, &model)?;
  profile.name = PROFILE.into();
  let fixture = McpFixture::new(&root)?;
  let native_configs = fixture.configure_inherited_mcp(&project_dir)?;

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
    .ok_or("Missing ZCode MCP profile")?;
  let sibling_draft = client
    .prepare_session_using(
      &project,
      Provider::ZCode,
      Some(&profile.profile_id),
      Uuid::new_v4(),
      SIBLING_BOOT,
    )
    .await?;
  let replacement = vec![fixture.managed_stdio("custom")];
  let different = vec![fixture.managed_stdio("other")];
  let managed_draft = client
    .prepare_session_using(
      &project,
      Provider::ZCode,
      Some(&profile.profile_id),
      Uuid::new_v4(),
      MANAGED_BOOT,
    )
    .await?
    .with_initial_mcp_servers(replacement.clone())?;

  let sibling = client.create_session(&sibling_draft).await?;
  wait_for_tools(&sibling, &model, 1, SIBLING_BOOT).await?;
  fixture.wait_for_catalog(0, &["baseline", "additional"]).await?;
  wait_idle(&sibling).await?;
  expect_catalog(&sibling, &model, 2, SIBLING_CATALOG, &INHERITED_TOOLS).await?;
  let sibling_state = sibling.mcp_configuration().await?;
  assert_eq!((sibling_state.revision, sibling_state.server_count), (0, 0));
  assert!(!sibling.compare_mcp_configuration(&[]).await?.matches_current);

  let replacement_start = fixture.trace()?.len();
  let managed = client.create_session(&managed_draft).await?;
  let boot_tools = wait_for_tools(&managed, &model, 3, MANAGED_BOOT).await?;
  assert!(
    boot_tools
      .iter()
      .filter(|name| name.starts_with("mcp__"))
      .all(|name| name == MANAGED_TOOLS[0]),
    "The first managed input exposed an inherited MCP tool: {boot_tools:?}"
  );
  fixture.wait_for_catalog(replacement_start, &["custom"]).await?;
  let snapshot = wait_idle(&managed).await?;
  let key = snapshot.session_key.ok_or("Missing managed ZCode session key")?;
  let native_id = snapshot.session_id.ok_or("Missing managed native ZCode session ID")?;
  assert_ne!(key, sibling_state.session_key);
  let live = managed.attach().await?;
  assert_eq!(
    sibling.control_status().await?.instance_id.as_deref(),
    Some(live.instance_id.as_str())
  );
  let saved = managed.mcp_configuration().await?;
  assert_eq!(saved.session_key, key);
  assert_eq!((saved.revision, saved.server_count), (0, 1));
  let same = managed.compare_mcp_configuration(&replacement).await?;
  let changed = managed.compare_mcp_configuration(&different).await?;
  assert_eq!((&same.session_key, &changed.session_key), (&key, &key));
  assert_eq!((same.revision, changed.revision), (saved.revision, saved.revision));
  assert!(same.matches_current && !changed.matches_current);
  expect_catalog(&managed, &model, 4, MANAGED_CATALOG, &MANAGED_TOOLS).await?;
  expect_catalog(&sibling, &model, 5, SIBLING_AFTER, &INHERITED_TOOLS).await?;
  assert_eq!(sibling.mcp_configuration().await?, sibling_state);
  client.shutdown().await?;
  assert!(Client::connect().await?.is_none());
  drop((client, sibling, managed));

  let traffic_before = fixture.trace()?.len();
  let model_before = model.requests().len();
  let client = Client::connect_or_start(&cli).await?;
  let managed = client
    .recover_session(&managed_draft, Some(&key))
    .await?
    .ok_or("Missing original ZCode session")?;
  let by_key = client.session_by_key(key.clone());
  assert_eq!(by_key.mcp_configuration().await?, saved);
  assert_eq!(managed.compare_mcp_configuration(&replacement).await?, same);
  assert_eq!(managed.compare_mcp_configuration(&different).await?, changed);
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  assert_eq!(fixture.trace()?.len(), traffic_before);
  assert_eq!(model.requests().len(), model_before);

  let resumed = managed.attach().await?;
  assert_eq!(resumed.session_key, key);
  assert_ne!(resumed.instance_id, live.instance_id);
  fixture.wait_for_catalog(traffic_before, &["custom"]).await?;
  assert_eq!(model.requests().len(), model_before);
  expect_catalog(&managed, &model, 6, RESUMED_CATALOG, &MANAGED_TOOLS).await?;
  assert_eq!(
    wait_idle(&managed).await?.session_id.as_deref(),
    Some(native_id.as_str())
  );

  let before_restore = fixture.trace()?.len();
  let model_before_restore = model.requests().len();
  let cleared = managed.set_mcp_configuration(&saved, Vec::new()).await?;
  assert_eq!(cleared.session_key, key);
  assert_eq!((cleared.revision, cleared.server_count), (saved.revision + 1, 0));
  let empty = by_key.compare_mcp_configuration(&[]).await?;
  assert_eq!(
    (&empty.session_key, empty.revision, empty.matches_current),
    (&key, cleared.revision, true)
  );
  assert!(!by_key.compare_mcp_configuration(&replacement).await?.matches_current);
  assert_eq!(fixture.trace()?.len(), before_restore);
  assert_eq!(model.requests().len(), model_before_restore);
  assert_eq!(
    managed.control_status().await?.instance_id.as_deref(),
    Some(resumed.instance_id.as_str())
  );
  expect_catalog(&managed, &model, 7, LIVE_AFTER_CLEAR, &MANAGED_TOOLS).await?;

  let runtime = client
    .runtime_inventory()
    .await?
    .runtimes
    .into_iter()
    .find(|runtime| runtime.instance_id == resumed.instance_id)
    .ok_or("Missing resumed ZCode runtime")?;
  assert!(client.close_runtime(Uuid::new_v4(), &runtime).await?);
  let cold_start = fixture.trace()?.len();
  assert!(client.runtime_inventory().await?.runtimes.is_empty());
  assert_eq!(by_key.mcp_configuration().await?, cleared);
  let restored = managed.attach().await?;
  assert_eq!(restored.session_key, key);
  assert_ne!(restored.instance_id, resumed.instance_id);
  fixture
    .wait_for_catalog(cold_start, &["baseline", "additional"])
    .await?;
  assert_eq!(foreground_count(&model), 7, "Cold attachment sent a foreground prompt");
  expect_catalog(&managed, &model, 8, RESTORED_CATALOG, &INHERITED_TOOLS).await?;
  let final_snapshot = wait_idle(&managed).await?;
  assert_eq!(final_snapshot.session_key.as_deref(), Some(key.as_str()));
  assert_eq!(final_snapshot.session_id.as_deref(), Some(native_id.as_str()));
  assert_eq!(foreground_count(&model), 8);
  client.shutdown().await?;
  assert!(Client::connect().await?.is_none());
  fixture.verify_unchanged(&native_configs)
}

async fn expect_catalog(
  session: &Session,
  model: &ModelServer,
  phase: usize,
  prompt: &str,
  expected: &[&str],
) -> TestResult {
  let input = Message::new(Uuid::new_v4(), prompt).with_delivery(DeliveryMode::Queue);
  let receipt = session.send(&input).await?;
  assert_eq!(receipt.status, InputDeliveryStatus::Accepted, "{receipt:?}");
  let tools = wait_for_tools(session, model, phase, prompt).await?;
  assert!(tools.contains("Read") && tools.contains("WebFetch"));
  let mcp: Vec<_> = tools
    .iter()
    .filter(|name| name.starts_with("mcp__"))
    .map(String::as_str)
    .collect();
  assert_eq!(mcp, expected, "Unexpected MCP catalog for {prompt:?}");
  wait_idle(session).await?;
  Ok(())
}

struct McpFixture {
  node: PathBuf,
  script: PathBuf,
  trace_file: PathBuf,
}

#[derive(Debug, Deserialize)]
struct CatalogEntry {
  name: String,
  method: String,
}

impl McpFixture {
  fn new(root: &Path) -> TestResult<Self> {
    let node = PathBuf::from(env::var("TOKN_SDK_TEST_ZCODE_NODE")?);
    let script = root.join("mcp-fixture.ts");
    let trace_file = root.join("mcp.jsonl");
    fs::write(&script, include_str!("mcp_fixture.ts"))?;
    fs::write(&trace_file, [])?;
    Ok(Self {
      node,
      script,
      trace_file,
    })
  }

  fn args(&self, tool: &str) -> Vec<String> {
    vec![
      self.script.to_string_lossy().into_owned(),
      tool.into(),
      self.trace_file.to_string_lossy().into_owned(),
    ]
  }

  fn native_stdio(&self, tool: &str) -> Value {
    json!({"type": "stdio", "command": self.node, "args": self.args(tool),
      "isolation": "session", "protocolVersion": "legacy", "alwaysLoad": true})
  }

  fn configure_inherited_mcp(&self, project_dir: &Path) -> TestResult<[(PathBuf, Vec<u8>); 2]> {
    let user = PathBuf::from(env::var("HOME")?).join(".zcode/cli/config.json");
    let mut native_config: Value = serde_json::from_slice(&fs::read(&user)?)?;
    native_config["features"]["mcp"] = json!(true);
    native_config["features"]["computerUse"] = json!(false);
    native_config["mcp"] = json!({"servers": {
      "shared": self.native_stdio("baseline"),
      "unrelated": self.native_stdio("additional"),
    }});
    fs::create_dir(project_dir.join(".zcode"))?;
    let settings = [
      (user, serde_json::to_vec(&native_config)?),
      (
        project_dir.join(".zcode/config.json"),
        br#"{"hooks":{"enabled":false}}"#.to_vec(),
      ),
    ];
    for (path, bytes) in &settings {
      fs::write(path, bytes)?;
    }
    Ok(settings)
  }

  fn verify_unchanged(&self, native_configs: &[(PathBuf, Vec<u8>)]) -> TestResult {
    let traffic = self.trace()?;
    assert!(
      traffic.iter().all(|entry| matches!(
        entry.method.as_str(),
        "initialize" | "notifications/initialized" | "tools/list" | "ping"
      )),
      "The fixture is catalog only: {traffic:?}"
    );
    for (path, original) in native_configs {
      assert_eq!(
        &fs::read(path)?,
        original,
        "Native ZCode configuration changed: {path:?}"
      );
    }
    Ok(())
  }

  fn managed_stdio(&self, tool: &str) -> McpServer {
    McpServer {
      name: "shared".into(),
      transport: McpTransport::Stdio {
        command: self.node.clone(),
        args: self.args(tool),
        env: Default::default(),
      },
    }
  }

  fn trace(&self) -> TestResult<Vec<CatalogEntry>> {
    let bytes = fs::read_to_string(&self.trace_file)?;
    bytes
      .split_terminator('\n')
      .map(|line| Ok(serde_json::from_str(line)?))
      .collect()
  }

  async fn wait_for_catalog(&self, offset: usize, expected: &[&str]) -> TestResult {
    let mut last = Vec::new();
    tokio::time::timeout(Duration::from_secs(15), async {
      loop {
        last = self.trace()?;
        let ready: BTreeSet<_> = last
          .iter()
          .skip(offset)
          .filter(|entry| entry.method == "tools/list")
          .map(|entry| entry.name.as_str())
          .collect();
        if expected.iter().all(|name| ready.contains(name)) {
          assert_eq!(ready, expected.iter().copied().collect());
          return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
      }
    })
    .await
    .map_err(|_| {
      format!(
        "Missing ZCode tools/list responses {expected:?}: {:?}",
        &last[offset.min(last.len())..]
      )
    })?
  }
}
