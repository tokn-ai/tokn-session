use rusqlite::Connection;
use serde_json::{Value, json};
use tokn_session_core::{AgentEvent, NormalizedRecord, Role};
use tokn_session_opencode::{CompactRecord, OpenCodeCompactCache, OpenCodeSessionCache, OpenCodeSessionSource};
use tokn_session_zcode::ZCodeSessionSource;

fn database() -> (tempfile::TempDir, std::path::PathBuf) {
  let root = tempfile::tempdir().unwrap();
  let path = root.path().join("db.sqlite");
  Connection::open(&path)
    .unwrap()
    .execute_batch(include_str!("../fixtures/current.sql"))
    .unwrap();
  (root, path)
}

fn records_json<'a>(records: impl IntoIterator<Item = &'a NormalizedRecord>) -> Vec<Value> {
  records
    .into_iter()
    .map(|record| serde_json::to_value(record).unwrap())
    .collect()
}

#[test]
fn current_native_selection_and_order_match_direct_cached_and_compact_reads() {
  let (_root, path) = database();
  let source = OpenCodeSessionSource::for_zcode(Some(path.clone()));
  let direct = source.load_session_records_exact("sess_current", true).unwrap();
  assert_eq!(direct.reference.preview.as_deref(), Some("Visible first prompt"));
  let ids: Vec<_> = direct.records.iter().map(|record| record.record_id.as_str()).collect();
  assert_eq!(
    ids,
    [
      "session:sess_current",
      "entry:entry_model",
      "message:hidden",
      "message:z_user",
      "message:a_reply",
      "message:b_second",
      "entry:entry_clear"
    ]
  );
  let events: Vec<_> = direct.records.iter().flat_map(|record| &record.events).collect();
  let models: Vec<_> = events
    .iter()
    .filter_map(|event| match event {
      AgentEvent::ProviderChanged(model) => Some((model.model_provider.as_deref(), model.model_id.as_deref())),
      _ => None,
    })
    .collect();
  assert_eq!(
    models,
    [
      (Some("current"), Some("initial")),
      (Some("current"), Some("primary")),
      (Some("current"), Some("answer")),
      (Some("current"), Some("followup"))
    ]
  );
  let selection = &direct.records[1].events[0];
  assert!(matches!(selection, AgentEvent::ProviderChanged(model) if model.thinking_level.as_deref() == Some("high")));
  assert!(matches!(
    direct.records.last().unwrap().events[0],
    AgentEvent::Unknown(_)
  ));
  let reply = &direct.records[4];
  let kinds: Vec<_> = reply
    .events
    .iter()
    .filter_map(|event| match event {
      AgentEvent::Reasoning(_) => Some("reasoning"),
      AgentEvent::ToolCall(tool) if tool.tool_call_id.as_deref() == Some("call_screenshot") => Some("screenshot"),
      AgentEvent::ToolCall(_) => Some("tool"),
      AgentEvent::Message(message) if !message.images.is_empty() => Some("image"),
      AgentEvent::Message(_) => Some("text"),
      AgentEvent::Usage(_) => Some("usage"),
      _ => None,
    })
    .collect();
  assert_eq!(kinds, ["reasoning", "screenshot", "text", "image", "tool", "usage"]);
  let json = records_json(&direct.records);
  let mut cache = OpenCodeSessionCache::default();
  let cached = source
    .load_session_records_cached_exact("sess_current", true, &mut cache)
    .unwrap();
  assert_eq!(records_json(cached.records.iter().map(AsRef::as_ref)), json);
  let mut compact = OpenCodeCompactCache::default();
  let first = source
    .load_session_records_compact_exact("sess_current", true, &mut compact)
    .unwrap();
  let changed: Vec<_> = first
    .records
    .iter()
    .map(|record| match record {
      CompactRecord::Changed(record) => record.as_ref(),
      CompactRecord::Reused(_) => panic!("first read must materialize records"),
    })
    .collect();
  assert_eq!(records_json(changed), json);
  let header_source = ZCodeSessionSource::new(Some(path));
  let header = header_source.session_header_exact("sess_current").unwrap();
  assert_eq!(
    header_source.hydrate_session_header(header).unwrap().preview.as_deref(),
    Some("Visible first prompt")
  );
}

