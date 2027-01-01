use super::*;
use tokio::io::{AsyncWriteExt, DuplexStream, ReadHalf, WriteHalf};
use tokn_interaction_core::runtime::WriterConflict;

#[path = "tests_dynamic_tools.rs"]
mod dynamic_tool_tests;
#[path = "tests_history.rs"]
mod history_tests;

struct Peer {
  reader: framing::RpcReader<ReadHalf<DuplexStream>>,
  writer: WriteHalf<DuplexStream>,
}

impl Peer {
  async fn next(&mut self) -> Value {
    tokio::time::timeout(Duration::from_secs(3), self.reader.read_frame())
      .await
      .expect("adapter did not send the expected native message")
      .unwrap()
      .expect("adapter disconnected")
  }

  async fn send(&mut self, value: Value) {
    let mut bytes = serde_json::to_vec(&value).unwrap();
    bytes.push(b'\n');
    self.writer.write_all(&bytes).await.unwrap();
  }

  async fn answer(&mut self, request: &Value, result: Value) {
    self.send(json!({"id":request["id"],"result":result})).await;
  }
}

async fn attach() -> (CodexAdapter, Peer) {
  peer_with_ownership(Ownership::Attached).await
}

#[cfg(unix)]
#[test]
fn unix_socket_endpoints_require_an_explicit_local_path() {
  assert_eq!(
    unix_socket_path("unix:///tmp/socket with spaces"),
    Some(Path::new("/tmp/socket with spaces"))
  );
  for endpoint in [
    "unix://",
    "unix:///",
    "unix://host/path",
    "unix:////host/path",
    "unix:///path?query",
    "unix:///path#fragment",
    "unix:///line\nfeed",
    "ws://localhost/rpc",
  ] {
    assert_eq!(unix_socket_path(endpoint), None, "{endpoint:?}");
  }
}

