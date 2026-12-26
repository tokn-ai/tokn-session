use super::*;
use serde_json::json;
use std::io::Write;
use tempfile::TempDir;

fn row(value: serde_json::Value) -> String {
  format!("{value}\n")
}

fn turn(index: usize) -> String {
  row(json!({"type":"event_msg","payload":{"type":"task_started","turn_id":format!("turn-{index}")}}))
    + &row(
      json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":format!("prompt-{index}")}]}}),
    )
    + &row(
      json!({"type":"response_item","payload":{"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":format!("answer-{index}")}]}}),
    )
}

fn fixture(body: &str) -> (TempDir, PathBuf, CodexSessionSource) {
  let directory = TempDir::new().unwrap();
  let path = directory.path().join("rollout-lazy.jsonl");
  std::fs::write(
    &path,
    row(json!({"type":"session_meta","payload":{"id":"lazy","cwd":"/tmp"}})) + body,
  )
  .unwrap();
  let source = CodexSessionSource::new(Some(directory.path().to_path_buf()));
  (directory, path, source)
}

#[test]
fn only_event_readers_skip_redundant_paginated_images() {
  #[derive(Default)]
  struct Inspector(Vec<NormalizedRecord>);
  impl CodexHistoryPage for Inspector {
    fn needs_empty_native(&self) -> bool {
      false
    }

    fn begin(&mut self, _: &tokn_session_core::SessionRef) -> Result<(), String> {
      self.0.clear();
      Ok(())
    }

    fn push_record(&mut self, record: NormalizedRecord, _: usize) -> Result<(), String> {
      self.0.push(record);
      Ok(())
    }
  }

  let (_directory, path, source) = fixture("");
  let image = json!({"type":"input_image","image_url":format!("data:image/png;base64,{}", "A".repeat(128 * 1024))});
  let duplicate = json!({"ordinal":2,"type":"response_item","payload":{
    "type":"custom_tool_call_output","call_id":"picture","output":[{"type":"input_text","text":"done"},image]
  }});
  let mut invalid = duplicate.clone();
  invalid["ordinal"] = json!(3);
  invalid["payload"]["name"] = json!(false);
  let input = [
    json!({"ordinal":0,"type":"session_meta","payload":{"id":"lazy","history_mode":"paginated"}}),
    json!({"ordinal":1,"type":"response_item","payload":{"type":"custom_tool_call","call_id":"picture","name":"exec"}}),
    duplicate.clone(),
    invalid.clone(),
    json!({"ordinal":4,"type":"event_msg","payload":{"type":"task_complete","turn_id":"turn"}}),
  ];
  std::fs::write(&path, input.into_iter().map(row).collect::<String>()).unwrap();
  let reader = || CodexHistoryReader::new_window(path.clone(), true, 1024 * 1024, 1);
  let mut raw = reader();
  let records = raw.poll(&source).unwrap().unwrap().records;
  assert_eq!(raw.stats().duplicate_image_rows, 0);
  assert_eq!(records[2].native.as_ref(), Some(&duplicate));

  let mut projected = reader();
  let mut page = Inspector::default();
  projected.open_into(&source, &mut page).unwrap();
  assert_eq!(projected.stats().duplicate_image_rows, 1);
  assert_eq!(records.len(), page.0.len());
  assert_eq!(page.0[3].native.as_ref(), Some(&invalid));
  for (original, displayed) in records.iter().zip(&page.0) {
    assert_eq!(original.record_id, displayed.record_id);
    assert_eq!(
      serde_json::to_value(&original.events).unwrap(),
      serde_json::to_value(&displayed.events).unwrap()
    );
    if displayed.events.is_empty() {
      assert!(displayed.native.is_none());
    } else {
      assert_eq!(original.native, displayed.native);
    }
  }

  // The background activity reader and the live tail see the same events
  // as the raw reader, including malformed rows and newly appended results.
  let mut activity = CodexHistoryProjectionReader::new(path.clone(), 1024 * 1024);
  let mut live = CodexHistoryReader::new_window(path.clone(), false, 1024 * 1024, 1);
  let mut compare = |expected: &[NormalizedRecord], skipped| {
    let mut streamed = Vec::new();
    activity.poll(&source, |_, record| streamed.push(record)).unwrap();
    let tail = live.poll(&source).unwrap().unwrap();
    assert_eq!(activity.stats().duplicate_image_rows, skipped);
    assert_eq!(live.stats().duplicate_image_rows, skipped);
    for rows in [streamed, tail.records] {
      assert_eq!(rows.len(), expected.len());
      for (actual, raw) in rows.iter().zip(expected) {
        assert_eq!(actual.record_id, raw.record_id);
        assert!(actual.native.is_none());
        assert_eq!(
          serde_json::to_value(&actual.events).unwrap(),
          serde_json::to_value(&raw.events).unwrap()
        );
      }
    }
  };
  compare(&records, 1);
  let mut appended = duplicate;
  appended["ordinal"] = json!(5);
  let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
  writeln!(file, "{appended}").unwrap();
  let delta = raw.poll(&source).unwrap().unwrap();
  assert!(!delta.reset);
  assert_eq!(delta.records[0].native.as_ref(), Some(&appended));
  compare(&delta.records, 2);
}