#[test]
fn sequence_only_reordering_is_observed_by_follow_and_compact_caches() {
  let (_root, path) = database();
  let source = OpenCodeSessionSource::for_zcode(Some(path.clone()));
  let mut cache = OpenCodeSessionCache::default();
  let mut compact = OpenCodeCompactCache::default();
  let first = source
    .load_session_records_cached_exact("sess_current", true, &mut cache)
    .unwrap();
  source
    .load_session_records_compact_exact("sess_current", true, &mut compact)
    .unwrap();
  Connection::open(path)
    .unwrap()
    .execute("update message set sequence=4 where id='z_user'", [])
    .unwrap();
  let direct = source.load_session_records_exact("sess_current", true).unwrap();
  let cached = source
    .load_session_records_cached_exact("sess_current", true, &mut cache)
    .unwrap();
  assert_eq!(
    records_json(cached.records.iter().map(AsRef::as_ref)),
    records_json(&direct.records)
  );
  let next = source
    .load_session_records_compact_exact("sess_current", true, &mut compact)
    .unwrap();
  let materialized: Vec<_> = next
    .records
    .iter()
    .map(|record| match record {
      CompactRecord::Changed(record) => record.as_ref(),
      CompactRecord::Reused(position) => first.records[*position].as_ref(),
    })
    .collect();
  assert_eq!(records_json(materialized), records_json(&direct.records));
  assert_eq!(cached.reference.preview.as_deref(), Some("Visible second prompt"));
}

#[test]
fn append_only_edits_replace_the_visible_branch_on_all_read_paths() {
  let (_root, path) = database();
  let source = OpenCodeSessionSource::for_zcode(Some(path.clone()));
  let headers = ZCodeSessionSource::new(Some(path.clone()));
  let connection = Connection::open(&path).unwrap();
  let mut cache = OpenCodeSessionCache::default();
  let mut compact = OpenCodeCompactCache::default();
  let mut previous = source.load_session_records_exact("sess_current", true).unwrap().records;
  source
    .load_session_records_cached_exact("sess_current", true, &mut cache)
    .unwrap();
  source
    .load_session_records_compact_exact("sess_current", true, &mut compact)
    .unwrap();

  for (generation, target, replacement, text) in [
    (1, "b_second", "edited_1", "First edit"),
    (2, "edited_1", "edited_2", "Second edit"),
  ] {
    let revert = json!({
      "targetMessageID": target,
      "keptMessageIDs": ["hidden", "z_user", "a_reply"],
      "branchCutAfterMessageID": target,
      "branchGeneration": generation,
    });
    connection
      .execute(
        "update session set revert = ?1 where id = 'sess_current'",
        [revert.to_string()],
      )
      .unwrap();
    let pending = source.load_session_records_exact("sess_current", true).unwrap();
    assert_eq!(
      pending.reference.message_count, 3,
      "a cut can be visible before its replacement is written"
    );
    connection
      .execute(
        "insert into message values (?1, 'sess_current', 1, 1, '{\"role\":\"user\"}', ?2)",
        rusqlite::params![replacement, generation + 3],
      )
      .unwrap();
    connection
      .execute(
        "insert into part values (?1, ?2, 'sess_current', 1, 1, ?3, 0)",
        rusqlite::params![
          format!("{replacement}_text"),
          replacement,
          json!({"type":"text","text":text}).to_string()
        ],
      )
      .unwrap();

    let direct = source.load_session_records_exact("sess_current", true).unwrap();
    let ids: Vec<_> = direct
      .records
      .iter()
      .filter_map(|record| record.record_id.strip_prefix("message:"))
      .collect();
    assert_eq!(ids, ["hidden", "z_user", "a_reply", replacement]);
    let latest_user = direct
      .records
      .iter()
      .flat_map(|record| &record.events)
      .filter_map(|event| match event {
        AgentEvent::Message(message) if message.role == Role::User && !event.is_hidden() => Some(message),
        _ => None,
      })
      .last()
      .unwrap();
    assert_eq!(latest_user.message_id.as_deref(), Some(replacement));
    assert_eq!(latest_user.text, text);
    assert_eq!(headers.list_sessions().unwrap()[0].message_count, 4);
    let header = headers.session_header_exact("sess_current").unwrap();
    assert_eq!(
      headers.hydrate_session_header(header).unwrap().preview.as_deref(),
      Some("Visible first prompt")
    );

    let cached = source
      .load_session_records_cached_exact("sess_current", true, &mut cache)
      .unwrap();
    assert_eq!(
      records_json(cached.records.iter().map(AsRef::as_ref)),
      records_json(&direct.records)
    );
    let next = source
      .load_session_records_compact_exact("sess_current", true, &mut compact)
      .unwrap();
    let materialized = next.records.iter().map(|record| match record {
      CompactRecord::Changed(record) => record.as_ref(),
      CompactRecord::Reused(position) => &previous[*position],
    });
    assert_eq!(records_json(materialized), records_json(&direct.records));
    previous = direct.records;
  }

  let physical_count: i64 = connection
    .query_row("select count(*) from message", [], |row| row.get(0))
    .unwrap();
  let opencode = OpenCodeSessionSource::new(Some(path));
  assert_eq!(physical_count, 6);
  assert_eq!(
    opencode
      .load_session_exact("sess_current")
      .unwrap()
      .reference
      .message_count,
    6
  );
}