#[cfg(unix)]
#[tokio::test]
async fn attaches_to_a_unix_app_server_using_the_native_websocket_upgrade() {
  use futures_util::{SinkExt, StreamExt};
  use tokio_tungstenite::tungstenite::Message;

  let directory = tempfile::tempdir().unwrap();
  let path = directory.path().join("control socket");
  let endpoint = format!("unix://{}", path.display());
  let listener = tokio::net::UnixListener::bind(&path).unwrap();
  let server = tokio::spawn(async move {
    let (stream, _) = listener.accept().await.unwrap();
    let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
    let frame = socket.next().await.unwrap().unwrap().into_text().unwrap();
    let request: Value = serde_json::from_str(&frame).unwrap();
    assert_eq!(request["method"], "initialize");
    let reply = json!({"id":request["id"],"result":{"userAgent":"fixture"}});
    socket.send(Message::Text(reply.to_string().into())).await.unwrap();
    let frame = socket.next().await.unwrap().unwrap().into_text().unwrap();
    assert_eq!(serde_json::from_str::<Value>(&frame).unwrap()["method"], "initialized");
    assert!(matches!(socket.next().await, Some(Ok(Message::Close(_)))));
  });
  let options = EndpointOptions::new("unix-fixture");
  assert!(
    matches!(CodexAdapter::connect(options.clone(), &endpoint, Some("unused")).await, Err(error) if error.kind == ErrorKind::InvalidRequest)
  );
  let adapter = CodexAdapter::connect(options, &endpoint, None).await.unwrap();
  assert_eq!(adapter.descriptor().ownership, Ownership::Attached);
  adapter.close().await.unwrap();
  server.await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn stalled_unix_upgrade_times_out_and_releases_the_connection() {
  use tokio::io::AsyncReadExt;

  let directory = tempfile::tempdir().unwrap();
  let path = directory.path().join("control.sock");
  let listener = tokio::net::UnixListener::bind(&path).unwrap();
  let endpoint = format!("unix://{}", path.display());
  let mut options = EndpointOptions::new("unix-fixture");
  options.request_timeout = Duration::from_millis(100);
  let (result, accepted) = tokio::join!(CodexAdapter::connect(options, &endpoint, None), listener.accept());
  assert!(matches!(result, Err(error) if error.kind == ErrorKind::Unavailable && error.message.contains("timed out")));
  let (mut peer, _) = accepted.unwrap();
  let mut received = Vec::new();
  tokio::time::timeout(Duration::from_secs(2), peer.read_to_end(&mut received))
    .await
    .expect("client retained the stalled connection")
    .unwrap();
  let handshake = String::from_utf8(received).unwrap();
  assert_eq!(handshake.lines().next(), Some("GET /rpc HTTP/1.1"));
  assert!(
    handshake
      .lines()
      .any(|line| line.eq_ignore_ascii_case("host: localhost"))
  );
}

async fn peer_with_ownership(ownership: Ownership) -> (CodexAdapter, Peer) {
  peer_with_user_agent(ownership, "test-codex/1.0").await
}

async fn peer_with_user_agent(ownership: Ownership, user_agent: &str) -> (CodexAdapter, Peer) {
  peer_with_child(ownership, user_agent, None).await
}

async fn peer_with_child(ownership: Ownership, user_agent: &str, child: Option<OwnedChild>) -> (CodexAdapter, Peer) {
  let (adapter, peer) = peer_with_connection(ownership.into(), user_agent, child).await;
  assert_eq!(adapter.descriptor().ownership, ownership);
  (adapter, peer)
}

async fn peer_with_connection(
  connection: Connection,
  user_agent: &str,
  child: Option<OwnedChild>,
) -> (CodexAdapter, Peer) {
  let (adapter, native) = tokio::io::duplex(1024 * 1024);
  let (reader, writer) = tokio::io::split(adapter);
  let (native_reader, native_writer) = tokio::io::split(native);
  let mut peer = Peer {
    reader: framing::RpcReader::new(native_reader),
    writer: native_writer,
  };
  let initialize = tokio::spawn(async move {
    let options = EndpointOptions::new("test-codex");
    if connection == Connection::External {
      CodexAdapter::attach(options, reader, writer).await
    } else {
      let (transport, incoming) = Transport::stdio(reader, writer, child, options.request_timeout);
      CodexAdapter::initialize(options, connection, transport, incoming, None).await
    }
  });
  let request = peer.next().await;
  assert_eq!(request["method"], "initialize");
  assert_eq!(request["params"]["clientInfo"]["name"], "tokn_session");
  assert_eq!(request["params"]["capabilities"]["experimentalApi"], true);
  peer
    .answer(&request, json!({"userAgent":user_agent,"future":"preserved"}))
    .await;
  let initialized = peer.next().await;
  assert_eq!(initialized["method"], "initialized");
  assert!(initialized.get("id").is_none());
  let adapter = initialize.await.unwrap().unwrap();
  assert_eq!(adapter.descriptor().provider, Provider::Codex);
  (adapter, peer)
}

async fn attach_bound() -> (CodexAdapter, Peer) {
  let (adapter, mut peer) = attach().await;
  bind_test_thread(&adapter, &mut peer).await;
  (adapter, peer)
}

async fn bind_test_thread(adapter: &CodexAdapter, peer: &mut Peer) -> SessionTarget {
  let copy = adapter.clone();
  let resume = tokio::spawn(async move { copy.resume_thread("thread-one").await });
  let request = peer.next().await;
  assert_eq!(request["method"], "thread/resume");
  assert_eq!(request["params"], json!({"threadId":"thread-one","excludeTurns":true}));
  peer
    .answer(
      &request,
      json!({"thread":thread("thread-one","idle"),"model":"native-model","modelProvider":"local"}),
    )
    .await;
  let target = resume.await.unwrap().unwrap();
  assert_eq!(target.session_id.as_deref(), Some("thread-one"));
  target
}

const NAMED_MCP_USER_AGENT: &str = "Codex Desktop/0.163.0-alpha.11 (Linux; arm64)";

const ROSTER_PARENT: &str = "00000000-0000-7000-8000-000000000001";
const ROSTER_ACTIVE_CHILD: &str = "00000000-0000-7000-8000-000000000002";
const ROSTER_IDLE_CHILD: &str = "00000000-0000-7000-8000-000000000003";
const ROSTER_OTHER_PARENT: &str = "00000000-0000-7000-8000-000000000004";
const ROSTER_OTHER_CHILD: &str = "00000000-0000-7000-8000-000000000005";

async fn bound_roster_fixture() -> (CodexAdapter, Peer, SessionTarget) {
  let (adapter, mut peer) = peer_with_user_agent(Ownership::Attached, NAMED_MCP_USER_AGENT).await;
  let copy = adapter.clone();
  let bind = tokio::spawn(async move { copy.resume_thread(ROSTER_PARENT).await });
  let request = peer.next().await;
  assert_eq!(request["method"], "thread/resume");
  peer
    .answer(&request, json!({"thread":thread(ROSTER_PARENT,"idle")}))
    .await;
  (adapter, peer, bind.await.unwrap().unwrap())
}

fn request_roster(adapter: &CodexAdapter, target: &SessionTarget) -> JoinHandle<Result<Reply, InteractionError>> {
  let adapter = adapter.clone();
  let target = target.clone();
  tokio::spawn(async move {
    adapter
      .execute(InteractionRequest {
        request_id: "fixture-codex-roster".into(),
        target,
        command: Command::ListSubagents,
      })
      .await
  })
}

async fn roster_page(peer: &mut Peer) -> Value {
  let request = peer.next().await;
  assert_eq!(request["method"], wire::THREAD_LOADED_LIST);
  assert_eq!(request["params"]["limit"], 16);
  assert!(request["id"].as_str().unwrap().starts_with("tokn:private:"));
  request
}

fn roster_thread(id: &str, parent: Option<&str>, status: Value) -> Value {
  json!({
    "thread": {
      "id":id,"parentThreadId":parent,"status":status,"ephemeral":true,
      "agentNickname":"Fixture","agentRole":"explorer","preview":"PRIVATE_FIXTURE",
      "cwd":"/private/fixture","turns":[{"input":"PRIVATE_FIXTURE"}]
    }
  })
}

async fn roster_read(peer: &mut Peer) -> Value {
  let request = peer.next().await;
  assert_eq!(request["method"], "thread/read");
  assert_eq!(request["params"]["includeTurns"], false);
  assert!(request["id"].as_str().unwrap().starts_with("tokn:private:"));
  request
}

fn verify_resident_root(adapter: &CodexAdapter, target: &SessionTarget) -> JoinHandle<Result<(), InteractionError>> {
  let adapter = adapter.clone();
  let target = target.clone();
  tokio::spawn(async move { adapter.verify_resident_session(&target).await })
}

#[tokio::test]
async fn verifies_an_exact_resident_codex_root_using_only_private_metadata() {
  let (adapter, mut peer) = peer_with_user_agent(Ownership::Managed, NAMED_MCP_USER_AGENT).await;
  let target = bind_test_thread(&adapter, &mut peer).await;
  for status in [
    json!({"type":"idle"}),
    json!({"type":"active","activeFlags":["waitingOnApproval"]}),
  ] {
    let verification = verify_resident_root(&adapter, &target);
    let request = roster_read(&mut peer).await;
    assert_eq!(request["params"], json!({"threadId":"thread-one","includeTurns":false}));
    peer.answer(&request, roster_thread("thread-one", None, status)).await;
    verification.await.unwrap().unwrap();
  }
  assert!(
    tokio::time::timeout(Duration::from_millis(30), peer.reader.read_frame())
      .await
      .is_err()
  );
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn refuses_nonresident_or_unproven_codex_roots() {
  let (adapter, mut peer) = peer_with_user_agent(Ownership::Managed, NAMED_MCP_USER_AGENT).await;
  let target = bind_test_thread(&adapter, &mut peer).await;
  let mut no_parent_evidence = roster_thread("thread-one", None, json!({"type":"idle"}));
  no_parent_evidence["thread"]
    .as_object_mut()
    .unwrap()
    .remove("parentThreadId");
  for (reply, kind) in [
    (
      roster_thread("thread-one", None, json!({"type":"notLoaded"})),
      ErrorKind::StaleTarget,
    ),
    (
      roster_thread("thread-one", None, json!({"type":"systemError"})),
      ErrorKind::Unavailable,
    ),
    (
      roster_thread("thread-one", Some(ROSTER_PARENT), json!({"type":"idle"})),
      ErrorKind::StaleTarget,
    ),
    (
      roster_thread("another-thread", None, json!({"type":"idle"})),
      ErrorKind::Unavailable,
    ),
    (
      roster_thread("thread-one", None, json!({"type":"active"})),
      ErrorKind::Unavailable,
    ),
    (no_parent_evidence, ErrorKind::Unavailable),
  ] {
    let verification = verify_resident_root(&adapter, &target);
    let request = roster_read(&mut peer).await;
    peer.answer(&request, reply).await;
    let error = verification.await.unwrap().unwrap_err();
    assert_eq!(error.kind, kind);
    assert!(!error.message.contains("PRIVATE_FIXTURE"));
  }
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn refuses_residency_verification_for_attached_stale_or_unbound_targets_without_rpc() {
  let (adapter, mut peer) = peer_with_user_agent(Ownership::Managed, NAMED_MCP_USER_AGENT).await;
  let target = bind_test_thread(&adapter, &mut peer).await;
  for wrong in [
    SessionTarget {
      instance_id: "previous-instance".into(),
      ..target.clone()
    },
    SessionTarget {
      session_id: Some("unbound-thread".into()),
      ..target.clone()
    },
  ] {
    assert_eq!(
      adapter.verify_resident_session(&wrong).await.unwrap_err().kind,
      ErrorKind::StaleTarget
    );
  }
  assert!(
    tokio::time::timeout(Duration::from_millis(30), peer.reader.read_frame())
      .await
      .is_err()
  );
  adapter.close().await.unwrap();

  let (attached, mut peer) = peer_with_user_agent(Ownership::Attached, NAMED_MCP_USER_AGENT).await;
  let target = bind_test_thread(&attached, &mut peer).await;
  assert_eq!(
    attached.verify_resident_session(&target).await.unwrap_err().kind,
    ErrorKind::Unsupported
  );
  assert!(
    tokio::time::timeout(Duration::from_millis(30), peer.reader.read_frame())
      .await
      .is_err()
  );
  attached.close().await.unwrap();
}

#[tokio::test]
async fn rejects_a_codex_root_closed_before_the_residency_reply() {
  let (adapter, mut peer) = peer_with_user_agent(Ownership::Managed, NAMED_MCP_USER_AGENT).await;
  let target = bind_test_thread(&adapter, &mut peer).await;
  let verification = verify_resident_root(&adapter, &target);
  let request = roster_read(&mut peer).await;
  peer
    .send(json!({"method":"thread/closed","params":{"threadId":"thread-one"}}))
    .await;
  peer
    .answer(&request, roster_thread("thread-one", None, json!({"type":"idle"})))
    .await;
  assert_eq!(verification.await.unwrap().unwrap_err().kind, ErrorKind::StaleTarget);
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn codex_roster_reads_only_loaded_native_metadata_and_projects_active_exact_children() {
  let (adapter, mut peer, target) = bound_roster_fixture().await;
  let operations = adapter.descriptor().capabilities;
  assert!(operations.supports(Operation::ListSubagents));
  assert!(!operations.supports(Operation::CancelSubagent));
  let mut events = adapter.subscribe();
  let roster = request_roster(&adapter, &target);
  let first = roster_page(&mut peer).await;
  assert!(first["params"].get("cursor").is_none());
  peer
    .answer(
      &first,
      json!({"data":[ROSTER_PARENT,ROSTER_ACTIVE_CHILD], "nextCursor":ROSTER_ACTIVE_CHILD}),
    )
    .await;
  let second = roster_page(&mut peer).await;
  assert_eq!(second["params"]["cursor"], ROSTER_ACTIVE_CHILD);
  peer
    .answer(
      &second,
      json!({"data":[ROSTER_IDLE_CHILD,ROSTER_OTHER_PARENT,ROSTER_OTHER_CHILD], "nextCursor":null}),
    )
    .await;
  let mut expected = BTreeMap::from([
    (
      ROSTER_ACTIVE_CHILD,
      (
        Some(ROSTER_PARENT),
        json!({"type":"active","activeFlags":["waitingOnUserInput","waitingOnApproval"]}),
      ),
    ),
    (ROSTER_IDLE_CHILD, (Some(ROSTER_PARENT), json!({"type":"idle"}))),
    (ROSTER_OTHER_PARENT, (None, json!({"type":"idle"}))),
    (
      ROSTER_OTHER_CHILD,
      (Some(ROSTER_OTHER_PARENT), json!({"type":"active","activeFlags":[]})),
    ),
  ]);
  for _ in 0..expected.len() {
    let request = roster_read(&mut peer).await;
    let id = request["params"]["threadId"].as_str().unwrap();
    let (parent, status) = expected.remove(id).expect("exact listed candidate");
    peer.answer(&request, roster_thread(id, parent, status)).await;
  }
  let parent = roster_read(&mut peer).await;
  assert_eq!(parent["params"]["threadId"], ROSTER_PARENT);
  peer
    .answer(&parent, roster_thread(ROSTER_PARENT, None, json!({"type":"idle"})))
    .await;
  let Reply::Subagents(children) = roster.await.unwrap().unwrap() else {
    panic!("expected Codex child projection");
  };
  assert_eq!(
    children,
    [Subagent {
      id: ROSTER_ACTIVE_CHILD.into(),
      session_id: ROSTER_ACTIVE_CHILD.into(),
      kind: "explorer".into(),
      description: String::new(),
      execution_id: None,
      codex: Some(CodexChildStatus {
        nickname: Some("Fixture".into()),
        ephemeral: true,
        waiting_on_approval: true,
        waiting_on_user_input: true,
      }),
    }]
  );
  assert_eq!(
    adapter
      .inner
      .snapshot
      .lock()
      .unwrap()
      .sessions
      .keys()
      .map(String::as_str)
      .collect::<Vec<_>>(),
    [ROSTER_PARENT]
  );
  assert!(matches!(events.try_recv(), Err(broadcast::error::TryRecvError::Empty)));
}

#[tokio::test]
async fn codex_roster_rejects_an_unbound_target_and_unsupported_versions_without_native_reads() {
  let (adapter, mut peer) = peer_with_user_agent(Ownership::Attached, NAMED_MCP_USER_AGENT).await;
  let target = SessionTarget {
    runtime_id: adapter.descriptor().runtime_id,
    instance_id: adapter.descriptor().instance_id,
    session_id: Some(ROSTER_PARENT.into()),
  };
  assert_eq!(
    request_roster(&adapter, &target).await.unwrap().unwrap_err().kind,
    ErrorKind::StaleTarget
  );
  assert!(
    tokio::time::timeout(Duration::from_millis(25), peer.reader.read_frame())
      .await
      .is_err()
  );

  for user_agent in ["codex/0.162.0 (Linux)", "unnegotiated"] {
    let (adapter, mut peer) = peer_with_user_agent(Ownership::Attached, user_agent).await;
    let descriptor = adapter.descriptor();
    assert!(!descriptor.capabilities.supports(Operation::ListSubagents));
    let target = SessionTarget {
      runtime_id: descriptor.runtime_id,
      instance_id: descriptor.instance_id,
      ..target.clone()
    };
    assert_eq!(
      request_roster(&adapter, &target).await.unwrap().unwrap_err().kind,
      ErrorKind::Unsupported
    );
    assert!(
      tokio::time::timeout(Duration::from_millis(25), peer.reader.read_frame())
        .await
        .is_err()
    );
  }
}

#[tokio::test]
async fn codex_roster_fails_closed_on_repeated_or_exhausted_loaded_pages() {
  for repeat in [true, false] {
    let (adapter, mut peer, target) = bound_roster_fixture().await;
    let roster = request_roster(&adapter, &target);
    let page_count = if repeat { 2 } else { 8 };
    let mut cursor = Value::Null;
    for index in 0..page_count {
      let request = roster_page(&mut peer).await;
      assert_eq!(request["params"]["cursor"], cursor);
      let id = if repeat {
        ROSTER_PARENT.to_owned()
      } else {
        format!("00000000-0000-7000-8000-{:012x}", index + 1)
      };
      cursor = json!(id);
      peer.answer(&request, json!({"data":[id],"nextCursor":id})).await;
    }
    let error = roster.await.unwrap().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unavailable);
    assert_eq!(error.message.contains("exceeds"), !repeat);
    assert!(
      tokio::time::timeout(Duration::from_millis(25), peer.reader.read_frame())
        .await
        .is_err()
    );
  }
}

#[tokio::test]
async fn codex_roster_rejects_inconsistent_metadata_or_a_parent_that_closes_during_read() {
  let (adapter, mut peer, target) = bound_roster_fixture().await;
  let mut unknown_parent = roster_thread(ROSTER_ACTIVE_CHILD, Some(ROSTER_PARENT), json!({"type":"idle"}));
  unknown_parent["thread"]
    .as_object_mut()
    .unwrap()
    .remove("parentThreadId");
  for reply in [
    unknown_parent,
    roster_thread(
      ROSTER_IDLE_CHILD,
      Some(ROSTER_PARENT),
      json!({"type":"active","activeFlags":[]}),
    ),
    roster_thread(ROSTER_ACTIVE_CHILD, Some(ROSTER_PARENT), json!({"type":"notLoaded"})),
  ] {
    let roster = request_roster(&adapter, &target);
    let page = roster_page(&mut peer).await;
    peer
      .answer(
        &page,
        json!({"data":[ROSTER_PARENT,ROSTER_ACTIVE_CHILD],"nextCursor":null}),
      )
      .await;
    let read = roster_read(&mut peer).await;
    assert_eq!(read["params"]["threadId"], ROSTER_ACTIVE_CHILD);
    peer.answer(&read, reply).await;
    let error = roster.await.unwrap().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unavailable);
    assert!(!error.message.contains("PRIVATE_FIXTURE"));
  }
  let roster = request_roster(&adapter, &target);
  let page = roster_page(&mut peer).await;
  peer
    .answer(&page, json!({"data":[ROSTER_PARENT],"nextCursor":null}))
    .await;
  let read = roster_read(&mut peer).await;
  assert_eq!(read["params"]["threadId"], ROSTER_PARENT);
  peer
    .send(json!({"method":"thread/closed","params":{"threadId":ROSTER_PARENT}}))
    .await;
  peer
    .answer(&read, roster_thread(ROSTER_PARENT, None, json!({"type":"idle"})))
    .await;
  assert_eq!(roster.await.unwrap().unwrap_err().kind, ErrorKind::StaleTarget);
}

fn approval_callback(id: u64, session: &str) -> Value {
  json!({
    "id":id,"method":"item/commandExecution/requestApproval","params":{
      "threadId":session,"turnId":"fixture-turn","itemId":"fixture-item","kind":"command","command":"printf fixture",
      "availableDecisions":["accept",{"acceptWithExecpolicyAmendment":{"execpolicyAmendment":["printf"]}},"cancel"]
    }
  })
}

async fn verify_child_callback_read(peer: &mut Peer, child_parent: &str) {
  let parent = roster_read(peer).await;
  assert_eq!(parent["params"]["threadId"], ROSTER_PARENT);
  peer
    .answer(&parent, roster_thread(ROSTER_PARENT, None, json!({"type":"idle"})))
    .await;
  let child = roster_read(peer).await;
  assert_eq!(child["params"]["threadId"], ROSTER_ACTIVE_CHILD);
  peer
    .answer(
      &child,
      roster_thread(
        ROSTER_ACTIVE_CHILD,
        Some(child_parent),
        json!({"type":"active","activeFlags":["waitingOnApproval"]}),
      ),
    )
    .await;
}

#[tokio::test]
async fn codex_child_callbacks_are_listed_only_for_a_fresh_exact_direct_relationship() {
  let (adapter, mut peer, target) = bound_roster_fixture().await;
  assert!(adapter.descriptor().capabilities.supports(Operation::ChildInteractions));
  let mut events = adapter.subscribe();
  for (request_id, session) in [(12, ROSTER_ACTIVE_CHILD), (13, ROSTER_OTHER_CHILD), (14, ROSTER_PARENT)] {
    peer.send(approval_callback(request_id, session)).await;
    assert_eq!(next_interaction(&mut events).await.session_id.as_deref(), Some(session));
  }
  let listing = execute(
    &adapter,
    InteractionRequest {
      request_id: "list-child-callbacks".into(),
      target,
      command: Command::PendingChildInteractions,
    },
  );
  let parent = roster_read(&mut peer).await;
  assert_eq!(parent["params"]["threadId"], ROSTER_PARENT);
  peer
    .answer(&parent, roster_thread(ROSTER_PARENT, None, json!({"type":"idle"})))
    .await;
  for _ in 0..2 {
    let read = roster_read(&mut peer).await;
    let id = read["params"]["threadId"].as_str().unwrap();
    let parent = match id {
      ROSTER_ACTIVE_CHILD => ROSTER_PARENT,
      ROSTER_OTHER_CHILD => ROSTER_OTHER_PARENT,
      _ => panic!("unexpected pending candidate"),
    };
    peer
      .answer(
        &read,
        roster_thread(
          id,
          Some(parent),
          json!({"type":"active","activeFlags":["waitingOnApproval"]}),
        ),
      )
      .await;
  }
  let Reply::ChildInteractions(items) = listing.await.unwrap().unwrap() else {
    panic!("expected addressed child callbacks");
  };
  assert_eq!(items.len(), 1);
  assert_eq!(items[0].interaction_id, "request:12");
  assert_eq!(items[0].session_id.as_deref(), Some(ROSTER_ACTIVE_CHILD));
  assert_eq!(items[0].native["permission_decisions"], json!(["allow_once", "cancel"]));
  assert_eq!(
    adapter
      .inner
      .snapshot
      .lock()
      .unwrap()
      .bound
      .iter()
      .map(String::as_str)
      .collect::<Vec<_>>(),
    [ROSTER_PARENT]
  );
}

#[tokio::test]
async fn codex_child_callback_cancel_reuses_the_exact_address_without_binding_or_implied_denial() {
  let (adapter, mut peer, target) = bound_roster_fixture().await;
  let mut events = adapter.subscribe();
  peer.send(approval_callback(25, ROSTER_ACTIVE_CHILD)).await;
  let child_callback = next_interaction(&mut events).await;
  let child_request = |request_id: &str, child: &str, response| InteractionRequest {
    request_id: request_id.into(),
    target: target.clone(),
    command: Command::RespondChild {
      child_session_id: child.into(),
      interaction_id: child_callback.interaction_id.clone(),
      response,
    },
  };
  let cancel = InteractionResponse::Permission {
    decision: PermissionDecision::Cancel,
  };
  let forged = adapter
    .execute(child_request("forged-child", ROSTER_OTHER_CHILD, cancel.clone()))
    .await
    .unwrap_err();
  assert_eq!(forged.kind, ErrorKind::StaleTarget);
  let direct = adapter
    .execute(request(
      &adapter,
      "direct-child",
      Some(ROSTER_ACTIVE_CHILD),
      Command::Respond {
        interaction_id: child_callback.interaction_id.clone(),
        response: cancel.clone(),
      },
    ))
    .await
    .unwrap_err();
  assert_eq!(direct.kind, ErrorKind::StaleTarget);
  assert!(
    tokio::time::timeout(Duration::from_millis(25), peer.reader.read_frame())
      .await
      .is_err()
  );

  let mismatch = execute(
    &adapter,
    child_request("mismatched-parent", ROSTER_ACTIVE_CHILD, cancel.clone()),
  );
  verify_child_callback_read(&mut peer, ROSTER_OTHER_PARENT).await;
  assert_eq!(mismatch.await.unwrap().unwrap_err().kind, ErrorKind::StaleTarget);
  for (id, response) in [
    (
      "explicit-deny",
      InteractionResponse::Permission {
        decision: PermissionDecision::Deny,
      },
    ),
    ("generic-reject", InteractionResponse::Reject),
  ] {
    let deny = execute(&adapter, child_request(id, ROSTER_ACTIVE_CHILD, response));
    verify_child_callback_read(&mut peer, ROSTER_PARENT).await;
    assert_eq!(deny.await.unwrap().unwrap_err().kind, ErrorKind::Unsupported);
  }
  let cancel_request = child_request("exact-child-cancel", ROSTER_ACTIVE_CHILD, cancel);
  let cancelled = execute(&adapter, cancel_request.clone());
  verify_child_callback_read(&mut peer, ROSTER_PARENT).await;
  assert_eq!(peer.next().await, json!({"id":25,"result":{"decision":"cancel"}}));
  assert!(matches!(cancelled.await.unwrap().unwrap(), Reply::Acknowledged));
  assert!(matches!(
    adapter.execute(cancel_request).await.unwrap(),
    Reply::Acknowledged
  ));
  assert!(
    tokio::time::timeout(Duration::from_millis(25), peer.reader.read_frame())
      .await
      .is_err()
  );
  assert_eq!(
    adapter
      .inner
      .snapshot
      .lock()
      .unwrap()
      .bound
      .iter()
      .map(String::as_str)
      .collect::<Vec<_>>(),
    [ROSTER_PARENT]
  );
}

async fn named_mcp_fixture() -> (CodexAdapter, Peer, SessionTarget) {
  let (adapter, mut peer) = peer_with_user_agent(Ownership::Attached, NAMED_MCP_USER_AGENT).await;
  assert!(adapter.descriptor().capabilities.named_mcp_server_status);
  let target = bind_test_thread(&adapter, &mut peer).await;
  (adapter, peer, target)
}

fn request_named_mcp(
  adapter: &CodexAdapter,
  target: &SessionTarget,
) -> JoinHandle<Result<CodexMcpServerState, InteractionError>> {
  let adapter = adapter.clone();
  let target = target.clone();
  tokio::spawn(async move { adapter.codex_mcp_server_status(&target, "fixture").await })
}

async fn named_mcp_rpc(peer: &mut Peer) -> Value {
  let request = peer.next().await;
  assert_eq!(request["method"], wire::MCP_SERVER_STATUS_LIST);
  assert_eq!(
    request["params"],
    json!({"threadId":"thread-one","serverName":"fixture","detail":"toolsAndAuthOnly","limit":1})
  );
  request
}

#[tokio::test]
async fn named_mcp_status_projects_only_exact_runtime_connection_states() {
  let (adapter, mut peer, target) = named_mcp_fixture().await;
  for (native, expected) in [
    (Some("notStarted"), CodexMcpServerState::NotStarted),
    (Some("starting"), CodexMcpServerState::Starting),
    (Some("connected"), CodexMcpServerState::Connected),
    (
      Some("authenticationRequired"),
      CodexMcpServerState::AuthenticationRequired,
    ),
    (Some("failed"), CodexMcpServerState::Failed),
    (Some("cancelled"), CodexMcpServerState::Cancelled),
    (Some("disabled"), CodexMcpServerState::Disabled),
    (Some("futureStatus"), CodexMcpServerState::Unknown),
    (None, CodexMcpServerState::Unknown),
  ] {
    let read = request_named_mcp(&adapter, &target);
    let rpc = named_mcp_rpc(&mut peer).await;
    peer
      .answer(
        &rpc,
        json!({
          "data": [{
            "name":"fixture","runtimeStatus":native,"authStatus":"oAuth",
            "tools":{"private_tool":{}},
            "httpOrigin":"https://example.test",
            "toolsError":"private diagnostic"
          }],
          "nextCursor":null
        }),
      )
      .await;
    assert_eq!(read.await.unwrap().unwrap(), expected);
  }

  let read = request_named_mcp(&adapter, &target);
  let rpc = named_mcp_rpc(&mut peer).await;
  peer.answer(&rpc, json!({"data":[],"nextCursor":null})).await;
  assert_eq!(read.await.unwrap().unwrap(), CodexMcpServerState::NotReported);
}

#[tokio::test]
async fn named_mcp_status_requires_versioned_support_and_exact_binding_before_writing() {
  for user_agent in ["codex/0.158.0 (Linux)", "codex/not-a-version (Linux)", "unknown"] {
    let (adapter, mut peer) = peer_with_user_agent(Ownership::Attached, user_agent).await;
    assert!(!adapter.descriptor().capabilities.named_mcp_server_status);
    let target = bind_test_thread(&adapter, &mut peer).await;
    assert_eq!(
      adapter
        .codex_mcp_server_status(&target, "fixture")
        .await
        .unwrap_err()
        .kind,
      ErrorKind::Unsupported
    );
    assert!(
      tokio::time::timeout(Duration::from_millis(25), peer.reader.read_frame())
        .await
        .is_err()
    );
  }

  let (adapter, mut peer, target) = named_mcp_fixture().await;
  for wrong in [
    SessionTarget {
      runtime_id: "other-runtime".into(),
      ..target.clone()
    },
    SessionTarget {
      instance_id: "other-instance".into(),
      ..target.clone()
    },
    SessionTarget {
      session_id: Some("unbound-thread".into()),
      ..target.clone()
    },
  ] {
    assert_eq!(
      adapter
        .codex_mcp_server_status(&wrong, "fixture")
        .await
        .unwrap_err()
        .kind,
      ErrorKind::StaleTarget
    );
  }
  assert_eq!(
    adapter
      .codex_mcp_server_status(&target, "fixture\n")
      .await
      .unwrap_err()
      .kind,
    ErrorKind::InvalidRequest
  );
  assert!(
    tokio::time::timeout(Duration::from_millis(25), peer.reader.read_frame())
      .await
      .is_err()
  );
}

#[tokio::test]
async fn named_mcp_status_sanitizes_native_errors_and_discards_a_closed_thread_reply() {
  let (adapter, mut peer, target) = named_mcp_fixture().await;
  let row = json!({"name":"fixture","runtimeStatus":"connected"});
  for invalid in [
    json!({"data":[{"name":"other","runtimeStatus":"connected"}],"nextCursor":null}),
    json!({"data":[row.clone(),row.clone()],"nextCursor":null}),
    json!({"data":[row.clone()],"nextCursor":"private cursor"}),
    json!({"data":[{"name":"fixture","runtimeStatus":1234}],"nextCursor":null}),
  ] {
    let read = request_named_mcp(&adapter, &target);
    let rpc = named_mcp_rpc(&mut peer).await;
    peer.answer(&rpc, invalid).await;
    let error = read.await.unwrap().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unavailable);
    assert_eq!(
      error.message,
      "Codex returned an incompatible named MCP status response"
    );
  }
  let read = request_named_mcp(&adapter, &target);
  let rpc = named_mcp_rpc(&mut peer).await;
  peer
    .send(json!({"id":rpc["id"],"error":{"code":-32601,"message":"private native diagnostic"}}))
    .await;
  let error = read.await.unwrap().unwrap_err();
  assert_eq!(error.kind, ErrorKind::Unsupported);
  assert!(!error.message.contains("private"));

  let read = request_named_mcp(&adapter, &target);
  let rpc = named_mcp_rpc(&mut peer).await;
  peer
    .send(json!({"method":"thread/closed","params":{"threadId":"thread-one"}}))
    .await;
  peer.answer(&rpc, json!({"data":[row],"nextCursor":null})).await;
  assert_eq!(read.await.unwrap().unwrap_err().kind, ErrorKind::StaleTarget);
  assert!(adapter.descriptor().capabilities.named_mcp_server_status);
  adapter.close().await.unwrap();
  assert!(!adapter.descriptor().capabilities.named_mcp_server_status);
}

#[test]
fn classifies_only_known_resume_rejections_for_the_requested_id() {
  use ThreadResumeFailure::{ActiveWriter, Archived, Other, RolloutNotFound};
  let id = "thread-one";
  let not_found = "Codex RPC -32600: no rollout found for thread id thread-one";
  let archived =
    "Codex RPC -32600: session thread-one is archived. Run `codex unarchive thread-one` to unarchive it first.";
  for (kind, message, expected) in [
    (ErrorKind::Rejected, not_found, RolloutNotFound),
    (ErrorKind::Rejected, archived, Archived),
    (
      ErrorKind::Rejected,
      "Codex RPC -32600: thread thread-one already has an active writer",
      ActiveWriter,
    ),
    (
      ErrorKind::Rejected,
      "Codex RPC -32600: thread thread-two already has an active writer",
      Other,
    ),
    (
      ErrorKind::Rejected,
      "Codex RPC -32603: thread thread-one already has an active writer",
      Other,
    ),
    (
      ErrorKind::Rejected,
      "Codex RPC -32600: thread thread-one already has a live local writer",
      Other,
    ),
    (ErrorKind::Unavailable, not_found, Other),
    (
      ErrorKind::Rejected,
      "Codex RPC -32602: no rollout found for thread id thread-one",
      Other,
    ),
    (
      ErrorKind::Rejected,
      "Codex RPC -32600: no rollout found for thread id thread-two",
      Other,
    ),
    (
      ErrorKind::Rejected,
      "Codex RPC -32600: no rollout found for thread id thread-one (other context)",
      Other,
    ),
    (
      ErrorKind::Rejected,
      "Codex RPC -32600: session thread-one is archived. Run `codex unarchive thread-two` to unarchive it first.",
      Other,
    ),
  ] {
    assert_eq!(
      classify_thread_resume_failure(id, &InteractionError::new(kind, message)),
      expected
    );
  }
}

const QUEUE_REQUEST_ID: &str = "01a0c923-943a-7820-b93f-15e26e7e7cd4";

#[tokio::test]
async fn a_held_host_lease_only_permits_queueing_on_a_verified_resident_cli_thread() {
  let directory = tempfile::tempdir().unwrap();
  let selected = directory.path().join("selected.jsonl");
  let other = directory.path().join("other.jsonl");
  std::fs::write(&selected, "fixture").unwrap();
  std::fs::write(&other, "fixture").unwrap();
  let input = MessageInput {
    text: "for the current writer".into(),
    ..Default::default()
  };
  for connection in [Connection::External, Connection::Private] {
    let (adapter, mut peer) = peer_with_connection(connection, NAMED_MCP_USER_AGENT, None).await;
    let result = tokio::select! {
      result = adapter.queue_after_writer_conflict(
        WriterConflict::SessionLease, "thread-one", &selected, QUEUE_REQUEST_ID, &input,
      ) => result,
      _ = peer.next() => panic!("contacted a server that cannot prove a shared writer"),
    };
    assert_eq!(result.unwrap_err().kind, ErrorKind::Conflict);
  }

  let (adapter, mut peer) = peer_with_connection(Connection::CliDaemon, NAMED_MCP_USER_AGENT, None).await;
  for (id, path, status, ephemeral, expected) in [
    ("thread-one", &selected, "notLoaded", false, ErrorKind::Conflict),
    ("thread-one", &selected, "systemError", false, ErrorKind::Conflict),
    ("thread-one", &selected, "unknown", false, ErrorKind::Conflict),
    ("thread-one", &selected, "idle", true, ErrorKind::Conflict),
    ("thread-other", &selected, "idle", false, ErrorKind::StaleTarget),
    ("thread-one", &other, "idle", false, ErrorKind::StaleTarget),
  ] {
    let task = {
      let adapter = adapter.clone();
      let selected = selected.clone();
      let input = input.clone();
      tokio::spawn(async move {
        adapter
          .queue_after_writer_conflict(
            WriterConflict::SessionLease,
            "thread-one",
            &selected,
            QUEUE_REQUEST_ID,
            &input,
          )
          .await
      })
    };
    let read = peer.next().await;
    assert_eq!(read["method"], "thread/read");
    assert_eq!(read["params"], json!({"threadId":"thread-one","includeTurns":false}));
    peer
      .answer(
        &read,
        json!({"thread":{"id":id,"path":path,"status":{"type":status},"ephemeral":ephemeral}}),
      )
      .await;
    let result = tokio::select! {
      result = task => result.unwrap(),
      _ = peer.next() => panic!("unverified thread received a second request"),
    };
    assert_eq!(result.unwrap_err().kind, expected);
  }
  assert!(adapter.inner.snapshot.lock().unwrap().bound.is_empty());
}

#[tokio::test]
async fn external_writer_queue_checks_rollout_and_sends_only_native_queue_add() {
  check_writer_queue(WriterConflict::Native, Connection::Private, json!({"type":"notLoaded"})).await;
}

#[tokio::test]
async fn a_held_host_lease_can_queue_to_an_idle_or_active_shared_cli_thread() {
  for status in [json!({"type":"idle"}), json!({"type":"active", "activeFlags":[]})] {
    check_writer_queue(WriterConflict::SessionLease, Connection::CliDaemon, status).await;
  }
}

async fn check_writer_queue(conflict: WriterConflict, connection: Connection, status: Value) {
  let directory = tempfile::tempdir().unwrap();
  let plain = directory.path().join("rollout-with-continuation-id.jsonl");
  let compressed = plain.with_extension("jsonl.zst");
  std::fs::write(&compressed, "fixture").unwrap();
  let (adapter, mut peer) = peer_with_connection(connection, NAMED_MCP_USER_AGENT, None).await;
  let task = {
    let adapter = adapter.clone();
    tokio::spawn(async move {
      adapter
        .queue_after_writer_conflict(
          conflict,
          "thread-one",
          &compressed,
          QUEUE_REQUEST_ID,
          &MessageInput {
            text: "queue this".into(),
            ..Default::default()
          },
        )
        .await
    })
  };
  let read = peer.next().await;
  assert_eq!(read["method"], "thread/read");
  assert_eq!(read["params"], json!({"threadId":"thread-one", "includeTurns":false}));
  peer
    .answer(
      &read,
      json!({"thread":{"id":"thread-one", "path":plain, "status":status, "ephemeral":false}}),
    )
    .await;
  let queue = peer.next().await;
  assert_eq!(queue["method"], "thread/queue/add");
  assert_eq!(
    queue["params"],
    json!({
      "threadId":"thread-one",
      "input":[{"type":"text", "text":"queue this", "text_elements":[]}],
      "clientUserMessageId":QUEUE_REQUEST_ID,
    })
  );
  peer
    .answer(
      &queue,
      json!({"queuedSubmission":{
        "id":"queued-message",
        "clientUserMessageId":QUEUE_REQUEST_ID,
        "input":queue["params"]["input"],
      }}),
    )
    .await;
  task.await.unwrap().unwrap();
  assert!(adapter.inner.snapshot.lock().unwrap().bound.is_empty());
}

#[tokio::test]
async fn external_writer_queue_keeps_mismatched_identity_and_ambiguous_replies_distinct() {
  let directory = tempfile::tempdir().unwrap();
  let selected = directory.path().join("selected-segment.jsonl");
  let other = directory.path().join("other-segment.jsonl");
  std::fs::write(&selected, "fixture").unwrap();
  std::fs::write(&other, "fixture").unwrap();
  let (adapter, mut peer) = attach().await;
  for (read_id, read_path, reply, expected) in [
    ("thread-other", &selected, None, ErrorKind::StaleTarget),
    ("thread-one", &other, None, ErrorKind::StaleTarget),
    (
      "thread-one",
      &selected,
      Some(json!({"result":{"queuedSubmission":{
        "id":"queued-item", "clientUserMessageId":"different-id",
      }}})),
      ErrorKind::Uncertain,
    ),
    (
      "thread-one",
      &selected,
      Some(json!({"error":{"code":-32603,"message":"private queue diagnostic"}})),
      ErrorKind::Uncertain,
    ),
    (
      "thread-one",
      &selected,
      Some(json!({"error":{"code":-32601,"message":"method not found"}})),
      ErrorKind::Unsupported,
    ),
  ] {
    let task = {
      let adapter = adapter.clone();
      let selected = selected.clone();
      tokio::spawn(async move {
        adapter
          .queue_external_writer(
            "thread-one",
            &selected,
            QUEUE_REQUEST_ID,
            &MessageInput {
              text: "queue this".into(),
              ..Default::default()
            },
          )
          .await
      })
    };
    let read = peer.next().await;
    assert_eq!(read["method"], "thread/read");
    peer
      .answer(
        &read,
        json!({"thread":{"id":read_id, "path":read_path, "status":{"type":"notLoaded"}}}),
      )
      .await;
    if let Some(mut reply) = reply {
      let queue = peer.next().await;
      assert_eq!(queue["method"], "thread/queue/add");
      reply["id"] = queue["id"].clone();
      peer.send(reply).await;
    }
    let error = task.await.unwrap().unwrap_err();
    assert_eq!(error.kind, expected);
    assert!(!error.message.contains("private queue diagnostic"));
  }
  assert!(
    tokio::time::timeout(Duration::from_millis(25), peer.reader.read_frame())
      .await
      .is_err()
  );
}

#[tokio::test]
async fn explicit_rollout_resume_checks_id_and_path_before_binding() {
  let directory = tempfile::tempdir().unwrap();
  let rollout = directory.path().join("fixture rollout.jsonl");
  let other = directory.path().join("other.jsonl");
  for (reply_id, reply_path, accepted) in [
    ("thread-one", Some(&rollout), true),
    ("thread-one", Some(&other), false),
    ("thread-one", None, false),
    ("thread-two", Some(&rollout), false),
  ] {
    let (adapter, mut peer) = peer_with_ownership(Ownership::Managed).await;
    let copy = adapter.clone();
    let path = rollout.clone();
    let resume = tokio::spawn(async move { copy.resume_thread_from_rollout("thread-one", &path).await });
    let request = peer.next().await;
    assert_eq!(request["method"], "thread/resume");
    assert_eq!(
      request["params"],
      json!({"threadId":"thread-one","path":rollout,"excludeTurns":true})
    );
    let mut native_thread = thread(reply_id, "idle");
    if let Some(path) = reply_path {
      native_thread["path"] = json!(path);
    }
    peer.answer(&request, json!({"thread":native_thread})).await;
    let resumed = resume.await.unwrap();
    if accepted {
      assert_eq!(resumed.unwrap().session_id.as_deref(), Some("thread-one"));
    } else {
      assert_eq!(resumed.unwrap_err().kind, ErrorKind::Uncertain);
    }
    {
      let snapshot = adapter.inner.snapshot.lock().unwrap();
      assert_eq!(snapshot.bound.contains("thread-one"), accepted);
      assert!(!snapshot.bound.contains("thread-two"));
      assert_eq!(snapshot.sessions.contains_key("thread-one"), accepted);
      assert!(!snapshot.sessions.contains_key("thread-two"));
    }
    adapter.close().await.unwrap();
  }
}

#[tokio::test]
async fn explicit_rollout_resume_refuses_attached_and_invalid_paths_without_writing() {
  let directory = tempfile::tempdir().unwrap();
  let (attached, mut peer) = attach().await;
  let error = attached
    .resume_thread_from_rollout("thread-one", &directory.path().join("fixture.jsonl"))
    .await
    .unwrap_err();
  assert_eq!(error.kind, ErrorKind::Unsupported);
  assert!(
    tokio::time::timeout(Duration::from_millis(30), peer.reader.read_frame())
      .await
      .is_err()
  );
  attached.close().await.unwrap();

  let (managed, mut peer) = peer_with_ownership(Ownership::Managed).await;
  for invalid in [
    PathBuf::from("relative.jsonl"),
    directory.path().join("fixture.jsonl.zst"),
  ] {
    let error = managed
      .resume_thread_from_rollout("thread-one", &invalid)
      .await
      .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
  }
  assert!(
    tokio::time::timeout(Duration::from_millis(30), peer.reader.read_frame())
      .await
      .is_err()
  );
  managed.close().await.unwrap();
}

pub(super) fn request(adapter: &CodexAdapter, id: &str, session: Option<&str>, command: Command) -> InteractionRequest {
  let descriptor = adapter.descriptor();
  InteractionRequest {
    request_id: id.into(),
    target: SessionTarget {
      runtime_id: descriptor.runtime_id,
      instance_id: descriptor.instance_id,
      session_id: session.map(str::to_owned),
    },
    command,
  }
}

fn execute(adapter: &CodexAdapter, request: InteractionRequest) -> JoinHandle<Result<Reply, InteractionError>> {
  let adapter = adapter.clone();
  tokio::spawn(async move { adapter.execute(request).await })
}

fn thread(id: &str, status: &str) -> Value {
  json!({"id":id,"status":{"type":status},"model":"native-model","modelProvider":"local","name":"A native thread","turns":[]})
}

fn message(text: &str, delivery: DeliveryMode) -> Command {
  Command::Message {
    input: MessageInput {
      text: text.into(),
      ..Default::default()
    },
    delivery,
  }
}

async fn next_interaction(events: &mut broadcast::Receiver<RuntimeEvent>) -> PendingInteraction {
  loop {
    let event = tokio::time::timeout(Duration::from_secs(3), events.recv())
      .await
      .unwrap()
      .unwrap();
    if let RuntimeEventKind::InteractionRequested(interaction) = event.kind {
      return interaction;
    }
  }
}

#[tokio::test]
async fn creation_preserves_native_history_descriptor_without_sending_input() {
  let (adapter, mut peer) = attach().await;
  let copy = adapter.clone();
  let creation = tokio::spawn(async move {
    copy
      .create_thread_with_descriptor(ThreadOptions {
        cwd: Some("/test/project".into()),
        ephemeral: Some(false),
        ..Default::default()
      })
      .await
  });
  let native = peer.next().await;
  assert_eq!(native["method"], "thread/start");
  assert_eq!(native["params"], json!({"cwd":"/test/project", "ephemeral":false}));
  let mut created = thread("created-thread", "idle");
  created["cwd"] = json!("/test/project");
  created["path"] = json!("/native/history/not-created-yet.jsonl");
  created["ephemeral"] = json!(false);
  peer
    .answer(
      &native,
      json!({"thread":created,"model":"native-model","modelProvider":"local","cwd":"/test/project"}),
    )
    .await;
  let created = creation.await.unwrap().unwrap();
  assert_eq!(created.target.session_id.as_deref(), Some("created-thread"));
  assert_eq!(created.working_directory, PathBuf::from("/test/project"));
  assert_eq!(
    created.history_path,
    Some(PathBuf::from("/native/history/not-created-yet.jsonl"))
  );
  assert!(!created.ephemeral);
  assert!(
    tokio::time::timeout(Duration::from_millis(30), peer.reader.read_frame())
      .await
      .is_err()
  );
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn managed_web_search_policy_overrides_native_config_at_thread_start() {
  let (adapter, mut peer) = peer_with_user_agent(Ownership::Managed, NAMED_MCP_USER_AGENT).await;
  let creation = tokio::spawn(async move {
    adapter
      .create_thread_with_descriptor_and_web_search_policy(
        ThreadOptions {
          cwd: Some("/test/project".into()),
          config: BTreeMap::from([
            ("web_search".into(), json!("cached")),
            ("model_reasoning_effort".into(), json!("low")),
          ]),
          ephemeral: Some(false),
          ..Default::default()
        },
        wire::CodexWebSearchPolicy::Disabled,
      )
      .await
  });
  let request = peer.next().await;
  assert_eq!(request["method"], "thread/start");
  assert_eq!(
    request["params"],
    json!({"cwd":"/test/project","ephemeral":false,"config":{"web_search":"disabled","model_reasoning_effort":"low"}})
  );
  let mut created = thread("created-thread", "idle");
  created["cwd"] = json!("/test/project");
  created["path"] = json!("/native/history/session.jsonl");
  created["ephemeral"] = json!(false);
  peer
    .answer(
      &request,
      json!({"thread":created,"model":"native-model","modelProvider":"local"}),
    )
    .await;
  assert_eq!(
    creation.await.unwrap().unwrap().target.session_id.as_deref(),
    Some("created-thread")
  );
}

#[tokio::test]
async fn managed_web_search_policy_applies_to_both_native_resume_paths() {
  for path in [None, Some("/fixture/verified rollout.jsonl")] {
    let (adapter, mut peer) = peer_with_user_agent(Ownership::Managed, NAMED_MCP_USER_AGENT).await;
    let resume = tokio::spawn(async move {
      let policy = wire::CodexWebSearchPolicy::Disabled;
      match path {
        Some(path) => {
          adapter
            .resume_thread_from_rollout_with_web_search_policy("thread-one", Path::new(path), policy)
            .await
        }
        None => adapter.resume_thread_with_web_search_policy("thread-one", policy).await,
      }
    });
    let request = peer.next().await;
    assert_eq!(request["method"], "thread/resume");
    let mut params = json!({"threadId":"thread-one","excludeTurns":true,"config":{"web_search":"disabled"}});
    let mut resumed = thread("thread-one", "idle");
    if let Some(path) = path {
      params["path"] = json!(path);
      resumed["path"] = json!(path);
    }
    assert_eq!(request["params"], params);
    peer.answer(&request, json!({"thread":resumed})).await;
    assert_eq!(resume.await.unwrap().unwrap().session_id.as_deref(), Some("thread-one"));
  }
}

fn disabled_view_image() -> ManagedThreadConfig<'static> {
  ManagedThreadConfig {
    view_image_policy: wire::CodexViewImagePolicy::Disabled,
    ..Default::default()
  }
}

async fn answer_view_image_requirements(peer: &mut Peer, requirements: Value) {
  let request = peer.next().await;
  assert_eq!(request["method"], wire::CONFIG_REQUIREMENTS_READ);
  assert_eq!(request["params"], Value::Null);
  assert!(request["id"].as_str().unwrap().starts_with("tokn:private:"));
  peer.answer(&request, json!({"requirements":requirements})).await;
}

async fn view_image_feature_request(peer: &mut Peer, id: &str) -> Value {
  let request = peer.next().await;
  assert_eq!(request["method"], wire::EXPERIMENTAL_FEATURE_LIST);
  assert_eq!(request["params"], json!({"threadId":id,"limit":256}));
  assert!(request["id"].as_str().unwrap().starts_with("tokn:private:"));
  request
}

fn view_image_feature(enabled: bool) -> Value {
  json!({"name":"view_image","stage":"stable","enabled":enabled})
}

async fn assert_unverified_view_image_cannot_send(adapter: &CodexAdapter, id: &str) {
  let descriptor = adapter.descriptor();
  let target = SessionTarget {
    runtime_id: descriptor.runtime_id,
    instance_id: descriptor.instance_id,
    session_id: Some(id.into()),
  };
  let result = tokio::time::timeout(
    Duration::from_secs(1),
    adapter.execute(InteractionRequest {
      request_id: format!("unverified-{id}"),
      target,
      command: Command::Message {
        input: MessageInput {
          text: "Fixture".into(),
          ..Default::default()
        },
        delivery: DeliveryMode::Prompt,
      },
    }),
  )
  .await
  .expect("unverified thread attempted native input")
  .unwrap_err();
  assert_eq!(result.kind, ErrorKind::StaleTarget);
}

#[tokio::test]
async fn managed_view_image_policy_checks_effective_state_before_start_binding() {
  let (adapter, mut peer) = peer_with_user_agent(Ownership::Managed, NAMED_MCP_USER_AGENT).await;
  let caller = adapter.clone();
  let creation = tokio::spawn(async move {
    caller
      .create_thread_with_managed_config(
        ThreadOptions {
          cwd: Some("/test/project".into()),
          ephemeral: Some(false),
          config: BTreeMap::from([
            ("features".into(), json!({"memories":true})),
            ("model_reasoning_effort".into(), json!("low")),
          ]),
          ..Default::default()
        },
        ManagedThreadConfig {
          web_search_policy: wire::CodexWebSearchPolicy::Disabled,
          ..disabled_view_image()
        },
      )
      .await
  });
  answer_view_image_requirements(&mut peer, Value::Null).await;
  let request = peer.next().await;
  assert_eq!(request["method"], "thread/start");
  assert_eq!(
    request["params"]["config"],
    json!({
      "features.view_image":false, "features.memories":true, "model_reasoning_effort":"low", "web_search":"disabled"
    })
  );
  let mut native = thread("view-image-start", "idle");
  native["cwd"] = json!("/test/project");
  native["ephemeral"] = json!(false);
  native["path"] = json!("/test/history/session.jsonl");
  peer
    .answer(
      &request,
      json!({"thread":native,"model":"native-model","modelProvider":"local"}),
    )
    .await;
  let check = view_image_feature_request(&mut peer, "view-image-start").await;
  assert_unverified_view_image_cannot_send(&adapter, "view-image-start").await;
  peer
    .answer(&check, json!({"data":[view_image_feature(false)],"nextCursor":null}))
    .await;
  let thread = creation.await.unwrap().unwrap();
  assert_eq!(thread.target.session_id.as_deref(), Some("view-image-start"));
  assert!(
    adapter
      .inner
      .snapshot
      .lock()
      .unwrap()
      .bound
      .contains("view-image-start")
  );
  assert_eq!(adapter.inner.snapshot.lock().unwrap().unverified_policy_opens, 0);
}

#[tokio::test]
async fn managed_view_image_policy_checks_both_native_resume_paths() {
  for path in [None, Some("/test/legacy/session.jsonl")] {
    let (adapter, mut peer) = peer_with_user_agent(Ownership::Managed, NAMED_MCP_USER_AGENT).await;
    let caller = adapter.clone();
    let resume = tokio::spawn(async move {
      caller
        .resume_thread_with_managed_config(
          "thread-one",
          Some(Path::new("/test/project")),
          path.map(Path::new),
          disabled_view_image(),
        )
        .await
    });
    answer_view_image_requirements(&mut peer, json!({"featureRequirements":{"shell_tool":true}})).await;
    let request = peer.next().await;
    assert_eq!(request["method"], "thread/resume");
    assert_eq!(request["params"]["cwd"], "/test/project");
    assert_eq!(request["params"]["path"].as_str(), path);
    assert_eq!(request["params"]["config"], json!({"features.view_image":false}));
    let mut native = thread("thread-one", "idle");
    native["cwd"] = json!("/test/project");
    native["path"] = json!(path);
    peer.answer(&request, json!({"thread":native})).await;
    let check = view_image_feature_request(&mut peer, "thread-one").await;
    assert!(!adapter.inner.snapshot.lock().unwrap().bound.contains("thread-one"));
    peer
      .answer(&check, json!({"data":[view_image_feature(false)],"nextCursor":null}))
      .await;
    assert_eq!(resume.await.unwrap().unwrap().session_id.as_deref(), Some("thread-one"));
    assert!(adapter.inner.snapshot.lock().unwrap().bound.contains("thread-one"));
    let warm = adapter
      .resume_thread_with_managed_config("thread-one", None, None, disabled_view_image())
      .await
      .unwrap_err();
    assert!(matches!(warm, ManagedThreadResumeError::NotActivated(error) if error.kind == ErrorKind::Conflict));
    assert!(
      tokio::time::timeout(Duration::from_millis(25), peer.reader.read_frame())
        .await
        .is_err()
    );
  }
}

#[tokio::test]
async fn ambiguous_enabled_or_stale_view_image_readback_never_authorizes_input() {
  for (page, closed) in [
    (json!({"data":[view_image_feature(true)],"nextCursor":null}), false),
    (
      json!({"data":[view_image_feature(false),view_image_feature(false)],"nextCursor":null}),
      false,
    ),
    (json!({"data":[view_image_feature(false)],"nextCursor":"opaque"}), false),
    (json!({"data":[],"nextCursor":null}), false),
    (json!({"data":[view_image_feature(false)],"nextCursor":null}), true),
  ] {
    let (adapter, mut peer) = peer_with_user_agent(Ownership::Managed, NAMED_MCP_USER_AGENT).await;
    let caller = adapter.clone();
    let resume = tokio::spawn(async move {
      caller
        .resume_thread_with_managed_config("thread-one", None, None, disabled_view_image())
        .await
    });
    answer_view_image_requirements(&mut peer, Value::Null).await;
    let request = peer.next().await;
    peer
      .answer(&request, json!({"thread":thread("thread-one", "idle")}))
      .await;
    let check = view_image_feature_request(&mut peer, "thread-one").await;
    if closed {
      peer
        .send(json!({"method":"thread/closed","params":{"threadId":"thread-one"}}))
        .await;
    }
    peer.answer(&check, page).await;
    let error = resume.await.unwrap().unwrap_err();
    assert!(matches!(error, ManagedThreadResumeError::Native(error) if error.kind == ErrorKind::Uncertain));
    assert_unverified_view_image_cannot_send(&adapter, "thread-one").await;
    if !closed {
      assert_eq!(
        adapter.resume_thread("thread-one").await.unwrap_err().kind,
        ErrorKind::Conflict
      );
    }
    assert!(
      tokio::time::timeout(Duration::from_millis(25), peer.reader.read_frame())
        .await
        .is_err()
    );
  }
}

#[tokio::test]
async fn view_image_policy_rejects_unverified_or_conflicting_configuration_before_native_open() {
  for (ownership, user_agent) in [
    (Ownership::Attached, NAMED_MCP_USER_AGENT),
    (Ownership::Managed, "codex/0.162.0 (Linux)"),
    (Ownership::Managed, "unknown"),
  ] {
    let (adapter, mut peer) = peer_with_user_agent(ownership, user_agent).await;
    assert_eq!(
      adapter
        .create_thread_with_managed_config(ThreadOptions::default(), disabled_view_image())
        .await
        .unwrap_err()
        .kind,
      ErrorKind::Unsupported
    );
    let resume = adapter
      .resume_thread_with_managed_config("thread-one", None, None, disabled_view_image())
      .await
      .unwrap_err();
    assert!(matches!(resume, ManagedThreadResumeError::NotActivated(error) if error.kind == ErrorKind::Unsupported));
    assert!(
      tokio::time::timeout(Duration::from_millis(25), peer.reader.read_frame())
        .await
        .is_err()
    );
  }
  let (adapter, mut peer) = peer_with_user_agent(Ownership::Managed, NAMED_MCP_USER_AGENT).await;
  for (key, value) in [
    ("features.view_image", json!(true)),
    ("features.view_image.enabled", json!(true)),
    ("features", json!({"view_image":false})),
  ] {
    let options = ThreadOptions {
      config: BTreeMap::from([(key.into(), value)]),
      ..Default::default()
    };
    assert_eq!(
      adapter
        .create_thread_with_managed_config(options, disabled_view_image())
        .await
        .unwrap_err()
        .kind,
      ErrorKind::InvalidRequest
    );
  }
  assert!(
    tokio::time::timeout(Duration::from_millis(25), peer.reader.read_frame())
      .await
      .is_err()
  );
}

#[tokio::test]
async fn view_image_policy_refuses_an_explicit_enterprise_requirement_before_open() {
  let (adapter, mut peer) = peer_with_user_agent(Ownership::Managed, NAMED_MCP_USER_AGENT).await;
  let caller = adapter.clone();
  let create = tokio::spawn(async move {
    caller
      .create_thread_with_managed_config(ThreadOptions::default(), disabled_view_image())
      .await
  });
  answer_view_image_requirements(&mut peer, json!({"featureRequirements":{"view_image":true}})).await;
  let error = create.await.unwrap().unwrap_err();
  assert_eq!(error.kind, ErrorKind::Conflict);
  assert_eq!(
    error.message,
    "Codex managed requirements require the stock image viewer"
  );
  let caller = adapter.clone();
  let resume = tokio::spawn(async move {
    caller
      .resume_thread_with_managed_config("thread-one", None, None, disabled_view_image())
      .await
  });
  answer_view_image_requirements(&mut peer, json!({"featureRequirements":{"view_image":true}})).await;
  assert!(
    matches!(resume.await.unwrap().unwrap_err(), ManagedThreadResumeError::NotActivated(error) if error.kind == ErrorKind::Conflict)
  );
  assert_eq!(adapter.inner.snapshot.lock().unwrap().unverified_policy_opens, 0);
  assert!(
    tokio::time::timeout(Duration::from_millis(25), peer.reader.read_frame())
      .await
      .is_err()
  );
}

#[tokio::test]
async fn view_image_policy_retains_generic_native_open_errors_as_unconfirmed() {
  let (adapter, mut peer) = peer_with_user_agent(Ownership::Managed, NAMED_MCP_USER_AGENT).await;
  let caller = adapter.clone();
  let create = tokio::spawn(async move {
    caller
      .create_thread_with_managed_config(ThreadOptions::default(), disabled_view_image())
      .await
  });
  answer_view_image_requirements(&mut peer, Value::Null).await;
  let request = peer.next().await;
  assert_eq!(request["method"], "thread/start");
  peer
    .send(json!({"method":"thread/started","params":{"thread":thread("unconfirmed-open", "idle")}}))
    .await;
  peer
    .send(json!({"id":request["id"],"error":{"code":-32603,"message":"fixture-private error setting client info"}}))
    .await;
  let error = create.await.unwrap().unwrap_err();
  assert_eq!(error.kind, ErrorKind::Uncertain);
  assert_eq!(
    error.message,
    "Codex did not confirm opening the thread with the managed image viewer policy"
  );
  assert_unverified_view_image_cannot_send(&adapter, "unconfirmed-open").await;
  assert_eq!(adapter.inner.snapshot.lock().unwrap().unverified_policy_opens, 1);
  assert!(
    tokio::time::timeout(Duration::from_millis(25), peer.reader.read_frame())
      .await
      .is_err()
  );
}

#[tokio::test]
async fn view_image_policy_bounds_unknown_opens_without_disabling_other_threads() {
  let (adapter, mut peer) = peer_with_user_agent(Ownership::Managed, NAMED_MCP_USER_AGENT).await;
  let caller = adapter.clone();
  let rejected = tokio::spawn(async move {
    caller
      .resume_thread_with_managed_config("thread-one", None, None, disabled_view_image())
      .await
  });
  answer_view_image_requirements(&mut peer, Value::Null).await;
  let rejected_native = peer.next().await;
  peer
    .send(
      json!({"id":rejected_native["id"],"error":{"code":-32600,"message":"no rollout found for thread id thread-one"}}),
    )
    .await;
  let ManagedThreadResumeError::Native(error) = rejected.await.unwrap().unwrap_err() else {
    panic!("Expected native missing rollout result");
  };
  assert_eq!(
    classify_thread_resume_failure("thread-one", &error),
    ThreadResumeFailure::RolloutNotFound
  );
  assert_eq!(adapter.inner.snapshot.lock().unwrap().unverified_policy_opens, 0);

  let caller = adapter.clone();
  let staged = tokio::spawn(async move {
    caller
      .resume_thread_with_managed_config("thread-one", None, None, disabled_view_image())
      .await
  });
  answer_view_image_requirements(&mut peer, Value::Null).await;
  let request = peer.next().await;
  peer
    .answer(&request, json!({"thread":thread("thread-one", "idle")}))
    .await;
  let check = view_image_feature_request(&mut peer, "thread-one").await;
  peer
    .answer(&check, json!({"data":[view_image_feature(true)],"nextCursor":null}))
    .await;
  assert!(
    matches!(staged.await.unwrap().unwrap_err(), ManagedThreadResumeError::Native(error) if error.kind == ErrorKind::Uncertain)
  );
  assert_eq!(adapter.inner.snapshot.lock().unwrap().unverified_policy_opens, 1);
  peer
    .send(json!({"method":"thread/closed","params":{"threadId":"thread-one"}}))
    .await;
  tokio::time::timeout(Duration::from_secs(1), async {
    while adapter.inner.snapshot.lock().unwrap().unverified_policy_opens != 0 {
      tokio::task::yield_now().await;
    }
  })
  .await
  .unwrap();

  for _ in 0..view_image::MAX_UNVERIFIED_POLICY_OPENS {
    let caller = adapter.clone();
    let create = tokio::spawn(async move {
      caller
        .create_thread_with_managed_config(ThreadOptions::default(), disabled_view_image())
        .await
    });
    answer_view_image_requirements(&mut peer, Value::Null).await;
    let request = peer.next().await;
    assert_eq!(request["method"], "thread/start");
    peer.answer(&request, json!({"thread":{"id":null}})).await;
    assert_eq!(create.await.unwrap().unwrap_err().kind, ErrorKind::Uncertain);
  }
  let caller = adapter.clone();
  let capped = tokio::spawn(async move {
    caller
      .resume_thread_with_managed_config("thread-one", None, None, disabled_view_image())
      .await
  });
  answer_view_image_requirements(&mut peer, Value::Null).await;
  assert!(
    matches!(capped.await.unwrap().unwrap_err(), ManagedThreadResumeError::NotActivated(error) if error.kind == ErrorKind::Unavailable)
  );
  assert!(
    tokio::time::timeout(Duration::from_millis(25), peer.reader.read_frame())
      .await
      .is_err()
  );
  let _target = bind_test_thread(&adapter, &mut peer).await;
  assert_eq!(
    adapter.inner.snapshot.lock().unwrap().unverified_policy_opens,
    view_image::MAX_UNVERIFIED_POLICY_OPENS
  );
}

const MANAGED_MCP_NAME: &str = "tokn_123456781234423482341234567890ab";

fn managed_mcp_fixture() -> BTreeMap<String, Value> {
  BTreeMap::from([(
    MANAGED_MCP_NAME.into(),
    json!({"url":"http://localhost/mcp", "env_http_headers":{"Authorization":"FIXTURE_AUTH"}}),
  )])
}

fn managed_mcp_config(servers: &BTreeMap<String, Value>) -> ManagedThreadConfig<'_> {
  ManagedThreadConfig {
    web_search_policy: wire::CodexWebSearchPolicy::Disabled,
    mcp_servers: Some(servers),
    ..Default::default()
  }
}

