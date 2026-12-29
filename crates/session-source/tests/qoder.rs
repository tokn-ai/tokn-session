use std::path::{Path, PathBuf};
use tokn_session_core::Provider as Source;
use tokn_session_source::catalog::SessionCatalog;

fn root() -> PathBuf {
  Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/qoder")
}

#[test]
fn qoder_file_catalog_exact_path_and_subagent_tree_share_one_source() {
  let root = root();
  let headers = SessionCatalog::list_session_headers(Source::Qoder, Some(root.clone())).unwrap();
  assert_eq!(headers.len(), 2);
  assert_eq!(
    SessionCatalog::file_session_paths(Source::Qoder, Some(root.clone()))
      .unwrap()
      .len(),
    2
  );
  assert_eq!(
    SessionCatalog::session_catalog_roots(Source::Qoder, Some(root.clone())).unwrap(),
    vec![root.clone()]
  );
  let header =
    SessionCatalog::session_header_at_path(Source::Qoder, Some(root.clone()), &root.join("main.jsonl")).unwrap();
  assert_eq!(header.id, "main");
  let tree = SessionCatalog::resolve_tree(Source::Qoder, Some(root.clone()), "main").unwrap();
  assert_eq!(tree.children.len(), 1);
  assert_eq!(tree.children[0].header.id, "main/agent/worker");
  let path = root.join("main.jsonl");
  assert_eq!(
    SessionCatalog::resolve_session(Source::Qoder, None, path.to_str().unwrap())
      .unwrap()
      .id,
    "main"
  );
}
