//! Selection is orthogonal to richness. Unloaded work is represented by inner
//! group summaries; complete child membership is delivered only for interests.
use super::{DisplayRow, Projection};
use crate::service::{FoldedWork, WorkMember};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HistoryScope {
  #[default]
  LatestTurn,
  RecentTurns,
  Retained,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct UpdateScope {
  #[serde(default)]
  pub history: HistoryScope,
  /// Pin the initial turn so live appends extend, rather than slide, the view.
  #[serde(default)]
  pub turn_key: Option<String>,
  /// Reopen this same reading window across level changes and reconnects.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub window_cursor: Option<String>,
  #[serde(default)]
  pub group_keys: Vec<String>,
}

fn key(value: &Value) -> &str {
  value["event_key"].as_str().unwrap_or("")
}

// A collapsed tool may carry a long command, diff or nested agent card.
// Keep that data typed until a subscriber actually requests the member.
#[derive(Clone)]
pub(super) enum Semantic {
  Ready(Value),
  Folded(FoldedWork),
}

impl Semantic {
  pub(super) fn into_value(self) -> Value {
    match self {
      Self::Ready(value) => value,
      Self::Folded(step) => json!(step.summary()),
    }
  }

  fn key(&self) -> &str {
    match self {
      Self::Ready(value) => key(value),
      Self::Folded(step) => &step.key,
    }
  }

  fn kind(&self) -> &str {
    match self {
      Self::Ready(value) => value["type"].as_str().unwrap_or("event"),
      Self::Folded(step) => step.kind(),
    }
  }

  fn starts_prompt(&self) -> bool {
    self.kind() == "message"
      && match self {
        Self::Ready(item) => item["role"] == "user" && item["is_hidden"] != true && item["prompt_continuation"] != true,
        Self::Folded(_) => false,
      }
  }

  fn member(&self) -> WorkMember<'_> {
    match self {
      Self::Ready(value) => WorkMember {
        kind: self.kind(),
        tool: value["tool"]["kind"].as_str(),
        status: value["tool"]["status"].as_str(),
        exit_code: value["tool"]["exit_code"].as_i64(),
        routine: value["is_bookkeeping"] == true,
        error: value["is_error"] == true,
        hidden: value["is_hidden"] == true,
      },
      Self::Folded(step) => step.member(),
    }
  }
}

fn group_summary<'a>(members: impl IntoIterator<Item = &'a Semantic>) -> Value {
  let mut members = members.into_iter().peekable();
  let first = *members.peek().expect("nonempty activity group");
  let mut summary = match first {
    Semantic::Ready(value) => json!({"provider": value["provider"], "timestamp": value["timestamp"]}),
    Semantic::Folded(step) => {
      let (provider, timestamp) = step.origin();
      json!({"provider":provider,"timestamp":timestamp})
    }
  };
  let mut routine = true;
  let mut substantive = 0;
  let mut single_tool = None;
  let mut counts = BTreeMap::<&str, usize>::new();
  let mut running = false;
  let mut failed = false;
  for member in members {
    let info = member.member();
    let kind = info.tool.unwrap_or(info.kind);
    routine &= info.routine;
    if !info.routine || info.error {
      substantive += 1;
      if info.kind == "tool_call" && !info.hidden {
        single_tool = Some(member.key());
      }
    }
    let category = match kind {
      "shell" => "command",
      "file_read" => "file read",
      "file_edit" => "file edit",
      "file_write" => "file write",
      "search" | "web" => "search",
      "reasoning" => "reasoning",
      "agent_activity" | "task" => "agent activity",
      "terminal" => "terminal interaction",
      "code_execution" => "code block",
      _ => "event",
    };
    *counts.entry(category).or_default() += 1;
    running |= matches!(info.status, Some("pending" | "running"));
    failed |= info.error
      || info.kind == "error"
      || info.status == Some("failed")
      || info.exit_code.is_some_and(|code| code != 0);
  }
  let text = counts
    .into_iter()
    .map(|(kind, count)| {
      format!(
        "{count} {}",
        match (kind, count) {
          ("search", n) if n != 1 => "searches".into(),
          ("agent activity", n) if n != 1 => "agent activities".into(),
          (_, 1) => kind.to_owned(),
          _ => format!("{kind}s"),
        }
      )
    })
    .collect::<Vec<_>>()
    .join(", ");
  summary["event_key"] = json!(format!("activity:{}", first.key()));
  summary["type"] = json!("activity_group");
  summary["title"] = json!("Activity");
  summary["summary"] = json!(text);
  summary["summary_truncated"] = json!(false);
  summary["phase"] = json!(if running { "running" } else { "finished" });
  summary["is_error"] = json!(failed);
  summary["is_hidden"] = json!(false);
  summary["is_bookkeeping"] = json!(routine);
  if substantive == 1
    && let Some(tool) = single_tool
  {
    summary["single_tool_key"] = json!(tool);
  }
  for field in [
    "tool",
    "trajectory",
    "usage",
    "reasoning",
    "agent_activity",
    "compaction",
    "role",
    "slot_key",
  ] {
    summary[field] = Value::Null;
  }
  summary
}