#[test]
fn earlier_paginated_window_skips_work_only_turns_and_injected_context_in_one_read() {
  let directory = TempDir::new().unwrap();
  let path = directory.path().join("rollout-prompts.jsonl");
  let mut rows = row(json!({"type":"session_meta","payload":{"id":"thread","history_mode":"paginated"}}));
  for i in 0..54 {
    let id = format!("t-{i}");
    rows += &row(json!({"type":"event_msg","payload":{"type":"task_started","turn_id":id}}));
    rows += &row(json!({"type":"turn_context","payload":{"turn_id":id,"model":"one"}}));
    rows += &row(json!({"type":"response_item","payload":{"type":"message","role":"user",
      "content":[{"type":"input_text","text":"injected context"}]}}));
    // A reply in the intervening work must not make the page one prompt short.
    if i == 48 {
      let reply = json!({"questionItemId":"one","question":"Proceed?","answer":"Yes"});
      let text = format!("<send_user_message_question_reply>{reply}</send_user_message_question_reply>");
      rows += &row(
        json!({"type":"event_msg","payload":{"type":"item_completed","thread_id":"thread","turn_id":id,
          "item":{"type":"UserMessage","id":id,"content":[{"type":"text","text":text}]}}}),
      );
    }
    if !(6..51).contains(&i) {
      rows += &row(
        json!({"type":"event_msg","payload":{"type":"item_completed","thread_id":"thread","turn_id":id,
        "item":{"type":"UserMessage","id":id,"content":[{"type":"text","text":format!("prompt {i}")}]}}}),
      );
    }
  }
  let indexed = rows
    .lines()
    .enumerate()
    .map(|(ordinal, line)| {
      let mut value: serde_json::Value = serde_json::from_str(line).unwrap();
      value["ordinal"] = json!(ordinal);
      row(value)
    })
    .collect::<String>();
  std::fs::write(&path, indexed).unwrap();
  let source = CodexSessionSource::new(Some(directory.path().into()));
  let mut reader = CodexHistoryReader::new_window(path, false, 1024 * 1024, 3);
  let previous = reader.poll(&source).unwrap().unwrap();
  let edge = reader.window_boundary().unwrap();
  let mut earlier = Vec::new();
  let start = reader.read_before_into(&source, edge, 3, 3, &mut earlier).unwrap();
  assert_eq!(reader.stats().lineage_resolutions, 1);
  assert!(!start.is_start());
  let observations = earlier
    .iter()
    .chain(previous.records.iter())
    .flat_map(|record| &record.events);
  assert_eq!(
    observations
      .clone()
      .filter(|event| matches!(event,AgentEvent::Message(m) if m.role==tokn_session_core::Role::User))
      .count(),
    6
  );
  assert!(
    observations
      .into_iter()
      .any(|event| matches!(event, AgentEvent::QuestionReply(_)))
  );
  assert_eq!(reader.window_boundary(), Some(edge));
}

#[test]
fn reading_pages_bounds_work_by_the_new_rows_and_preserves_the_append_cursor() {
  let body = (0..12).map(turn).collect::<String>();
  let (_directory, path, source) = fixture(&body);
  let per_page = 3 * turn(11).len() + 160;
  assert!(body.len() > per_page * 2);
  let mut reader = CodexHistoryReader::new_window(path.clone(), true, per_page, 3);
  let latest = reader.poll(&source).unwrap().unwrap();
  let start = latest.source_start.unwrap();
  assert_eq!(latest.records.len(), 9);
  let mut records = latest.records;
  let mut boundary = reader.window_boundary().unwrap();
  for _ in 0..3 {
    let before = reader.stats();
    let mut earlier = Vec::new();
    let prior = reader.read_before_into(&source, boundary, 3, 3, &mut earlier).unwrap();
    assert_ne!(prior, boundary);
    earlier.append(&mut records);
    records = earlier;
    boundary = prior;
    let after = reader.stats();
    assert!(after.rows_parsed - before.rows_parsed <= 10);
    assert!(after.source_bytes_read - before.source_bytes_read <= per_page as u64);
    assert!(reader.poll(&source).unwrap().is_none());
  }
  assert!(boundary.is_start());
  assert_eq!(
    start + (turn(9).len() + turn(10).len() + turn(11).len()) as u64,
    reader.stats().source_bytes_read
  );
  let mut full = CodexHistoryReader::new(path.clone(), true, 1024 * 1024);
  let expected = full.poll(&source).unwrap().unwrap();
  assert_eq!(
    serde_json::to_value(records).unwrap(),
    serde_json::to_value(&expected.records).unwrap()
  );
  std::fs::OpenOptions::new()
    .append(true)
    .open(path)
    .unwrap()
    .write_all(turn(12).as_bytes())
    .unwrap();
  let appended = reader.poll(&source).unwrap().unwrap();
  assert!(!appended.reset);
  assert_eq!(appended.source_start, Some(start));
  assert_eq!(appended.records.len(), 3);
  let control = full.poll(&source).unwrap().unwrap();
  assert_eq!(appended.reference.message_count, latest.reference.message_count + 1);
  assert_eq!(
    serde_json::to_value(appended.records).unwrap(),
    serde_json::to_value(control.records).unwrap()
  );
}

#[test]
fn detached_windows_cross_inherited_segments_and_reuse_decoded_storage_in_both_directions() {
  let directory = TempDir::new().unwrap();
  let parent = directory.path().join("rollout-parent-thread.jsonl");
  let head = directory.path().join("rollout-active-thread.jsonl.zst");
  let prompt = |i: usize, ordinal: usize| {
    let id = format!("turn-{i}");
    row(json!({"ordinal":ordinal,"type":"event_msg","payload":{"type":"task_started","turn_id":id}}))
      + &row(json!({"ordinal":ordinal+1,"type":"event_msg","payload":{
        "type":"item_completed","turn_id":id,"thread_id":"thread",
        "item":{"type":"UserMessage","id":id,"content":[{"type":"text","text":format!("prompt {i}")}]}
      }}))
  };
  let mut base = row(json!({"ordinal":0,"type":"session_meta","payload":{"id":"thread","history_mode":"paginated"}}));
  for i in 0..8 {
    base += &prompt(i, i * 2 + 1);
  }
  std::fs::write(&parent, &base).unwrap();
  let mut active = row(json!({"ordinal":17,"type":"session_meta","payload":{
    "id":"thread","history_mode":"paginated",
    "history_base":{"thread_id":"thread","end_ordinal_exclusive":17,"end_byte_offset":base.len()}
  }}));
  for i in 8..12 {
    active += &prompt(i, i * 2 + 2);
  }
  std::fs::write(&head, zstd::stream::encode_all(active.as_bytes(), 0).unwrap()).unwrap();
  let source = CodexSessionSource::new(Some(directory.path().into()));
  let mut reader = CodexHistoryReader::new_window(head.clone(), true, 64 * 1024, 3)
    .with_prompt_boundaries(CodexPageTarget {
      decoded_bytes: 1024 * 1024,
      records: 1024,
    })
    .with_scratch_reuse();
  let mut records = reader.poll(&source).unwrap().unwrap().records;
  let live = reader.window_boundary().unwrap();
  let mut end = live;
  let mut edges = Vec::new();
  while !end.is_start() {
    let mut earlier = Vec::new();
    let start = reader.read_before_into(&source, end, 3, 3, &mut earlier).unwrap();
    edges.push((end, start));
    earlier.append(&mut records);
    records = earlier;
    end = start;
  }
  assert_eq!(edges.len(), 3);
  let mut full = CodexHistoryReader::new(head, true, 64 * 1024);
  assert_eq!(json!(records), json!(full.poll(&source).unwrap().unwrap().records));
  for (end, start) in edges.into_iter().rev() {
    assert_eq!(
      reader.read_before_into(&source, end, 3, 3, &mut Vec::new()).unwrap(),
      start
    );
  }
  assert_eq!(reader.window_boundary(), Some(live));
  assert_eq!(reader.stats().scratch_hits, 6);
  assert_eq!(reader.stats().lineage_resolutions, 1);
  std::fs::write(&parent, base.replace("prompt 2", "edited 2")).unwrap();
  assert!(reader.read_before_into(&source, live, 3, 3, &mut Vec::new()).is_err());
}