async fn request_managed_mcp_config(peer: &mut Peer) -> Value {
  let request = peer.next().await;
  assert_eq!(request["method"], wire::CONFIG_READ);
  assert_eq!(request["params"], json!({"cwd":"/test/project","includeLayers":false}));
  assert!(request["id"].as_str().unwrap().starts_with("tokn:private:"));
  request
}

#[tokio::test]
async fn managed_mcp_checks_exact_workspace_and_combines_native_start_overrides() {
  let (adapter, mut peer) = peer_with_user_agent(Ownership::Managed, NAMED_MCP_USER_AGENT).await;
  let creation = tokio::spawn(async move {
    adapter
      .create_thread_with_managed_config(
        ThreadOptions {
          cwd: Some("/test/project".into()),
          ephemeral: Some(false),
          ..Default::default()
        },
        managed_mcp_config(&managed_mcp_fixture()),
      )
      .await
  });
  let request = request_managed_mcp_config(&mut peer).await;
  peer
    .answer(
      &request,
      json!({"config":{"mcp_servers":{"existing":{"http_headers":{"Authorization":"PRIVATE_FIXTURE"}}}}}),
    )
    .await;
  let request = peer.next().await;
  assert_eq!(request["method"], "thread/start");
  assert_eq!(
    request["params"],
    json!({"cwd":"/test/project","ephemeral":false,"config":{"web_search":"disabled","mcp_servers":managed_mcp_fixture()}})
  );
  let mut created = thread("created-thread", "idle");
  created["cwd"] = json!("/test/project");
  created["path"] = json!("/native/history/session.jsonl");
  created["ephemeral"] = json!(false);
  peer
    .answer(
      &request,
      json!({"thread":created,"model":"native-model","modelProvider":"local"}),
    )
    .await;
  assert_eq!(
    creation.await.unwrap().unwrap().target.session_id.as_deref(),
    Some("created-thread")
  );
}

