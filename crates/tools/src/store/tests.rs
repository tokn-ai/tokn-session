use super::*;

fn fixture() -> (tempfile::TempDir, ToolStore) {
  let temp = tempfile::tempdir().unwrap();
  let store = ToolStore::new(temp.path().join("tools"));
  (temp, store)
}

fn install_fixture(store: &ToolStore, tool: ToolId, expected: Option<&str>, version: &str) -> InstalledTool {
  let directory = store.prepare_tool_directory(tool).unwrap();
  let _mutation = mutation_lock(&directory).unwrap();
  require_generation(&directory, tool, expected).unwrap();
  let stage = new_stage(&directory).unwrap();
  let executable = stage.path().join("fixture");
  fs::write(&executable, b"fixture executable").unwrap();
  #[cfg(unix)]
  {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
  }
  publish(
    &directory,
    tool,
    stage,
    StagedTool {
      version: version.into(),
      entrypoint: "fixture".into(),
      artifact_digest: format!("sha256:{}", "0".repeat(64)),
    },
  )
  .unwrap();
  store.installed(tool).unwrap().unwrap()
}

#[test]
fn discovery_is_passive_and_only_exact_current_generations_can_be_removed() {
  let (_temp, store) = fixture();
  assert_eq!(store.installed(ToolId::Codex).unwrap(), None);
  assert!(!store.root.exists());

  let first = install_fixture(&store, ToolId::Codex, None, "1.0.0");
  assert!(require_generation(&store.root.join("codex"), ToolId::Codex, None).is_err());
  assert!(store.remove(ToolId::OpenCode, &first.generation).is_err());
  assert!(store.remove(ToolId::Codex, "../outside").is_err());
  assert_eq!(store.installed(ToolId::Codex).unwrap(), Some(first.clone()));
  store.remove(ToolId::Codex, &first.generation).unwrap();
  assert_eq!(store.installed(ToolId::Codex).unwrap(), None);
  assert!(!first.path.exists());
}

#[test]
fn a_running_generation_survives_replacement_until_the_last_lease_is_released() {
  let (_temp, store) = fixture();
  let tool = ToolId::Codex;
  let first = install_fixture(&store, tool, None, "1.0.0");
  let running = store.acquire(tool, &first.path).unwrap().unwrap();
  let other = ToolStore::new(store.root.clone());
  let also_running = other.acquire(tool, &first.path).unwrap().unwrap();
  let second = install_fixture(&store, tool, Some(&first.generation), "1.1.0");

  assert!(first.path.is_file());
  assert!(store.acquire(tool, &first.path).is_err());
  assert!(store.remove(tool, &first.generation).is_err());
  assert_eq!(store.installed(tool).unwrap(), Some(second.clone()));
  drop(running);
  assert!(first.path.is_file());
  drop(also_running);
  assert!(!first.path.exists());
  store.remove(tool, &second.generation).unwrap();
  assert!(!second.path.exists());
}

