use super::*;
use futures_util::{SinkExt, StreamExt};
use tokio::net::{UnixListener, UnixStream};
use tokio_tungstenite::{WebSocketStream, accept_async, tungstenite::Message};

const ID: &str = "01a2c9e6-1805-7f01-b0a9-299c07cfb3f9";
struct Server(WebSocketStream<UnixStream>);

impl Server {
  async fn receive(&mut self, method: &str) -> Value {
    let msg = self.0.next().await.unwrap().unwrap();
    let request: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
    assert_eq!(request["method"], method);
    request
  }

  async fn send(&mut self, frame: Value) {
    self.0.send(Message::Text(frame.to_string().into())).await.unwrap();
  }

  async fn reply(&mut self, method: &str, result: Value) -> Value {
    let request = self.receive(method).await;
    self.send(json!({"id":request["id"], "result":result})).await;
    request["params"].clone()
  }

  async fn roster(&mut self, home: &Path, status: &str) {
    self.roster_with_model(home, status, "original").await;
  }

  async fn roster_with_model(&mut self, home: &Path, status: &str, model: &str) {
    self
      .reply("thread/loaded/list", json!({"data":[ID],"nextCursor":null}))
      .await;
    self.metadata(home, status, model).await;
  }

  async fn metadata(&mut self, home: &Path, status: &str, model: &str) {
    let metadata = json!({"thread":{
      "id":ID, "ephemeral":false, "path":home.join("sessions/thread.jsonl"),
      "status":{"type":status,"activeFlags":[]}, "cwd":"/work", "model":model
    }});
    let params = self.reply("thread/read", metadata).await;
    assert_eq!(params, json!({"threadId":ID,"includeTurns":false}));
  }

  async fn join(&mut self, home: &Path, status: &str) {
    self.metadata(home, "active", "original").await;
    let value = json!({
      "thread":{"id":ID,"status":{"type":status,"activeFlags":[]},"ephemeral":false,
        "path":home.join("sessions/thread.jsonl")},
      "initialTurnsPage":{"data":[{"id":"turn","status":"inProgress","itemsView":"full","items":[
        {"id":"tool","type":"dynamicToolCall","arguments":{"private":true},"contentItems":["private"]},
        {"id":"reply","type":"agentMessage","text":"first "}
      ]}]},
      "cwd":"/private","config":{"private":true}
    });
    let params = self.reply("thread/resume", value).await;
    assert_eq!(
      params,
      json!({
        "threadId":ID, "excludeTurns":true,
        "initialTurnsPage":{"limit":1,"sortDirection":"desc","itemsView":"full"}
      })
    );
  }

  async fn unsubscribe(&mut self) {
    assert_eq!(
      self.reply("thread/unsubscribe", json!({"status":"unsubscribed"})).await,
      json!({"threadId":ID})
    );
  }

  async fn revision(&mut self, revision: &str, status: &str) {
    let result = json!({"itemsRevision":revision, "data":[{
      "id":"turn", "itemsView":"notLoaded", "status":status, "items":[]
    }]});
    let params = self.reply("thread/turns/list", result).await;
    assert_eq!(
      params,
      json!({"threadId":ID,"itemsView":"notLoaded","sortDirection":"desc","limit":1})
    );
  }
}

fn listen(home: &Path) -> (CliHistorySocket, UnixListener) {
  let path = home.join(SOCKET);
  std::fs::create_dir_all(path.parent().unwrap()).unwrap();
  let actual = home.join("daemon.sock");
  let listener = UnixListener::bind(&actual).unwrap();
  std::os::unix::fs::symlink(actual, path).unwrap();
  (CliHistorySocket::discover(home).unwrap(), listener)
}

async fn pair(home: &Path) -> (CliHistoryObserver, Server) {
  let (socket, listener) = listen(home);
  let (client, server) = tokio::join!(CliHistoryObserver::connect(&socket), async {
    let mut server = Server(accept_async(listener.accept().await.unwrap().0).await.unwrap());
    server
      .reply("initialize", json!({"userAgent":"codex/test","codexHome":home}))
      .await;
    server.receive("initialized").await;
    server
  });
  (client.unwrap(), server)
}

