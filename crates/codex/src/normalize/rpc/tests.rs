use super::*;
use tokn_session_core::RecordedImageSource;

fn notify(transcript: &mut Transcript, method: &str, mut params: Value) -> NormalizedRecord {
  params["threadId"] = json!("session");
  transcript
    .notification(1, json!({"method":method,"params":params}))
    .unwrap()
}

#[test]
fn preserve_native_user_attachments_without_repeating_a_steered_message() {
  let mut transcript = Transcript::new("session", true);
  let item = json!({"type":"userMessage","id":"u","content":[
    {"type":"text","text":"Compare these."},
    {"type":"localImage","path":"/tmp/photo.png"},
    {"type":"image","fileId":"opaque"},
    {"type":"audio","url":"data:audio/wav;base64,AAAA"}
  ]});
  let row = notify(
    &mut transcript,
    "item/started",
    json!({"turnId":"t", "item":item, "startedAtMs":120}),
  );
  let [AgentEvent::Message(message)] = row.events.as_slice() else {
    panic!("{:?}", row.events)
  };
  assert_eq!(message.text, "Compare these.");
  assert_eq!(message.role, Role::User);
  assert_eq!(message.timestamp.as_deref(), Some("120"));
  assert_eq!(message.images.len(), 2);
  assert!(matches!(&message.images[0].source, RecordedImageSource::LocalFile { path } if path == "/tmp/photo.png"));
  assert!(
    matches!(&message.images[1].source, RecordedImageSource::Unavailable { reference: Some(id) } if id == "opaque")
  );
  assert_eq!(row.native.unwrap()["params"]["item"], item);
  assert!(
    notify(&mut transcript, "item/completed", json!({"turnId":"t","item":item}))
      .events
      .is_empty()
  );
}

#[test]
fn async_questions_and_answers_retain_their_ids_on_native_pages() {
  let mut transcript = Transcript::new("session", false);
  let question_id = json!(["request_user_input_async", "ask", 0]).to_string();
  let reply = json!([{"questionItemId":question_id,"question":"Which?","answer":"Local"}]);
  let text = format!("<send_user_message_question_reply>\n{reply}\n</send_user_message_question_reply>");
  let turn = serde_json::from_value(json!({"id":"turn","status":"completed","items":[
    {"type":"agentMessage","id":"ask","text":"Which?", "delivery":"async",
      "questions":[{"title":"Which?","options":["Local","Remote"]}]},
    {"type":"userMessage","id":"reply","content":[{"type":"text","text":text}]}
  ]}))
  .unwrap();
  let rows = transcript.turn(turn).unwrap();
  assert!(rows.iter().all(|row| row.native.is_none()));
  let [AgentEvent::QuestionRequest(request)] = &rows[1].events[..] else {
    panic!("{:?}", rows[1])
  };
  let [AgentEvent::QuestionReply(reply)] = &rows[2].events[..] else {
    panic!("{:?}", rows[2])
  };
  assert_eq!(request.is_blocking, Some(false));
  assert_eq!(request.turn_id.as_deref(), Some("turn"));
  assert_eq!(request.questions[0].id.as_ref(), Some(&question_id));
  assert_eq!(reply.request_id, request.request_id);
  assert_eq!(reply.replies[0].question_id, question_id);
  assert_eq!(reply.replies[0].answers, ["Local"]);
}