#[cfg(unix)]
#[test]
fn managed_update_and_removal_preserve_bundled_and_external_copies() {
  use crate::{
    ToolSource::{Bundled, External, ToknInstalled},
    discovery::{discover_tool, launch_path_with_environment},
  };
  use std::os::unix::fs::PermissionsExt;

  let (temp, store) = fixture();
  let tool = ToolId::OpenCode;
  let bundled_dir = temp.path().join("bundled");
  let external_dir = temp.path().join("external");
  let bundled = bundled_dir.join(tool.command());
  let external = external_dir.join(tool.command());
  for (dir, path, bytes) in [
    (&bundled_dir, &bundled, b"bundled copy".as_slice()),
    (&external_dir, &external, b"external copy".as_slice()),
  ] {
    fs::create_dir(dir).unwrap();
    fs::write(path, bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
  }
  let search_path = std::env::join_paths([&external_dir]).unwrap();
  let assert_inventory = |managed: Option<&InstalledTool>| {
    let mut expected = Vec::new();
    if let Some(installed) = managed {
      expected.push((
        ToknInstalled,
        &installed.path,
        Some(installed.generation.as_str()),
        true,
      ));
    }
    expected.extend([
      (Bundled, &bundled, None, managed.is_none()),
      (External, &external, None, false),
    ]);
    let inventory = discover_tool(tool, &store, Some(&bundled_dir), &[], None, Some(&search_path));
    let actual: Vec<_> = inventory
      .copies
      .iter()
      .map(|copy| (copy.source, &copy.path, copy.generation.as_deref(), copy.selected))
      .collect();
    assert_eq!(actual, expected);
    let launch =
      launch_path_with_environment(tool, Some(&store), Some(&bundled_dir), None, Some(&search_path), &[]).unwrap();
    assert_eq!(launch.as_ref(), Some(expected[0].1));
    assert_eq!(fs::read(&bundled).unwrap(), b"bundled copy");
    assert_eq!(fs::read(&external).unwrap(), b"external copy");
  };

  assert_inventory(None);
  let first = install_fixture(&store, tool, None, "1.0.0");
  let running = store.acquire(tool, &first.path).unwrap().unwrap();
  assert_inventory(Some(&first));
  let replacement = install_fixture(&store, tool, Some(&first.generation), "2.0.0");
  assert_inventory(Some(&replacement));
  assert!(first.path.is_file());
  store.remove(tool, &replacement.generation).unwrap();
  assert_inventory(None);
  drop(running);
  assert!(!first.path.exists());
  assert!(!replacement.path.exists());
}

#[test]
fn an_intact_receipt_keeps_a_damaged_copy_listed_and_repairable() {
  use crate::{
    ToolSource, discover,
    discovery::{discover_tool, launch_path_with_environment},
  };

  let (_temp, store) = fixture();
  let tool = ToolId::Codex;
  let installed = install_fixture(&store, tool, None, "1.0.0");
  let healthy = install_fixture(&store, ToolId::OpenCode, None, "1.0.0");

  fs::write(&installed.path, b"truncated").unwrap();
  for remove_entrypoint in [false, true] {
    if remove_entrypoint {
      fs::remove_file(&installed.path).unwrap();
    }
    let copy = store.installed(tool).unwrap().unwrap();
    assert_eq!(copy.path, installed.path);
    assert_eq!(copy.version, installed.version);
    assert_eq!(copy.generation, installed.generation);
    assert!(!copy.ready);
    let entry = discover_tool(tool, &store, None, &[], None, None);
    let managed = entry
      .copies
      .iter()
      .find(|copy| copy.source == ToolSource::ToknInstalled)
      .unwrap();
    assert_eq!(managed.generation.as_deref(), Some(installed.generation.as_str()));
    assert!(!managed.ready);
    assert!(entry.copies.iter().all(|copy| !copy.selected));
    assert!(launch_path_with_environment(tool, Some(&store), None, None, None, &[]).is_err());
    assert!(store.acquire(tool, &installed.path).is_err());
    assert!(discover(&store, None, &[]).tools.iter().any(|entry| {
      entry.id == ToolId::OpenCode.as_str() && entry.copies.iter().any(|copy| copy.path == healthy.path && copy.ready)
    }));
  }

  let repaired = install_fixture(&store, tool, Some(&installed.generation), "2.0.0");
  assert!(repaired.ready);
  assert!(store.acquire(tool, &repaired.path).unwrap().is_some());
  assert!(!installed.path.parent().unwrap().exists());
  store.remove(tool, &repaired.generation).unwrap();
}

#[test]
fn removal_retires_a_leased_package_without_touching_its_files() {
  let (_temp, store) = fixture();
  let tool = ToolId::Codex;
  let first = install_fixture(&store, tool, None, "1.0.0");
  let lease = store.acquire(tool, &first.path).unwrap().unwrap();
  store.remove(tool, &first.generation).unwrap();
  assert_eq!(store.installed(tool).unwrap(), None);
  assert!(first.path.is_file());
  assert!(store.acquire(tool, &first.path).is_err());
  drop(lease);
  assert!(!first.path.exists());

  let second = install_fixture(&store, tool, None, "1.1.0");
  assert!(second.path.is_file());
}

#[test]
fn failed_publication_does_not_replace_the_active_package() {
  let (_temp, store) = fixture();
  let tool = ToolId::Codex;
  let first = install_fixture(&store, tool, None, "1.0.0");
  let directory = store.prepare_tool_directory(tool).unwrap();
  let _mutation = mutation_lock(&directory).unwrap();
  let stage = new_stage(&directory).unwrap();

  assert!(
    publish(
      &directory,
      tool,
      stage,
      StagedTool {
        version: "1.1.0".into(),
        entrypoint: "../outside".into(),
        artifact_digest: format!("sha256:{}", "0".repeat(64)),
      }
    )
    .is_err()
  );
  assert_eq!(store.installed(tool).unwrap(), Some(first.clone()));
  assert!(first.path.is_file());
}

#[cfg(unix)]
#[test]
fn reclamation_ignores_unrecognized_generation_paths_and_external_executables() {
  use std::os::unix::fs::PermissionsExt;

  let (temp, store) = fixture();
  let tool = ToolId::Codex;
  let first = install_fixture(&store, tool, None, "1.0.0");
  let directory = store.prepare_tool_directory(tool).unwrap();
  let foreign = temp.path().join("external");
  fs::create_dir(&foreign).unwrap();
  let external = foreign.join("program");
  fs::write(&external, b"external").unwrap();
  let unrecognized = directory.join("generations").join(Uuid::new_v4().to_string());
  std::os::unix::fs::symlink(&foreign, &unrecognized).unwrap();
  assert!(store.acquire(tool, &external).unwrap().is_none());
  let alias = foreign.join("managed-alias");
  std::os::unix::fs::symlink(&first.path, &alias).unwrap();
  assert!(store.acquire(tool, &alias).unwrap().is_some());
  assert!(store.acquire(ToolId::OpenCode, &alias).is_err());
  let bad_other_store = store.root.join(ToolId::OpenCode.as_str());
  fs::create_dir(&bad_other_store).unwrap();
  fs::set_permissions(&bad_other_store, fs::Permissions::from_mode(0o755)).unwrap();
  assert!(store.acquire(ToolId::OpenCode, &external).unwrap().is_none());

  store.remove(tool, &first.generation).unwrap();
  assert!(external.is_file());
  assert!(unrecognized.is_symlink());
}

#[test]
fn an_existing_mutation_lock_fences_another_process_view() {
  let (_temp, store) = fixture();
  let directory = store.prepare_tool_directory(ToolId::Codex).unwrap();
  let guard = mutation_lock(&directory).unwrap();
  assert!(mutation_lock(&directory).is_err());
  drop(guard);
  assert!(mutation_lock(&directory).is_ok());
}

#[test]
fn lease_subprocess_helper() {
  let Some(root) = std::env::var_os("TOKN_TEST_MANAGED_TOOL_LEASE_ROOT") else {
    return;
  };
  let root = PathBuf::from(root);
  let store = ToolStore::new(root.join("tools"));
  let copy = store.installed(ToolId::Codex).unwrap().unwrap();
  let lease = store.acquire(ToolId::Codex, &copy.path).unwrap().unwrap();
  fs::write(root.join("lease-ready"), b"ready").unwrap();
  std::io::stdin().read_line(&mut String::new()).unwrap();
  assert!(copy.path.is_file());
  drop(lease);
}

#[test]
fn an_uninstall_reclaims_after_a_different_process_releases_its_lease() {
  use std::{
    process::{Command, Stdio},
    time::{Duration, Instant},
  };

  let (temp, store) = fixture();
  let copy = install_fixture(&store, ToolId::Codex, None, "1.0.0");
  let mut child = Command::new(std::env::current_exe().unwrap())
    .args(["--exact", "store::tests::lease_subprocess_helper"])
    .env("TOKN_TEST_MANAGED_TOOL_LEASE_ROOT", temp.path())
    .stdin(Stdio::piped())
    .stdout(Stdio::null())
    .spawn()
    .unwrap();

  let ready = temp.path().join("lease-ready");
  let start = Instant::now();
  while !ready.is_file() && start.elapsed() < Duration::from_secs(5) {
    std::thread::sleep(Duration::from_millis(10));
  }
  let result = if ready.is_file() {
    store.remove(ToolId::Codex, &copy.generation)
  } else {
    Err("The fixture subprocess did not acquire its lease".into())
  };
  let present_while_leased = copy.path.is_file();
  drop(child.stdin.take());
  assert!(child.wait().unwrap().success());
  result.unwrap();
  assert!(present_while_leased);
  assert!(!copy.path.exists());
}

#[tokio::test]
async fn an_unreadable_receipt_blocks_its_mutations_but_keeps_other_copies_visible() {
  let (temp, store) = fixture();
  let tool = ToolId::Codex;
  let installed = install_fixture(&store, tool, None, "1.0.0");
  let receipt = installed.path.parent().unwrap().join("tool.json");
  fs::write(&receipt, b"invalid receipt").unwrap();
  let external = std::env::current_exe().unwrap();
  let healthy = install_fixture(&store, ToolId::OpenCode, None, "2.0.0");

  let inventory = crate::discover(&store, None, &[(tool, external.clone())]);
  let codex = inventory.tools.iter().find(|entry| entry.id == tool.as_str()).unwrap();
  assert!(codex.issue.is_some() && !codex.installable);
  assert!(
    codex
      .copies
      .iter()
      .any(|copy| copy.path == external && copy.source == crate::ToolSource::External)
  );
  assert!(
    inventory
      .tools
      .iter()
      .any(|entry| entry.copies.iter().any(|copy| copy.path == healthy.path))
  );
  assert!(store.update(tool, &installed.generation).await.is_err());
  assert!(store.remove(tool, &installed.generation).is_err());
  assert!(installed.path.exists());
  assert_eq!(
    read_current(&temp.path().join("tools/codex")).unwrap(),
    Some(installed.generation)
  );
}
