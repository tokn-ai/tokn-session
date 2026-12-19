#![cfg(unix)]

// Isolated integration fixture for the viewer-facing SDK and the real daemon.
// No native agents, profile reads, model calls or host-managed state.
use std::{
  fs::{File, OpenOptions},
  io::Write,
  process::{Child, Command},
  time::Duration,
};
use tokn_session_sdk::{Client, HistoryProvider, SessionQuery, viewer::UpdateLevel};
use tokn_session_storage::SessionPaths;

struct Host(Child);

impl Drop for Host {
  fn drop(&mut self) {
    let _ = self.0.kill();
    let _ = self.0.wait();
  }
}

fn prompt(file: &mut File, index: usize) {
  writeln!(
    file,
    r#"{{"type":"message","id":"m{index}","message":{{"role":"user","content":"prompt {index}"}}}}"#
  )
  .unwrap();
  file.flush().unwrap();
}

#[tokio::test]
async fn local_daemon_delivers_a_typed_feed_with_backfill_follow_and_release() {
  let root = tempfile::tempdir().unwrap();
  let directory = root.path().join(".pi/agent/sessions/test");
  std::fs::create_dir_all(&directory).unwrap();
  let path = directory.join("session.jsonl");
  let mut file = OpenOptions::new().append(true).create_new(true).open(&path).unwrap();
  writeln!(
    file,
    r#"{{"type":"session","id":"pi-test","timestamp":"2026-01-01","cwd":"."}}"#
  )
  .unwrap();
  for i in 0..6 {
    prompt(&mut file, i);
  }
  let paths = SessionPaths::from_home(root.path());
  let mut host = Host(
    Command::new(env!("CARGO_BIN_EXE_tokn-session"))
      .arg("daemon")
      .env_clear()
      .env("HOME", root.path())
      .env("PATH", std::env::var_os("PATH").unwrap_or_default())
      .env("TMPDIR", std::env::temp_dir())
      .spawn()
      .unwrap(),
  );
  let (daemon, client, key) = tokio::time::timeout(Duration::from_secs(15), async {
    let daemon = loop {
      if let Some(daemon) = tokn_session_daemon::discover_in(&paths).await.unwrap() {
        break daemon;
      }
      assert!(host.0.try_wait().unwrap().is_none());
      tokio::time::sleep(Duration::from_millis(25)).await;
    };
    let client = Client::from_daemon(daemon.clone()).await.unwrap();
    let query = SessionQuery {
      providers: vec![HistoryProvider::Pi],
      ..Default::default()
    };
    loop {
      let result = client.list_sessions(&query, None, 8).await.unwrap();
      if let Some(row) = result.sessions.into_iter().find(|row| row.session_id == "pi-test") {
        break (daemon, client, row.session_key);
      }
      tokio::time::sleep(Duration::from_millis(50)).await;
    }
  })
  .await
  .expect("isolated daemon did not index Pi history");
  let session = client.session_by_key(&key);
  let steps = session.follow(UpdateLevel::Steps).await.unwrap();
  let row = steps.view().timeline().next_back().unwrap();
  assert_eq!(row.summary, "prompt 5");
  assert!(steps.view().detail(&row.event_key).is_none());
  assert_eq!(steps.view().observations().count(), 0);
  let mut feed = session.follow(UpdateLevel::All).await.unwrap();
  let first = feed.view().clone();
  assert_eq!(first.session_key(), key);
  assert_eq!(first.timeline().next_back().unwrap().summary, "prompt 5");
  assert_eq!(first.detail(&row.event_key).unwrap().event["text"], "prompt 5");
  assert_eq!(first.state().total_events, first.timeline().count());
  steps.close().await.unwrap();
  assert!(first.state().previous_cursor.is_some());
  assert!(feed.load_earlier().await.unwrap());
  assert_eq!(
    feed
      .view()
      .timeline()
      .filter(|e| e.role.as_deref() == Some("user"))
      .count(),
    6
  );
  let id = feed.view().cursor().subscription_id.clone();
  prompt(&mut file, 6);
  tokio::time::timeout(Duration::from_secs(12), async {
    loop {
      let view = feed
        .next()
        .await
        .unwrap()
        .expect("daemon closed before delivering the append");
      let Some(last) = view.timeline().next_back() else {
        continue;
      };
      if last.summary == "prompt 6" {
        assert_eq!(view.observations().next_back().unwrap().event["text"], "prompt 6");
        assert_eq!(view.detail(&last.event_key).unwrap().event["text"], "prompt 6");
        assert_eq!(
          view.semantic().filter(|i| i.summary.is_some()).count(),
          view.timeline().count()
        );
        break;
      }
    }
  })
  .await
  .expect("no session update for appended record");
  assert_eq!(first.timeline().next_back().unwrap().summary, "prompt 5");
  feed.close().await.unwrap();
  assert_eq!(
    client
      .viewer()
      .renew_session_subscriptions(std::slice::from_ref(&id))
      .await
      .unwrap()
      .missing_ids,
    [id]
  );
  daemon
    .call_checked::<()>("stop_daemon", serde_json::json!({}))
    .await
    .unwrap();
  tokio::time::timeout(Duration::from_secs(10), async {
    while host.0.try_wait().unwrap().is_none() {
      tokio::time::sleep(Duration::from_millis(30)).await;
    }
  })
  .await
  .unwrap();
}
