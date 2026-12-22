use crate::*;
use serde_json::{Value, json};
use std::{
  fs,
  path::{Path, PathBuf},
};
use tokn_session_core::*;

fn summary(id: &str, cwd: &Path) -> Value {
  json!({"info":{"id":id,"cwd":cwd},"created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-02T00:00:00Z","session_summary":"Fallback title","current_model_id":"fixture-model"})
}
fn create(root: &Path, cwd: &Path, id: &str, rows: &[Value]) -> PathBuf {
  let path = session_path(root, cwd, id).unwrap();
  fs::create_dir_all(path.parent().unwrap()).unwrap();
  fs::write(
    path.with_file_name("summary.json"),
    serde_json::to_vec(&summary(id, cwd)).unwrap(),
  )
  .unwrap();
  write_rows(&path, rows);
  path
}
fn write_rows(path: &Path, rows: &[Value]) {
  fs::write(path, rows.iter().map(|value| format!("{value}\n")).collect::<String>()).unwrap();
}
fn acp(id: &str, value: Value) -> Value {
  json!({"timestamp":1767225600,"method":"session/update","params":{"sessionId":id,"update":value}})
}
fn xai(id: &str, value: Value) -> Value {
  json!({"timestamp":1767225600,"method":"_x.ai/session/update","params":{"sessionId":id,"update":value}})
}
fn user(id: &str, index: u64, text: &str) -> Value {
  acp(
    id,
    json!({"sessionUpdate":"user_message_chunk","content":{"type":"text","text":text},"_meta":{"promptIndex":index}}),
  )
}
fn assistant(id: &str, text: &str) -> Value {
  acp(
    id,
    json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}}),
  )
}
fn messages(loaded: &SessionRecords) -> Vec<&MessageEvent> {
  loaded
    .observations()
    .filter_map(|event| {
      if let AgentEvent::Message(message) = event {
        Some(message)
      } else {
        None
      }
    })
    .collect()
}

#[test]
fn sanitized_native_fixture_reads_only_durable_updates() {
  let temporary = tempfile::tempdir().unwrap();
  let path = create(
    temporary.path(),
    Path::new("/workspace/project"),
    "session-fixture",
    &[],
  );
  fs::write(
    path.with_file_name("summary.json"),
    include_str!("../fixtures/current/summary.json"),
  )
  .unwrap();
  fs::write(&path, include_str!("../fixtures/current/updates.jsonl")).unwrap();
  fs::write(
    path.with_file_name("chat_history.jsonl"),
    "derived data is not an update log",
  )
  .unwrap();
  let source = GrokSessionSource::new(Some(temporary.path().into()));
  let headers = source.list_session_header_catalog().unwrap();
  assert!(headers.complete);
  assert_eq!(headers.headers.len(), 1);
  assert_eq!(headers.headers[0].title.as_deref(), Some("Say hello fixture"));
  assert!(headers.headers[0].preview.is_none());
  let loaded = source
    .load_session_records_path(&path, false, 128 * 1024 * 1024)
    .unwrap();
  let messages = messages(&loaded);
  assert_eq!(messages.len(), 2);
  assert_eq!(messages[0].text, "Say hello fixture");
  assert_eq!(messages[1].text, "Fixture greeting.");
  assert_eq!(messages[1].delivery, MessageDelivery::Final);
  assert!(
    matches!(loaded.observations().next_back(), Some(AgentEvent::Lifecycle(event)) if event.turn_id == "fixture-prompt")
  );
  assert_eq!(
    storage_dependency_paths(&path).unwrap(),
    vec![path.clone(), path.with_file_name("summary.json")]
  );
}

#[test]
fn discovery_and_exact_header_do_not_read_body_and_summary_only_is_empty() {
  let temporary = tempfile::tempdir().unwrap();
  let path = create(temporary.path(), Path::new("/workspace/project"), "empty", &[]);
  fs::write(&path, "malformed body\n").unwrap();
  let source = GrokSessionSource::new(Some(temporary.path().into()));
  assert!(source.list_session_header_catalog().unwrap().complete);
  assert!(read_session_header_exact(&path, "empty").is_ok());
  assert!(read_session_header_exact(&path, "other").is_err());
  assert!(
    source
      .load_session_records_path(&path, false, 128 * 1024 * 1024)
      .is_err()
  );
  fs::remove_file(&path).unwrap();
  let loaded = source
    .load_session_records_path(&path, false, 128 * 1024 * 1024)
    .unwrap();
  assert!(messages(&loaded).is_empty());
  assert_eq!(loaded.observations().count(), 1);
  let mut metadata = summary("empty", Path::new("/workspace/project"));
  metadata["generated_title"] = json!("  Preferred\u{202e} title\n  ");
  metadata["session_kind"] = json!("future_kind");
  metadata["parent_session_id"] = json!("parent");
  fs::write(path.with_file_name("summary.json"), metadata.to_string()).unwrap();
  let header = read_session_header_exact(&path, "empty").unwrap();
  assert_eq!(header.title.as_deref(), Some("Preferred title"));
  assert_eq!(header.agent_role.as_deref(), Some("future_kind"));
  assert_eq!(header.parent_session_id.as_deref(), Some("parent"));
  assert!(!is_root_session(&header));
}