#[test]
fn legacy_and_missing_branch_anchors_follow_native_prefix_rules() {
  let (_root, path) = database();
  let source = OpenCodeSessionSource::for_zcode(Some(path.clone()));
  let connection = Connection::open(&path).unwrap();
  for (revert, expected) in [
    (
      json!({"targetMessageID":"z_user","createdMessageID":"b_second"}),
      vec!["hidden", "b_second"],
    ),
    (
      json!({"targetMessageID":"z_user","keptMessageIDs":["hidden"],"branchCutAfterMessageID":"missing"}),
      vec!["hidden"],
    ),
    (
      json!({"targetMessageID":"missing","createdMessageID":"b_second"}),
      vec!["hidden", "z_user", "a_reply", "b_second"],
    ),
  ] {
    connection
      .execute("update session set revert = ?1", [revert.to_string()])
      .unwrap();
    let direct = source.load_session_records_exact("sess_current", true).unwrap();
    let ids: Vec<_> = direct
      .records
      .iter()
      .filter_map(|record| record.record_id.strip_prefix("message:"))
      .collect();
    assert_eq!(ids, expected);
  }
}

#[test]
fn incomplete_block_indexes_preserve_physical_order_and_part_sequence_edits_are_visible() {
  let (_root, path) = database();
  let connection = Connection::open(&path).unwrap();
  connection
    .execute(
      "update part set data=json_remove(data,'$.blockIndex') where id='m_text'",
      [],
    )
    .unwrap();
  let source = OpenCodeSessionSource::for_zcode(Some(path));
  let mut cache = OpenCodeSessionCache::default();
  let first = source
    .load_session_records_cached_exact("sess_current", true, &mut cache)
    .unwrap();
  let reply = first
    .records
    .iter()
    .find(|record| record.record_id == "message:a_reply")
    .unwrap();
  assert!(
    matches!(&reply.events[1..4], [AgentEvent::ToolCall(tool), AgentEvent::ToolCall(screenshot), AgentEvent::Reasoning(_)]
    if tool.tool_call_id.as_deref() == Some("call_main") && screenshot.tool_call_id.as_deref() == Some("call_screenshot"))
  );
  connection
    .execute("update part set sequence=-1 where id='image'", [])
    .unwrap();
  let direct = source.load_session_records_exact("sess_current", true).unwrap();
  let next = source
    .load_session_records_cached_exact("sess_current", true, &mut cache)
    .unwrap();
  assert_eq!(
    records_json(next.records.iter().map(AsRef::as_ref)),
    records_json(&direct.records)
  );
  let reply = next
    .records
    .iter()
    .find(|record| record.record_id == "message:a_reply")
    .unwrap();
  assert!(matches!(&reply.events[1], AgentEvent::Message(message) if !message.images.is_empty()));
}

