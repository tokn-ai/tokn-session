#![cfg(unix)]

// Isolated integration fixture for the viewer-facing SDK and the real daemon.
// No native agents, profile reads, model calls or host-managed state.
use std::{
  fs::{File, OpenOptions},
  io::Write,
  process::{Child, Command},
  time::Duration,
};
use tokn_session_sdk::{Client, HistoryProvider, SessionQuery, UpdateLevel};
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
    if i == 3 {
      for line in [
        serde_json::json!({"type":"message","id":"assistant","message":{"role":"assistant","content":[
          {"type":"toolCall","id":"call","name":"read","arguments":{"path":"README.md"}}
        ]}}),
        serde_json::json!({"type":"message","id":"result","message":{"role":"toolResult","toolCallId":"call","toolName":"read",
          "content":[{"type":"text","text":"fixture output"}]}}),
      ] {
        writeln!(file, "{line}").unwrap();
      }
    }
  }
  let paths = SessionPaths::from_home(root.path());
  let mut host = Host(
    // The packaged desktop binary exposes the same private daemon command.
    Command::new(std::env::var_os("TOKN_TEST_DESKTOP").unwrap_or_else(|| env!("CARGO_BIN_EXE_tokn-session").into()))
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
  // The standalone terminal and the daemon start from the same bounded
  // tail. Reading one snapshot releases its lease but leaves a usable cursor.
  let selection = tokn_session_service::local::LocalSession::resolve(
    tokn_session_core::Provider::Pi,
    Some(directory.clone()),
    "pi-test",
  )
  .unwrap();
  let mut local = selection.follow().await.unwrap();
  let tail = local.latest().unwrap();
  let recent = session.read_window(UpdateLevel::All, None).await.unwrap();
  let texts = |window: &tokn_session_service::reading::SessionWindow| {
    window
      .events
      .items()
      .filter_map(|item| match item.event() {
        tokn_session_core::AgentEvent::Message(message) => Some(message.text.clone()),
        _ => None,
      })
      .collect::<Vec<_>>()
  };
  let remote = |view: &tokn_session_sdk::SessionView| {
    view
      .timeline()
      .filter(|row| row.role.as_deref() == Some("user"))
      .map(|row| row.summary.clone())
      .collect::<Vec<_>>()
  };
  assert_eq!(texts(&tail.display), remote(&recent));
  assert_eq!(remote(&recent).len(), 3);
  let earlier = session
    .read_window(UpdateLevel::All, recent.state().previous_cursor.as_deref())
    .await
    .unwrap();
  let cursor = tail.live_view().previous_cursor().unwrap();
  let (page, _) = tail.read(selection.provider(), &cursor, None).unwrap();
  assert_eq!(texts(&page.view.display), remote(&earlier));
  assert_eq!(remote(&earlier).len(), 6);
  let export = Command::new(env!("CARGO_BIN_EXE_tokn-session"))
    .args(["show", "--source", "pi", "--format", "jsonl"])
    .arg(&path)
    .output()
    .unwrap();
  assert!(export.status.success(), "{}", String::from_utf8_lossy(&export.stderr));
  let prompts = String::from_utf8(export.stdout)
    .unwrap()
    .lines()
    .filter_map(|line| {
      let event: serde_json::Value = serde_json::from_str(line).unwrap();
      event["text"].as_str().map(str::to_string)
    })
    .collect::<Vec<_>>();
  assert_eq!(prompts, remote(&earlier));
  let mut steps = session.follow(UpdateLevel::Steps).await.unwrap();
  let row = steps.view().timeline().next_back().unwrap();
  assert_eq!(row.summary, "prompt 5");
  assert!(steps.view().detail(&row.event_key).is_none());
  assert_eq!(steps.view().observations().count(), 0);
  let key_of_last = row.event_key.clone();
  let display = steps.load_detail(&key_of_last).await.unwrap();
  assert_eq!(display.event["text"], "prompt 5");
  assert!(display.native.is_none());
  assert_eq!(steps.inspect(&key_of_last).await.unwrap().event, display.event);
  let first_steps = steps.view().clone();
  let work = first_steps
    .timeline()
    .find(|row| row.event_type == "trajectory")
    .unwrap();
  let groups = first_steps.group_members(&work.event_key).unwrap();
  let group = groups.iter().find(|item| item.event_type == "activity_group").unwrap();
  let group_key = &group.event_key;
  assert!(first_steps.group_members(group_key).is_none());
  steps
    .set_expanded_groups(std::slice::from_ref(group_key))
    .await
    .unwrap();
  let expanded = steps.view().clone();
  assert_eq!(first_steps.cursor().subscription_id, expanded.cursor().subscription_id);
  assert_eq!(expanded.group_members(group_key).unwrap().len(), 1);
  assert!(first_steps.group_members(group_key).is_none());
  steps.set_expanded_groups(&[]).await.unwrap();
  assert!(steps.view().group_members(group_key).is_none());
  assert_eq!(expanded.group_members(group_key).unwrap().len(), 1);
  let mut feed = session.follow(UpdateLevel::All).await.unwrap();
  let first = feed.view().clone();
  assert_eq!(first.session_key(), key);
  assert_eq!(first.timeline().next_back().unwrap().summary, "prompt 5");
  assert_eq!(first.detail(&key_of_last).unwrap().event["text"], "prompt 5");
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
  assert!(!feed.load_earlier().await.unwrap());
  assert!(!feed.load_newer().await.unwrap());
  let oldest = feed
    .view()
    .timeline()
    .find(|row| row.summary == "prompt 0")
    .unwrap()
    .event_key
    .clone();
  let id = feed.view().cursor().subscription_id.clone();
  prompt(&mut file, 6);
  tokio::time::timeout(Duration::from_secs(12), async {
    loop {
      let view = feed
        .next()
        .await
        .unwrap()
        .expect("daemon closed before delivering the append");
      if view.state().next_cursor.is_some() {
        assert_eq!(view.timeline().next_back().unwrap().summary, "prompt 5");
        assert!(view.detail(&oldest).is_some());
        break;
      }
    }
  })
  .await
  .expect("no session update for appended record");
  assert!(feed.load_newer().await.unwrap());
  let view = feed.view();
  assert_eq!(view.cursor().subscription_id, id);
  assert!(view.detail(&oldest).is_none());
  let last = view.timeline().next_back().unwrap();
  assert_eq!(last.summary, "prompt 6");
  assert_eq!(view.observations().next_back().unwrap().event["text"], "prompt 6");
  assert_eq!(view.detail(&last.event_key).unwrap().event["text"], "prompt 6");
  // A collapsed trajectory occupies one display slot. Semantic order also
  // contains the activity group and its tool, each under its original key.
  let semantic: Vec<_> = view.semantic().map(|item| item.summary.as_deref().unwrap()).collect();
  let tools = view.group_members(group_key).unwrap();
  assert_eq!(tools.len(), 1);
  assert_eq!(
    tools[0].event_key,
    expanded.group_members(group_key).unwrap()[0].event_key
  );
  for key in [group_key, &tools[0].event_key] {
    assert_eq!(semantic.iter().filter(|item| item.event_key == *key).count(), 1);
    assert!(!view.timeline().any(|item| item.event_key == *key));
  }
  assert_eq!(
    semantic
      .iter()
      .filter(|row| row.role.as_deref() == Some("user"))
      .map(|row| row.summary.clone())
      .collect::<Vec<_>>(),
    remote(view),
  );
  assert!(feed.load_earlier().await.unwrap());
  assert!(feed.view().detail(&oldest).is_some());
  feed.jump_to_latest().await.unwrap();
  assert!(feed.view().state().next_cursor.is_none());
  assert!(feed.view().detail(&oldest).is_none());
  assert_eq!(feed.view().timeline().next_back().unwrap().summary, "prompt 6");
  prompt(&mut file, 7);
  tokio::time::timeout(Duration::from_secs(12), async {
    while let Some(view) = feed.next().await.unwrap() {
      if view.timeline().next_back().is_some_and(|row| row.summary == "prompt 7") {
        return;
      }
    }
    panic!("feed closed before the live prompt");
  })
  .await
  .expect("Jump to latest did not resume follow");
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
