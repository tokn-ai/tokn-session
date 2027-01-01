use super::*;
use crate::repository::Fixture;
use crate::{
  model::encode_session_key,
  repository::ViewerRepository,
  rpc_profiles::{RpcRuntimeMode, RpcRuntimeProfileInput, RpcSaveProfileRequest},
  rpc_runtime::tests::CodexPeer,
  service::{locator_for_header, tests::service_with_indexed_headers},
};
use std::{path::Path, sync::Arc};
use tokn_interaction_core::{Capabilities, ErrorKind, ExecutionState, RuntimeDescriptor, SessionState};
use tokn_session_core::SessionHeader;
use uuid::Uuid;

use SessionControlAvailability::Available;

struct Headers(Vec<SessionHeader>);

impl ViewerRepository for Headers {
  fn list_session_headers(&self, _: ViewerProvider) -> Result<Vec<SessionHeader>, String> {
    panic!("Support discovery must use the existing index")
  }

  fn session_header_exact(&self, _: ViewerProvider, path: &Path, id: &str) -> Result<SessionHeader, String> {
    self
      .0
      .iter()
      .find(|header| header.path == path && header.id == id)
      .cloned()
      .ok_or_else(|| "The fixture history is missing".into())
  }

  fn load_fixture(&self, _: &SessionLocator) -> Result<Fixture, String> {
    panic!("Support discovery only needs history metadata")
  }
}

fn header(id: &str, path: &Path, cwd: &Path, parent: Option<&str>) -> SessionHeader {
  SessionHeader {
    id: id.into(),
    parent_session_id: parent.map(str::to_owned),
    agent_path: None,
    agent_nickname: None,
    agent_role: None,
    title: None,
    preview: None,
    path: path.to_owned(),
    cwd: Some(cwd.to_string_lossy().into_owned()),
    timestamp: None,
    updated_at: None,
    updated_at_ms: None,
  }
}

fn control_key(provider: ViewerProvider, header: &SessionHeader) -> String {
  encode_session_key(&locator_for_header(provider, header)).unwrap()
}

async fn discover(service: &ViewerService, key: &str) -> Result<SessionSubagentCapabilities, InteractionError> {
  service
    .session_subagent_capabilities(SessionControlRequest {
      session_key: key.into(),
    })
    .await
}

fn live_controls(support: &SessionSubagentCapabilities) -> [SessionControlAvailability; 3] {
  [support.list_children, support.cancel_child, support.child_interactions]
}

#[tokio::test]
async fn verified_history_distinguishes_detached_codex_from_unsupported_sessions() {
  let fixture = tempfile::tempdir().unwrap();
  let cwd = fixture.path();
  let root = header("root", &cwd.join("root.jsonl"), cwd, None);
  let child = header("child", &cwd.join("child.jsonl"), cwd, Some("root"));
  let qoder = header("qoder", &cwd.join("qoder.jsonl"), cwd, None);
  let service = service_with_indexed_headers(
    Arc::new(Headers(vec![root.clone(), child.clone()])),
    vec![
      (ViewerProvider::Codex, vec![root.clone(), child.clone()]),
      (ViewerProvider::Qoder, vec![qoder.clone()]),
    ],
  );
  let key = control_key(ViewerProvider::Codex, &root);
  let root_support = discover(&service, &key).await.unwrap();
  assert_eq!(root_support.session_key, key);
  assert_eq!(root_support.saved_configuration, Unsupported);
  assert_eq!(root_support.runtime, None);
  assert_eq!(
    live_controls(&root_support),
    [NeedsAttachment, Unsupported, NeedsAttachment]
  );
  for (provider, header) in [(ViewerProvider::Codex, child), (ViewerProvider::Qoder, qoder)] {
    let key = control_key(provider, &header);
    let support = discover(&service, &key).await.unwrap();
    assert_eq!(support.session_key, key);
    assert_eq!(support.saved_configuration, Unsupported);
    assert_eq!(support.runtime, None);
    assert_eq!(live_controls(&support), [Unsupported; 3]);
  }
  let mut locator = locator_for_header(ViewerProvider::Codex, &root);
  locator.source_path = cwd.join("unverified.jsonl");
  assert_eq!(
    discover(&service, &encode_session_key(&locator).unwrap())
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Unavailable
  );
  let alias = format!(
    "session.v1.{}",
    key.trim_start_matches("session.v1.").to_ascii_uppercase()
  );
  assert_eq!(
    discover(&service, &alias).await.unwrap_err().kind,
    ErrorKind::InvalidRequest
  );
  let shared = service.scoped_to_sessions(&[key.clone()]).unwrap();
  assert_eq!(discover(&shared, &key).await.unwrap_err().kind, ErrorKind::Unsupported);

  assert!(service.sessions.runtimes.inventory().runtimes.is_empty());
}