#[test]
fn optional_sequence_columns_and_opencode_identity_keep_legacy_behavior() {
  let (_root, path) = database();
  let opencode = OpenCodeSessionSource::new(Some(path.clone()))
    .load_session_records_exact("sess_current", false)
    .unwrap();
  let message_ids: Vec<_> = opencode
    .records
    .iter()
    .filter(|record| record.record_id.starts_with("message:"))
    .map(|record| record.record_id.as_str())
    .collect();
  assert_eq!(
    message_ids,
    [
      "message:hidden",
      "message:b_second",
      "message:a_reply",
      "message:z_user"
    ]
  );
  assert!(
    opencode
      .records
      .iter()
      .flat_map(|record| &record.events)
      .filter_map(|event| match event {
        AgentEvent::ProviderChanged(model) => model.model_id.as_deref(),
        _ => None,
      })
      .all(|model| model == "rollback")
  );
  Connection::open(&path)
    .unwrap()
    .execute_batch("alter table message drop column sequence; alter table part drop column sequence;")
    .unwrap();
  let source = OpenCodeSessionSource::for_zcode(Some(path));
  let direct = source.load_session_records_exact("sess_current", true).unwrap();
  let message_ids: Vec<_> = direct
    .records
    .iter()
    .filter(|record| record.record_id.starts_with("message:"))
    .map(|record| record.record_id.as_str())
    .collect();
  assert_eq!(
    message_ids,
    [
      "message:hidden",
      "message:b_second",
      "message:a_reply",
      "message:z_user"
    ]
  );
  let mut cache = OpenCodeSessionCache::default();
  let cached = source
    .load_session_records_cached_exact("sess_current", true, &mut cache)
    .unwrap();
  assert_eq!(
    records_json(cached.records.iter().map(AsRef::as_ref)),
    records_json(&direct.records)
  );
}

#[test]
fn migrated_store_does_not_resurrect_rollback_models_when_current_members_are_missing() {
  let (_root, path) = database();
  Connection::open(&path)
    .unwrap()
    .execute_batch(
      "update message set data=json_remove(data,'$.modelSelection') where id='z_user';
     update message set data=json_remove(data,'$.providerId','$.modelId','$.reasoningLevel') where id='a_reply';
     update session_entry set data=json_remove(data,'$.modelSelection');",
    )
    .unwrap();
  let source = OpenCodeSessionSource::for_zcode(Some(path));
  let direct = source.load_session_records_exact("sess_current", true).unwrap();
  let models: Vec<_> = direct
    .records
    .iter()
    .flat_map(|record| &record.events)
    .filter_map(|event| match event {
      AgentEvent::ProviderChanged(model) => model.model_id.as_deref(),
      _ => None,
    })
    .collect();
  assert_eq!(models, ["followup"]);
  let reply = direct
    .records
    .iter()
    .find(|record| record.record_id == "message:a_reply")
    .unwrap();
  assert!(
    reply
      .events
      .iter()
      .filter_map(|event| match event {
        AgentEvent::Message(message) => Some(message),
        _ => None,
      })
      .all(|message| message.response_metadata.is_none())
  );
  assert_eq!(
    reply.native.as_ref().unwrap().pointer("/data/providerID"),
    Some(&Value::String("stale".into()))
  );
  let mut cache = OpenCodeSessionCache::default();
  let cached = source
    .load_session_records_cached_exact("sess_current", true, &mut cache)
    .unwrap();
  assert_eq!(
    records_json(cached.records.iter().map(AsRef::as_ref)),
    records_json(&direct.records)
  );
}

#[test]
fn malformed_rollback_snapshot_does_not_hide_current_user_preview_or_model() {
  let (_root, path) = database();
  Connection::open(&path)
    .unwrap()
    .execute(
      "update message set data=json_set(data,'$.model',42) where id='z_user'",
      [],
    )
    .unwrap();
  let source = OpenCodeSessionSource::for_zcode(Some(path));
  let direct = source.load_session_records_exact("sess_current", true).unwrap();
  assert_eq!(direct.reference.preview.as_deref(), Some("Visible first prompt"));
  let user = direct
    .records
    .iter()
    .find(|record| record.record_id == "message:z_user")
    .unwrap();
  assert!(
    user
      .events
      .iter()
      .any(|event| matches!(event, AgentEvent::ProviderChanged(model)
    if model.model_provider.as_deref() == Some("current") && model.model_id.as_deref() == Some("primary")))
  );
  let mut cache = OpenCodeSessionCache::default();
  let cached = source
    .load_session_records_cached_exact("sess_current", true, &mut cache)
    .unwrap();
  assert_eq!(cached.reference.preview.as_deref(), Some("Visible first prompt"));
}

