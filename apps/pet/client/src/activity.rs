//! Project committed SDK windows into transient pet activity. Historical
//! snapshots are baselines, never a queue of messages waiting for delivery.
use chrono::DateTime;
use serde_json::{Value, json};
use std::{
  collections::{HashMap, HashSet, VecDeque},
  hash::{DefaultHasher, Hash, Hasher},
  time::{SystemTime, UNIX_EPOCH},
};
use tokn_session_sdk::{EventDetail, SessionView};

pub fn now_ms() -> i64 {
  SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .unwrap_or_default()
    .as_millis() as i64
}

fn timestamp(value: &str) -> Option<i64> {
  DateTime::parse_from_rfc3339(value)
    .ok()
    .map(|time| time.timestamp_millis())
    .or_else(|| value.parse::<i64>().ok().filter(|time| *time > 1_000_000_000_000))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct State {
  running: bool,
  question: bool,
}

// Retain recent observations across temporary window shrinkage and source
// replacements. A moving window of historical observations must never become
// a fresh outbox for a worker when it grows again.
const RECENT_LIMIT: usize = 2048;

fn visible(detail: &EventDetail) -> bool {
  !detail.is_hidden && detail.event["redacted"] != true && detail.event["provenance"]["display"] != false
}

#[derive(Default)]
pub struct Activity {
  tail: Option<String>,
  seen: HashSet<u64>,
  order: VecDeque<u64>,
  state: Option<State>,
}

impl Activity {
  pub fn update(&mut self, view: &SessionView, since: i64, started_at: Option<&str>) -> Vec<Value> {
    let state = State {
      running: view.state().is_running,
      question: view
        .state()
        .outstanding_questions
        .iter()
        .any(|question| question.requires_input),
    };
    // A logical message may combine many streaming observations. Use the
    // engine's completed text, never a partial fragment or provider payload.
    let messages: HashMap<_, _> = view
      .semantic()
      .filter_map(|item| item.summary.as_deref())
      .filter(|row| row.event_type == "message" && !row.is_hidden)
      .map(|row| (row.event_key.as_str(), row))
      .collect();
    let observations = view.observations().filter_map(|detail| {
      if !visible(detail) {
        return None;
      }
      if detail.event["type"] == "message" {
        let row = messages.get(detail.event_key.as_str())?;
        let logical = view.detail(&row.event_key).unwrap_or(detail);
        if !visible(logical) {
          return None;
        }
        return Some(logical);
      }
      Some(detail)
    });
    self.advance(observations, state, since, started_at.and_then(timestamp), now_ms())
  }

  fn advance<'a>(
    &mut self,
    observations: impl Iterator<Item = &'a EventDetail>,
    state: State,
    since: i64,
    started_at: Option<i64>,
    now: i64,
  ) -> Vec<Value> {
    let fresh = |time| time > since && time <= now;
    let mut after_tail = false;
    let mut next_tail = None;
    let mut occurrences = HashMap::<u64, u32>::new();
    let mut events = Vec::new();
    for detail in observations {
      let event = &detail.event;
      let Some(kind) = event["type"].as_str() else { continue };
      // Event keys belong to a history generation. A durable message ID
      // survives source switches, replay and moving a retained page.
      let mut id = DefaultHasher::new();
      kind.hash(&mut id);
      if kind == "message" {
        event["role"].hash(&mut id);
        event["phase"].hash(&mut id);
        event["delivery"].hash(&mut id);
        if let Some(message_id) = event["message_id"].as_str().filter(|id| !id.is_empty()) {
          message_id.hash(&mut id);
        } else {
          event["timestamp"].hash(&mut id);
          event["text"].hash(&mut id);
          let occurrence = occurrences.entry(id.finish()).or_default();
          occurrence.hash(&mut id);
          *occurrence += 1;
        }
      } else {
        detail.event_key.hash(&mut id);
        event.hash(&mut id);
      }
      let fingerprint = id.finish();
      let unseen = self.seen.insert(fingerprint);
      if unseen {
        self.order.push_back(fingerprint);
      }
      let time = event["timestamp"].as_str().and_then(timestamp);
      // An undated observation is eligible only after a known append
      // boundary or in a session provably created after we connected.
      let eligible = time.map_or_else(
        || event["timestamp"].is_null() && (after_tail || started_at.is_some_and(fresh)),
        fresh,
      );
      if unseen && eligible && visible(detail) {
        events.push(event.clone());
      }
      after_tail |= Some(&detail.event_key) == self.tail.as_ref();
      next_tail = Some(detail.event_key.clone());
    }
    // An empty revision can be followed by the same window after a reset.
    if next_tail.is_some() {
      self.tail = next_tail;
    }
    while self.order.len() > RECENT_LIMIT {
      self.seen.remove(&self.order.pop_front().unwrap());
    }
    let previous = self.state.replace(state);
    if !events.is_empty() || (previous != Some(state) && (state.running || state.question || previous.is_some())) {
      events.push(json!({
        "type": "session_state", "is_running": state.running, "requires_input": state.question
      }));
    }
    events
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  const SINCE: i64 = 1_700_000_000_000;
  const IDLE: State = State {
    running: false,
    question: false,
  };

  fn message(key: &str, id: &str, time: Option<i64>) -> EventDetail {
    EventDetail {
      event_key: key.into(),
      event: json!({
        "type": "message", "role": "user", "text": "work", "phase": "finished",
        "timestamp": time.map(|t| t.to_string()), "message_id": id
      }),
      content_revision: None,
      native: None,
      is_hidden: false,
      tool_output: None,
    }
  }

  fn update(activity: &mut Activity, page: &[EventDetail]) -> Vec<Value> {
    activity.advance(page.iter(), IDLE, SINCE, None, SINCE + 100)
  }

  #[test]
  fn old_undated_and_future_history_are_silent_then_a_real_append_is_delivered_once() {
    let mut activity = Activity::default();
    let mut page = vec![
      message("one", "old", Some(SINCE)),
      message("two", "unknown", None),
      message("three", "future", Some(SINCE + 200)),
    ];
    assert!(update(&mut activity, &page).is_empty());
    page.insert(0, message("backfill", "earlier", None));
    page.push(message("four", "new", None));
    let events = update(&mut activity, &page);
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["message_id"], "new");
    assert_eq!(events[1]["type"], "session_state");
    assert!(update(&mut activity, &page).is_empty());
  }

  #[test]
  fn a_new_session_allows_undated_messages_but_hidden_and_redacted_content_stays_private() {
    let mut page = [
      message("a", "a", None),
      message("b", "b", None),
      message("c", "c", None),
      message("d", "d", None),
    ];
    page[0].is_hidden = true;
    page[1].event["redacted"] = json!(true);
    page[2].event["provenance"] = json!({"display": false});
    let events = Activity::default().advance(page.iter(), IDLE, SINCE, Some(SINCE + 1), SINCE + 2);
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["message_id"], "d");
  }

  #[test]
  fn a_reset_and_rekeyed_history_do_not_replay_delivered_messages() {
    let mut activity = Activity::default();
    let mut page = [
      message("a", "original", Some(SINCE + 1)),
      message("b", "latest", Some(SINCE + 2)),
    ];
    assert_eq!(update(&mut activity, &page).len(), 3);
    assert!(update(&mut activity, &page[1..]).is_empty());
    assert!(update(&mut activity, &[]).is_empty());
    page[0].event_key = "another-generation".into();
    page[1].event_key = "also-moved".into();
    assert!(update(&mut activity, &page).is_empty());
  }

  #[test]
  fn message_completion_and_distinct_identical_prompts_are_each_delivered_once() {
    let mut activity = Activity::default();
    let mut page = vec![message("a", "answer", Some(SINCE + 1))];
    page[0].event["role"] = json!("assistant");
    page[0].event["phase"] = json!("started");
    assert_eq!(update(&mut activity, &page).len(), 2);
    page[0].event["phase"] = json!("finished");
    page[0].event["delivery"] = json!("final");
    page.push(message("b", "", Some(SINCE + 2)));
    page.push(message("c", "", Some(SINCE + 2)));
    assert_eq!(update(&mut activity, &page).len(), 4);
    assert!(update(&mut activity, &page).is_empty());
  }

  #[test]
  fn current_activity_survives_a_silent_baseline_and_clears_without_new_messages() {
    let mut activity = Activity::default();
    let page = [message("a", "old", Some(SINCE - 1))];
    let active = State {
      running: true,
      question: true,
    };
    let events = activity.advance(page.iter(), active, SINCE, None, SINCE + 1);
    assert_eq!(
      events,
      [json!({"type":"session_state", "is_running":true, "requires_input":true})]
    );
    assert!(activity.advance(page.iter(), active, SINCE, None, SINCE + 2).is_empty());
    assert_eq!(
      update(&mut activity, &page),
      [json!({"type":"session_state", "is_running":false, "requires_input":false})]
    );
  }
}