#[tokio::test]
async fn retained_native_ownership_needs_recovery_and_exact_binding_uses_negotiated_support() {
  let fixture = tempfile::tempdir().unwrap();
  let cwd = fixture.path();
  let root = header("root", &cwd.join("root.jsonl"), cwd, None);
  let service = service_with_indexed_headers(
    Arc::new(Headers(vec![root.clone()])),
    vec![(ViewerProvider::Codex, vec![root.clone()])],
  );
  let peer = CodexPeer::start_with_user_agent(false, "Codex Desktop/0.163.0-alpha.11 (Linux; arm64)").await;
  let manager = &service.sessions.runtimes;
  let profiles = manager.profiles().unwrap();
  profiles
    .save(RpcSaveProfileRequest {
      expected_revision: profiles.snapshot().unwrap().revision,
      profile: RpcRuntimeProfileInput {
        profile_id: None,
        name: "Fixture server".into(),
        provider: Provider::Codex,
        mode: RpcRuntimeMode::Attached,
        executable: None,
        arguments: vec![],
        working_directory: None,
        endpoint: Some(peer.endpoint.clone()),
        environment: None,
        credentials: None,
        is_default: true,
      },
    })
    .unwrap();
  let key = control_key(ViewerProvider::Codex, &root);
  let request = crate::session_supervisor::SessionControlRequest {
    session_key: key.clone(),
  };
  let history = service.get_session_control(request.clone()).await.unwrap();
  assert!(history.available && !history.connected);
  assert!(history.runtime_id.is_none() && history.instance_id.is_none() && history.cancel_target.is_none());
  assert!(manager.inventory().runtimes.is_empty());
  assert!(peer.methods().is_empty());

  manager
    .ensure_session(
      &Uuid::new_v4().to_string(),
      "retained-owner",
      Provider::Codex,
      &root.id,
      cwd,
    )
    .await
    .unwrap();
  let observed = peer.methods();
  let unavailable = discover(&service, &key).await.unwrap();
  assert_eq!(live_controls(&unavailable), [NeedsRecovery, Unsupported, NeedsRecovery]);
  assert_eq!(unavailable.runtime, None);
  assert_eq!(peer.methods(), observed);

  manager.release_binding("retained-owner").await.unwrap();
  let binding = manager
    .ensure_session(&Uuid::new_v4().to_string(), &key, Provider::Codex, &root.id, cwd)
    .await
    .unwrap();
  let observed = peer.methods();
  let connected = service.get_session_control(request).await.unwrap();
  assert!(connected.connected && connected.available);
  assert_eq!(connected.runtime_id.as_ref(), Some(&binding.target.runtime_id));
  assert_eq!(connected.instance_id.as_ref(), Some(&binding.target.instance_id));
  let live = discover(&service, &key).await.unwrap();
  assert_eq!(live_controls(&live), [Available, Unsupported, Available]);
  assert_eq!(
    live.runtime,
    Some(SessionControlRuntime {
      runtime_id: binding.target.runtime_id,
      instance_id: binding.target.instance_id,
    })
  );
  assert_eq!(peer.methods(), observed);
  manager.shutdown().await;
}

