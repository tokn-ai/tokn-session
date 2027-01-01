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
    let metadata = json!({"thread":{
      "id":ID, "ephemeral":false, "path":home.join("sessions/thread.jsonl"),
      "status":{"type":status,"activeFlags":[]}, "cwd":"/work", "model":model
    }});
    let params = self.reply("thread/read", metadata).await;
    assert_eq!(params, json!({"threadId":ID,"includeTurns":false}));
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
  assert!(observer.next(|_| false).await.is_err());
  drop(observer);
  assert!(!matches!(
    server.0.next().await,
    Some(Ok(Message::Text(_) | Message::Binary(_)))
  ));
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
