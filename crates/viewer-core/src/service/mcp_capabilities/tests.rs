use super::SessionMcpAvailability::{NeedsAttachment, NeedsRecovery};
use super::*;
use crate::repository::Fixture;
use crate::{
  model::{SessionLocator, encode_session_key},
  repository::ViewerRepository,
  rpc_runtime::RpcSessionBinding,
  service::{session_control_support::snapshot_matches_session, tests::service_with_indexed_headers},
};
use std::{
  path::{Path, PathBuf},
  sync::Arc,
};
use tokn_interaction_core::{Capabilities, ErrorKind, ExecutionState, RuntimeDescriptor, SessionState, SessionTarget};
use tokn_session_core::SessionHeader;

struct HeaderRepository(Vec<SessionHeader>);

impl ViewerRepository for HeaderRepository {
  fn list_session_headers(&self, _: ViewerProvider) -> Result<Vec<SessionHeader>, String> {
    panic!("MCP capability inspection must not run provider discovery");
  }

  fn session_header_at_path(&self, provider: ViewerProvider, path: &Path) -> Result<SessionHeader, String> {
    assert_eq!(provider, ViewerProvider::Codex);
    self
      .0
      .iter()
      .find(|header| header.path == path)
      .cloned()
      .ok_or_else(|| "Missing fixture".into())
  }

  fn load_fixture(&self, _: &SessionLocator) -> Result<Fixture, String> {
    panic!("MCP capability inspection must not read conversation content");
  }
}

fn header(id: &str, path: &str, parent: Option<&str>) -> SessionHeader {
  SessionHeader {
    id: id.into(),
    parent_session_id: parent.map(str::to_owned),
    agent_path: None,
    agent_nickname: None,
    agent_role: None,
    title: None,
    preview: None,
    path: PathBuf::from(path),
    cwd: Some("/fixture/project".into()),
    timestamp: None,
    updated_at: None,
    updated_at_ms: None,
  }
}

#[tokio::test]
async fn passive_query_verifies_exact_history_without_launching_or_reading_conversations() {
  let root = header("root", "/fixture/root.jsonl", None);
  let child = header("child", "/fixture/child.jsonl", Some("root"));
  let capture = header("captured", "/fixture/capture.sqlite", None);
  let service = service_with_indexed_headers(
    Arc::new(HeaderRepository(vec![root.clone(), child.clone()])),
    vec![
      (ViewerProvider::Codex, vec![root.clone(), child.clone()]),
      (ViewerProvider::WorkBuddy, vec![capture.clone()]),
    ],
  );

  for (provider, header, named_status) in [
    (ViewerProvider::Codex, root.clone(), NeedsAttachment),
    (ViewerProvider::Codex, child, Unsupported),
    (ViewerProvider::WorkBuddy, capture, Unsupported),
  ] {
    let key = encode_session_key(&crate::service::locator_for_header(provider, &header)).unwrap();
    let result = service
      .session_mcp_capabilities(SessionControlRequest {
        session_key: key.clone(),
      })
      .await
      .unwrap();
    assert_eq!(
      result,
      SessionMcpCapabilities {
        session_key: key,
        runtime: None,
        saved_configuration: Unsupported,
        live_catalog: Unsupported,
        live_replacement: Unsupported,
        apply_saved_configuration: Unsupported,
        named_server_status: named_status,
      }
    );
  }

  let mut locator = crate::service::locator_for_header(ViewerProvider::Codex, &root);
  let exact = encode_session_key(&locator).unwrap();
  let alias = format!(
    "session.v1.{}",
    exact.trim_start_matches("session.v1.").to_ascii_uppercase()
  );
  let shared = service.scoped_to_sessions(&[exact.clone()]).unwrap();
  let bad_key = service
    .session_mcp_capabilities(SessionControlRequest { session_key: alias })
    .await
    .unwrap_err();
  assert_eq!(bad_key.kind, ErrorKind::InvalidRequest);
  let scoped = shared
    .session_mcp_capabilities(SessionControlRequest { session_key: exact })
    .await
    .unwrap_err();
  assert_eq!(scoped.kind, ErrorKind::Unsupported);

  locator.source_path = "/unverified/root.jsonl".into();
  let unverified = service
    .session_mcp_capabilities(SessionControlRequest {
      session_key: encode_session_key(&locator).unwrap(),
    })
    .await
    .unwrap_err();
  assert_eq!(unverified.kind, ErrorKind::Unavailable);
  assert!(service.sessions.runtimes.inventory().runtimes.is_empty());
}