#[test]
fn long_promptless_ranges_stop_at_the_next_whole_execution_and_replay_exactly() {
  let body = (0..12).map(turn).collect::<String>();
  let (_directory, path, source) = fixture(&body);
  let full = CodexHistoryReader::new(path.clone(), true, 1024 * 1024)
    .poll(&source)
    .unwrap()
    .unwrap()
    .records;
  for target in [
    CodexPageTarget {
      decoded_bytes: u64::MAX,
      records: 4,
    },
    CodexPageTarget {
      decoded_bytes: (turn(11).len() + 1) as u64,
      records: u64::MAX,
    },
  ] {
    let mut reader = CodexHistoryReader::new_window(path.clone(), true, 1024 * 1024, 3).with_prompt_boundaries(target);
    let mut records = reader.poll(&source).unwrap().unwrap().records;
    assert_eq!(records.len(), 6, "each execution contains three rows");
    let mut end = reader.window_boundary().unwrap();
    let mut pages = 1;
    while !end.is_start() {
      assert!(end.page_limited());
      let mut page = Vec::new();
      end = reader.read_before_into(&source, end, 3, 1, &mut page).unwrap();
      assert_eq!(page.len(), 6 + usize::from(end.is_start()));
      page.append(&mut records);
      records = page;
      pages += 1;
    }
    assert_eq!(pages, 6);
    assert_eq!(json!(records), json!(full));
  }
}

#[test]
fn viewer_counts_multiple_prompts_in_one_execution_without_absorbing_an_extra_turn() {
  let mut body = String::new();
  for i in 0..5 {
    body += &row(json!({"type":"event_msg","payload":{"type":"task_started","turn_id":format!("task-{i}")}}));
    for p in 0..=i % 2 {
      body += &row(json!({"type":"event_msg","payload":{"type":"user_message","message":format!("prompt-{i}-{p}")}}));
    }
  }
  let (_directory, path, source) = fixture(&body);
  let mut reader =
    CodexHistoryReader::new_window(path, false, 1024 * 1024, 3).with_prompt_boundaries(CodexPageTarget {
      decoded_bytes: 1024 * 1024,
      records: 1024,
    });
  let latest = reader.poll(&source).unwrap().unwrap();
  assert_eq!(latest.records.len(), 5);
  let end = reader.window_boundary().unwrap();
  let mut earlier = Vec::new();
  let before = reader.read_before_into(&source, end, 3, 1, &mut earlier).unwrap();
  assert!(!before.is_start());
  assert_eq!(earlier.len(), 5);
  assert_eq!(reader.window_boundary(), Some(end));
}

#[test]
fn detached_pages_can_be_reopened_out_of_order_without_moving_live_history() {
  let body = (0..12).map(turn).collect::<String>();
  let (_directory, path, source) = fixture(&body);
  let budget = 3 * turn(11).len() + 160;
  let mut reader = CodexHistoryReader::new_window(path.clone(), true, budget, 3);
  let latest = reader.poll(&source).unwrap().unwrap();
  let edge = reader.window_boundary().unwrap();
  let mut before = edge;
  let mut pages = Vec::new();
  while !before.is_start() {
    let mut page = Vec::new();
    let start = reader.read_before_into(&source, before, 3, 3, &mut page).unwrap();
    pages.push((before, start, page));
    before = start;
    assert_eq!(reader.window_boundary(), Some(edge));
  }
  assert_eq!(pages.len(), 3);
  std::fs::OpenOptions::new()
    .append(true)
    .open(&path)
    .unwrap()
    .write_all(turn(12).as_bytes())
    .unwrap();
  for (end, start, expected) in pages.into_iter().rev() {
    let stats = reader.stats();
    let mut page = Vec::new();
    assert_eq!(reader.read_before_into(&source, end, 3, 3, &mut page).unwrap(), start);
    assert_eq!(
      serde_json::to_value(page).unwrap(),
      serde_json::to_value(expected).unwrap()
    );
    assert!(reader.stats().source_bytes_read - stats.source_bytes_read <= budget as u64);
  }
  let appended = reader.poll(&source).unwrap().unwrap();
  assert!(!appended.reset);
  assert_eq!(appended.reference.message_count, latest.reference.message_count + 1);
  assert_eq!(appended.source_start, latest.source_start);
  assert_eq!(appended.records.len(), 3);
  std::fs::write(path, turn(0)).unwrap();
  assert!(reader.read_before_into(&source, edge, 3, 3, &mut Vec::new()).is_err());
  assert_eq!(reader.window_boundary(), Some(edge));
}