#[test]
fn natively_reported_model_usage_goals_and_reasoning_are_observations() {
  let mut transcript = Transcript::new("session", false);
  let model = notify(
    &mut transcript,
    "thread/settings/updated",
    json!({"threadSettings":{"model":"next","modelProvider":"local"}}),
  );
  assert!(
    matches!(&model.events[..], [AgentEvent::ProviderChanged(m)] if m.model_id.as_deref() == Some("next") && m.model_provider.as_deref() == Some("local"))
  );
  let usage = notify(
    &mut transcript,
    "thread/tokenUsage/updated",
    json!({"turnId":"t","tokenUsage":{
      "total":{"inputTokens":13,"outputTokens":7,"totalTokens":20,"cachedInputTokens":4,"reasoningOutputTokens":3},
      "last":{"inputTokens":6,"outputTokens":3}
    }}),
  );
  assert!(
    matches!(&usage.events[..], [AgentEvent::Usage(u)] if u.kind == UsageKind::SessionSnapshot && u.input_tokens == 13 && u.output_tokens == 7 && u.cache_read_tokens == Some(4) && u.reasoning_tokens == Some(3))
  );
  let goal = notify(
    &mut transcript,
    "thread/goal/updated",
    json!({"goal":{"objective":"Review"}}),
  );
  assert!(
    matches!(&goal.events[..], [AgentEvent::GoalUpdated(g)] if g.goal.as_ref().unwrap()["objective"] == "Review")
  );
  let clear = notify(&mut transcript, "thread/goal/cleared", json!({}));
  assert!(matches!(&clear.events[..], [AgentEvent::GoalUpdated(g)] if g.goal.is_none()));
  let delta = notify(
    &mut transcript,
    "item/reasoning/summaryTextDelta",
    json!({"turnId":"t","itemId":"r","delta":"See"}),
  );
  assert!(matches!(&delta.events[..], [AgentEvent::Reasoning(r)] if r.text_update == TextUpdate::Append));
  let end = notify(
    &mut transcript,
    "item/completed",
    json!({"turnId":"t","item":{"id":"r","type":"reasoning","summary":["See logs"],"content":[]}}),
  );
  assert!(
    matches!(&end.events[..], [AgentEvent::Reasoning(r)] if r.text_update == TextUpdate::Snapshot && r.text.as_deref() == Some("See logs"))
  );
}

#[test]
fn failed_and_interrupted_turns_keep_outcomes_and_ignore_late_deltas() {
  let mut transcript = Transcript::new("session", false);
  let turn = serde_json::from_value(json!({"id":"failed","status":"failed","startedAt":12,
    "completedAt":14,"error":{"message":"test failure"},"items":[]}))
  .unwrap();
  let rows = transcript.turn(turn).unwrap();
  assert!(
    matches!(&rows[0].events[..], [AgentEvent::Lifecycle(l)] if l.timestamp.as_deref() == Some("12000") && l.phase == Phase::Started)
  );
  assert!(
    matches!(&rows[1].events[..], [AgentEvent::Error(e), AgentEvent::Lifecycle(l)] if e.message == "test failure" && l.outcome == Some(LifecycleOutcome::Failed) && l.timestamp.as_deref() == Some("14000"))
  );
  let end = notify(
    &mut transcript,
    "turn/completed",
    json!({"turn":{"id":"next","status":"interrupted","items":[]}}),
  );
  assert!(matches!(&end.events[..], [AgentEvent::Lifecycle(l)] if l.outcome == Some(LifecycleOutcome::Interrupted)));
  let late = notify(
    &mut transcript,
    "item/agentMessage/delta",
    json!({"turnId":"next","itemId":"a","delta":"late"}),
  );
  assert!(late.events.is_empty());
}

#[test]
fn reject_foreign_or_callback_frames_and_keep_unknown_items_inspectable() {
  let mut transcript = Transcript::new("session", true);
  for frame in [
    json!({"method":"item/started","params":{"threadId":"other"}}),
    json!({"method":"item/started","params":{}}),
    json!({"id":123,"method":"item/started","params":{"threadId":"session"}}),
  ] {
    assert!(transcript.notification(1, frame).is_err());
  }
  for item in [
    json!({"type":"future","id":"a","extra":1}),
    json!({"type":"agentMessage","id":"b","text":3}),
  ] {
    let row = notify(&mut transcript, "item/completed", json!({"turnId":"t","item":item}));
    assert!(matches!(&row.events[..], [AgentEvent::Unknown(event)] if event.native.as_ref() == Some(&item)));
    assert_eq!(row.native.unwrap()["params"]["item"], item);
  }
}