fn snapshot(provider: Provider) -> RuntimeSnapshot {
  RuntimeSnapshot {
    descriptor: RuntimeDescriptor {
      runtime_id: "runtime".into(),
      instance_id: "instance".into(),
      provider,
      ownership: Ownership::Managed,
      capabilities: Capabilities::default(),
    },
    connected: true,
    recovery_required: false,
    reattach_required: false,
    last_sequence: None,
    states: vec![SessionState {
      session_id: Some("native".into()),
      status: ExecutionState::Running,
      model: None,
      pending_inputs: Some(1),
      revision: None,
    }],
    pending_interactions: Vec::new(),
  }
}

#[test]
fn only_an_exact_healthy_cached_binding_identifies_a_runtime() {
  let binding = RpcSessionBinding {
    session_key: "key".into(),
    profile_id: "profile".into(),
    target: SessionTarget {
      runtime_id: "runtime".into(),
      instance_id: "instance".into(),
      session_id: Some("native".into()),
    },
    capabilities: Capabilities::default(),
  };
  let mut snapshot = snapshot(Provider::Codex);
  assert!(snapshot_matches_session(&snapshot, &binding, Provider::Codex, "native"));
  assert!(!snapshot_matches_session(&snapshot, &binding, Provider::Grok, "native"));
  assert!(!snapshot_matches_session(&snapshot, &binding, Provider::Codex, "other"));
  snapshot.descriptor.instance_id = "restarted".into();
  assert!(!snapshot_matches_session(
    &snapshot,
    &binding,
    Provider::Codex,
    "native"
  ));
  snapshot.descriptor.instance_id = "instance".into();
  snapshot.recovery_required = true;
  assert!(!snapshot_matches_session(
    &snapshot,
    &binding,
    Provider::Codex,
    "native"
  ));
  snapshot.recovery_required = false;
  snapshot.states.clear();
  assert!(!snapshot_matches_session(
    &snapshot,
    &binding,
    Provider::Codex,
    "native"
  ));
}

#[test]
fn capability_flags_are_provider_scoped_and_independent_of_busy_state() {
  let mut grok = snapshot(Provider::Grok);
  grok.descriptor.capabilities = Capabilities::default().with(Operation::ListMcpServers);
  let result = project_capabilities("key".into(), Available, Some(Provider::Grok), Ok(grok));
  assert_eq!(result.live_catalog, Available);
  assert_eq!(result.live_replacement, Unsupported);
  assert_eq!(result.named_server_status, Unsupported);
  assert_eq!(result.apply_saved_configuration, Unsupported);

  let mut codex = snapshot(Provider::Codex);
  let without = project_capabilities("key".into(), Unsupported, Some(Provider::Codex), Ok(codex.clone()));
  assert_eq!(without.named_server_status, Unsupported);
  codex.descriptor.capabilities.named_mcp_server_status = true;
  let negotiated = project_capabilities("key".into(), Unsupported, Some(Provider::Codex), Ok(codex));
  assert_eq!(negotiated.named_server_status, Available);
  assert!(negotiated.runtime.is_some());

  let mut zcode = snapshot(Provider::ZCode);
  zcode.descriptor.capabilities.session_mcp_apply = true;
  let managed = project_capabilities("key".into(), Available, Some(Provider::ZCode), Ok(zcode.clone()));
  assert_eq!(managed.apply_saved_configuration, Available);
  zcode.descriptor.ownership = Ownership::Attached;
  let attached = project_capabilities("key".into(), Available, Some(Provider::ZCode), Ok(zcode));
  assert_eq!(attached.apply_saved_configuration, Unsupported);
  let unhealthy = project_capabilities("key".into(), Available, Some(Provider::ZCode), Err(NeedsRecovery));
  assert_eq!(unhealthy.saved_configuration, Available);
  assert_eq!(unhealthy.apply_saved_configuration, NeedsRecovery);
  assert!(unhealthy.runtime.is_none());
}