#[test]
fn earlier_page_validates_the_ordinal_at_the_join_before_publication() {
  let (_directory, path, source) = fixture("");
  let mut body = row(json!({"ordinal":0,"type":"session_meta","payload":{"id":"lazy","history_mode":"paginated"}}));
  for (index, ordinal) in [1, 4, 3].into_iter().enumerate() {
    body += &row(
      json!({"ordinal":ordinal,"type":"event_msg","payload":{"type":"task_started","turn_id":format!("t-{index}")}}),
    );
  }
  std::fs::write(&path, body).unwrap();
  let mut reader = CodexHistoryReader::new_window(path, false, 4096, 1);
  reader.poll(&source).unwrap().unwrap();
  let error = reader
    .read_before_into(&source, reader.window_boundary().unwrap(), 1, 1, &mut Vec::new())
    .unwrap_err();
  assert!(error.contains("boundary"));
  assert!(reader.poll(&source).unwrap().is_none());
}

#[test]
fn latest_turn_and_detached_read_skip_old_payloads() {
  let old = turn(0) + &row(json!({"type":"unknown","payload":{"data":"x".repeat(2 * 1024 * 1024)}}));
  let (_directory, path, source) = fixture(&(old + &turn(1) + &turn(2)));
  // The limit applies to loaded content, not the size of omitted history.
  let mut reader = CodexHistoryReader::new_window(path, false, 64 * 1024, 1);
  let latest = reader.poll(&source).unwrap().unwrap();
  assert!(latest.source_start.unwrap() > 2 * 1024 * 1024);
  assert_eq!(latest.records.len(), 3);
  assert!(reader.stats().rows_parsed < 10);
  assert!(reader.stats().boundary_bytes_read < 128 * 1024);
  assert!(reader.poll(&source).unwrap().is_none());
  let mut earlier = Vec::new();
  let edge = reader.window_boundary().unwrap();
  reader.read_before_into(&source, edge, 1, 1, &mut earlier).unwrap();
  assert_eq!(earlier.len(), 3);
  assert_ne!(earlier[0].record_id, latest.records[0].record_id);
  assert_eq!(reader.window_boundary(), Some(edge));
}

#[test]
fn an_oldest_turn_window_does_not_offer_a_header_only_earlier_page() {
  let (_directory, path, source) = fixture(&(turn(0) + &turn(1) + &turn(2)));
  let mut reader = CodexHistoryReader::new_window(path, false, 64 * 1024, 3);
  let page = reader.poll(&source).unwrap().unwrap();
  assert_eq!(page.source_start, Some(0));
}

#[test]
fn malformed_omitted_history_is_reported_when_loaded() {
  let (_directory, path, source) = fixture(&("invalid json\n".to_string() + &turn(1)));
  let mut reader = CodexHistoryReader::new_window(path, false, 64 * 1024, 1);
  assert!(reader.poll(&source).unwrap().unwrap().source_start.unwrap() > 0);
  let edge = reader.window_boundary().unwrap();
  assert!(
    reader
      .read_before_into(&source, edge, 1, 1, &mut Vec::new())
      .unwrap_err()
      .contains("invalid Codex history")
  );
  assert!(reader.poll(&source).unwrap().is_none());
}

#[test]
fn incomplete_tail_is_retained_until_append_completes_it() {
  let partial = row(
    json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"completed later"}]}}),
  );
  let split = partial.len() / 2;
  let (_directory, path, source) = fixture(&(turn(0) + &partial[..split]));
  let mut reader = CodexHistoryReader::new_window(path.clone(), false, 64 * 1024, 1);
  let initial = reader.poll(&source).unwrap().unwrap();
  assert_eq!(initial.source_start, Some(0));
  assert_eq!(initial.records.len(), 4);
  std::fs::OpenOptions::new()
    .append(true)
    .open(path)
    .unwrap()
    .write_all(partial[split..].as_bytes())
    .unwrap();
  let delta = reader.poll(&source).unwrap().unwrap();
  assert!(!delta.reset);
  assert_eq!(delta.records.len(), 1);
}

#[test]
fn tool_result_widens_the_window_to_its_invocation() {
  let invocation = row(
    json!({"type":"response_item","payload":{"type":"function_call","name":"exec_command","call_id":"call-old","arguments":"{\"cmd\":\"pwd\"}"}}),
  );
  let result =
    row(json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"call-old","output":"/tmp"}}));
  let (_directory, path, source) = fixture(&(turn(0) + &invocation + &turn(1) + &result));
  let mut reader = CodexHistoryReader::new_window(path.clone(), false, 64 * 1024, 1);
  let loaded = reader.poll(&source).unwrap().unwrap();
  assert_eq!(loaded.source_start, Some(0));
  assert_eq!(loaded.records.len(), 9);
  assert!(loaded.records.iter().flat_map(|record| &record.events).any(|event| matches!(event, AgentEvent::ToolCall(tool) if tool.record_kind == tokn_session_core::ToolRecordKind::Invocation)));

  let mut staged = CodexHistoryReader::new_window(path, false, 64 * 1024, 1);
  let mut page = Vec::new();
  let update = staged.open_into(&source, &mut page).unwrap();
  assert_eq!(update.source_start, loaded.source_start);
  assert!(update.records.is_empty());
  // Dependency expansion must discard the partial first attempt.
  assert_eq!(json!(page), json!(loaded.records));
  assert!(staged.open_into(&source, &mut page).is_err());
  assert!(staged.poll(&source).unwrap().is_none());
}

#[test]
fn rejected_opening_batch_leaves_the_source_readable_from_the_beginning() {
  #[derive(Default)]
  struct Reject {
    accepted_bytes: usize,
  }
  impl CodexHistoryPage for Reject {
    fn begin(&mut self, _: &tokn_session_core::SessionRef) -> Result<(), String> {
      self.accepted_bytes = 0;
      Ok(())
    }
    fn push_record(&mut self, _: NormalizedRecord, source_bytes: usize) -> Result<(), String> {
      if self.accepted_bytes != 0 {
        return Err("staging failed".into());
      }
      self.accepted_bytes += source_bytes;
      Ok(())
    }
  }

  let (_directory, path, source) = fixture(&(turn(0) + &turn(1)));
  let mut staged = CodexHistoryReader::new_window(path.clone(), true, 64 * 1024, 1);
  let mut reject = Reject::default();
  assert_eq!(
    staged.open_into(&source, &mut reject).err().as_deref(),
    Some("staging failed")
  );
  assert!(reject.accepted_bytes > 0);
  let mut page = Vec::new();
  staged.open_into(&source, &mut page).unwrap();
  let mut control = CodexHistoryReader::new_window(path, true, 64 * 1024, 1);
  assert_eq!(json!(page), json!(control.poll(&source).unwrap().unwrap().records));
  assert!(staged.poll(&source).unwrap().is_none());
}

