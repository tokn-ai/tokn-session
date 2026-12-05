use crate::*;
use std::{
  fs,
  os::unix::fs::{DirBuilderExt, PermissionsExt},
};

const SESSION: &str = "sess_fixture";
const TEST_PROBE_DEADLINE: Duration = Duration::from_secs(1);

struct FixtureDirectory(PathBuf);

impl FixtureDirectory {
  fn new() -> Self {
    let directory = std::env::temp_dir().join(format!("tokn-zcode-tools-{}", uuid::Uuid::new_v4()));
    fs::DirBuilder::new().mode(0o700).create(&directory).unwrap();
    Self(directory.canonicalize().unwrap())
  }
}

impl Drop for FixtureDirectory {
  fn drop(&mut self) {
    let _ = fs::remove_dir_all(&self.0);
  }
}

fn options(root: &FixtureDirectory, version: &str, node_prefix: bool) -> LaunchOptions {
  let directory = root.0.clone();
  let history_path = directory.join("history.sqlite");
  let executable = directory.join(if node_prefix { "node" } else { "zcode" });
  let bundle = directory.join("zcode.cjs");
  if node_prefix {
    fs::write(&bundle, b"synthetic Node entrypoint").unwrap();
  }
  fs::write(&executable, r#"#!/bin/sh
    if [ -n "$FIXTURE_BUNDLE" ]; then
      [ "$1" = "$FIXTURE_BUNDLE" ] || exit 2
      shift
    fi
    if [ "$1" = --version ]; then
      [ "$#" = 1 ] || exit 3
      retry=no
      if [ -s "$FIXTURE_VERSION_TRACE" ]; then
        IFS= read -r previous < "$FIXTURE_VERSION_TRACE"
        retry=yes
      fi
      printf '%s\n' "$$" >> "$FIXTURE_VERSION_TRACE"
      if [ "$retry" = yes ]; then
        # Native handshake must precede the retry, and the first child must be gone.
        [ -s "$FIXTURE_TRACE" ] && ! kill -0 "$previous" 2>/dev/null || exit 7
      fi
      case "$FIXTURE_VERSION_TIMEOUT:$retry" in
        always:* | once:no) exec sleep 15 ;;
        after_output:no) printf '%s\n' "$FIXTURE_VERSION"; exec sleep 15 ;;
      esac
      if [ -n "${FIXTURE_VERSION_DELAY:-}" ]; then
        sleep "$FIXTURE_VERSION_DELAY" || exit 3
      fi
      if [ -n "$FIXTURE_REPLACE_BUNDLE_DURING_PROBE" ]; then
        printf '%s\n' 'Bundle changed before native startup' > "$FIXTURE_BUNDLE"
      fi
      if [ -n "$FIXTURE_VERSION" ]; then
        printf '%s\n' "$FIXTURE_VERSION"
      fi
      exit "${FIXTURE_VERSION_EXIT:-0}"
    fi
    [ "$1" = app-server ] && [ "$2" = --stdio ] && [ "$#" = 2 ] || exit 4
    if [ -n "$FIXTURE_REPLACE_BUNDLE" ]; then
      printf '%s\n' 'Bundle changed after the version probe' > "$FIXTURE_BUNDLE"
    fi
    printf '{"method":"startup/storageState","params":{"databaseKind":"session","phase":"ready","databaseId":"%s"}}\n' "$FIXTURE_DATABASE_ID"
    while IFS= read -r request; do
      printf '%s\n' "$request" >> "$FIXTURE_TRACE"
      id=${request#*'"id":'}; id=${id%%,*}
      case "$request" in
        *'"method":"runtime/capabilities"'*)
          printf '{"id":%s,"result":{"sessionLifecycleWorkspace":true,"sessionWorkspaceRouting":%s}}\n' "$id" "${FIXTURE_WORKSPACE_ROUTING:-true}"
          ;;
        *'"method":"v4/command"'*'"type":"sendText"'*)
          command=${request#*'"commandId":"'}; command=${command%%'"'*}
          case "$command" in
            'idle-hidden') delivery='startNow' ;;
            'busy-hidden') delivery='queue' ;;
            'ordinary') delivery='startNow' ;;
            *) exit 5 ;;
          esac
          printf '{"id":%s,"result":{"commandId":"%s","status":"accepted","revisionAtDecision":1,"result":{"type":"inputAccepted","delivery":"%s","inputId":"%s"}}}\n' "$id" "$command" "$delivery" "$command"
          ;;
        *) exit 6 ;;
      esac
    done
  "#).unwrap();
  fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
  LaunchOptions {
    runtime_id: "fixture".into(),
    executable,
    arguments: if node_prefix {
      vec![bundle.to_str().unwrap().into()]
    } else {
      Vec::new()
    },
    environment: BTreeMap::from([
      ("FIXTURE_VERSION".into(), version.into()),
      (
        "FIXTURE_DATABASE_ID".into(),
        crate::database_hash(&history_path).unwrap(),
      ),
      (
        "FIXTURE_TRACE".into(),
        directory.join("trace.jsonl").to_str().unwrap().into(),
      ),
      (
        "FIXTURE_VERSION_TRACE".into(),
        directory.join("version.txt").to_str().unwrap().into(),
      ),
      (
        "FIXTURE_BUNDLE".into(),
        if node_prefix {
          bundle.to_str().unwrap().into()
        } else {
          String::new()
        },
      ),
    ]),
    directory,
    history_path,
  }
}