#[cfg(test)]
fn project(
  page: Value,
  semantic: Vec<Value>,
  events: Vec<Value>,
  scope: &mut UpdateScope,
  include_all: bool,
) -> (Value, Vec<Value>, Vec<Value>) {
  let mut projection = Projection::fixture(page, semantic, Vec::new(), events);
  project_from(&mut projection, scope, include_all);
  let delivered = projection
    .semantic
    .into_iter()
    .map(Semantic::into_value)
    .collect::<Vec<_>>();
  projection.page["events"] = Value::Array(
    projection
      .rows
      .into_iter()
      .map(|row| match row {
        DisplayRow::Summary(value) => value,
        DisplayRow::Semantic(id) => delivered.iter().find(|item| key(item) == id).unwrap().clone(),
      })
      .collect(),
  );
  (projection.page, delivered, projection.events)
}

pub(super) fn project_from(projection: &mut Projection, scope: &mut UpdateScope, include_all: bool) {
  let suffix = projection.suffix;
  let semantic = std::mem::take(&mut projection.semantic);
  let page = &mut projection.page;
  let start = if suffix.is_none() && scope.history != HistoryScope::Retained {
    scope
      .turn_key
      .as_ref()
      .and_then(|anchor| semantic.iter().position(|item| item.key() == anchor))
      .or_else(|| {
        semantic
          .iter()
          .enumerate()
          .rev()
          .filter(|(_, item)| item.starts_prompt())
          .nth(if scope.history == HistoryScope::RecentTurns {
            crate::service_history::INITIAL_HISTORY_TURNS - 1
          } else {
            0
          })
          .map(|(index, _)| index)
      })
      .unwrap_or(0)
  } else {
    0
  };
  if suffix.is_none() && scope.history != HistoryScope::Retained {
    scope.turn_key = semantic.get(start).map(|item| item.key().to_owned());
    // Another tab may already be following a wider live window. Page from
    // this tab's first prompt, including when the shared journal starts at 0.
    if semantic[..start].iter().any(Semantic::starts_prompt)
      && let Some(first) = scope.turn_key.as_deref().and_then(super::position)
    {
      page["previous_cursor"] = json!(crate::service::history_cursor_at(first, super::source_generation(page)));
    }
  }
  let selected = &semantic[start..];
  let by_key: HashMap<_, _> = selected.iter().enumerate().map(|(i, item)| (item.key(), i)).collect();
  let interests: HashSet<_> = scope.group_keys.iter().map(String::as_str).collect();
  // Resolve membership first and then walk the semantic order once. A
  // question, message or error inside an expanded group still has one ID.
  let mut folded = vec![false; selected.len()];
  let mut groups = HashMap::new();
  let mut roots = Vec::new();
  for row in std::mem::take(&mut projection.rows) {
    let mut root = match row {
      DisplayRow::Semantic(id) => {
        if by_key.contains_key(id.as_str()) {
          roots.push(DisplayRow::Semantic(id));
        }
        continue;
      }
      DisplayRow::Summary(value) => value,
    };
    if root["type"] != "trajectory" {
      if by_key.contains_key(key(&root)) {
        roots.push(DisplayRow::Summary(root));
      }
      continue;
    }
    // Reuse the trajectory's owned keys in each activity group. Membership
    // uses the semantic position so it never needs another copy of the key.
    let Value::Array(children) = root["child_keys"].take() else {
      continue;
    };
    let mut outer_keys = Vec::new();
    let mut block = Vec::new();
    let mut flush = |block: &mut Vec<(usize, Value)>, outer_keys: &mut Vec<Value>| {
      let Some(&(first, _)) = block.first() else { return };
      let mut group = group_summary(block.iter().map(|(position, _)| &selected[*position]));
      let group_key = key(&group);
      outer_keys.push(Value::String(group_key.to_owned()));
      if !include_all && !interests.contains(group_key) {
        for &(position, _) in block.iter() {
          if !matches!(
            selected[position].kind(),
            "question_request" | "question_reply" | "error"
          ) {
            folded[position] = true;
          }
        }
      }
      group["child_keys"] = Value::Array(block.drain(..).map(|(_, id)| id).collect());
      groups.insert(first, Semantic::Ready(group));
    };
    for id in children {
      let Some(&position) = id.as_str().and_then(|key| by_key.get(key)) else {
        continue;
      };
      if selected[position].kind() == "message" {
        flush(&mut block, &mut outer_keys);
        outer_keys.push(id);
      } else {
        block.push((position, id));
      }
    }
    flush(&mut block, &mut outer_keys);
    if outer_keys.is_empty() {
      continue;
    }
    root["child_keys"] = Value::Array(outer_keys);
    roots.push(DisplayRow::Summary(root));
  }
  let mut delivered = Vec::new();
  let outstanding: HashSet<_> = page["outstanding_questions"]
    .as_array()
    .into_iter()
    .flatten()
    .filter_map(|question| question["event_key"].as_str())
    .collect();
  for item in &semantic[..start] {
    if outstanding.contains(item.key()) {
      roots.push(DisplayRow::Semantic(item.key().to_owned()));
      delivered.push(item.clone());
    }
  }
  // All keeps native records within the selected source range, independently
  // of semantic tool correlation and work interests.
  if start > 0 {
    let source_index = |key: &str| {
      key
        .rsplit_once("event.v1.")
        .and_then(|(_, index)| usize::from_str_radix(index, 16).ok())
    };
    if let Some(before) = selected.first().and_then(|item| source_index(item.key())) {
      projection
        .events
        .retain(|event| source_index(key(event)).is_some_and(|index| index >= before));
    }
  }
  // Move each selected item once. Standalone and unfamiliar shapes stay
  // visible. An inner group occupies its first member's position.
  for (position, item) in semantic.into_iter().skip(start).enumerate() {
    let group = groups.remove(&position);
    if !folded[position] {
      delivered.push(item);
    }
    delivered.extend(group);
  }
  let available: HashSet<_> = delivered
    .iter()
    .filter(|item| item.kind() == "activity_group")
    .map(Semantic::key)
    .collect();
  scope.group_keys.retain(|id| {
    available.contains(id.as_str()) || suffix.is_some_and(|start| super::position(id).is_some_and(|i| i < start))
  });
  projection.rows = roots;
  page["scope"] = serde_json::to_value(scope).expect("serializable scope");
  projection.semantic = delivered;
}