#[test]
fn legacy_without_turn_starts_loads_full_history() {
  let (_directory, path, source) = fixture(&row(
    json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"old format"}]}}),
  ));
  let mut reader = CodexHistoryReader::new_window(path, false, 64 * 1024, 1);
  let loaded = reader.poll(&source).unwrap().unwrap();
  assert_eq!(loaded.source_start, Some(0));
  assert_eq!(loaded.records.len(), 2);
}

#[test]
fn latest_turn_skips_inherited_body_but_keeps_prefix_verification() {
  let directory = TempDir::new().unwrap();
  let base_path = directory.path().join("rollout-base-lazy.jsonl");
  let head_path = directory.path().join("rollout-head-lazy.jsonl");
  let base =
    row(json!({"ordinal":0,"type":"session_meta","payload":{"id":"lazy","history_mode":"paginated","cwd":"/tmp"}}))
      + &row(json!({"ordinal":1,"type":"event_msg","payload":{"type":"task_started","turn_id":"older"}}))
      + &row(json!({"ordinal":2,"type":"unknown","payload":{"data":"x".repeat(1024 * 1024)}}));
  std::fs::write(&base_path, &base).unwrap();
  let head = row(
    json!({"ordinal":3,"type":"session_meta","payload":{"id":"lazy","history_mode":"paginated","cwd":"/tmp","history_base":{"thread_id":"lazy","end_ordinal_exclusive":3,"end_byte_offset":base.len()}}}),
  ) + &row(json!({"ordinal":4,"type":"event_msg","payload":{"type":"task_started","turn_id":"latest"}}))
    + &row(json!({"ordinal":5,"type":"event_msg","payload":{"type":"user_message","message":"latest"}}));
  std::fs::write(&head_path, head).unwrap();
  let source = CodexSessionSource::new(Some(directory.path().into()));
  let mut reader = CodexHistoryReader::new_window(head_path.clone(), false, 64 * 1024, 1);
  let latest = reader.poll(&source).unwrap().unwrap();
  assert_eq!(latest.records.len(), 2);
  assert!(reader.stats().source_bytes_read < 1024);
  assert!(latest.source_start.unwrap() > base.len() as u64);
  let mut file = std::fs::OpenOptions::new().append(true).open(&head_path).unwrap();
  let next = row(json!({"ordinal":6,"type":"event_msg","payload":{"type":"user_message","message":"more"}}));
  file.write_all(next.as_bytes()).unwrap();
  let appended = reader.poll(&source).unwrap().unwrap();
  assert!(!appended.reset);
  let mut full = CodexHistoryReader::new(head_path, false, 2 * 1024 * 1024);
  let all = full.poll(&source).unwrap().unwrap();
  let ids: Vec<_> = all.records.iter().map(|row| &row.record_id).collect();
  assert_eq!(ids.iter().collect::<std::collections::HashSet<_>>().len(), ids.len());
  assert!(ids[1].starts_with("segment:0:"));
  let tail: Vec<_> = latest
    .records
    .iter()
    .chain(&appended.records)
    .map(|row| &row.record_id)
    .collect();
  assert!(tail.iter().all(|id| id.starts_with("segment:1:") && id.len() < 32));
  assert!(ids.ends_with(&tail));
  // A same-size rewrite of a skipped prefix must still invalidate its lineage.
  let changed = base.replace("older", "other");
  std::fs::write(base_path, changed).unwrap();
  assert!(reader.poll(&source).unwrap().unwrap().reset);
}

#[test]
fn completed_lifecycle_snapshots_do_not_require_an_invocation() {
  let snapshot = row(
    json!({"type":"event_msg","payload":{"type":"item_completed","thread_id":"lazy","turn_id":"turn-1","item":{"type":"CommandExecution","id":"complete-command","command":["pwd"],"cwd":"/tmp","status":"completed","exit_code":0,"stdout":"/tmp"}}}),
  );
  let (_directory, path, source) = fixture(&(turn(0) + &turn(1) + &snapshot));
  let mut reader = CodexHistoryReader::new_window(path, false, 64 * 1024, 1);
  let loaded = reader.poll(&source).unwrap().unwrap();
  assert_eq!(loaded.records.len(), 4);
  assert!(loaded.source_start.unwrap() > 0);
}

#[test]
fn late_result_for_omitted_invocation_widens_during_live_follow() {
  let invocation = row(
    json!({"type":"response_item","payload":{"type":"function_call","name":"exec_command","call_id":"late-call","arguments":"{\"cmd\":\"pwd\"}"}}),
  );
  let (_directory, path, source) = fixture(&(turn(0) + &invocation + &turn(1)));
  let mut reader = CodexHistoryReader::new_window(path.clone(), false, 64 * 1024, 1);
  assert_eq!(reader.poll(&source).unwrap().unwrap().records.len(), 3);
  let result = row(
    json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"late-call","output":"/tmp"}}),
  );
  std::fs::OpenOptions::new()
    .append(true)
    .open(path)
    .unwrap()
    .write_all(result.as_bytes())
    .unwrap();
  let widened = reader.poll(&source).unwrap().unwrap();
  assert!(widened.reset);
  assert_eq!(widened.source_start, Some(0));
  assert_eq!(widened.records.len(), 9);
}

#[test]
fn a_new_turn_without_a_user_message_does_not_slide_the_loaded_range() {
  let (_directory, path, source) = fixture(&(turn(0) + &turn(1)));
  let mut reader = CodexHistoryReader::new_window(path.clone(), false, 64 * 1024, 1);
  let first = reader.poll(&source).unwrap().unwrap();
  let start = row(json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"turn-2"}}));
  std::fs::OpenOptions::new()
    .append(true)
    .open(path)
    .unwrap()
    .write_all(start.as_bytes())
    .unwrap();
  assert!(!reader.poll(&source).unwrap().unwrap().reset);
  reader.invalidate();
  let reset = reader.poll(&source).unwrap().unwrap();
  assert_eq!(reset.source_start, first.source_start);
  assert_eq!(reset.records.len(), 4);
}