#[test]
fn native_task_type_is_preserved_with_lineage_in_every_metadata_path() {
  let (_root, path) = database();
  let connection = Connection::open(&path).unwrap();
  let source = ZCodeSessionSource::new(Some(path.clone()));
  let shared = OpenCodeSessionSource::for_zcode(Some(path.clone()));
  for kind in [
    "interactive",
    "fork",
    "selection_side_chat",
    "workflow_parent",
    "workflow_child",
    "subagent_child",
    "nested_workflow_child",
    "future_task_kind",
    "",
  ] {
    connection
      .execute(
        "update session set parent_id='sess_parent', task_type=?1 where id='sess_current'",
        [kind],
      )
      .unwrap();
    let exact = source.session_header_exact("sess_current").unwrap();
    assert_eq!(exact.agent_role.as_deref(), Some(kind));
    assert_eq!(exact.parent_session_id.as_deref(), Some("sess_parent"));
    let catalog = source.list_session_header_catalog().unwrap();
    assert_eq!(catalog.headers[0].agent_role.as_deref(), Some(kind));
    let listed = source.list_sessions().unwrap();
    assert_eq!(listed[0].agent_role.as_deref(), Some(kind));
    assert_eq!(listed[0].parent_session_id.as_deref(), Some("sess_parent"));
    assert_eq!(
      source
        .load_session_exact("sess_current")
        .unwrap()
        .reference
        .agent_role
        .as_deref(),
      Some(kind)
    );
    let mut cache = OpenCodeSessionCache::default();
    let cached = shared
      .load_session_records_cached_exact("sess_current", false, &mut cache)
      .unwrap();
    assert_eq!(cached.header.agent_role.as_deref(), Some(kind));
    assert_eq!(cached.reference.agent_role.as_deref(), Some(kind));
    let mut compact = OpenCodeCompactCache::default();
    let compact = shared
      .load_session_records_compact_exact("sess_current", false, &mut compact)
      .unwrap();
    assert_eq!(compact.header.agent_role.as_deref(), Some(kind));
    assert_eq!(compact.reference.agent_role.as_deref(), Some(kind));
  }
  let stale = source.session_header_exact("sess_current").unwrap();
  connection
    .execute(
      "update session set task_type='workflow_child' where id='sess_current'",
      [],
    )
    .unwrap();
  assert_eq!(
    source.hydrate_session_header(stale).unwrap().agent_role.as_deref(),
    Some("workflow_child")
  );
  assert!(
    OpenCodeSessionSource::new(Some(path.clone()))
      .session_header_exact("sess_current")
      .unwrap()
      .agent_role
      .is_none()
  );
  connection
    .execute_batch("alter table session drop column task_type")
    .unwrap();
  assert!(
    source
      .session_header_exact("sess_current")
      .unwrap()
      .agent_role
      .is_none()
  );
  assert!(source.list_session_headers().unwrap()[0].agent_role.is_none());
  assert!(
    source
      .load_session_exact("sess_current")
      .unwrap()
      .reference
      .agent_role
      .is_none()
  );
}

#[test]
fn opencode_reads_do_not_interpret_zcode_extensions() {
  let (_root, path) = database();
  Connection::open(&path)
    .unwrap()
    .execute_batch(
      "update session set task_type = x'00';
     drop table schema_migration;
     create view schema_migration as select abs(-9223372036854775808) as id;",
    )
    .unwrap();
  // OpenCode can use a different type for its own columns. Reading this
  // unrelated migration view would also throw an integer overflow.
  let source = OpenCodeSessionSource::new(Some(path));
  let direct = source.load_session_records_exact("sess_current", true).unwrap();
  let mut cache = OpenCodeSessionCache::default();
  let cached = source
    .load_session_records_cached_exact("sess_current", true, &mut cache)
    .unwrap();
  assert_eq!(
    records_json(cached.records.iter().map(AsRef::as_ref)),
    records_json(&direct.records)
  );
}