#[tokio::test]
async fn observes_revisions_without_joining_and_retires_stale_readers() {
  let dir = tempfile::tempdir().unwrap();
  let (mut observer, mut server) = pair(dir.path()).await;
  let (threads, ()) = tokio::join!(observer.next(|_| false), async {
    server.roster(dir.path(), "active").await;
    server.revision("a", "inProgress").await;
  });
  let reader = threads.unwrap().pop().unwrap().history;
  let initial = reader.events_after(None).unwrap();
  assert!(initial.requires_page && initial.events.is_empty());
  assert_eq!(initial.context.unwrap().id, ID);
  let mut changes = reader.changes();
  let mut revision = *changes.borrow_and_update();
  // Drive the heartbeat directly, without depending on scheduler timing.
  for (token, changed) in [("a", false), ("b", true)] {
    observer.probe = Instant::now();
    let (result, ()) = tokio::join!(
      observer.update(BTreeSet::new(), &|_| false),
      server.revision(token, "inProgress")
    );
    assert!(!result.unwrap());
    let batch = reader.events_after(Some(revision)).unwrap();
    assert_eq!(batch.requires_page, changed);
    assert_eq!(changes.has_changed().unwrap(), changed);
    assert!(batch.events.is_empty());
    revision = *changes.borrow_and_update();
  }
  observer.probe = Instant::now();
  assert!(!observer.update(BTreeSet::new(), &|_| true).await.unwrap());
  // A lifecycle event can arrive before completion reaches the page.
  server
    .send(json!({"method":"thread/status/changed","params":{"threadId":ID}}))
    .await;
  let (threads, ()) = tokio::join!(observer.next(|_| false), async {
    server.roster(dir.path(), "idle").await;
    server.revision("b", "inProgress").await;
  });
  assert_eq!(threads.unwrap()[0].history.stream_id(), reader.stream_id());
  assert!(observer.residents[ID].polling());
  observer.probe = Instant::now();
  let (result, ()) = tokio::join!(
    observer.update(BTreeSet::new(), &|_| false),
    server.revision("b", "completed")
  );
  assert!(!result.unwrap());
  assert!(!observer.residents[ID].polling());
  assert!(reader.events_after(Some(revision)).unwrap().requires_page);
  let (page, params) = tokio::join!(
    reader.turns(None, 2),
    server.reply(
      "thread/turns/list",
      json!({"data":[{"id":"turn","items":[],"status":"completed","itemsView":"full"}]})
    )
  );
  assert_eq!(
    params,
    json!({"threadId":ID,"itemsView":"full","sortDirection":"desc","limit":2})
  );
  assert_eq!(page.unwrap().data[0].status, "completed");
  server
    .send(json!({"method":"thread/closed","params":{"threadId":ID}}))
    .await;
  assert!(observer.next(|_| false).await.unwrap().is_empty());
  assert!(changes.has_changed().is_err());
  assert!(reader.events_after(None).is_err());
  assert!(reader.turns(None, 1).await.is_err());
  server
    .send(json!({"method":"thread/started","params":{"thread":{"id":ID}}}))
    .await;
  let (threads, ()) = tokio::join!(observer.next(|_| false), async {
    server.roster(dir.path(), "active").await;
    server.revision("b", "inProgress").await;
  });
  let new = threads.unwrap().pop().unwrap().history;
  assert_ne!(new.stream_id(), reader.stream_id());
  assert!(reader.events_after(None).is_err());
  drop(observer);
  assert!(new.events_after(None).is_err());
}

#[tokio::test]
async fn a_peer_model_change_replaces_the_reader_even_if_the_turn_is_unchanged() {
  let dir = tempfile::tempdir().unwrap();
  let (mut observer, mut server) = pair(dir.path()).await;
  let mut previous = None::<ThreadHistory>;
  for model in ["original", "replacement"] {
    observer.reconcile = Instant::now();
    let (threads, ()) = tokio::join!(observer.next(|_| false), async {
      server.roster_with_model(dir.path(), "active", model).await;
      server.revision("same", "inProgress").await;
    });
    let reader = threads.unwrap().pop().unwrap().history;
    let context = reader.events_after(None).unwrap().context.unwrap();
    assert_eq!(context.model.as_deref(), Some(model));
    if let Some(old) = previous.replace(reader) {
      assert!(old.events_after(None).is_err());
    }
  }
}