#[test]
fn lazy_model_checkpoint_is_separate_cached_and_preserves_source_identity() {
  let settings = row(json!({"type":"event_msg","payload":{"type":"thread_settings_applied",
    "thread_settings":{"model_provider_id":"custom","model":"before"}}}));
  let context = row(json!({"type":"turn_context","payload":{"turn_id":"turn-4","model":"after"}}));
  let body = settings + &turn(0) + &turn(1) + &turn(2) + &turn(3) + &turn(4) + &context;
  let (_directory, path, source) = fixture(&body);
  let mut reader = CodexHistoryReader::new_window(path.clone(), false, 64 * 1024, 3);
  let retained = reader.poll(&source).unwrap().unwrap();
  let baseline = retained.reference.model_baseline.as_ref().unwrap();
  assert_eq!(baseline.model.model_provider.as_deref(), Some("custom"));
  assert_eq!(baseline.model.model_id, "before");
  assert_eq!(baseline.origin, tokn_session_core::ModelOrigin::Selection);
  assert_eq!(retained.records.len(), 10);
  assert!(
    retained
      .records
      .iter()
      .flat_map(|record| &record.events)
      .any(|event| matches!(event,
    AgentEvent::ProviderChanged(event) if event.model_id.as_deref() == Some("after")
      && event.model_provider.as_deref() == Some("custom")))
  );
  let checkpoint_reads = reader.stats().model_checkpoint_bytes_read;
  assert!(checkpoint_reads > 0);
  reader.invalidate();
  let same = reader.poll(&source).unwrap().unwrap();
  assert_eq!(reader.stats().model_checkpoint_bytes_read, checkpoint_reads);
  assert_eq!(same.records[0].record_id, retained.records[0].record_id);
  let full = CodexHistoryReader::new(path, false, 64 * 1024)
    .poll(&source)
    .unwrap()
    .unwrap();
  assert!(full.reference.model_baseline.is_none());
  assert_eq!(full.records[8].record_id, retained.records[0].record_id);
}

#[test]
fn token_and_rate_snapshots_have_the_same_rows_in_window_and_full_scan() {
  let limits = |percent| json!({"primary":{"used_percent":percent,"window_minutes":300}});
  let snapshot = |total, rate: serde_json::Value| {
    let counters = json!({"input_tokens":10,"output_tokens":5,"cached_input_tokens":0,
      "reasoning_output_tokens":2,"total_tokens":total});
    row(json!({"type":"event_msg","payload":{"type":"token_count",
      "info":{"total_token_usage":counters,"last_token_usage":counters},"rate_limits":rate}}))
  };
  let settings = row(json!({"type":"event_msg","payload":{"type":"thread_settings_applied",
    "thread_settings":{"model_provider_id":"test","model":"model"}}}));
  for (reset, total, rate, expected) in [
    // The model is in the first probe block but the previous token snapshot
    // is in an earlier one. Both must survive a page boundary.
    (
      row(json!({"type":"unknown","payload":{"data":"x".repeat(24 * 1024)}})).repeat(4),
      15,
      limits(25),
      (false, false),
    ),
    (String::new(), 15, limits(25), (false, false)),
    (String::new(), 16, limits(25), (true, false)),
    (String::new(), 15, limits(35), (false, true)),
    (String::new(), 15, serde_json::Value::Null, (false, true)),
    (
      row(json!({"type":"event_msg","payload":{"type":"token_count","extra":"unknown"}})),
      15,
      limits(25),
      (false, false),
    ),
    (
      row(json!({"type":"event_msg","payload":{"type":"thread_rolled_back","num_turns":1}})),
      15,
      limits(25),
      (true, false),
    ),
    (
      row(json!({"type":"event_msg","payload":{"type":"context_compacted"}})),
      15,
      limits(25),
      (true, false),
    ),
  ] {
    let body = turn(0) + &snapshot(15, limits(25)) + &reset + &settings + &turn(1) + &snapshot(total, rate);
    let (_directory, path, source) = fixture(&body);
    let mut reader = CodexHistoryReader::new_window(path.clone(), true, 256 * 1024, 1);
    let initial = reader.poll(&source).unwrap().unwrap();
    let record = initial.records.last().unwrap();
    assert_eq!(
      record.events.iter().any(|event| matches!(event, AgentEvent::Usage(_))),
      expected.0
    );
    assert_eq!(
      record
        .events
        .iter()
        .any(|event| matches!(event, AgentEvent::Metadata(_))),
      expected.1
    );
    let expanded = CodexHistoryReader::new(path, true, 256 * 1024)
      .poll(&source)
      .unwrap()
      .unwrap();
    for (before, after) in initial.records.iter().rev().zip(expanded.records.iter().rev()) {
      assert_eq!(after.record_id, before.record_id);
      assert_eq!(after.events, before.events);
      assert_eq!(after.native, before.native);
    }
  }
}

#[test]
fn latest_model_checkpoint_does_not_scan_older_payloads_to_guess_a_provider() {
  let large = row(json!({"type":"unknown","payload":{"data":"x".repeat(2 * 1024 * 1024)}}));
  let context = row(json!({"type":"turn_context","payload":{"turn_id":"old","model":"unqualified"}}));
  let (_directory, path, source) = fixture(&(large + &context + &turn(1)));
  let mut reader = CodexHistoryReader::new_window(path, false, 64 * 1024, 1);
  let retained = reader.poll(&source).unwrap().unwrap();
  let baseline = retained.reference.model_baseline.as_ref().unwrap();
  assert_eq!(baseline.model.model_id, "unqualified");
  assert!(baseline.model.model_provider.is_none());
  assert_eq!(reader.stats().rows_parsed, 3);
  assert!(reader.stats().model_checkpoint_bytes_read < 128 * 1024);
}

