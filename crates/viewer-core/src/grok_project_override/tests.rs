use super::*;
use serde_json::json;

#[test]
fn definitions_require_an_explicit_value_or_null() {
  let mut request = json!({
    "project_id": "project",
    "builtin": "explore",
    "expected_project_instance": "verified",
    "expected_revision": 0,
    "request_id": Uuid::new_v4(),
  });
  assert!(serde_json::from_value::<SetGrokProjectSubagentRequest>(request.clone()).is_err());
  request["definition"] = serde_json::Value::Null;
  assert!(
    serde_json::from_value::<SetGrokProjectSubagentRequest>(request)
      .unwrap()
      .definition
      .is_none()
  );
  assert!(
    serde_json::from_value::<CompareGrokProjectSubagentRequest>(json!({
      "project_id": "project",
      "builtin": "explore",
    }))
    .is_err()
  );
}

#[cfg(unix)]
mod unix {
  use super::*;
  use std::fs as disk;

  const BUILTIN: GrokBuiltinSubagent = GrokBuiltinSubagent::Explore;
  const PROJECT_ID: &str = "saved-project";

  fn open(control: &Path, folder: &Path) -> Override {
    Override::open(control, PROJECT_ID.into(), folder, BUILTIN).unwrap()
  }

  fn project() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let folder = root.join("project");
    disk::create_dir(&folder).unwrap();
    (temporary, root.join("claims"), folder)
  }

  fn definition(prompt: &str) -> GrokSubagent {
    GrokSubagent::override_builtin(BUILTIN, "Exploration rules", prompt)
  }

  fn edit(
    expected: &GrokProjectSubagentConfiguration,
    definition: Option<GrokSubagent>,
  ) -> SetGrokProjectSubagentRequest {
    SetGrokProjectSubagentRequest {
      project_id: expected.project_id.clone(),
      builtin: expected.builtin,
      expected_project_instance: expected.project_instance.clone(),
      expected_revision: expected.revision,
      request_id: Uuid::new_v4(),
      definition,
    }
  }

  #[test]
  fn managed_project_override_has_exact_retries_and_preserves_native_fallback() {
    use GrokProjectSubagentState::*;
    let (_temporary, control, folder) = project();
    let claude = folder.join(".claude/agents");
    disk::create_dir_all(&claude).unwrap();
    let fallback = claude.join("explore.md");
    disk::write(&fallback, "external fallback").unwrap();
    let manager = open(&control, &folder);
    let available = manager.inspect().unwrap();
    assert_eq!(available.state, Available);
    assert!(manager.compare(None).unwrap().matches_current);
    assert_eq!(manager.set(edit(&available, None)).unwrap(), available);
    assert!(!control.exists());
    assert!(!folder.join(".grok").exists());

    let first = definition("first private prompt");
    let request = edit(&available, Some(first.clone()));
    let installed = manager.set(request.clone()).unwrap();
    assert_eq!(installed.state, Active);
    assert_eq!(installed.revision, 1);
    let marker = folder.join(&installed.relative_path);
    let destination = disk::read_link(&marker).unwrap();
    assert!(destination.is_relative());
    assert!(disk::read_to_string(&marker).unwrap().contains("first private prompt"));
    assert!(manager.compare(Some(&first)).unwrap().matches_current);
    assert!(!manager.compare(None).unwrap().matches_current);

    let reopened = open(&control, &folder);
    assert_eq!(reopened.set(request.clone()).unwrap(), installed);
    let different = SetGrokProjectSubagentRequest {
      definition: Some(definition("changed retry")),
      ..request.clone()
    };
    assert_eq!(reopened.set(different).unwrap_err().kind, ErrorKind::Conflict);
    assert_eq!(
      reopened
        .set(edit(&available, Some(definition("stale attempt"))))
        .unwrap_err()
        .kind,
      ErrorKind::Conflict
    );
    let changed = reopened.set(edit(&installed, Some(definition("next rule")))).unwrap();
    assert_eq!(changed.revision, 2);
    assert!(!reopened.compare(Some(&first)).unwrap().matches_current);
    assert_eq!(reopened.set(request).unwrap_err().kind, ErrorKind::Conflict);

    let clear_request = edit(&changed, None);
    let cleared = reopened.set(clear_request.clone()).unwrap();
    assert_eq!(cleared.revision, 3);
    assert_eq!(cleared.state, Cleared);
    assert!(reopened.compare(None).unwrap().matches_current);
    assert_eq!(reopened.set(clear_request).unwrap(), cleared);
    assert_eq!(disk::read_link(&marker).unwrap(), destination);
    assert!(!marker.exists());
    assert_eq!(disk::read_to_string(fallback).unwrap(), "external fallback");
    assert_eq!(reopened.set(edit(&cleared, Some(first))).unwrap().state, Active);
    assert_eq!(disk::read_link(&marker).unwrap(), destination);
  }

  #[test]
  fn first_link_before_claim_commit_can_recover_without_replacing_the_marker() {
    let (_temporary, control, folder) = project();
    let manager = open(&control, &folder);
    let available = manager.inspect().unwrap();
    let claim = Claim {
      version: FORMAT_VERSION,
      project_instance: manager.instance.clone(),
      owner: Uuid::new_v4(),
      marker_claimed: false,
      revision_floor: 0,
      pending: None,
    };
    manager.save_claim(None, &claim).unwrap();
    manager.project.recover_private(claim.owner).unwrap();
    manager.project.install_marker(BUILTIN, claim.owner).unwrap();
    let marker = folder.join(&available.relative_path);
    let before = disk::read_link(&marker).unwrap();
    assert_eq!(manager.inspect().unwrap(), available);
    let request = edit(&available, Some(definition("after interruption")));
    let pending = Claim {
      marker_claimed: true,
      pending: Some(PendingRevision {
        revision: 1,
        request_id: request.request_id,
        request_digest: request_digest(&request).unwrap(),
      }),
      ..claim.clone()
    };
    manager.save_claim(Some(&claim), &pending).unwrap();
    assert_eq!(manager.inspect().unwrap(), available);
    assert_eq!(
      manager
        .set(edit(&available, Some(definition("different operation"))))
        .unwrap_err()
        .kind,
      ErrorKind::Conflict
    );
    let installed = manager.set(request).unwrap();
    assert_eq!(installed.revision, 1);
    assert_eq!(disk::read_link(&marker).unwrap(), before);
    let committed = manager.read_claim().unwrap().unwrap();
    assert!(committed.marker_claimed);
    assert_eq!(committed.revision_floor, 1);
    assert!(committed.pending.is_none());
  }

  #[test]
  fn external_leaf_and_recreated_project_keep_their_contents() {
    use GrokProjectSubagentState::*;
    let (_temporary, control, folder) = project();
    let manager = open(&control, &folder);
    let marker = folder.join(fs::marker_path(BUILTIN));
    disk::create_dir_all(marker.parent().unwrap()).unwrap();
    disk::write(&marker, "existing external definition").unwrap();
    let external = manager.inspect().unwrap();
    assert_eq!(external.state, External);
    assert!(!manager.compare(None).unwrap().matches_current);
    assert_eq!(
      manager
        .set(edit(&external, Some(definition("refused"))))
        .unwrap_err()
        .kind,
      ErrorKind::Conflict
    );
    assert_eq!(disk::read_to_string(&marker).unwrap(), "existing external definition");
    disk::remove_file(&marker).unwrap();

    let inspected = manager.inspect().unwrap();
    let wrong = GrokSubagent::override_builtin(GrokBuiltinSubagent::Plan, "Planning", "Never install as Explore.");
    assert_eq!(
      manager.set(edit(&inspected, Some(wrong))).unwrap_err().kind,
      ErrorKind::InvalidRequest
    );
    let installed = manager.set(edit(&inspected, Some(definition("managed")))).unwrap();
    disk::remove_file(&marker).unwrap();
    disk::write(&marker, "replacement from editor").unwrap();
    let detached = manager.inspect().unwrap();
    assert_eq!(detached.state, Detached);
    assert_eq!(detached.revision, installed.revision);
    assert_eq!(
      manager.set(edit(&detached, None)).unwrap_err().kind,
      ErrorKind::Conflict
    );
    assert_eq!(disk::read_to_string(&marker).unwrap(), "replacement from editor");
    disk::remove_file(&marker).unwrap();
    assert_eq!(manager.inspect().unwrap().state, Detached);
    assert!(
      manager
        .set(edit(&installed, Some(definition("refused again"))))
        .is_err()
    );
    assert!(disk::symlink_metadata(&marker).is_err());

    let displaced = folder.with_file_name("displaced");
    disk::rename(&folder, &displaced).unwrap();
    disk::create_dir(&folder).unwrap();
    let new_manager = open(&control, &folder);
    let new_project = new_manager.inspect().unwrap();
    assert_ne!(new_project.project_instance, installed.project_instance);
    assert_eq!(new_project.state, Available);
    assert!(
      new_manager
        .set(edit(&installed, Some(definition("different directory"))))
        .is_err()
    );
    assert!(!folder.join(".grok").exists());
    assert_eq!(
      new_manager
        .set(edit(&new_project, Some(definition("new checkout"))))
        .unwrap()
        .state,
      Active
    );
  }

  #[test]
  fn committed_selector_loss_prevents_revision_rollback() {
    use GrokProjectSubagentState::*;
    let (_temporary, control, folder) = project();
    let manager = open(&control, &folder);
    let available = manager.inspect().unwrap();
    let installed = manager
      .set(edit(&available, Some(definition("latest managed"))))
      .unwrap();
    let claim = manager.read_claim().unwrap().unwrap();
    let marker = folder.join(&installed.relative_path);
    let private = folder.join(format!(".grok/.tokn-grok-{}", claim.owner));
    let current = private.join("current");
    let stored = private.join(disk::read_link(&current).unwrap()).join("agent.md");
    let original = disk::read_to_string(&stored).unwrap();
    disk::remove_file(current).unwrap();
    let detached = manager.inspect().unwrap();
    assert_eq!(detached.state, Detached);
    assert_eq!(detached.revision, installed.revision);
    assert!(!manager.compare(None).unwrap().matches_current);
    assert!(
      manager
        .set(edit(&available, Some(definition("obsolete witness"))))
        .is_err()
    );
    assert!(disk::symlink_metadata(marker).unwrap().is_symlink());
    assert_eq!(disk::read_to_string(stored).unwrap(), original);
  }

  #[test]
  fn an_exact_published_generation_repairs_a_lost_claim_acknowledgement() {
    let (_temporary, control, folder) = project();
    let manager = open(&control, &folder);
    let initial = manager.inspect().unwrap();
    let first = manager.set(edit(&initial, Some(definition("first revision")))).unwrap();
    let claim = manager.read_claim().unwrap().unwrap();
    let request = edit(&first, Some(definition("second revision")));
    let markdown = render(BUILTIN, request.definition.as_ref()).unwrap().unwrap();
    let state = GenerationState {
      version: FORMAT_VERSION,
      revision: 2,
      request_id: request.request_id,
      request_digest: request_digest(&request).unwrap(),
      markdown_digest: Some(markdown_digest(&markdown)),
    };
    let prepared = Claim {
      pending: Some(PendingRevision {
        revision: state.revision,
        request_id: state.request_id,
        request_digest: state.request_digest,
      }),
      ..claim.clone()
    };
    let store = manager.project.open_private(claim.owner).unwrap().unwrap();
    let old = store.read_current().unwrap().unwrap().id;
    store
      .publish(Some(old), &serde_json::to_vec(&state).unwrap(), Some(&markdown), || {
        manager.save_claim(Some(&claim), &prepared)
      })
      .unwrap();
    assert_eq!(manager.inspect().unwrap().revision, 2);
    assert_eq!(manager.read_claim().unwrap().unwrap().revision_floor, 1);
    assert_eq!(manager.set(request).unwrap().revision, 2);
    assert_eq!(manager.read_claim().unwrap().unwrap().revision_floor, 2);
    assert_eq!(store.read_current().unwrap().unwrap().markdown.unwrap(), markdown);
  }
}