fn request(adapter: &ZCodeAdapter, id: &str, delivery: DeliveryMode, hidden_tools: HiddenTools) -> InteractionRequest {
  InteractionRequest {
    request_id: id.into(),
    target: adapter.inner.target(SESSION),
    command: Command::Message {
      input: MessageInput {
        text: "Fixture".into(),
        hidden_tools,
        ..Default::default()
      },
      delivery,
    },
  }
}

fn reads(root: &FixtureDirectory) -> Vec<Value> {
  fs::read_to_string(root.0.join("trace.jsonl"))
    .unwrap()
    .lines()
    .map(|line| serde_json::from_str(line).unwrap())
    .collect()
}

fn version_attempts(root: &FixtureDirectory) -> usize {
  fs::read_to_string(root.0.join("version.txt")).unwrap().lines().count()
}

#[tokio::test]
async fn metadata_startup_negotiates_native_capabilities_without_running_a_version_probe() {
  let root = FixtureDirectory::new();
  let adapter = ZCodeAdapter::launch_for_metadata(options(&root, "0.18.0", true))
    .await
    .unwrap();
  assert!(!root.0.join("version.txt").exists());
  let descriptor = adapter.descriptor();
  assert!(descriptor.capabilities.supports(Operation::Metadata));
  assert!(!descriptor.capabilities.per_input_tool_visibility);
  assert!(!descriptor.capabilities.session_mcp_apply);
  assert_eq!(
    adapter.require_session_mcp_replacement().unwrap_err().kind,
    ErrorKind::Unavailable
  );
  let frames = reads(&root);
  assert_eq!(frames.len(), 1);
  assert_eq!(frames[0]["method"], "runtime/capabilities");
  assert_eq!(
    frames[0]["params"]["hostCapabilities"],
    json!({"sessionDirectorySource": true, "sessionWorkspaceRouting": true})
  );
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn metadata_startup_rejects_unverified_native_workspaces_and_storage() {
  for (setting, value, diagnostic) in [
    ("FIXTURE_WORKSPACE_ROUTING", "false", "verified workspace activation"),
    ("FIXTURE_DATABASE_ID", "different-database", "history database"),
  ] {
    let root = FixtureDirectory::new();
    let mut options = options(&root, "0.18.0", true);
    options.environment.insert(setting.into(), value.into());
    let Err(error) = ZCodeAdapter::launch_for_metadata(options).await else {
      panic!("metadata startup accepted an unverifiable native handshake");
    };
    assert_eq!(error.kind, ErrorKind::Unavailable);
    assert!(error.message.contains(diagnostic));
    assert!(!root.0.join("version.txt").exists());
    let frames = reads(&root);
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0]["method"], "runtime/capabilities");
  }
}

#[tokio::test]
async fn verified_runtime_hides_exact_tools_only_on_the_requested_queue_input() {
  let root = FixtureDirectory::new();
  let adapter = ZCodeAdapter::launch(options(&root, "0.18.0", true)).await.unwrap();
  assert!(adapter.descriptor().capabilities.per_input_tool_visibility);
  assert!(adapter.descriptor().capabilities.session_mcp_apply);
  adapter
    .inner
    .sessions
    .lock()
    .unwrap()
    .insert(SESSION.into(), Subscription::Bound(None, None));

  let hidden = HiddenTools::new(["mcp__fixture__lookup", "Read"]).unwrap();
  let unsupported = adapter
    .execute(request(&adapter, "guide-hidden", DeliveryMode::Guide, hidden.clone()))
    .await
    .unwrap_err();
  assert_eq!(unsupported.kind, ErrorKind::InvalidRequest);
  assert_eq!(
    reads(&root).len(),
    1,
    "A hidden Guide must stop before provider traffic"
  );
  for (id, expected) in [
    ("idle-hidden", InputDisposition::Started),
    ("busy-hidden", InputDisposition::Queued),
  ] {
    let result = adapter
      .execute(request(&adapter, id, DeliveryMode::Queue, hidden.clone()))
      .await
      .unwrap();
    let Reply::Admission(receipt) = result else {
      panic!("Expected native admission")
    };
    assert_eq!(receipt.disposition, expected);
  }
  adapter
    .execute(request(
      &adapter,
      "ordinary",
      DeliveryMode::Queue,
      HiddenTools::default(),
    ))
    .await
    .unwrap();
  let frames = reads(&root);
  assert_eq!(frames.len(), 4);
  for frame in &frames[1..3] {
    assert_eq!(frame["method"], "v4/command");
    assert_eq!(frame["params"]["payload"]["requestedDelivery"], "queue");
    assert_eq!(
      frame["params"]["payload"]["toolDisallowlist"],
      json!(["Read", "mcp__fixture__lookup"])
    );
  }
  assert!(frames[3]["params"]["payload"].get("toolDisallowlist").is_none());
  adapter.close().await.unwrap();
  assert!(!adapter.descriptor().capabilities.session_mcp_apply);
}