#[tokio::test]
async fn opencode_support_accepts_current_nested_sessions_and_reports_legacy_as_unsupported() {
  let fixture = tempfile::tempdir().unwrap();
  let path = fixture.path().join("opencode.db");
  let db = rusqlite::Connection::open(&path).unwrap();
  let cwd = fixture.path().to_str().unwrap();
  db.execute_batch(
    "create table session (id text primary key, parent_id text, directory text, time_created integer, time_updated integer);
     create table message (id text primary key, session_id text, time_created integer, data text);
     create table part (id text primary key, message_id text, session_id text, time_created integer, data text);
     create table session_v2 (id text primary key, parent_id text, directory text, time_created integer, time_updated integer);
     create table session_message (id text primary key, session_id text, type text, seq integer, time_created integer, data text);
     insert into message values ('msg_legacy','ses_legacy',1,'{}');",
  )
  .unwrap();
  db.execute("insert into session values ('ses_legacy',null,?1,1,1)", [cwd])
    .unwrap();
  db.execute(
    "insert into session_v2 values ('ses_root',null,?1,2,2), ('ses_child','ses_root',?1,3,3)",
    [cwd],
  )
  .unwrap();
  drop(db);
  let headers = tokn_session_opencode::OpenCodeSessionSource::new(Some(path.clone()))
    .list_session_headers()
    .unwrap();
  let nested = headers.iter().find(|header| header.id == "ses_child").unwrap();
  let legacy = headers.iter().find(|header| header.id == "ses_legacy").unwrap();
  let nested_key = control_key(ViewerProvider::OpenCode, nested);
  let legacy_key = control_key(ViewerProvider::OpenCode, legacy);
  let service = service_with_indexed_headers(
    Arc::new(Headers(headers.clone())),
    vec![(ViewerProvider::OpenCode, headers)],
  );
  assert_eq!(
    live_controls(&discover(&service, &nested_key).await.unwrap()),
    [NeedsAttachment; 3]
  );
  assert_eq!(
    live_controls(&discover(&service, &legacy_key).await.unwrap()),
    [Unsupported; 3]
  );
  let control = crate::session_supervisor::SessionControlRequest {
    session_key: legacy_key.clone(),
  };
  let status = service.get_session_control(control.clone()).await.unwrap();
  assert_eq!(status.session_key, legacy_key);
  assert!(status.read_only && !status.available && !status.connected && status.cancel_target.is_none());
  assert!(status.message.contains("read-only"));
  assert!(status.instance_id.is_none() && status.runtime_id.is_none());
  let interactions = tokn_session_service::interaction::SessionInteractionsRequest {
    session_key: legacy_key.clone(),
  };
  let pending = service.list_session_interactions(interactions.clone()).await.unwrap();
  assert!(pending.interactions.is_empty() && pending.runtime_id.is_none());
  assert!(service.list_sdk_session_interactions(interactions).await.is_err());
  assert!(service.control_target(legacy_key.clone()).await.is_err());
  assert!(service.resolve_input_target(&legacy_key).is_err());
  std::fs::remove_file(path).unwrap();
  assert!(service.get_session_control(control).await.is_err());
  assert_eq!(
    discover(&service, &legacy_key).await.unwrap_err().kind,
    ErrorKind::Unavailable
  );
  assert!(service.sessions.runtimes.inventory().runtimes.is_empty());
}

#[test]
fn runtime_support_projects_each_operation_independently_of_turn_state() {
  let mut snapshot = RuntimeSnapshot {
    descriptor: RuntimeDescriptor {
      runtime_id: "runtime".into(),
      instance_id: "instance".into(),
      provider: Provider::Grok,
      ownership: Ownership::Managed,
      capabilities: Capabilities::default().with(Operation::ChildInteractions),
    },
    connected: true,
    recovery_required: false,
    reattach_required: false,
    last_sequence: None,
    states: vec![SessionState {
      session_id: Some("parent".into()),
      status: ExecutionState::Running,
      model: None,
      pending_inputs: Some(1),
      revision: None,
    }],
    pending_interactions: Vec::new(),
  };
  let grok = project_capabilities("key".into(), Available, Some(Provider::Grok), Ok(snapshot.clone()));
  assert_eq!(grok.saved_configuration, Available);
  assert_eq!(live_controls(&grok), [Unsupported, Unsupported, Available]);

  snapshot.descriptor.provider = Provider::OpenCode;
  snapshot.descriptor.capabilities = Capabilities::default().with(Operation::ListSubagents);
  let opencode = project_capabilities(
    "key".into(),
    Unsupported,
    Some(Provider::OpenCode),
    Ok(snapshot.clone()),
  );
  assert_eq!(live_controls(&opencode), [Available, Unsupported, Unsupported]);

  snapshot.descriptor.provider = Provider::ZCode;
  snapshot.descriptor.capabilities = snapshot.descriptor.capabilities.with(Operation::CancelSubagent);
  let zcode = project_capabilities("key".into(), Available, Some(Provider::ZCode), Ok(snapshot.clone()));
  assert_eq!(live_controls(&zcode), [Available, Available, Unsupported]);
  snapshot.descriptor.ownership = Ownership::Attached;
  let attached = project_capabilities("key".into(), Available, Some(Provider::ZCode), Ok(snapshot));
  assert_eq!(live_controls(&attached), [Unsupported; 3]);
  let recovering = project_capabilities("key".into(), Available, Some(Provider::ZCode), Err(NeedsRecovery));
  assert_eq!(recovering.saved_configuration, Available);
  assert_eq!(recovering.runtime, None);
  assert_eq!(live_controls(&recovering), [NeedsRecovery, NeedsRecovery, Unsupported]);
}