#[test]
fn checkpoint_crosses_many_small_rows_but_obeys_the_total_scan_limit() {
  let context = row(json!({"type":"turn_context","payload":{"turn_id":"previous","model":"test"}}));
  let padding = row(json!({"type":"unknown","payload":{"data":"x".repeat(24*1024)}}));
  for (count, found) in [(64, true), (192, false)] {
    let (_directory, path, source) = fixture(&(context.clone() + &padding.repeat(count) + &turn(1)));
    let mut reader = CodexHistoryReader::new_window(path, false, 64 * 1024, 1);
    let retained = reader.poll(&source).unwrap().unwrap();
    assert_eq!(retained.reference.model_baseline.is_some(), found);
    assert!(reader.stats().model_checkpoint_bytes_read <= 4 * 1024 * 1024);
    assert_eq!(reader.stats().rows_parsed, 3);
  }
}

#[test]
fn a_long_execution_does_not_repeat_the_same_model_when_paging() {
  let start = |i: usize| row(json!({"type":"event_msg","payload":{"type":"task_started","turn_id":format!("t{i}")}}));
  let model = |i: usize| row(json!({"type":"turn_context","payload":{"turn_id":format!("t{i}"),"model":"same"}}));
  let work = row(json!({"type":"unknown","payload":{"data":"x".repeat(24*1024)}})).repeat(192);
  let (_directory, path, source) = fixture(&(start(1) + &model(1) + &work + &start(2) + &model(2)));
  let limits = CodexHistoryLimits {
    max_snapshot_bytes: 64 * 1024,
    max_checkpoint_bytes: 8 * 1024 * 1024,
    ..Default::default()
  };
  let mut reader = CodexHistoryReader::new_window_with_limits(path, false, limits, 1);
  let page = reader.poll(&source).unwrap().unwrap();
  assert_eq!(page.reference.model_baseline.unwrap().model.model_id, "same");
  assert_eq!(reader.stats().rows_parsed, 2);
  assert_eq!(page.records.len(), 2);
  assert!(
    page.records[1]
      .events
      .iter()
      .all(|event| !matches!(event, AgentEvent::ProviderChanged(_)))
  );
}

#[test]
fn checkpoint_does_not_skip_an_unread_segment_to_seed_from_a_parent() {
  let directory = TempDir::new().unwrap();
  let scratch = crate::storage::CodexScratchBudget::default();
  let work = ReadWorkBudget::default();
  let mut files = Vec::new();
  let mut lengths = Vec::new();
  for (name, body) in [
    (
      "parent.jsonl",
      row(json!({"type":"turn_context","payload":{"model":"stale"}})),
    ),
    (
      "child.jsonl",
      row(json!({"type":"turn_context","payload":{"model":"new"}}))
        + &row(json!({"type":"unknown","payload":{"data":"x".repeat(80*1024)}})),
    ),
  ] {
    let path = directory.path().join(name);
    std::fs::write(&path, &body).unwrap();
    lengths.push(body.len() as u64);
    files.push(crate::storage::seekable(&path, None, &scratch, &work).unwrap());
  }
  let mut stats = CodexHistoryReadStats::default();
  let offset = lengths.iter().sum();
  let limits = CodexHistoryLimits {
    max_record_bytes: 64 * 1024,
    ..Default::default()
  };
  let baseline = window::baseline(&mut files, &lengths, offset, &limits, &work, &mut stats).unwrap();
  assert!(baseline.model.is_none());
  assert_eq!(stats.model_checkpoint_bytes_read, 64 * 1024);
}

#[test]
fn absent_model_checkpoint_has_a_hard_read_budget_without_loading_omitted_rows() {
  let large = row(json!({"type":"unknown","payload":{"data":"x".repeat(2 * 1024 * 1024)}}));
  let (_directory, path, source) = fixture(&(large + &turn(1)));
  let mut reader = CodexHistoryReader::new_window(path, false, 64 * 1024, 1);
  let retained = reader.poll(&source).unwrap().unwrap();
  assert!(retained.reference.model_baseline.is_none());
  assert_eq!(retained.records.len(), 3);
  assert_eq!(reader.stats().rows_parsed, 3);
  assert_eq!(reader.stats().model_checkpoint_bytes_read, 1024 * 1024);
  assert!(retained.source_start.unwrap() > 2 * 1024 * 1024);
  assert!(reader.poll(&source).unwrap().is_none());
}

#[test]
fn response_metadata_is_not_seeded_from_lazy_model_baselines_and_follows_exact_appends() {
  fn response(turn: &str, text: &str) -> String {
    row(
      json!({"type":"response_item","payload":{"type":"message","id":text,"role":"assistant",
      "phase":"final_answer","content":[{"type":"output_text","text":text}],
      "internal_chat_message_metadata_passthrough":{"turn_id":turn}}}),
    )
  }
  fn messages(records: &[NormalizedRecord]) -> Vec<(&str, &tokn_session_core::MessageEvent)> {
    records
      .iter()
      .flat_map(|record| {
        record.events.iter().filter_map(|event| match event {
          AgentEvent::Message(message) if message.role == tokn_session_core::Role::Assistant => {
            Some((record.record_id.as_str(), message))
          }
          _ => None,
        })
      })
      .collect()
  }
  let old = row(json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"old"}}))
    + &row(json!({"type":"turn_context","payload":{"turn_id":"old","model":"model-a"}}))
    + &response("old", "old-answer")
    + &row(json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":"old"}}));
  let current = row(json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"current"}}))
    + &response("current", "unscoped-answer");
  let (_directory, path, source) = fixture(&(old + &current));
  let mut reader = CodexHistoryReader::new_window(path.clone(), true, 64 * 1024, 1);
  let latest = reader.poll(&source).unwrap().unwrap();
  assert!(latest.source_start.unwrap() > 0);
  assert_eq!(
    latest.reference.model_baseline.as_ref().unwrap().model.model_id,
    "model-a"
  );
  let retained = messages(&latest.records);
  assert_eq!(retained.len(), 1);
  assert!(retained[0].1.response_metadata.is_none());
  let retained_key = retained[0].0.to_owned();

  let append = row(json!({"type":"turn_context","payload":{"turn_id":"current","model":"model-b"}}))
    + &response("current", "current-answer");
  std::fs::OpenOptions::new()
    .append(true)
    .open(&path)
    .unwrap()
    .write_all(append.as_bytes())
    .unwrap();
  let delta = reader.poll(&source).unwrap().unwrap();
  assert!(!delta.reset);
  let appended = messages(&delta.records);
  assert_eq!(appended.len(), 1);
  assert_eq!(
    appended[0]
      .1
      .response_metadata
      .as_ref()
      .unwrap()
      .model
      .as_ref()
      .unwrap()
      .model
      .model_id,
    "model-b"
  );
  let appended_key = appended[0].0.to_owned();

  let full = CodexHistoryReader::new(path, true, 64 * 1024)
    .poll(&source)
    .unwrap()
    .unwrap();
  let full_messages = messages(&full.records);
  assert_eq!(full_messages.len(), 3);
  assert_eq!(full_messages[1].0, retained_key);
  assert_eq!(full_messages[2].0, appended_key);
  assert_eq!(full_messages[1].1.response_metadata, retained[0].1.response_metadata);
  assert_eq!(full_messages[2].1.response_metadata, appended[0].1.response_metadata);
}