#[tokio::test]
async fn managed_mcp_checks_native_and_host_verified_resume_workspaces() {
  for path in [None, Some("/fixture/verified rollout.jsonl")] {
    let (adapter, mut peer) = peer_with_user_agent(Ownership::Managed, NAMED_MCP_USER_AGENT).await;
    let resume = tokio::spawn(async move {
      adapter
        .resume_thread_with_managed_config(
          "thread-one",
          path.map(|_| Path::new("/test/project")),
          path.map(Path::new),
          managed_mcp_config(&managed_mcp_fixture()),
        )
        .await
    });
    let mut resumed = thread("thread-one", "idle");
    resumed["cwd"] = json!("/test/project");
    if path.is_none() {
      let read = peer.next().await;
      assert_eq!(read["method"], "thread/read");
      assert_eq!(read["params"], json!({"threadId":"thread-one","includeTurns":false}));
      peer.answer(&read, json!({"thread":resumed})).await;
    }
    let preflight = request_managed_mcp_config(&mut peer).await;
    peer.answer(&preflight, json!({"config":{"mcp_servers":{}}})).await;
    let request = peer.next().await;
    assert_eq!(request["method"], "thread/resume");
    let mut params = json!({"threadId":"thread-one","excludeTurns":true,"cwd":"/test/project",
                           "config":{"web_search":"disabled","mcp_servers":managed_mcp_fixture()}});
    if let Some(path) = path {
      params["path"] = json!(path);
      resumed["path"] = json!(path);
    }
    assert_eq!(request["params"], params);
    peer.answer(&request, json!({"thread":resumed})).await;
    assert_eq!(resume.await.unwrap().unwrap().session_id.as_deref(), Some("thread-one"));
  }
}

