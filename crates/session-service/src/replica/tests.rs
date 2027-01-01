use super::*;
use serde_json::{Value, json};

fn message(id: &str, text: &str) -> Value {
  json!({
    "item_id":id, "kind":"assistant_message", "level":"messages",
    "summary":{
      "provider":"pi", "event_key":id, "type":"message", "role":"assistant", "title":"Assistant",
      "summary":text, "summary_truncated":false,"is_hidden":false,"is_bookkeeping":false
    }
  })
}

fn update(snapshot: bool) -> Value {
  let mut value = json!({
    "subscription_id":"test", "session_key":"session", "level":"all", "generation":"g1",
    "revision":"1", "state_hash":"a".repeat(64),"snapshot":snapshot,
    "items":[], "groups":[], "removed_items":[],
    "state":{"current_model":SessionModelState::unknown(),"history_source":"storage","history_status":"complete","total_events":2,
      "is_running":false,"outstanding_questions":[]}
  });
  if snapshot {
    value["items"] = json!([message("first", "one"), message("second", "two")]);
    value["item_order"] = json!(["first", "second"]);
    value["semantic_order"] = value["item_order"].clone();
    value["event_order"] = json!([]);
  } else {
    value["base_revision"] = value["revision"].clone();
    value["revision"] = json!("2");
    value["base_state_hash"] = value["state_hash"].clone();
    value["state_hash"] = json!("b".repeat(64));
  }
  value
}

fn project(previous: Option<&SessionView>, value: Value) -> Result<SessionView, InvalidRevision> {
  SessionView::project(previous, serde_json::from_value(value).unwrap())
}

#[test]
fn completed_delivery_requires_confirmation_on_open_and_on_each_delta() {
  let request = OpenSessionRequest::window("test".into(), "session".into(), UpdateLevel::All, None)
    .with_message_delivery(MessageDeliveryMode::Completed);
  let old_host = serde_json::from_value(update(true)).unwrap();
  assert!(SessionView::for_request(None, &request, old_host).is_err());
  let mut confirmed = update(true);
  confirmed["state"]["scope"] = json!(request.scope);
  let view = SessionView::for_request(None, &request, serde_json::from_value(confirmed).unwrap()).unwrap();
  assert_eq!(view.state().message_delivery(), MessageDeliveryMode::Completed);
  let mut delta = update(false);
  assert!(project(Some(&view), delta.clone()).is_err());
  delta["state"]["scope"] = json!(request.scope);
  assert_eq!(project(Some(&view), delta).unwrap().cursor().revision, "2");
}

#[test]
fn a_revision_shares_untouched_rows_and_does_not_mutate_earlier_views() {
  let first = project(None, update(true)).unwrap();
  let mut second = update(false);
  second["state"]["total_events"] = json!(3);
  second["items"] = json!([message("second", "updated"), message("third", "three")]);
  let splice = json!({"start":2,"delete_count":0,"insert":["third"]});
  second["order_edits"] = json!({"item_order":splice,"semantic_order":splice});
  let next = project(Some(&first), second).unwrap();
  assert_eq!(first.timeline().next_back().unwrap().summary, "two");
  assert!(std::ptr::eq(first.item("first").unwrap(), next.item("first").unwrap()));
  assert_eq!(
    next.timeline().map(|row| row.summary.as_str()).collect::<Vec<_>>(),
    ["one", "updated", "three"]
  );
  let mut resume = update(false);
  resume["revision"] = json!("1");
  resume["state_hash"] = resume["base_state_hash"].clone();
  assert_eq!(project(Some(&first), resume).unwrap().cursor().revision, "1");

  let mut reset = update(true);
  reset["generation"] = json!("g2");
  assert!(project(Some(&next), reset).unwrap().item("third").is_none());
}