#[test]
fn goal_triggered_window_keeps_the_preamble_and_finds_a_continued_goal_completion() {
  let objective = "Review the parser.";
  let goal = |status| json!({"threadId":"lazy","objective":objective,"status":status,"createdAt":10});
  let marker = row(
    json!({"type":"response_item","payload":{"type":"message","role":"user","id":"goal-input",
    "content":[{"type":"input_text","text":format!(
      "<codex_internal_context source=\"user_goal\">\nUser set the goal: \"{objective}\"\nUser set goal status: \"active\".\n</codex_internal_context>")}],
    "internal_chat_message_metadata_passthrough":{"turn_id":"input-turn","content_item_kinds":["user.goal"],
    "content_item_metadata":[{"provenance":{"type":"harness","hook":false}}]}}}),
  );
  let active =
    row(json!({"type":"event_msg","payload":{"type":"thread_goal_updated","threadId":"lazy","goal":goal("active")}}));
  let goal_turn = row(
    json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"work",
    "turn_attribution":{"turn_trigger":"goal"}}}),
  );
  let (_directory, path, source) = fixture(&(turn(0) + &marker + &active + &goal_turn));
  let mut reader = CodexHistoryReader::new_window(path.clone(), false, 64 * 1024, 1);
  let first = reader.poll(&source).unwrap().unwrap();
  assert!(first.source_start.unwrap() > 0);
  assert!(
    matches!(first.records[0].events.as_slice(), [AgentEvent::Message(m)] if m.is_user_goal() && m.text == objective)
  );

  // A later goal continuation can have no user prompt or active snapshot in its
  // own turn. Its successful receipt still belongs to the original objective.
  let metadata = json!({"turn_id":"continued"});
  let continuation = row(
    json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"continued",
    "turn_attribution":{"turn_trigger":"goal"}}}),
  ) + &row(
    json!({"type":"response_item","payload":{"type":"custom_tool_call","name":"exec","call_id":"update",
      "input":"text(await tools.update_goal({status:\"complete\"}))","internal_chat_message_metadata_passthrough":metadata}}),
  ) + &row(
    json!({"type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"update",
      "output":[{"type":"input_text","text":"Script completed\nWall time 0.0 seconds\nOutput:\n"},
        {"type":"input_text","text":json!({"goal":goal("complete")}).to_string()}],"internal_chat_message_metadata_passthrough":metadata}}),
  );
  std::fs::OpenOptions::new()
    .append(true)
    .open(&path)
    .unwrap()
    .write_all(continuation.as_bytes())
    .unwrap();

  let appended = reader.poll(&source).unwrap().unwrap();
  let mut reopened = CodexHistoryReader::new_window(path, false, 64 * 1024, 1);
  let reopened = reopened.poll(&source).unwrap().unwrap();
  for snapshot in [appended, reopened] {
    assert_eq!(
      snapshot
        .records
        .iter()
        .flat_map(|r| &r.events)
        .filter(|event| matches!(event,
      AgentEvent::GoalUpdated(g) if g.turn_id.as_deref()==Some("continued") && g.goal==Some(goal("complete"))))
        .count(),
      1
    );
  }
}

#[test]
fn optional_goal_preamble_does_not_load_an_oversized_unrelated_record() {
  let old = row(json!({"type":"unknown","payload":{"text":"x".repeat(256 * 1024)}}));
  let recent = row(
    json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"current",
    "turn_attribution":{"turn_trigger":"goal"}}}),
  );
  let (_directory, path, source) = fixture(&(old + &recent));
  let limits = CodexHistoryLimits {
    max_record_bytes: 32 * 1024,
    ..Default::default()
  };
  let mut reader = CodexHistoryReader::new_window_with_limits(path, false, limits, 1);
  let page = reader.poll(&source).unwrap().unwrap();
  assert_eq!(page.records.len(), 1);
  assert!(page.source_start.unwrap() > 256 * 1024);
}

#[test]
fn goal_lookbehind_skips_unrelated_message_payloads() {
  // This provider extension exceeds the depth accepted when materializing a
  // serde_json::Value. Scanning for a marker only needs the content item kinds.
  let extra = format!("{}null{}", "[".repeat(150), "]".repeat(150));
  let previous = format!(
    r#"{{"type":"response_item","payload":{{"type":"message","role":"assistant","content":[],"extension":{extra}}}}}"#
  );
  let recent = row(
    json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"goal",
    "turn_attribution":{"turn_trigger":"goal"}}}),
  );
  let (_directory, path, source) = fixture(&(previous + "\n" + &recent));
  let mut reader = CodexHistoryReader::new_window(path, false, 32 * 1024, 1);
  let page = reader.poll(&source).unwrap().unwrap();
  assert_eq!(page.records.len(), 1);
  assert!(matches!(page.records[0].events.as_slice(), [AgentEvent::Lifecycle(turn)] if turn.turn_id == "goal"));
}