#[tokio::test]
async fn managed_mcp_collision_and_malformed_config_never_reach_thread_resume() {
  for (native, kind) in [
    (
      json!({"config":{"mcp_servers":{(MANAGED_MCP_NAME):{"command":"PRIVATE_FIXTURE"}}}}),
      ErrorKind::InvalidRequest,
    ),
    (
      json!({"config":{"mcp_servers":{"existing":"PRIVATE_FIXTURE"}}}),
      ErrorKind::Unavailable,
    ),
  ] {
    let (adapter, mut peer) = peer_with_user_agent(Ownership::Managed, NAMED_MCP_USER_AGENT).await;
    let copy = adapter.clone();
    let resume = tokio::spawn(async move {
      copy
        .resume_thread_with_managed_config(
          "thread-one",
          Some(Path::new("/test/project")),
          None,
          managed_mcp_config(&managed_mcp_fixture()),
        )
        .await
    });
    let request = request_managed_mcp_config(&mut peer).await;
    peer.answer(&request, native).await;
    let ManagedThreadResumeError::NotActivated(error) = resume.await.unwrap().unwrap_err() else {
      panic!("managed MCP failure must happen before native resume");
    };
    assert_eq!(error.kind, kind);
    assert!(!error.message.contains("PRIVATE_FIXTURE"));
    assert!(
      tokio::time::timeout(Duration::from_millis(25), peer.reader.read_frame())
        .await
        .is_err()
    );
    adapter.close().await.unwrap();
  }
}