#[test]
fn invalid_predecessors_and_non_atomic_edits_are_rejected() {
  let first = project(None, update(true)).unwrap();
  assert!(project(None, update(false)).is_err());
  for (key, bad) in [
    ("base_revision", json!("0")),
    ("revision", json!("3")),
    ("base_state_hash", json!("b".repeat(64))),
    ("session_key", json!("other")),
    ("generation", json!("g2")),
    ("subscription_id", json!("other")),
    ("level", json!("steps")),
    ("removed_items", json!(["first"])),
    ("removed_items", json!(["absent"])),
    ("item_order", json!(["first"])),
    (
      "order_edits",
      json!({"item_order":{"start":2,"delete_count":1,"insert":[]}}),
    ),
    (
      "order_edits",
      json!({"event_order":{"start":0,"delete_count":0,"insert":["second"]}}),
    ),
    (
      "order_edits",
      json!({"semantic_order":{"start":1,"delete_count":0,"insert":["first"]}}),
    ),
    (
      "order_edits",
      json!({"semantic_order":{"start":1,"delete_count":0,"insert":["absent"]}}),
    ),
    ("items", json!([message("first", "abc"), message("first", "def")])),
  ] {
    let mut delta = update(false);
    delta[key] = bad;
    assert!(
      matches!(project(Some(&first), delta), Err(InvalidRevision)),
      "accepted invalid {key}"
    );
    assert_eq!(first.timeline().count(), 2);
  }
  let mut malformed = update(true);
  malformed["items"][0]["summary"]["event_key"] = json!("second");
  assert!(project(None, malformed).is_err());
}

#[test]
fn a_conflicting_revision_requires_recovery_and_cursors_use_canonical_u64_strings() {
  let first = project(None, update(true)).unwrap();
  let mut duplicate = serde_json::from_value::<SessionDelta>(update(true)).unwrap();
  assert!(first.already_applied(&duplicate));
  duplicate.state_hash = "b".repeat(64);
  assert!(!first.already_applied(&duplicate));
  for bad in ["0", "+1", "01", "18446744073709551616"] {
    let mut snapshot = update(true);
    snapshot["revision"] = json!(bad);
    assert!(project(None, snapshot).is_err());
  }
}

#[test]
fn event_and_detail_items_must_address_their_nested_payload() {
  for kind in ["detail", "event"] {
    let mut snapshot = update(true);
    let mut item = json!({"kind":kind,"item_id":format!("{kind}:first"),"event_key":"first","level":"all"});
    item[kind] = json!({"event_key":"first","event":{},"is_hidden":false});
    snapshot["items"].as_array_mut().unwrap().push(item);
    assert!(project(None, snapshot.clone()).is_ok());
    snapshot["level"] = json!("steps");
    assert!(project(None, snapshot.clone()).is_err());
    snapshot["level"] = json!("all");
    snapshot["items"][2]["event_key"] = json!("second");
    assert!(project(None, snapshot).is_err());
  }
}

#[test]
fn removing_a_child_requires_updating_the_group_in_the_same_delta() {
  let mut snapshot = update(true);
  snapshot["items"][0]["summary"]["child_keys"] = json!(["second"]);
  let first = project(None, snapshot).unwrap();
  let mut delta = update(false);
  delta["state"]["total_events"] = json!(1);
  delta["removed_items"] = json!(["second"]);
  let splice = json!({"start":1,"delete_count":1,"insert":[]});
  delta["order_edits"] = json!({"item_order":splice,"semantic_order":splice});
  assert!(project(Some(&first), delta.clone()).is_err());
  delta["items"] = json!([message("first", "new")]);
  let view = project(Some(&first), delta).unwrap();
  assert_eq!(view.semantic().count(), 1);
  assert_eq!(view.timeline().next().unwrap().summary, "new");
}

#[test]
fn opening_rejects_snapshots_for_a_different_subscription_session_or_level() {
  let request = OpenSessionRequest::window("test".into(), "session".into(), UpdateLevel::All, None);
  let project = |before, value| SessionView::for_request(before, &request, serde_json::from_value(value).unwrap());
  let view = project(None, update(true)).unwrap();
  for (key, value) in [
    ("session_key", "other"),
    ("subscription_id", "other"),
    ("level", "steps"),
  ] {
    let mut wrong = update(true);
    wrong[key] = json!(value);
    assert!(matches!(project(None, wrong.clone()), Err(InvalidRevision)));
    assert!(matches!(project(Some(&view), wrong), Err(InvalidRevision)));
  }
  assert_eq!(view.timeline().count(), 2);
  let next = project(Some(&view), update(false)).unwrap();
  assert_eq!(next.cursor().revision, "2");
}