#[test]
fn chunks_reasoning_tool_progress_images_and_usage_keep_native_scope() {
  let temporary = tempfile::tempdir().unwrap();
  let id = "rich";
  let rows = vec![
    user(id, 0, "Prompt"),
    acp(
      id,
      json!({"sessionUpdate":"user_message_chunk","_meta":{"promptIndex":0},"content":{"type":"image","mimeType":"image/png","data":"aW1hZ2U="}}),
    ),
    xai(
      id,
      json!({"sessionUpdate":"response_started","message_id":"response-1","model":"actual-model"}),
    ),
    acp(
      id,
      json!({"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"Thinking"}}),
    ),
    assistant(id, "Inspect "),
    assistant(id, "the file."),
    acp(
      id,
      json!({"sessionUpdate":"tool_call","toolCallId":"call-1","title":"Read fixture","status":"pending","kind":"other","rawInput":{"path":"fixture.txt"},"_meta":{"x.ai/tool":{"name":"read_file","kind":"read"}}}),
    ),
    acp(
      id,
      json!({"sessionUpdate":"tool_call_update","toolCallId":"call-1","status":"completed","rawOutput":{"text":"Fixture content"}}),
    ),
    xai(
      id,
      json!({"sessionUpdate":"response_completed","message_id":"response-1","stop_reason":"tool_use"}),
    ),
    xai(
      id,
      json!({"sessionUpdate":"response_started","message_id":"response-2","model":"actual-model"}),
    ),
    assistant(id, "Done."),
    xai(
      id,
      json!({"sessionUpdate":"turn_completed","prompt_id":"prompt-1","stop_reason":"end_turn","usage":{"inputTokens":20,"outputTokens":4,"totalTokens":24,"cachedReadTokens":8,"cacheCreationTokens":2,"reasoningTokens":1}}),
    ),
  ];
  let path = create(temporary.path(), Path::new("/workspace/project"), id, &rows);
  let loaded = GrokSessionSource::new(None)
    .load_session_records_path(&path, false, 128 * 1024 * 1024)
    .unwrap();
  let messages = messages(&loaded);
  assert_eq!(messages.len(), 3);
  assert_eq!(messages[0].images.len(), 1);
  assert_eq!(messages[1].text, "Inspect the file.");
  assert_eq!(messages[2].delivery, MessageDelivery::Final);
  assert_eq!(
    messages[2]
      .response_metadata
      .as_ref()
      .unwrap()
      .model
      .as_ref()
      .unwrap()
      .origin,
    ModelOrigin::Response
  );
  let calls: Vec<_> = loaded
    .observations()
    .filter_map(|event| {
      if let AgentEvent::ToolCall(call) = event {
        Some(call)
      } else {
        None
      }
    })
    .collect();
  assert_eq!(calls.len(), 2);
  assert_eq!(calls[1].tool_name.as_deref(), Some("read_file"));
  assert_eq!(calls[1].input.as_ref().unwrap()["path"], "fixture.txt");
  assert_eq!(calls[1].record_kind, ToolRecordKind::Result);
  let usage: Vec<_> = loaded
    .observations()
    .filter_map(|event| {
      if let AgentEvent::Usage(usage) = event {
        Some(usage)
      } else {
        None
      }
    })
    .collect();
  assert_eq!(usage.len(), 1);
  assert_eq!(usage[0].kind, UsageKind::OperationTotal);
  assert_eq!(usage[0].input_tokens, 20); // Cache counts are subsets, never added twice.
  assert_eq!(usage[0].cache_read_tokens, Some(8));
}

#[test]
fn rewind_discards_abandoned_branch_but_native_records_remain_and_partial_tail_waits() {
  let temporary = tempfile::tempdir().unwrap();
  let rows = vec![
    user("branch", 0, "Keep"),
    assistant("branch", "First"),
    user("branch", 1, "Discard"),
    assistant("branch", "Abandoned"),
    xai(
      "branch",
      json!({"sessionUpdate":"rewind_marker","target_prompt_index":1,"created_at":"2026-01-01T00:00:00Z"}),
    ),
    user("branch", 1, "Replacement"),
    assistant("branch", "Current"),
    xai(
      "branch",
      json!({"sessionUpdate":"future_update","opaque":{"preserved":true}}),
    ),
  ];
  let path = create(temporary.path(), Path::new("/workspace/project"), "branch", &rows);
  use std::io::Write;
  fs::OpenOptions::new()
    .append(true)
    .open(&path)
    .unwrap()
    .write_all(b"{\"partial\":")
    .unwrap();
  let records = GrokSessionSource::new(None)
    .load_session_records_path(&path, true, 1024 * 1024)
    .unwrap();
  assert_eq!(records.records.len(), rows.len() + 1);
  assert!(records.records[3].events.is_empty());
  assert_eq!(records.records[3].native.as_ref().unwrap(), &rows[2]);
  assert!(records.records[5].events.is_empty());
  let loaded = records;
  assert_eq!(
    messages(&loaded)
      .iter()
      .map(|message| message.text.as_str())
      .collect::<Vec<_>>(),
    ["Keep", "First", "Replacement", "Current"]
  );
  assert!(
    matches!(loaded.observations().next_back(), Some(AgentEvent::Unknown(event)) if event.native.as_ref().unwrap() == rows.last().unwrap())
  );
}

#[test]
fn legacy_unwrapped_updates_and_host_turns_do_not_change_rewind_numbering() {
  let temporary = tempfile::tempdir().unwrap();
  let legacy = |text| json!({"sessionId":"legacy","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":text}}});
  let rows = vec![
    legacy("First"),
    assistant("legacy", "One"),
    acp(
      "legacy",
      json!({"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"Automatic continuation"},"_meta":{"hostTurn":true}}),
    ),
    assistant("legacy", "Still one"),
    legacy("Discard"),
    assistant("legacy", "Two"),
    xai(
      "legacy",
      json!({"sessionUpdate":"rewind_marker","target_prompt_index":1}),
    ),
    legacy("New second"),
  ];
  let path = create(temporary.path(), Path::new("/workspace/project"), "legacy", &rows);
  let loaded = GrokSessionSource::new(None)
    .load_session_records_path(&path, false, 128 * 1024 * 1024)
    .unwrap();
  assert!(!messages(&loaded).iter().any(|message| message.text == "Discard"));
  assert!(loaded.observations().any(|event| event.is_hidden()));
  assert_eq!(messages(&loaded).last().unwrap().text, "New second");
}

#[test]
fn identity_conflicts_duplicate_ids_size_limits_and_invalid_shapes_fail_safely() {
  let temporary = tempfile::tempdir().unwrap();
  let path = create(
    temporary.path(),
    Path::new("/workspace/a"),
    "same",
    &[assistant("other", "Wrong owner")],
  );
  let source = GrokSessionSource::new(Some(temporary.path().into()));
  assert!(
    source
      .load_session_records_path(&path, false, 128 * 1024 * 1024)
      .unwrap_err()
      .contains("conflicting")
  );
  write_rows(&path, &[assistant("same", "Large enough")]);
  assert!(source.load_session_records_path(&path, false, 10).is_err());
  create(temporary.path(), Path::new("/workspace/b"), "same", &[]);
  assert!(
    select_session(Provider::Grok, &source.list_session_relations().unwrap(), "same", |s| {
      &s.id
    })
    .unwrap_err()
    .contains("multiple")
  );
  write_rows(
    &path,
    &[acp(
      "same",
      json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":7}}),
    )],
  );
  let loaded = source
    .load_session_records_path(&path, false, 128 * 1024 * 1024)
    .unwrap();
  assert!(matches!(
    loaded.observations().next_back(),
    Some(AgentEvent::Unknown(_))
  ));
  fs::write(path.with_file_name("summary.json"), "bad summary").unwrap();
  assert!(!source.list_session_header_catalog().unwrap().complete);
}

#[test]
fn exact_project_ownership_checks_fresh_kind_id_and_directory() {
  let temporary = tempfile::tempdir().unwrap();
  let cwd = temporary.path().join("project");
  fs::create_dir(&cwd).unwrap();
  let cwd = cwd.canonicalize().unwrap();
  let root = temporary.path().join("sessions");
  let path = create(&root, &cwd, "owned", &[]);
  verify_session_path(&root, &cwd, "owned", &path).unwrap();
  for kind in ["fork", "worktree", "headless"] {
    let mut value = summary("owned", &cwd);
    value["session_kind"] = json!(kind);
    if kind != "headless" {
      value["parent_session_id"] = json!("parent");
    }
    fs::write(path.with_file_name("summary.json"), value.to_string()).unwrap();
    verify_session_path(&root, &cwd, "owned", &path).unwrap();
  }
  for kind in ["subagent", "subagent_fork", "future_kind", ""] {
    let mut value = summary("owned", &cwd);
    value["session_kind"] = json!(kind);
    fs::write(path.with_file_name("summary.json"), value.to_string()).unwrap();
    assert!(verify_session_path(&root, &cwd, "owned", &path).is_err());
  }
  let mut value = summary("owned", &cwd);
  value["parent_session_id"] = json!("parent");
  fs::write(path.with_file_name("summary.json"), value.to_string()).unwrap();
  assert!(verify_session_path(&root, &cwd, "owned", &path).is_err());
  fs::write(path.with_file_name("summary.json"), summary("owned", &cwd).to_string()).unwrap();
  let other = temporary.path().join("other");
  fs::create_dir(&other).unwrap();
  assert!(verify_session_path(&root, &other, "owned", &path).is_err());
  assert!(session_path(&root, &cwd, "../escape").is_err());
  assert!(session_path(&root, &cwd, "..").is_err());
}

#[test]
fn cwd_encoding_matches_native_short_and_long_path_rules() {
  assert_eq!(encode_cwd_dirname("/workspace/a b"), "%2Fworkspace%2Fa%20b");
  let cwd = format!("/{}//Some Project", "long".repeat(90));
  assert_eq!(
    encode_cwd_dirname(&cwd),
    format!("some-project-{}", &blake3::hash(cwd.as_bytes()).to_hex()[..16])
  );
}

#[test]
fn failed_turn_retains_error_and_does_not_promote_work_commentary_or_hidden_preview() {
  let temporary = tempfile::tempdir().unwrap();
  let rows = vec![
    acp(
      "failure",
      json!({"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"Automatic continuation"},"_meta":{"hostTurn":true}}),
    ),
    user("failure", 0, "User prompt"),
    assistant("failure", "I will inspect the file."),
    acp(
      "failure",
      json!({"sessionUpdate":"tool_call","toolCallId":"call","title":"Read","kind":"read","status":"pending"}),
    ),
    xai(
      "failure",
      json!({"sessionUpdate":"turn_completed","prompt_id":"prompt","stop_reason":"error","agent_result":"Fixture model failed","error_kind":"fixture_error"}),
    ),
    xai(
      "failure",
      json!({"sessionUpdate":"response_started","message_id":123,"model":false}),
    ),
  ];
  let path = create(temporary.path(), Path::new("/workspace/project"), "failure", &rows);
  let loaded = GrokSessionSource::new(None)
    .load_session_records_path(&path, false, 128 * 1024 * 1024)
    .unwrap();
  assert_eq!(loaded.reference.preview.as_deref(), Some("User prompt"));
  assert_eq!(messages(&loaded).last().unwrap().delivery, MessageDelivery::Commentary);
  assert!(loaded.observations().any(|event| matches!(event, AgentEvent::Error(error) if error.message == "Fixture model failed" && error.native.as_ref() == Some(&rows[4]))));
  assert!(matches!(
    loaded.observations().next_back(),
    Some(AgentEvent::Unknown(_))
  ));
}

#[cfg(unix)]
#[test]
fn symlinked_session_or_summary_cannot_escape_ownership_scope() {
  use std::os::unix::fs::symlink;
  let temporary = tempfile::tempdir().unwrap();
  let cwd = temporary.path().join("project");
  fs::create_dir(&cwd).unwrap();
  let cwd = cwd.canonicalize().unwrap();
  let root = temporary.path().join("sessions");
  let outside = temporary.path().join("outside");
  let path = create(&outside, &cwd, "linked", &[]);
  let candidate = session_path(&root, &cwd, "linked").unwrap();
  fs::create_dir_all(candidate.parent().unwrap().parent().unwrap()).unwrap();
  symlink(path.parent().unwrap(), candidate.parent().unwrap()).unwrap();
  assert!(verify_session_path(&root, &cwd, "linked", &candidate).is_err());
  assert!(
    !GrokSessionSource::new(Some(root))
      .session_path_catalog()
      .unwrap()
      .complete
  );
  let summary_path = path.with_file_name("summary.json");
  let original = path.with_file_name("original.json");
  fs::rename(&summary_path, &original).unwrap();
  symlink(&original, &summary_path).unwrap();
  assert!(read_session_header_exact(&path, "linked").is_err());
}