#[tokio::test]
async fn managed_mcp_does_not_read_config_on_attached_or_incompatible_servers() {
  for (ownership, user_agent) in [
    (Ownership::Attached, NAMED_MCP_USER_AGENT),
    (Ownership::Managed, "codex/0.162.0 (Linux)"),
    (Ownership::Managed, "unknown"),
  ] {
    let (adapter, mut peer) = peer_with_user_agent(ownership, user_agent).await;
    let servers = managed_mcp_fixture();
    let managed = ManagedThreadConfig {
      mcp_servers: Some(&servers),
      ..Default::default()
    };
    let error = adapter
      .create_thread_with_managed_config(
        ThreadOptions {
          cwd: Some("/test/project".into()),
          ..Default::default()
        },
        managed,
      )
      .await
      .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported);
    assert!(
      tokio::time::timeout(Duration::from_millis(25), peer.reader.read_frame())
        .await
        .is_err()
    );
  }
}

#[cfg(unix)]
fn child_with_managed_role(project: &Path) -> OwnedChild {
  let definition = wire::CodexSubagent {
    name: "explorer".into(),
    description: "Private fixture description".into(),
    developer_instructions: "Private fixture instructions\n[features]\nshell_tool = true".into(),
  };
  let files = subagents::RoleFiles::install(project, &[definition]).unwrap();
  let child = tokio::process::Command::new("/bin/sleep")
    .arg("60")
    .kill_on_drop(true)
    .spawn()
    .unwrap();
  OwnedChild::new(child, files)
}