#[tokio::test]
async fn skips_dormant_threads_and_rejects_unrelated_or_ephemeral_metadata() {
  let dir = tempfile::tempdir().unwrap();
  let (mut observer, mut server) = pair(dir.path()).await;
  let (threads, ()) = tokio::join!(observer.next(|_| false), server.roster(dir.path(), "idle"));
  assert!(threads.unwrap().is_empty());
  let valid = dir.path().join("sessions/thread.jsonl");
  for (id, ephemeral, path) in [
    ("another", false, valid.clone()),
    (ID, true, valid),
    (ID, false, dir.path().join("outside.jsonl")),
    (ID, false, dir.path().join("sessions/../outside.jsonl")),
  ] {
    let reply =
      json!({"thread":{"id":id,"ephemeral":ephemeral,"path":path,"status":{"type":"active","activeFlags":[]}}});
    let (metadata, _) = tokio::join!(
      metadata(&observer.transport, &observer.sessions, ID),
      server.reply("thread/read", reply)
    );
    assert!(metadata.is_none());
  }
  // The observer must never answer a callback on another client's behalf.
  server
    .send(json!({"id":7,"method":"item/commandExecution/requestApproval","params":{"threadId":ID}}))
    .await;
  observer.reconcile = Instant::now();
  let (next, _) = tokio::join!(
    observer.next(|_| false),
    server.reply("thread/loaded/list", json!({"data":[],"nextCursor":null}))
  );
  assert!(next.unwrap().is_empty());
}

async fn active(home: &Path) -> (CliHistoryObserver, Server, Vec<ObservedThread>) {
  let (mut observer, mut server) = pair(home).await;
  let (threads, ()) = tokio::join!(observer.next(|_| false), async {
    server.roster(home, "active").await;
    server.revision("a", "inProgress").await;
  });
  (observer, server, threads.unwrap())
}

#[tokio::test]
async fn peer_join_orders_snapshot_deltas_and_completion_without_answering_requests() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path();
  let (mut observer, mut server, threads) = active(home).await;
  let history = &threads[0].history;
  let before = history.events_after(None).unwrap().revision;
  let (result, ()) = tokio::join!(observer.subscribe_verified(&threads, |_| false), async {
    server.join(home, "active").await;
    server
      .send(json!({"id":9,"method":"item/commandExecution/requestApproval","params":{"threadId":ID}}))
      .await;
    server
      .send(json!({"method":"item/agentMessage/delta","params":{"threadId":"other","delta":"private"}}))
      .await;
    server.send(json!({"method":"item/agentMessage/delta","params":{"threadId":ID,"itemId":"reply","turnId":"turn","delta":"second"}})).await;
    server
      .send(
        json!({"method":"item/completed","params":{"threadId":ID,"turnId":"turn",
      "item":{"type":"dynamicToolCall","arguments":{"private":true},"contentItems":["private"]}}}),
      )
      .await;
  });
  result.unwrap();
  // A repeated hint must not resubscribe or issue a revision poll.
  observer.subscribe_verified(&threads, |_| false).await.unwrap();
  observer.probe = Instant::now();
  assert!(!observer.update(BTreeSet::new(), &|_| false).await.unwrap());
  let (barrier, _) = tokio::join!(
    history.turns(None, 1),
    server.reply("thread/turns/list", json!({"data":[]}))
  );
  barrier.unwrap();
  assert!(history.events_after(Some(before)).unwrap().requires_page);
  let batch = history.events_after(None).unwrap();
  let seed = std::str::from_utf8(batch.initial_turn.as_deref().unwrap()).unwrap();
  assert!(seed.contains("first ") && !seed.contains("private"));
  assert_eq!(batch.events.len(), 2);
  assert!(std::str::from_utf8(&batch.events[0]).unwrap().contains("second"));
  assert!(!std::str::from_utf8(&batch.events[1]).unwrap().contains("private"));
  server
    .send(json!({"method":"turn/completed","params":{"threadId":ID,"turn":{"id":"turn","status":"completed"}}}))
    .await;
  let (result, ()) = tokio::join!(observer.next(|_| false), async {
    server.roster(home, "idle").await;
    server.unsubscribe().await;
    server.revision("b", "completed").await;
  });
  assert_eq!(result.unwrap().len(), 1);
  let after = history.events_after(Some(batch.revision)).unwrap();
  assert!(!after.requires_page && after.initial_turn.is_none());
  assert_eq!(after.events.len(), 1);
  assert!(
    std::str::from_utf8(&after.events[0])
      .unwrap()
      .contains("turn/completed")
  );
  assert!(observer.following().is_empty());
}

#[tokio::test]
async fn an_unverified_bound_or_no_longer_active_thread_cannot_join() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path();
  let (mut observer, mut server, threads) = active(home).await;
  observer.subscribe_verified(&[], |_| false).await.unwrap();
  observer.subscribe_verified(&threads, |_| true).await.unwrap();
  let (result, ()) = tokio::join!(
    observer.subscribe_verified(&threads, |_| false),
    server.metadata(home, "idle", "original")
  );
  result.unwrap();
  // A narrower race can still complete between the recheck and resume.
  let (result, ()) = tokio::join!(observer.subscribe_verified(&threads, |_| false), async {
    server.join(home, "idle").await;
    server.unsubscribe().await;
  });
  result.unwrap();
  assert!(observer.following().is_empty());
  assert!(threads[0].history.events_after(None).unwrap().initial_turn.is_none());
}