#[cfg(test)]
mod tests {
  use super::*;
  fn message(id: &str, role: &str) -> Value {
    json!({"event_key":id,"type":"message","role":role,"summary":id})
  }
  fn tool(id: &str) -> Value {
    json!({"event_key":id,"type":"tool_call","tool":{"kind":"shell","status":"completed"},"summary":"private command"})
  }
  fn fixture() -> (Value, Vec<Value>) {
    let semantic = vec![
      message("old", "user"),
      tool("old-tool"),
      message("new", "user"),
      tool("a"),
      tool("b"),
      message("commentary", "assistant"),
      tool("c"),
      message("final", "assistant"),
    ];
    let page = json!({"events":[message("old", "user"), {"event_key":"old-work","type":"trajectory","child_keys":["old-tool"]},message("new", "user"), {"event_key":"work","type":"trajectory","child_keys":["a","b","commentary","c"]},message("final", "assistant")],"outstanding_questions":[]});
    (page, semantic)
  }
  #[test]
  fn latest_turn_defers_complete_inner_groups_and_preserves_messages() {
    let (page, semantic) = fixture();
    let mut scope = UpdateScope::default();
    let (page, items, _) = project(page, semantic, vec![], &mut scope, false);
    assert_eq!(scope.turn_key.as_deref(), Some("new"));
    assert_eq!(
      items.iter().map(key).collect::<Vec<_>>(),
      ["new", "activity:a", "commentary", "activity:c", "final"]
    );
    assert_eq!(items[1]["child_keys"], json!(["a", "b"]));
    assert_eq!(
      page["events"][1]["child_keys"],
      json!(["activity:a", "commentary", "activity:c"])
    );
    assert!(!items.iter().any(|item| item["type"] == "tool_call"));
  }