#[cfg(unix)]
#[tokio::test]
async fn private_roles_compose_with_mcp_and_web_settings_on_start_and_both_resume_paths() {
  use std::os::unix::fs::PermissionsExt;

  let project = tempfile::tempdir().unwrap();
  let cwd = project.path().to_path_buf();
  let child = child_with_managed_role(&cwd);
  let (adapter, mut peer) = peer_with_child(Ownership::Managed, NAMED_MCP_USER_AGENT, Some(child)).await;
  let copy = adapter.clone();
  let start_cwd = cwd.clone();
  let creation = tokio::spawn(async move {
    copy
      .create_thread_with_managed_config(
        ThreadOptions {
          cwd: Some(start_cwd),
          ephemeral: Some(false),
          config: BTreeMap::from([("model_reasoning_effort".into(), json!("low"))]),
          ..Default::default()
        },
        managed_mcp_config(&managed_mcp_fixture()),
      )
      .await
  });
  let config_read = peer.next().await;
  assert_eq!(config_read["method"], wire::CONFIG_READ);
  assert_eq!(config_read["params"], json!({"cwd":cwd,"includeLayers":false}));
  peer.answer(&config_read, json!({"config":{"mcp_servers":{}}})).await;
  let start = peer.next().await;
  assert_eq!(start["method"], "thread/start");
  assert!(start["id"].as_str().unwrap().starts_with("tokn:private:"));
  let agents = start["params"]["config"]["agents"].clone();
  let role_path = PathBuf::from(agents["explorer"]["config_file"].as_str().unwrap());
  assert!(role_path.is_absolute());
  assert!(!role_path.starts_with(cwd.canonicalize().unwrap()));
  assert_eq!(
    std::fs::symlink_metadata(&role_path).unwrap().permissions().mode() & 0o777,
    0o400
  );
  let private_dir = role_path.parent().unwrap();
  assert_eq!(
    std::fs::metadata(private_dir).unwrap().permissions().mode() & 0o777,
    0o700
  );
  let document: toml::Table = toml::from_str(&std::fs::read_to_string(&role_path).unwrap()).unwrap();
  assert_eq!(document.len(), 1);
  assert_eq!(
    document["developer_instructions"].as_str(),
    Some("Private fixture instructions\n[features]\nshell_tool = true")
  );
  let mut thread = thread("thread-one", "idle");
  thread["cwd"] = json!(cwd);
  thread["ephemeral"] = json!(false);
  thread["path"] = json!("/fixture/history.jsonl");
  assert_eq!(
    start["params"],
    json!({"cwd":cwd,"ephemeral":false,"config":{
      "agents":{"explorer":{"description":"Private fixture description","config_file":role_path}},
      "web_search":"disabled","mcp_servers":managed_mcp_fixture(),"model_reasoning_effort":"low"
    }})
  );
  assert!(!start.to_string().contains("Private fixture instructions"));
  peer
    .answer(
      &start,
      json!({"thread":thread,"model":"native-model","modelProvider":"local"}),
    )
    .await;
  creation.await.unwrap().unwrap();

  for rollout in [None, Some(PathBuf::from("/fixture/history.jsonl"))] {
    let copy = adapter.clone();
    let resume_cwd = cwd.clone();
    let resume_rollout = rollout.clone();
    let resume = tokio::spawn(async move {
      copy
        .resume_thread_with_managed_config(
          "thread-one",
          Some(&resume_cwd),
          resume_rollout.as_deref(),
          managed_mcp_config(&managed_mcp_fixture()),
        )
        .await
    });
    let config_read = peer.next().await;
    assert_eq!(config_read["method"], wire::CONFIG_READ);
    assert_eq!(config_read["params"], json!({"cwd":cwd,"includeLayers":false}));
    peer.answer(&config_read, json!({"config":{"mcp_servers":{}}})).await;
    let request = peer.next().await;
    assert_eq!(request["method"], "thread/resume");
    assert!(request["id"].as_str().unwrap().starts_with("tokn:private:"));
    let mut params = json!({"threadId":"thread-one","cwd":cwd,"excludeTurns":true,
      "config":{"agents":agents,"web_search":"disabled","mcp_servers":managed_mcp_fixture()}});
    if let Some(path) = rollout {
      params["path"] = json!(path);
    }
    assert_eq!(request["params"], params);
    peer.answer(&request, json!({"thread":thread})).await;
    resume.await.unwrap().unwrap();
  }
  assert!(role_path.is_file());
  adapter.close().await.unwrap();
  assert!(!private_dir.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn private_roles_reject_raw_override_and_redact_native_errors() {
  let project = tempfile::tempdir().unwrap();
  let child = child_with_managed_role(project.path());
  let (adapter, mut peer) = peer_with_child(Ownership::Managed, NAMED_MCP_USER_AGENT, Some(child)).await;
  let error = adapter
    .create_thread(ThreadOptions {
      cwd: Some(project.path().into()),
      config: BTreeMap::from([("agents.explorer.config_file".into(), json!("private.toml"))]),
      ..Default::default()
    })
    .await
    .unwrap_err();
  assert_eq!(error.kind, ErrorKind::InvalidRequest);
  assert!(
    tokio::time::timeout(Duration::from_millis(30), peer.reader.read_frame())
      .await
      .is_err()
  );
  for (native_error, expected_failure) in [
    ("a private fixture diagnostic", ThreadResumeFailure::Other),
    (
      "no rollout found for thread id thread-one",
      ThreadResumeFailure::RolloutNotFound,
    ),
  ] {
    let copy = adapter.clone();
    let cwd = project.path().to_owned();
    let resume = tokio::spawn(async move {
      copy
        .resume_thread_with_managed_config("thread-one", Some(&cwd), None, ManagedThreadConfig::default())
        .await
    });
    let request = peer.next().await;
    assert_eq!(request["method"], "thread/resume");
    peer
      .send(json!({"id":request["id"],"error":{"code":-32600,"message":native_error}}))
      .await;
    let ManagedThreadResumeError::Native(error) = resume.await.unwrap().unwrap_err() else {
      panic!("expected a native resume rejection");
    };
    assert_eq!(classify_thread_resume_failure("thread-one", &error), expected_failure);
    assert!(!error.message.contains("private fixture diagnostic"));
  }
}

#[cfg(unix)]
#[tokio::test]
async fn older_codex_with_private_roles_refuses_thread_requests() {
  let project = tempfile::tempdir().unwrap();
  let child = child_with_managed_role(project.path());
  let (adapter, mut peer) = peer_with_child(Ownership::Managed, "codex/0.162.0 (Linux)", Some(child)).await;
  let error = adapter
    .create_thread(ThreadOptions {
      cwd: Some(project.path().to_owned()),
      ..Default::default()
    })
    .await
    .unwrap_err();
  assert_eq!(error.kind, ErrorKind::Unsupported);
  assert!(
    tokio::time::timeout(Duration::from_millis(30), peer.reader.read_frame())
      .await
      .is_err()
  );
}

#[cfg(unix)]
#[tokio::test]
async fn managed_role_startup_reports_preparation_and_reaped_initialization_failures() {
  let definitions = [wire::CodexSubagent {
    name: "explorer".into(),
    description: "Private fixture description".into(),
    developer_instructions: "Private fixture instructions".into(),
  }];
  let project = tempfile::tempdir().unwrap();
  let launch = |working_directory| LaunchOptions {
    executable: PathBuf::from("/bin/sh"),
    working_directory,
    arguments: vec!["-c".into(), "exit 1".into()],
    environment: BTreeMap::new(),
  };
  let rejected = CodexAdapter::spawn_with_subagents_and_cleanup(
    EndpointOptions::new("test-role-artifact"),
    launch(std::env::temp_dir().canonicalize().unwrap()),
    None,
    &definitions,
  )
  .await
  .err()
  .unwrap();
  assert!(rejected.cleanup_confirmed);
  assert!(rejected.error.message.contains("outside the selected checkout"));

  let exited = CodexAdapter::spawn_with_subagents_and_cleanup(
    EndpointOptions::new("test-role-initialize"),
    launch(project.path().to_owned()),
    None,
    &definitions,
  )
  .await
  .err()
  .unwrap();
  assert!(exited.cleanup_confirmed);
  assert!(!exited.error.message.contains("Private fixture"));
}

#[tokio::test]
async fn disabled_web_search_requires_a_supported_managed_app_server() {
  for (ownership, user_agent) in [
    (Ownership::Managed, "codex/0.81.0 (Linux)"),
    (Ownership::Managed, "unknown"),
    (Ownership::Attached, NAMED_MCP_USER_AGENT),
  ] {
    let (adapter, mut peer) = peer_with_user_agent(ownership, user_agent).await;
    let policy = wire::CodexWebSearchPolicy::Disabled;
    assert_eq!(
      adapter
        .create_thread_with_descriptor_and_web_search_policy(ThreadOptions::default(), policy)
        .await
        .unwrap_err()
        .kind,
      ErrorKind::Unsupported
    );
    assert_eq!(
      adapter
        .resume_thread_with_web_search_policy("thread-one", policy)
        .await
        .unwrap_err()
        .kind,
      ErrorKind::Unsupported
    );
    assert!(
      tokio::time::timeout(Duration::from_millis(25), peer.reader.read_frame())
        .await
        .is_err()
    );
    bind_test_thread(&adapter, &mut peer).await;
  }
}

#[tokio::test]
async fn creation_descriptor_mismatches_remain_uncertain() {
  for (field, value) in [
    ("cwd", json!("/another/project")),
    ("path", json!("relative.jsonl")),
    ("ephemeral", json!(true)),
  ] {
    let (adapter, mut peer) = attach().await;
    let copy = adapter.clone();
    let creation = tokio::spawn(async move {
      copy
        .create_thread_with_descriptor(ThreadOptions {
          cwd: Some("/test/project".into()),
          ephemeral: Some(false),
          ..Default::default()
        })
        .await
    });
    let native = peer.next().await;
    let mut created = thread("created-thread", "idle");
    created["cwd"] = json!("/test/project");
    created["path"] = json!("/native/history/session.jsonl");
    created["ephemeral"] = json!(false);
    created[field] = value;
    peer
      .answer(
        &native,
        json!({"thread":created,"model":"native-model","modelProvider":"local"}),
      )
      .await;
    assert_eq!(creation.await.unwrap().unwrap_err().kind, ErrorKind::Uncertain);
    adapter.close().await.unwrap();
  }
}

#[tokio::test]
async fn lost_creation_response_is_uncertain_and_relative_cwd_is_rejected_before_write() {
  let (adapter, mut peer) = attach().await;
  let error = adapter
    .create_thread_with_descriptor(ThreadOptions {
      cwd: Some("relative".into()),
      ..Default::default()
    })
    .await
    .unwrap_err();
  assert_eq!(error.kind, ErrorKind::InvalidRequest);
  let copy = adapter.clone();
  let creation = tokio::spawn(async move { copy.create_thread_with_descriptor(ThreadOptions::default()).await });
  let native = peer.next().await;
  assert_eq!(native["method"], "thread/start");
  drop(peer);
  assert_eq!(creation.await.unwrap().unwrap_err().kind, ErrorKind::Uncertain);
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn metadata_and_catalog_queries_never_resume_threads() {
  let (adapter, mut peer) = attach().await;
  let metadata = execute(
    &adapter,
    request(&adapter, "metadata", Some("thread-one"), Command::Metadata),
  );
  let read = peer.next().await;
  assert_eq!(read["method"], "thread/read");
  assert_eq!(read["params"], json!({"threadId":"thread-one","includeTurns":false}));
  peer
    .answer(&read, json!({"thread":thread("thread-one","notLoaded")}))
    .await;
  let Reply::Metadata(metadata) = metadata.await.unwrap().unwrap() else {
    panic!("missing metadata")
  };
  assert_eq!(metadata.name.as_deref(), Some("A native thread"));
  assert_eq!(metadata.version.as_deref(), Some("test-codex/1.0"));
  assert_eq!(metadata.model.unwrap().model_id, "native-model");

  let models = execute(&adapter, request(&adapter, "models", None, Command::Models));
  let page_one = peer.next().await;
  assert_eq!(page_one["method"], "model/list");
  peer
    .answer(
      &page_one,
      json!({"data":[
    {"id":"image-id","model":"image-model","displayName":"Image model","inputModalities":["text","image"]},
    {"id":"hidden","model":"hidden-model","displayName":"Hidden model","hidden":true}
  ],"nextCursor":"page-two"}),
    )
    .await;
  let page_two = peer.next().await;
  assert_eq!(page_two["method"], "model/list");
  assert_eq!(page_two["params"]["cursor"], "page-two");
  peer.answer(&page_two, json!({"data":[{"id":"unknown-id","model":"unknown-model","displayName":"Unknown modalities","inputModalities":null}],"nextCursor":null})).await;
  let Reply::Models(models) = models.await.unwrap().unwrap() else {
    panic!("missing catalog")
  };
  assert_eq!(models.len(), 2);
  assert!(models[0].supports_images);
  assert!(!models[1].supports_images);
  assert_eq!(models[0].model.model_id, "image-model");
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn stale_runtime_and_mismatched_native_thread_are_rejected() {
  let (adapter, mut peer) = attach().await;
  let mut stale = request(&adapter, "stale", Some("thread-one"), Command::State);
  stale.target.instance_id = "previous-instance".into();
  assert_eq!(adapter.execute(stale).await.unwrap_err().kind, ErrorKind::StaleTarget);
  let inspect = execute(&adapter, request(&adapter, "state", Some("thread-one"), Command::State));
  let read = peer.next().await;
  assert_eq!(read["method"], "thread/read");
  peer
    .answer(&read, json!({"thread":thread("different-thread","idle")}))
    .await;
  assert_eq!(inspect.await.unwrap().unwrap_err().kind, ErrorKind::StaleTarget);
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn stale_read_reply_cannot_overwrite_a_preceding_live_turn_notification() {
  let (adapter, mut peer) = attach_bound().await;
  let inspect = execute(
    &adapter,
    request(&adapter, "state-ordering", Some("thread-one"), Command::State),
  );
  let read = peer.next().await;
  peer.send(json!({"method":"turn/started","params":{"threadId":"thread-one","turn":{"id":"new-turn","status":"inProgress","items":[]}}})).await;
  // The server's asynchronous read may have captured its snapshot before the
  // live event, even though the response follows that event on the wire.
  peer.answer(&read, json!({"thread":thread("thread-one","idle")})).await;
  let Reply::State(state) = inspect.await.unwrap().unwrap() else {
    panic!("missing state")
  };
  assert_eq!(state.status, ExecutionState::Running);
  assert_eq!(state.revision.as_deref(), Some("new-turn"));
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn stale_resume_response_preserves_a_newer_live_turn_and_binds_thread() {
  let (adapter, mut peer) = attach().await;
  let copy = adapter.clone();
  let resume = tokio::spawn(async move { copy.resume_thread("thread-one").await });
  let native = peer.next().await;
  peer
    .send(json!({"method":"thread/started","params":{"thread":thread("thread-one","idle")}}))
    .await;
  peer.send(json!({"method":"turn/started","params":{"threadId":"thread-one","turn":{"id":"new-turn","status":"inProgress","items":[]}}})).await;
  peer
    .answer(
      &native,
      json!({"thread":thread("thread-one","idle"),"model":"native-model","modelProvider":"local"}),
    )
    .await;
  assert_eq!(resume.await.unwrap().unwrap().session_id.as_deref(), Some("thread-one"));
  let snapshot = adapter.inner.snapshot.lock().unwrap();
  assert_eq!(snapshot.sessions["thread-one"].state.status, ExecutionState::Running);
  assert_eq!(
    snapshot.sessions["thread-one"].state.revision.as_deref(),
    Some("new-turn")
  );
  drop(snapshot);
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn inspection_does_not_grant_control_and_unsupported_delivery_is_explicit() {
  let (adapter, mut peer) = attach().await;
  let inspect = execute(
    &adapter,
    request(&adapter, "inspect-only", Some("thread-one"), Command::State),
  );
  let read = peer.next().await;
  peer.answer(&read, json!({"thread":thread("thread-one","idle")})).await;
  inspect.await.unwrap().unwrap();
  let control = request(
    &adapter,
    "unbound-input",
    Some("thread-one"),
    message("hello", DeliveryMode::StartOrSteer),
  );
  assert_eq!(adapter.execute(control).await.unwrap_err().kind, ErrorKind::StaleTarget);
  adapter.close().await.unwrap();

  let (adapter, _peer) = attach_bound().await;
  for (id, delivery) in [
    ("native-prompt", DeliveryMode::Prompt),
    ("strict-start", DeliveryMode::Start),
    ("guide", DeliveryMode::Guide),
    ("queue", DeliveryMode::Queue),
  ] {
    let command = request(&adapter, id, Some("thread-one"), message("hello", delivery));
    assert_eq!(adapter.execute(command).await.unwrap_err().kind, ErrorKind::Unsupported);
  }
  let input = MessageInput {
    text: "with model".into(),
    model: Some(ModelIdentity {
      model_id: "another".into(),
      model_provider: None,
      display_name: None,
    }),
    ..Default::default()
  };
  let command = request(
    &adapter,
    "atomic-model",
    Some("thread-one"),
    Command::Message {
      input,
      delivery: DeliveryMode::StartOrSteer,
    },
  );
  assert_eq!(adapter.execute(command).await.unwrap_err().kind, ErrorKind::Unsupported);
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn mutation_receipts_prevent_duplicate_native_input_and_bind_payload() {
  let (adapter, mut peer) = attach_bound().await;
  let input = request(
    &adapter,
    "same-input",
    Some("thread-one"),
    message("hello", DeliveryMode::StartOrSteer),
  );
  let delivery = execute(&adapter, input.clone());
  let native = peer.next().await;
  assert_eq!(native["method"], "turn/start");
  assert_eq!(
    native["params"]["input"],
    json!([{"type":"text","text":"hello","text_elements":[]}])
  );
  assert!(native["params"].get("model").is_none());
  assert!(matches!(adapter.execute(input.clone()).await.unwrap(), Reply::Pending));
  peer
    .answer(
      &native,
      json!({"turn":{"id":"turn-one","status":"inProgress","items":[]}}),
    )
    .await;
  assert!(
    matches!(delivery.await.unwrap().unwrap(), Reply::Admission(receipt) if receipt.native_id.as_deref() == Some("turn-one"))
  );
  assert!(matches!(
    adapter.execute(input.clone()).await.unwrap(),
    Reply::Admission(_)
  ));
  let mut changed = input;
  changed.command = message("changed", DeliveryMode::StartOrSteer);
  assert_eq!(adapter.execute(changed).await.unwrap_err().kind, ErrorKind::Conflict);
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn cancelled_caller_does_not_cancel_admitted_delivery() {
  let (adapter, mut peer) = attach_bound().await;
  let input = request(
    &adapter,
    "cancelled-caller",
    Some("thread-one"),
    message("deliver once", DeliveryMode::StartOrSteer),
  );
  let delivery = execute(&adapter, input.clone());
  let native = peer.next().await;
  delivery.abort();
  let _ = delivery.await;
  peer
    .answer(
      &native,
      json!({"turn":{"id":"turn-one","status":"inProgress","items":[]}}),
    )
    .await;
  let outcome = tokio::time::timeout(Duration::from_secs(3), async {
    loop {
      match adapter.execute(input.clone()).await.unwrap() {
        Reply::Pending => tokio::task::yield_now().await,
        result => break result,
      }
    }
  })
  .await
  .unwrap();
  assert!(matches!(outcome, Reply::Admission(_)));
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn attached_steering_uses_passive_discovery_and_the_exact_turn_fence() {
  let (adapter, mut peer) = attach().await;
  let inspect = tokio::spawn({
    let adapter = adapter.clone();
    async move { adapter.inspect_active_thread("thread-one").await.unwrap() }
  });
  let read = peer.next().await;
  assert_eq!(read["method"], "thread/read");
  assert_eq!(read["params"], json!({"threadId":"thread-one","includeTurns":false}));
  let mut active = thread("thread-one", "active");
  active["cwd"] = json!("/fixture/project");
  active["path"] = json!("/fixture/history.jsonl");
  peer.answer(&read, json!({"thread":active})).await;
  let page = peer.next().await;
  assert_eq!(page["method"], "thread/turns/list");
  assert_eq!(page["params"]["limit"], 1);
  peer
    .answer(
      &page,
      json!({"data":[{"id":"turn-one","status":"inProgress","items":[]}]}),
    )
    .await;
  let active = inspect.await.unwrap();
  assert_eq!(active.working_directory(), Some(Path::new("/fixture/project")));
  assert_eq!(active.history_path(), Some(Path::new("/fixture/history.jsonl")));
  let send = tokio::spawn({
    let adapter = adapter.clone();
    async move {
      adapter
        .steer_active_thread(active, "receipt".into(), "Adjust it".into())
        .await
    }
  });
  let native = peer.next().await;
  assert_eq!(native["method"], "turn/steer");
  assert_eq!(native["params"]["threadId"], "thread-one");
  assert_eq!(native["params"]["expectedTurnId"], "turn-one");
  assert_eq!(native["params"]["input"][0]["text"], "Adjust it");
  peer.answer(&native, json!({"turnId":"turn-one"})).await;
  let receipt = send.await.unwrap().unwrap();
  assert_eq!(receipt.disposition, InputDisposition::Steered);
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn attached_steering_does_not_resume_an_idle_thread() {
  let (adapter, mut peer) = attach().await;
  let inspect = tokio::spawn({
    let adapter = adapter.clone();
    async move { adapter.inspect_active_thread("thread-one").await }
  });
  let read = peer.next().await;
  assert_eq!(read["method"], "thread/read");
  peer.answer(&read, json!({"thread":thread("thread-one", "idle")})).await;
  assert!(matches!(inspect.await.unwrap(), Err(error) if error.kind == ErrorKind::Conflict));
  adapter.close().await.unwrap();
  assert!(peer.reader.read_frame().await.unwrap().is_none());
}

#[tokio::test]
async fn strict_steering_uses_native_turn_identity_and_revision_fence() {
  let (adapter, mut peer) = attach_bound().await;
  let steer = execute(
    &adapter,
    request(
      &adapter,
      "steer",
      Some("thread-one"),
      message("adjust", DeliveryMode::Steer),
    ),
  );
  let read = peer.next().await;
  assert_eq!(read["method"], "thread/read");
  assert_eq!(read["params"]["includeTurns"], false);
  let state = thread("thread-one", "active");
  peer.answer(&read, json!({"thread":state})).await;
  let turns = peer.next().await;
  assert_eq!(turns["method"], "thread/turns/list");
  assert_eq!(
    turns["params"],
    json!({"threadId":"thread-one","limit":1,"sortDirection":"desc","itemsView":"notLoaded"})
  );
  peer
    .answer(
      &turns,
      json!({"data":[{"id":"turn-one","status":"inProgress","items":[]}],"nextCursor":null}),
    )
    .await;
  let native = peer.next().await;
  assert_eq!(native["method"], "turn/steer");
  assert_eq!(native["params"]["expectedTurnId"], "turn-one");
  peer.answer(&native, json!({"turnId":"turn-one"})).await;
  assert!(
    matches!(steer.await.unwrap().unwrap(), Reply::Admission(receipt) if receipt.disposition == InputDisposition::Steered)
  );

  let input = MessageInput {
    text: "stale adjustment".into(),
    expected_revision: Some("old-turn".into()),
    ..Default::default()
  };
  let fenced = execute(
    &adapter,
    request(
      &adapter,
      "fenced",
      Some("thread-one"),
      Command::Message {
        input,
        delivery: DeliveryMode::Steer,
      },
    ),
  );
  assert_eq!(fenced.await.unwrap().unwrap_err().kind, ErrorKind::Conflict);
  let mismatched = execute(
    &adapter,
    request(
      &adapter,
      "mismatched",
      Some("thread-one"),
      message("adjust", DeliveryMode::Steer),
    ),
  );
  let native = peer.next().await;
  assert_eq!(native["params"]["expectedTurnId"], "turn-one");
  peer.answer(&native, json!({"turnId":"another-turn"})).await;
  assert_eq!(mismatched.await.unwrap().unwrap_err().kind, ErrorKind::Uncertain);
  adapter.close().await.unwrap();
}

fn question(id: Value, session: &str, is_blocking: bool) -> Value {
  json!({"id":id,"method":"item/tool/requestUserInput","params":{
    "threadId":session,"turnId":"turn-one","itemId":"item-one","isBlocking":is_blocking,
    "questions":[{"id":"choose","header":"Choice","question":"Pick one","isOther":true,
      "options":[{"label":"First","description":"first option"},{"label":"Second","description":"second option"}]}]
  }})
}

#[tokio::test]
async fn async_questions_are_scoped_validate_answers_and_preserve_native_ids() {
  let (adapter, mut peer) = attach_bound().await;
  let mut events = adapter.subscribe();
  peer.send(question(json!(17), "thread-one", false)).await;
  let pending = next_interaction(&mut events).await;
  assert_eq!(pending.native["params"]["isBlocking"], false);
  assert!(pending.questions[0].allows_free_text);
  let response = InteractionResponse::Answers {
    answers: vec![QuestionAnswer {
      question_id: "choose".into(),
      answers: vec!["First".into()],
      custom: None,
    }],
  };
  let wrong_scope = request(
    &adapter,
    "wrong-scope",
    Some("thread-two"),
    Command::Respond {
      interaction_id: pending.interaction_id.clone(),
      response: response.clone(),
    },
  );
  assert_eq!(
    adapter.execute(wrong_scope).await.unwrap_err().kind,
    ErrorKind::StaleTarget
  );
  let invalid = request(
    &adapter,
    "invalid-answer",
    Some("thread-one"),
    Command::Respond {
      interaction_id: pending.interaction_id.clone(),
      response: InteractionResponse::Answers {
        answers: vec![QuestionAnswer {
          question_id: "choose".into(),
          answers: vec!["invented".into()],
          custom: None,
        }],
      },
    },
  );
  assert_eq!(
    adapter.execute(invalid).await.unwrap_err().kind,
    ErrorKind::InvalidRequest
  );
  let reply = execute(
    &adapter,
    request(
      &adapter,
      "answer",
      Some("thread-one"),
      Command::Respond {
        interaction_id: pending.interaction_id,
        response,
      },
    ),
  );
  let native = peer.next().await;
  assert_eq!(
    native,
    json!({"id":17,"result":{"answers":{"choose":{"answers":["First"]}}}})
  );
  assert!(matches!(reply.await.unwrap().unwrap(), Reply::Acknowledged));
  let Reply::Interactions(remaining) = adapter
    .execute(request(
      &adapter,
      "remaining",
      Some("thread-one"),
      Command::PendingInteractions,
    ))
    .await
    .unwrap()
  else {
    panic!("missing pending list")
  };
  assert!(remaining.is_empty());
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn selected_option_and_free_text_notes_follow_native_answer_shape() {
  let (adapter, mut peer) = attach_bound().await;
  let mut events = adapter.subscribe();
  peer.send(question(json!("notes"), "thread-one", true)).await;
  let pending = next_interaction(&mut events).await;
  let reply = execute(
    &adapter,
    request(
      &adapter,
      "with-notes",
      Some("thread-one"),
      Command::Respond {
        interaction_id: pending.interaction_id,
        response: InteractionResponse::Answers {
          answers: vec![QuestionAnswer {
            question_id: "choose".into(),
            answers: vec!["First".into()],
            custom: Some("with a detail".into()),
          }],
        },
      },
    ),
  );
  assert_eq!(
    peer.next().await,
    json!({"id":"notes","result":{"answers":{"choose":{"answers":["First","user_note: with a detail"]}}}})
  );
  assert!(matches!(reply.await.unwrap().unwrap(), Reply::Acknowledged));
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn externally_resolved_questions_cannot_be_answered_again() {
  let (adapter, mut peer) = attach_bound().await;
  let mut events = adapter.subscribe();
  peer.send(question(json!("external"), "thread-one", false)).await;
  let pending = next_interaction(&mut events).await;
  peer
    .send(json!({"method":"serverRequest/resolved","params":{"threadId":"thread-two","requestId":"external"}}))
    .await;
  peer
    .send(json!({"method":"serverRequest/resolved","params":{"threadId":"thread-one","requestId":"external"}}))
    .await;
  loop {
    let event = tokio::time::timeout(Duration::from_secs(3), events.recv())
      .await
      .unwrap()
      .unwrap();
    if matches!(event.kind, RuntimeEventKind::InteractionResolved { interaction_id } if interaction_id == pending.interaction_id)
    {
      break;
    }
  }
  let late = request(
    &adapter,
    "late-answer",
    Some("thread-one"),
    Command::Respond {
      interaction_id: pending.interaction_id,
      response: InteractionResponse::Reject,
    },
  );
  assert_eq!(adapter.execute(late).await.unwrap_err().kind, ErrorKind::StaleTarget);
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn duplicate_server_requests_preserve_pending_identity_and_conflicting_reuse_disconnects() {
  let (adapter, mut peer) = attach_bound().await;
  let mut events = adapter.subscribe();
  let original = question(json!(42), "thread-one", false);
  peer.send(original.clone()).await;
  let first = next_interaction(&mut events).await;
  peer.send(original).await;
  peer.send(question(json!("42"), "thread-one", false)).await;
  let second = next_interaction(&mut events).await;
  assert_ne!(first.interaction_id, second.interaction_id);
  let Reply::Interactions(pending) = adapter
    .execute(request(
      &adapter,
      "pending-two",
      Some("thread-one"),
      Command::PendingInteractions,
    ))
    .await
    .unwrap()
  else {
    panic!("missing pending requests")
  };
  assert_eq!(pending.len(), 2);
  let mut conflicting = question(json!(42), "thread-one", false);
  conflicting["params"]["questions"][0]["question"] = json!("different question using the same request ID");
  peer.send(conflicting).await;
  loop {
    let event = tokio::time::timeout(Duration::from_secs(3), events.recv())
      .await
      .unwrap()
      .unwrap();
    if let RuntimeEventKind::Disconnected { reason } = event.kind {
      assert!(reason.contains("reused"));
      break;
    }
  }
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn interrupt_checks_the_observed_turn_again_at_dispatch() {
  let (adapter, mut peer) = attach_bound().await;
  let mut events = adapter.subscribe();
  peer.send(json!({"method":"turn/started","params":{"threadId":"thread-one","turn":{"id":"new-turn","status":"inProgress"}}})).await;
  tokio::time::timeout(Duration::from_secs(3), async {
    while !matches!(events.recv().await.unwrap().kind, RuntimeEventKind::Native(native) if native["method"] == "turn/started") {}
  }).await.unwrap();
  let cancel = |id: &str| {
    execute(
      &adapter,
      request(
        &adapter,
        id,
        Some("thread-one"),
        Command::CancelTurn {
          execution_id: Some(id.into()),
        },
      ),
    )
  };
  let stale = tokio::time::timeout(Duration::from_secs(3), cancel("old-turn"))
    .await
    .unwrap()
    .unwrap();
  assert_eq!(stale.unwrap_err().kind, ErrorKind::StaleTarget);
  let current = cancel("new-turn");
  let rpc = peer.next().await;
  assert_eq!(rpc["method"], "turn/interrupt");
  assert_eq!(rpc["params"], json!({"threadId":"thread-one","turnId":"new-turn"}));
  peer.answer(&rpc, json!({})).await;
  assert!(matches!(current.await.unwrap(), Ok(Reply::Acknowledged)));
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn completion_of_an_older_turn_does_not_clear_current_running_state() {
  let (adapter, mut peer) = attach_bound().await;
  let mut events = adapter.subscribe();
  peer.send(json!({"method":"turn/started","params":{"threadId":"thread-one","turn":{"id":"new-turn","status":"inProgress"}}})).await;
  peer.send(json!({"method":"turn/completed","params":{"threadId":"thread-one","turn":{"id":"old-turn","status":"completed"}}})).await;
  loop {
    let event = tokio::time::timeout(Duration::from_secs(3), events.recv())
      .await
      .unwrap()
      .unwrap();
    if matches!(event.kind, RuntimeEventKind::Native(native) if native["method"] == "turn/completed") {
      break;
    }
  }
  let snapshot = adapter.inner.snapshot.lock().unwrap();
  assert_eq!(snapshot.sessions["thread-one"].state.status, ExecutionState::Running);
  assert_eq!(
    snapshot.sessions["thread-one"].state.revision.as_deref(),
    Some("new-turn")
  );
  drop(snapshot);
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn approval_responses_never_widen_native_decisions() {
  let (adapter, mut peer) = attach_bound().await;
  let mut events = adapter.subscribe();
  peer
    .send(
      json!({"id":"approve-command","method":"item/commandExecution/requestApproval","params":{
        "threadId":"thread-one","turnId":"turn-one","itemId":"item-one","command":"printf harmless",
        "availableDecisions":["decline",{"acceptWithExecpolicyAmendment":{"execpolicyAmendment":["printf"]}}]
      }}),
    )
    .await;
  let pending = next_interaction(&mut events).await;
  assert_eq!(pending.native["permission_decisions"], json!(["deny"]));
  for (id, decision) in [
    ("not-offered", PermissionDecision::AllowOnce),
    ("permanent", PermissionDecision::AllowAlways),
    ("cancel-not-offered", PermissionDecision::Cancel),
  ] {
    let result = adapter
      .execute(request(
        &adapter,
        id,
        Some("thread-one"),
        Command::Respond {
          interaction_id: pending.interaction_id.clone(),
          response: InteractionResponse::Permission { decision },
        },
      ))
      .await;
    assert_eq!(result.unwrap_err().kind, ErrorKind::Unsupported);
  }
  let deny = execute(
    &adapter,
    request(
      &adapter,
      "deny",
      Some("thread-one"),
      Command::Respond {
        interaction_id: pending.interaction_id,
        response: InteractionResponse::Permission {
          decision: PermissionDecision::Deny,
        },
      },
    ),
  );
  assert_eq!(
    peer.next().await,
    json!({"id":"approve-command","result":{"decision":"decline"}})
  );
  assert!(matches!(deny.await.unwrap().unwrap(), Reply::Acknowledged));
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn unadvertised_human_checkpoints_and_unknown_approval_kinds_fail_closed() {
  let (adapter, mut peer) = attach_bound().await;
  for kind in ["humanCommand", "futureCommand"] {
    peer
      .send(
        json!({"id":kind,"method":"item/commandExecution/requestApproval","params":{
          "threadId":"thread-one","turnId":"turn-one","itemId":"checkpoint","kind":kind,
          "command":"printf fixture","availableDecisions":["accept","decline","cancel"]
        }}),
      )
      .await;
    let response = peer.next().await;
    assert_eq!(response["id"], kind);
    if kind == "humanCommand" {
      assert_eq!(response["result"], json!({"decision":"decline"}));
    } else {
      assert_eq!(response["error"]["code"], -32601);
    }
  }
  let pending = adapter
    .execute(request(
      &adapter,
      "pending",
      Some("thread-one"),
      Command::PendingInteractions,
    ))
    .await
    .unwrap();
  assert!(matches!(pending,Reply::Interactions(pending) if pending.is_empty()));
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn unsupported_server_requests_receive_method_error_without_disconnect() {
  let (adapter, mut peer) = attach().await;
  peer
    .send(json!({"id":"future-request","method":"future/request","params":{"threadId":"thread-one"}}))
    .await;
  let error = peer.next().await;
  assert_eq!(error["id"], "future-request");
  assert_eq!(error["error"]["code"], -32601);
  assert!(!adapter.inner.transport.is_closed());
  adapter.close().await.unwrap();
}