#[tokio::test]
async fn delayed_pinned_cli_advertises_mcp_apply_and_hides_exact_queued_tools() {
  let root = FixtureDirectory::new();
  let mut options = options(&root, "0.18.0", true);
  options.environment.insert("FIXTURE_VERSION_DELAY".into(), "3".into());
  let adapter = ZCodeAdapter::launch(options).await.unwrap();
  let descriptor = adapter.descriptor();
  assert!(descriptor.capabilities.session_mcp_apply);
  assert!(descriptor.capabilities.per_input_tool_visibility);
  assert!(adapter.supports_session_mcp_replacement());
  assert_eq!(version_attempts(&root), 1);

  adapter
    .inner
    .sessions
    .lock()
    .unwrap()
    .insert(SESSION.into(), Subscription::Bound(None, None));
  adapter
    .execute(request(
      &adapter,
      "idle-hidden",
      DeliveryMode::Queue,
      HiddenTools::new(["Read"]).unwrap(),
    ))
    .await
    .unwrap();
  let frames = reads(&root);
  assert_eq!(frames.len(), 2);
  assert_eq!(frames[1]["method"], "v4/command");
  assert_eq!(frames[1]["params"]["payload"]["toolDisallowlist"], json!(["Read"]));
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn timed_out_version_recovers_once_after_native_readiness() {
  let root = FixtureDirectory::new();
  let mut options = options(&root, "0.18.0", true);
  options
    .environment
    .insert("FIXTURE_VERSION_TIMEOUT".into(), "once".into());
  let adapter = ZCodeAdapter::launch_native(options, Some(TEST_PROBE_DEADLINE))
    .await
    .unwrap();
  assert_eq!(version_attempts(&root), 2);
  assert!(adapter.descriptor().capabilities.per_input_tool_visibility);
  assert!(adapter.descriptor().capabilities.session_mcp_apply);
  adapter.require_session_mcp_replacement().unwrap();
  adapter
    .inner
    .sessions
    .lock()
    .unwrap()
    .insert(SESSION.into(), Subscription::Bound(None, None));
  adapter
    .execute(request(
      &adapter,
      "idle-hidden",
      DeliveryMode::Queue,
      HiddenTools::new(["Read"]).unwrap(),
    ))
    .await
    .unwrap();
  let frames = reads(&root);
  assert_eq!(frames.len(), 2);
  assert_eq!(frames[0]["method"], "runtime/capabilities");
  assert_eq!(frames[1]["method"], "v4/command");
  assert_eq!(frames[1]["params"]["payload"]["toolDisallowlist"], json!(["Read"]));
  adapter.close().await.unwrap();
  assert!(!adapter.supports_session_mcp_replacement());
  assert_eq!(
    adapter.require_session_mcp_replacement().unwrap_err().kind,
    ErrorKind::Unavailable
  );
  assert_eq!(version_attempts(&root), 2);
}

#[tokio::test]
async fn repeated_version_timeout_never_admits_verified_operations() {
  let root = FixtureDirectory::new();
  let mut options = options(&root, "0.18.0", true);
  options
    .environment
    .insert("FIXTURE_VERSION_TIMEOUT".into(), "always".into());
  let adapter = ZCodeAdapter::launch_native(options, Some(TEST_PROBE_DEADLINE))
    .await
    .unwrap();
  assert_eq!(version_attempts(&root), 2);
  assert!(!adapter.descriptor().capabilities.per_input_tool_visibility);
  assert!(!adapter.descriptor().capabilities.session_mcp_apply);
  assert_eq!(
    adapter.require_session_mcp_replacement().unwrap_err().kind,
    ErrorKind::Unavailable
  );
  adapter
    .inner
    .sessions
    .lock()
    .unwrap()
    .insert(SESSION.into(), Subscription::Bound(None, None));
  let error = adapter
    .execute(request(
      &adapter,
      "idle-hidden",
      DeliveryMode::Queue,
      HiddenTools::new(["Read"]).unwrap(),
    ))
    .await
    .unwrap_err();
  assert_eq!(error.kind, ErrorKind::Unavailable);
  assert_eq!(reads(&root).len(), 1);
  adapter
    .execute(request(
      &adapter,
      "ordinary",
      DeliveryMode::Queue,
      HiddenTools::default(),
    ))
    .await
    .unwrap();
  assert_eq!(reads(&root).len(), 2);
  assert_eq!(version_attempts(&root), 2);
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn older_malformed_or_failed_version_keeps_ordinary_queue_available() {
  for (version, exit, expected) in [
    ("0.17.1", "0", ErrorKind::Unsupported),
    ("0.18.0\nextra", "0", ErrorKind::Unsupported),
    (&"x".repeat(65), "0", ErrorKind::Unsupported),
    ("", "1", ErrorKind::Unavailable),
    ("0.18.0", "1", ErrorKind::Unavailable),
    ("0.17.1", "1", ErrorKind::Unavailable),
  ] {
    let root = FixtureDirectory::new();
    let mut options = options(&root, version, false);
    options.environment.insert("FIXTURE_VERSION_EXIT".into(), exit.into());
    let adapter = ZCodeAdapter::launch(options).await.unwrap();
    assert_eq!(version_attempts(&root), 1);
    assert!(!adapter.descriptor().capabilities.per_input_tool_visibility);
    assert!(!adapter.descriptor().capabilities.session_mcp_apply);
    assert_eq!(adapter.require_session_mcp_replacement().unwrap_err().kind, expected);
    adapter
      .inner
      .sessions
      .lock()
      .unwrap()
      .insert(SESSION.into(), Subscription::Bound(None, None));

    let error = adapter
      .execute(request(
        &adapter,
        "hidden",
        DeliveryMode::Queue,
        HiddenTools::new(["Read"]).unwrap(),
      ))
      .await
      .unwrap_err();
    assert_eq!(error.kind, expected);
    assert_eq!(reads(&root).len(), 1, "An unverified runtime must see no hidden send");
    adapter
      .execute(request(
        &adapter,
        "ordinary",
        DeliveryMode::Queue,
        HiddenTools::default(),
      ))
      .await
      .unwrap();
    assert_eq!(reads(&root).len(), 2);
    adapter.close().await.unwrap();
  }
}

#[tokio::test]
async fn old_banner_before_version_timeout_is_incompatible_without_retry() {
  let root = FixtureDirectory::new();
  let mut options = options(&root, "0.17.1", true);
  options
    .environment
    .insert("FIXTURE_VERSION_TIMEOUT".into(), "after_output".into());
  let adapter = ZCodeAdapter::launch_native(options, Some(TEST_PROBE_DEADLINE))
    .await
    .unwrap();
  assert_eq!(version_attempts(&root), 1);
  assert_eq!(
    adapter.require_session_mcp_replacement().unwrap_err().kind,
    ErrorKind::Unsupported
  );
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn replaced_launcher_or_bundle_no_longer_matches_the_version_probe() {
  let root = FixtureDirectory::new();
  let mut options = options(&root, "0.18.0", true);
  let files = LaunchFiles::read(&options).unwrap();
  fs::write(&options.arguments[0], b"replacement entrypoint").unwrap();
  assert!(!files.matches());
  assert_eq!(
    files.probe(&options, TEST_PROBE_DEADLINE).await,
    Probe::Complete(Verification::Unconfirmed)
  );
  assert!(!root.0.join("version.txt").exists());
  options.arguments.insert(0, "--require".into());
  assert!(matches!(LaunchFiles::read(&options), Err(Verification::Incompatible)));
}

#[tokio::test]
async fn bundle_changed_before_app_server_ready_disables_hidden_tools() {
  for (setting, timeout) in [
    ("FIXTURE_REPLACE_BUNDLE_DURING_PROBE", ""),
    ("FIXTURE_REPLACE_BUNDLE", ""),
    ("FIXTURE_REPLACE_BUNDLE", "once"),
  ] {
    let root = FixtureDirectory::new();
    let mut options = options(&root, "0.18.0", true);
    options.environment.insert(setting.into(), "yes".into());
    options
      .environment
      .insert("FIXTURE_VERSION_TIMEOUT".into(), timeout.into());
    let adapter = ZCodeAdapter::launch_native(options, Some(TEST_PROBE_DEADLINE))
      .await
      .unwrap();
    assert_eq!(version_attempts(&root), 1);
    assert!(!adapter.descriptor().capabilities.per_input_tool_visibility);
    assert!(!adapter.descriptor().capabilities.session_mcp_apply);
    assert!(adapter.descriptor().capabilities.supports(Operation::Queue));
    assert_eq!(
      adapter.require_session_mcp_replacement().unwrap_err().kind,
      ErrorKind::Unavailable
    );
    adapter.close().await.unwrap();
  }
}