  #[test]
  fn grouped_attention_and_errors_have_one_semantic_position() {
    let page = json!({"events":[{"event_key":"work","type":"trajectory","child_keys":["q","err","cmd"]}]});
    let members = vec![
      json!({"event_key":"q","type":"question_request","question_selections":["private"]}),
      json!({"event_key":"err","type":"error"}),
      tool("cmd"),
    ];
    for (all, expanded) in [(false, false), (false, true), (true, false)] {
      let mut scope = UpdateScope::default();
      if expanded {
        scope.group_keys.push("activity:q".into());
      }
      let (_, rows, _) = project(page.clone(), members.clone(), vec![], &mut scope, all);
      let mut expected = vec!["q", "activity:q", "err"];
      if expanded || all {
        expected.push("cmd");
      }
      assert_eq!(rows.iter().map(key).collect::<Vec<_>>(), expected);
      assert!(rows[1].get("question_selections").is_none());
    }
  }

  #[test]
  fn only_one_visible_tool_with_routine_siblings_can_skip_its_group_control() {
    let routine = json!({"event_key":"routine","type":"lifecycle","is_bookkeeping":true});
    let mut command = tool("command");
    command["tool"]["exit_code"] = json!(7);
    let members = vec![routine.clone(), command.clone()];
    let page = json!({"events":[{"event_key":"work","type":"trajectory","child_keys":["routine","command"]}]});
    let (_, closed, _) = project(
      page.clone(),
      members.clone(),
      vec![],
      &mut UpdateScope::default(),
      false,
    );
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0]["single_tool_key"], "command");
    assert_eq!(closed[0]["is_error"], true);
    assert!(!closed[0].to_string().contains("private command"));
    let mut interest = UpdateScope {
      group_keys: vec![key(&closed[0]).to_owned()],
      ..Default::default()
    };
    let (_, open, _) = project(page, members, vec![], &mut interest, false);
    assert!(open.iter().any(|item| item == &command));
    assert!(open.iter().any(|item| item == &routine));

    for sibling in [
      tool("second"),
      json!({"type":"unknown"}),
      json!({"type":"reasoning"}),
      json!({"type":"lifecycle","is_bookkeeping":true,"is_error":true}),
    ] {
      assert!(
        group_summary([&Semantic::Ready(command.clone()), &Semantic::Ready(sibling)])
          .get("single_tool_key")
          .is_none()
      );
    }
    command["is_hidden"] = json!(true);
    assert!(
      group_summary([&Semantic::Ready(command)])
        .get("single_tool_key")
        .is_none()
    );
  }
  #[test]
  fn recent_turns_include_three_prompts_and_pin_the_start_across_appends() {
    let semantic = (0..5)
      .flat_map(|index| {
        [
          message(&format!("user-{index}"), "user"),
          message(&format!("answer-{index}"), "assistant"),
        ]
      })
      .collect::<Vec<_>>();
    let page = json!({"events":semantic,"outstanding_questions":[]});
    let mut scope = UpdateScope {
      history: HistoryScope::RecentTurns,
      ..Default::default()
    };
    let (_, items, _) = project(page.clone(), semantic.clone(), vec![], &mut scope, false);
    assert_eq!(scope.turn_key.as_deref(), Some("user-2"));
    assert_eq!(items.len(), 6);
    let mut appended = semantic;
    appended.push(message("user-5", "user"));
    let (_, items, _) = project(
      json!({"events":appended,"outstanding_questions":[]}),
      appended,
      vec![],
      &mut scope,
      false,
    );
    assert_eq!(items.len(), 7);
    assert_eq!(scope.turn_key.as_deref(), Some("user-2"));
    let small = vec![message("only", "user"), message("reply", "assistant")];
    let (_, items, _) = project(
      json!({"events":small,"outstanding_questions":[]}),
      small,
      vec![],
      &mut UpdateScope {
        history: HistoryScope::RecentTurns,
        ..Default::default()
      },
      false,
    );
    assert_eq!(items.len(), 2);
  }

  #[test]
  fn interests_deliver_one_whole_group_and_history_can_expand_independently() {
    let (page, semantic) = fixture();
    let mut scope = UpdateScope {
      history: HistoryScope::Retained,
      group_keys: vec!["activity:a".into()],
      ..Default::default()
    };
    let (_, items, _) = project(page, semantic, vec![], &mut scope, false);
    assert!(items.iter().any(|item| key(item) == "old"));
    assert!(items.iter().any(|item| key(item) == "a"));
    assert!(items.iter().any(|item| key(item) == "b"));
    assert!(!items.iter().any(|item| key(item) == "c" || key(item) == "old-tool"));
  }
  #[test]
  fn pinned_turn_survives_new_user_messages_and_retains_outstanding_attention() {
    let (mut page, mut semantic) = fixture();
    semantic.insert(0, json!({"event_key":"question","type":"question_request"}));
    semantic.push(message("next", "user"));
    page["outstanding_questions"] = json!([{"event_key":"question"}]);
    page["events"].as_array_mut().unwrap().push(message("next", "user"));
    let mut scope = UpdateScope {
      turn_key: Some("new".into()),
      ..Default::default()
    };
    let (_, items, _) = project(page, semantic, vec![], &mut scope, false);
    assert!(items.iter().any(|item| key(item) == "question"));
    assert!(items.iter().any(|item| key(item) == "new"));
    assert!(items.iter().any(|item| key(item) == "next"));
    assert_eq!(scope.turn_key.as_deref(), Some("new"));
  }
  #[test]
  fn all_includes_complete_membership_without_group_interests() {
    let (page, semantic) = fixture();
    let (_, items, _) = project(page, semantic, vec![], &mut UpdateScope::default(), true);
    assert!(items.iter().any(|item| key(item) == "a"));
    assert!(items.iter().any(|item| key(item) == "b"));
    assert!(items.iter().any(|item| key(item) == "c"));
    assert!(!items.iter().any(|item| key(item) == "old-tool"));
  }
}