#[tokio::test]
async fn binding_releases_only_the_secondary_subscription() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path();
  let (mut observer, mut server, threads) = active(home).await;
  let (result, ()) = tokio::join!(
    observer.subscribe_verified(&threads, |_| false),
    server.join(home, "active")
  );
  result.unwrap();
  let (update, ()) = tokio::join!(observer.update(BTreeSet::new(), &|_| true), server.unsubscribe());
  update.unwrap();
  assert!(observer.following().is_empty());
  // The primary writer never went idle. On control release, the next
  // native read must offer the same thread for an automatic join again.
  let (changed, ()) = tokio::join!(
    observer.update(BTreeSet::new(), &|_| false),
    server.revision("b", "inProgress")
  );
  assert!(changed.unwrap());
  let (result, ()) = tokio::join!(
    observer.subscribe_verified(&threads, |_| false),
    server.join(home, "active")
  );
  result.unwrap();
  // A header that no longer matches the native ID also revokes interest.
  let (result, ()) = tokio::join!(observer.subscribe_verified(&[], |_| false), server.unsubscribe());
  result.unwrap();
  assert!(observer.following().is_empty());
}

#[tokio::test]
async fn rejected_join_uses_revision_checks_without_repeated_resume() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path();
  let (mut observer, mut server, threads) = active(home).await;
  let reader = &threads[0].history;
  let before = reader.events_after(None).unwrap().revision;
  let (joined, ()) = tokio::join!(observer.subscribe_verified(&threads, |_| false), async {
    server.metadata(home, "active", "original").await;
    let request = server.receive("thread/resume").await;
    server
      .send(json!({"id":request["id"],"error":{"code":-32602,"message":"unsupported"}}))
      .await;
  });
  joined.unwrap();
  assert!(observer.following().is_empty());
  observer.subscribe_verified(&threads, |_| false).await.unwrap();
  observer.probe = Instant::now();
  let (update, ()) = tokio::join!(
    observer.update(BTreeSet::new(), &|_| false),
    server.revision("b", "inProgress")
  );
  assert!(!update.unwrap());
  let batch = reader.events_after(Some(before)).unwrap();
  assert!(batch.requires_page && batch.initial_turn.is_none() && batch.events.is_empty());
}

#[tokio::test]
async fn cold_history_only_reads_an_exact_saved_thread_and_never_joins() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path();
  let (observer, mut server) = pair(home).await;
  let reader = observer.reader();
  let path = home.join("sessions/thread.jsonl");
  let (lease, changes) = tokio::sync::watch::channel(0);
  let (wrong, ()) = tokio::join!(
    reader.saved(ID, home, changes.clone()),
    server.metadata(home, "notLoaded", "original")
  );
  assert!(wrong.is_none());
  let (saved, ()) = tokio::join!(reader.saved(ID, &path, changes), async {
    server.metadata(home, "notLoaded", "original").await;
    server.revision("v1", "completed").await;
  });
  let history = saved.unwrap();
  let batch = history.events_after(None).unwrap();
  assert!(batch.requires_page && batch.events.is_empty());
  assert_eq!(batch.context.unwrap().id, ID);
  assert!(!history.events_after(Some(batch.revision)).unwrap().requires_page);
  drop(lease);
  assert!(history.events_after(None).is_err());
}

#[test]
fn discovery_never_creates_a_home_or_accepts_a_regular_file() {
  let dir = tempfile::tempdir().unwrap();
  let path = dir.path().join(SOCKET);
  assert!(CliHistorySocket::discover(dir.path()).is_none());
  assert!(!path.parent().unwrap().exists());
  std::fs::create_dir(path.parent().unwrap()).unwrap();
  let other = dir.path().join("other.sock");
  std::fs::write(&other, []).unwrap();
  std::os::unix::fs::symlink(other, path).unwrap();
  assert!(CliHistorySocket::discover(dir.path()).is_none());
}

#[tokio::test]
async fn a_socket_serving_a_different_codex_home_cannot_supply_history() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path();
  let (socket, listener) = listen(home);
  let (client, ()) = tokio::join!(CliHistoryObserver::connect(&socket), async {
    let mut server = Server(accept_async(listener.accept().await.unwrap().0).await.unwrap());
    server
      .reply(
        "initialize",
        json!({"userAgent":"codex/test","codexHome":home.join("other")}),
      )
      .await;
    assert!(!matches!(
      server.0.next().await,
      Some(Ok(Message::Text(_) | Message::Binary(_)))
    ));
  });
  assert!(client.is_err());
}
