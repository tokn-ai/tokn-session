//! Compact body projection: attention, latest assistant line, and turn state.
//! JSONL readers retain decoding cursors, never completed transcript records.
use std::{
  collections::HashMap,
  time::{Instant, SystemTime},
};

use tokn_session_core::{AgentEvent, Provider, Role};
#[cfg(test)]
use tokn_session_core::{LifecycleScope, MessageDelivery, Phase};
use tokn_session_engine::Activity;
#[cfg(test)]
use tokn_session_engine::ActivitySummary;

use crate::{
  SourceEntry,
  identity::SessionLocator,
  reader::{FileVersion, NativePayloads, PresentationSource, SessionReader, versions},
};
use tokn_session_core::SessionHeader;

pub(crate) const MAX_QUESTION_STATE_BYTES: usize = 8 * 1024 * 1024;
const MAX_ACTIVITY_READERS: usize = 32;

enum Reader {
  Codex(Box<tokn_session_codex::CodexHistoryProjectionReader>),
  Pi(Box<crate::JsonlReader>),
}

struct Entry {
  reader: Reader,
  activity: Activity,
  version: Vec<Option<FileVersion>>,
  used: Instant,
}

impl Entry {
  /// Backfill may inspect hundreds of old files between two appends to a
  /// large live rollout. Retain cursors by source recency, using read time
  /// only to break ties on filesystems with coarse timestamps.
  fn recency(&self) -> (Option<SystemTime>, Instant) {
    (
      self
        .version
        .first()
        .and_then(Option::as_ref)
        .map(|version| version.modified),
      self.used,
    )
  }
}

#[derive(Default)]
pub struct ActivityReaders {
  journal_readers: HashMap<SessionLocator, JournalActivity>,
  entries: HashMap<SessionLocator, Entry>,
}

/// Non-streaming indexes and grouped providers still need a checkpoint for
/// mutable records. Reuse their verified journal and replay only when the
/// source replaces an observation or changes generation.
struct JournalActivity {
  reader: SessionReader,
  activity: Activity,
  used: Instant,
}

impl ActivityReaders {
  pub fn read_header(&mut self, locator: &SessionLocator, header: &SessionHeader) -> Result<Activity, String> {
    if header.id != locator.session_id || header.path != locator.source_path {
      return Err("Session activity owner changed".into());
    }
    if matches!(locator.provider, Provider::Codex | Provider::Pi) {
      return self.read(locator);
    }
    let (mut entry, mut position) = if let Some(mut entry) = self.journal_readers.remove(locator) {
      let previous = entry.reader.snapshot.clone();
      entry.reader.poll()?;
      let current = &entry.reader.snapshot;
      let start = if current.generation != previous.generation
        || current.records.replacements_after(previous.revision).next().is_some()
      {
        entry.activity = Activity::default();
        0
      } else {
        previous.records.len()
      };
      (entry, start)
    } else {
      let source = SourceEntry::new(locator.provider, header.clone())?;
      let root = source.root()?;
      let reader = SessionReader::open(
        source,
        NativePayloads::Disabled,
        root,
        None,
        crate::reader::ReadMode::Window,
        PresentationSource::Provider,
      )?;
      (
        JournalActivity {
          reader,
          activity: Activity::default(),
          used: Instant::now(),
        },
        0,
      )
    };
    let snapshot = &entry.reader.snapshot;
    if snapshot.entry.header.id != locator.session_id {
      return Err("Session activity owner changed".into());
    }
    while position < snapshot.records.len() {
      let rows = snapshot.records.read_batch_until(position, snapshot.records.len())?;
      position += rows.len();
      for (row, _, _) in rows {
        for event in &row.record.events {
          entry.activity.observe(event);
        }
      }
      if entry.activity.questions().retained_bytes() > MAX_QUESTION_STATE_BYTES {
        return Err("Session questions exceed the retained state budget".into());
      }
    }
    entry.activity.presentation.title = snapshot
      .entry
      .header
      .title
      .as_ref()
      .map(|v| v.chars().take(160).collect());
    entry.activity.presentation.preview = snapshot
      .entry
      .header
      .preview
      .as_ref()
      .map(|v| v.chars().take(240).collect());
    let activity = entry.activity.clone();
    // Large sources release their journal after indexing. Even a long
    // cold start cannot fill the process journal budget with inactive rows.
    if snapshot.records.bytes <= 4 * 1024 * 1024 {
      if self.journal_readers.len() >= 4
        && let Some(oldest) = self
          .journal_readers
          .iter()
          .min_by_key(|(_, v)| v.used)
          .map(|(id, _)| id.clone())
      {
        self.journal_readers.remove(&oldest);
      }
      entry.used = Instant::now();
      self.journal_readers.insert(locator.clone(), entry);
    }
    Ok(activity)
  }

  pub fn contains(&self, locator: &SessionLocator) -> bool {
    self.entries.contains_key(locator)
  }

  fn read(&mut self, locator: &SessionLocator) -> Result<Activity, String> {
    self.read_with_question_budget(locator, MAX_QUESTION_STATE_BYTES)
  }

  fn read_with_question_budget(
    &mut self,
    locator: &SessionLocator,
    max_question_bytes: usize,
  ) -> Result<Activity, String> {
    // Removing the entry makes every error invalidate the cursor atomically.
    let version = versions(&locator.source_path, false);
    // Pi still buffers a whole changed batch. Codex folds bounded records and
    // its source length is unrelated to the retained activity state.
    if locator.provider == Provider::Pi
      && version
        .first()
        .and_then(Option::as_ref)
        .is_some_and(|v| v.length > crate::MAX_MATERIALIZED_SOURCE_BYTES as u64)
    {
      return Err("Pi activity exceeds the buffered source budget".into());
    }
    let mut entry = self.entries.remove(locator);
    if locator.provider == Provider::Pi
      && entry.as_ref().is_some_and(|entry| {
        version != entry.version
          && version[0]
            .as_ref()
            .zip(entry.version[0].as_ref())
            .is_none_or(|(after, before)| {
              #[cfg(unix)]
              if after.identity != before.identity {
                return true;
              }
              after.length <= before.length
            })
      })
    {
      entry = None;
    }
    let mut entry = match entry {
      Some(entry) => entry,
      None => Entry {
        reader: match locator.provider {
          Provider::Codex => Reader::Codex(Box::new(tokn_session_codex::CodexHistoryProjectionReader::new(
            locator.source_path.clone(),
            tokn_session_codex::CodexHistoryLimits::default().max_record_bytes,
          ))),
          Provider::Pi => Reader::Pi(Box::new(crate::JsonlReader::for_snapshot(
            locator.source_path.clone(),
            Provider::Pi,
            false,
            locator.source_path.parent().unwrap_or(std::path::Path::new(".")),
          )?)),
          _ => return Err("Incremental activity requires a JSONL source".into()),
        },
        activity: Activity::default(),
        version: Vec::new(),
        used: Instant::now(),
      },
    };
    match &mut entry.reader {
      Reader::Codex(reader) => {
        let mut question_budget_exceeded = false;
        // The entry is detached until the whole update validates. A late parse,
        // lineage, or owner error discards both the staged activity and cursor.
        if let Some(update) = reader.poll(&tokn_session_codex::CodexSessionSource::new(None), |reset, record| {
          if question_budget_exceeded {
            return;
          }
          if reset {
            entry.activity = Activity::default();
          }
          for event in record.events {
            entry.activity.observe(&event);
            if matches!(event, AgentEvent::QuestionRequest(_) | AgentEvent::Lifecycle(_))
              && entry.activity.questions().retained_bytes() > max_question_bytes
            {
              // Preserve the last published attention instead of silently
              // dropping unanswered identities to make the cache fit.
              entry.activity = Activity::default();
              question_budget_exceeded = true;
              return;
            }
          }
        })? {
          if question_budget_exceeded {
            return Err("Codex question attention exceeds the retained state budget".into());
          }
          if update.reference.id != locator.session_id {
            return Err("Session activity owner changed".into());
          }
          entry.activity.presentation.title = update.reference.title.map(|v| v.chars().take(160).collect());
          entry.activity.presentation.preview = update.reference.preview.map(|v| v.chars().take(240).collect());
        }
      }
      Reader::Pi(reader) => {
        let (update, reset) = reader.follow_snapshot()?;
        if !update.warnings.is_empty() {
          return Err(update.warnings.join("; "));
        }
        if reset {
          entry.activity = Activity::default();
        }
        if let Some(last) = update.records.last() {
          entry.activity.presentation.title = last.session.title.as_ref().map(|v| v.chars().take(160).collect());
        }
        for record in update.records {
          if record.session.session_id != locator.session_id {
            return Err("Session activity owner changed".into());
          }
          for event in record.record.events {
            if entry.activity.presentation.preview.is_none()
              && let AgentEvent::Message(m) = &event
              && m.role == Role::User
              && !event.is_hidden()
            {
              entry.activity.presentation.preview = Some(m.text.chars().take(240).collect());
            }
            entry.activity.observe(&event);
          }
        }
      }
    }
    entry.version = version;
    entry.used = Instant::now();
    let activity = entry.activity.clone();
    if self.entries.len() >= MAX_ACTIVITY_READERS
      && let Some((key, oldest)) = self.entries.iter().min_by_key(|(_, e)| e.recency())
    {
      if entry.recency() <= oldest.recency() {
        return Ok(activity);
      }
      let key = key.clone();
      self.entries.remove(&key);
    }
    self.entries.insert(locator.clone(), entry);
    Ok(activity)
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;
  use std::io::Write;
  use tokn_session_core::{LifecycleEvent, MessageEvent};

  fn message(role: Role, delivery: MessageDelivery, phase: Phase) -> AgentEvent {
    AgentEvent::Message(MessageEvent {
      text_update: tokn_session_core::TextUpdate::Snapshot,
      response_metadata: None,
      images: Vec::new(),
      provenance: None,
      provider: Provider::Codex,
      session_id: None,
      message_id: None,
      parent_id: None,
      role,
      delivery,
      phase,
      text: "reply".into(),
      timestamp: None,
    })
  }

  fn lifecycle(turn: &str, scope: LifecycleScope, phase: Phase) -> AgentEvent {
    AgentEvent::Lifecycle(LifecycleEvent {
      provider: Provider::Codex,
      session_id: None,
      turn_id: turn.into(),
      step_id: None,
      scope,
      phase,
      outcome: None,
      native: json!({}),
      timestamp: None,
    })
  }

  fn pending_codex_response() -> (tokn_session_codex::normalize::CodexNormalizer, Activity) {
    let mut normalizer = tokn_session_codex::normalize::CodexNormalizer::new();
    let mut activity = Activity::default();
    for payload in [
      json!({"type":"task_started", "turn_id":"turn"}),
      json!({"type":"request_user_input", "call_id":"request", "turn_id":"turn", "questions":[
        {"id":"question", "header":"Choice", "question":"Which option?"}
      ]}),
    ] {
      for event in normalizer.normalize(serde_json::from_value(json!({"type":"event_msg", "payload":payload})).unwrap())
      {
        activity.observe(&event);
      }
    }
    assert!(activity.running);
    assert_eq!(activity.question_attention.required_count, 1);
    (normalizer, activity)
  }

  #[test]
  fn normalized_codex_abort_without_turn_identity_stops_activity_and_retires_questions() {
    for reason in ["interrupted", "replaced", "review_ended", "budget_limited"] {
      for explicit_null in [false, true] {
        let (mut normalizer, mut activity) = pending_codex_response();
        let mut payload = json!({"type":"turn_aborted", "reason":reason});
        if explicit_null {
          payload["turn_id"] = serde_json::Value::Null;
        }
        let events =
          normalizer.normalize(serde_json::from_value(json!({"type":"event_msg", "payload":payload})).unwrap());
        assert!(matches!(&events[..], [AgentEvent::Metadata(event)]
          if matches!(event.kind, tokn_session_core::MetadataKind::Diagnostic)));
        assert!(events[0].is_response_cancelled());
        for event in events {
          activity.observe(&event);
        }
        assert!(!activity.running);
        assert!(!activity.has_active_turn());
        assert_eq!(activity.question_attention, Default::default());
        assert_eq!(activity.final_count, 0);
      }
    }
  }

  #[test]
  fn normalized_codex_control_errors_leave_the_active_response_and_questions_pending() {
    for code in [
      json!("thread_rollback_failed"),
      json!({"active_turn_not_steerable":{"turn_kind":"review"}}),
      json!({"active_turn_not_steerable":{"turn_kind":"compact"}}),
    ] {
      let (mut normalizer, mut activity) = pending_codex_response();
      let events = normalizer.normalize(
        serde_json::from_value(json!({
          "type":"event_msg", "payload":{"type":"error", "message":"Request rejected", "codex_error_info":code}
        }))
        .unwrap(),
      );
      assert!(matches!(&events[..], [AgentEvent::Metadata(event)]
        if matches!(event.kind, tokn_session_core::MetadataKind::Diagnostic)));
      for event in events {
        assert!(!event.is_response_cancelled());
        activity.observe(&event);
      }
      assert!(activity.running);
      assert!(activity.is_active_turn("turn"));
      assert_eq!(activity.question_attention.required_count, 1);
      assert_eq!(activity.final_count, 0);
    }
  }

  #[test]
  fn normalized_pi_cancellation_stops_partial_reasoning_and_tool_activity() {
    let mut normalizer = tokn_session_pi::normalize::PiNormalizer::new();
    normalizer.normalize(serde_json::from_value(json!({"type":"session", "id":"session"})).unwrap());
    let events = normalizer.normalize(
      serde_json::from_value(json!({
        "type":"message", "id":"assistant", "parentId":"user", "message":{
          "role":"assistant", "content":[{"type":"thinking", "thinking":"Partial reasoning"},
            {"type":"toolCall", "id":"call", "name":"read", "arguments":{"path":"file"}}],
          "stopReason":"aborted", "errorMessage":"Request aborted."
        }
      }))
      .unwrap(),
    );
    let mut activity = Activity::default();
    let mut saw_work = false;
    for event in events {
      activity.observe(&event);
      if matches!(event, AgentEvent::Reasoning(_) | AgentEvent::ToolCall(_)) {
        assert!(activity.running);
        saw_work = true;
      }
    }
    assert!(saw_work);
    assert!(!activity.running);
    assert!(!activity.has_active_turn());
    assert!(activity.streaming_first_line().is_none());
    assert_eq!(activity.final_count, 0);
  }

  #[test]
  fn normalized_opencode_and_zcode_reasoning_only_errors_and_cancellations_end_activity() {
    for zcode in [false, true] {
      for cancelled in [false, true] {
        for recovered in [false, true] {
          let directory = tempfile::tempdir().unwrap();
          let path = directory.path().join("db.sqlite");
          let connection = rusqlite::Connection::open(&path).unwrap();
          connection.execute_batch(
            "CREATE TABLE session(id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT, title TEXT, time_created INTEGER, time_updated INTEGER);
             CREATE TABLE message(id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, data TEXT);
             CREATE TABLE part(id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, time_created INTEGER, data TEXT);
             INSERT INTO session VALUES('session', NULL, '/synthetic/project', 'Errors', 100, 101);
             INSERT INTO part VALUES('reasoning', 'assistant', 'session', 101, '{\"type\":\"reasoning\",\"text\":\"Partial reasoning\"}');",
          ).unwrap();
          let mut data = json!({"role":"assistant", "parentID":"user", "error":{
            "name":if cancelled {"MessageAbortedError"} else {"APIError"}, "data":{"message":"terminal outcome"}
          }});
          if recovered {
            data["providerID"] = json!(42);
          }
          connection
            .execute(
              "INSERT INTO message VALUES('assistant', 'session', 101, ?1)",
              [data.to_string()],
            )
            .unwrap();
          drop(connection);
          let source = if zcode {
            tokn_session_opencode::OpenCodeSessionSource::for_zcode(Some(path))
          } else {
            tokn_session_opencode::OpenCodeSessionSource::new(Some(path))
          };
          let loaded = source.load_session_records_exact("session", false).unwrap();
          let mut activity = Activity::default();
          let mut saw_reasoning = false;
          for event in loaded.observations() {
            activity.observe(event);
            if matches!(event, AgentEvent::Reasoning(_)) {
              assert!(activity.running);
              saw_reasoning = true;
            }
          }
          assert!(saw_reasoning);
          assert!(
            !activity.running,
            "zcode={zcode}, cancelled={cancelled}, recovered={recovered}"
          );
          assert!(!activity.has_active_turn());
          assert!(activity.streaming_first_line().is_none());
          assert_eq!(activity.final_count, 0);
        }
      }
    }
  }

  #[test]
  fn warnings_retries_and_unsuccessful_tools_do_not_cancel_response_activity() {
    let mut activity = Activity::default();
    activity.observe(&lifecycle("existing-turn", LifecycleScope::Turn, Phase::Started));
    activity.observe(&text_message(Provider::Codex, None, Phase::Delta, "Partial reply"));
    for native_type in ["warning", "retry", "message.error"] {
      let diagnostic: AgentEvent = serde_json::from_value(json!({
        "type":"metadata", "provider":"opencode", "session_id":"session", "kind":"diagnostic",
        "native_type":native_type, "summary":"response cancelled", "native":{
          "data":{"role":"assistant", "error":{"name":"APIError", "data":{"message":"retrying"}}}
        }, "timestamp":null
      }))
      .unwrap();
      activity.observe(&diagnostic);
      assert!(activity.running);
      assert!(activity.is_active_turn("existing-turn"));
      assert_eq!(latest(&activity)["preview"], "Partial reply");
      assert!(activity.streaming_first_line().is_none());
    }
    let tool = tokn_session_opencode::OpenCodeLiveNormalizer::normalize_line(
      &json!({
        "type":"tool_use", "sessionID":"session", "part":{"type":"tool", "tool":"bash", "callID":"call",
          "state":{"status":"error", "error":"Tool execution aborted", "metadata":{"interrupted":true}}}
      })
      .to_string(),
    )
    .unwrap();
    for event in tool {
      let tokn_session_core::LiveSessionEvent::Event(event) = event else {
        panic!("expected normalized tool")
      };
      activity.observe(&event);
      assert!(activity.running);
    }
    let cancellation = tokn_session_opencode::OpenCodeLiveNormalizer::normalize_line(
      &json!({
        "type":"error", "sessionID":"session", "error":{"name":"MessageAbortedError", "data":{"message":"Stopped"}}
      })
      .to_string(),
    )
    .unwrap();
    for event in cancellation {
      let tokn_session_core::LiveSessionEvent::Event(event) = event else {
        panic!("expected cancellation diagnostic")
      };
      activity.observe(&event);
    }
    assert!(!activity.running);
    assert!(!activity.has_active_turn());
    assert!(activity.streaming_first_line().is_none());
  }

  #[test]
  fn latest_assistant_projection_includes_commentary_but_excludes_hidden_and_other_roles() {
    let mut activity = Activity::default();
    assert_eq!(activity.presentation.latest_message.as_deref(), Some("null"));
    let mut event = message(Role::Assistant, MessageDelivery::Final, Phase::Finished);
    if let AgentEvent::Message(m) = &mut event {
      m.message_id = Some("final".into());
      m.text = "First reply".into();
    }
    activity.observe(&event);
    if let AgentEvent::Message(m) = &mut event {
      m.message_id = Some("commentary".into());
      m.delivery = MessageDelivery::Commentary;
      m.text = "\n  Checking  schema. \nSecond line".into();
    }
    activity.observe(&event);
    let expected =
      json!({"message_id":"commentary", "delivery":"commentary", "phase":"finished", "preview":"Checking schema."});
    assert_eq!(
      serde_json::from_str::<serde_json::Value>(activity.presentation.latest_message.as_deref().unwrap()).unwrap(),
      expected
    );
    for role in [Role::User, Role::System, Role::Tool] {
      activity.observe(&message(role, MessageDelivery::Unspecified, Phase::Finished));
    }
    if let AgentEvent::Message(m) = &mut event {
      m.text = "Hidden private text".into();
      m.provenance = Some(tokn_session_core::MessageProvenance {
        source: json!({}),
        display: Some(false),
        native: None,
        surface_op: None,
        source_event_seqs: None,
      });
    }
    activity.observe(&event);
    assert_eq!(
      serde_json::from_str::<serde_json::Value>(activity.presentation.latest_message.as_deref().unwrap()).unwrap(),
      expected
    );
  }

  #[test]
  fn latest_assistant_projection_bounds_text_and_preserves_empty_as_authoritative() {
    let mut activity = Activity::default();
    let mut event = message(Role::Assistant, MessageDelivery::Commentary, Phase::Delta);
    if let AgentEvent::Message(m) = &mut event {
      m.text = "😀".repeat(500);
      m.message_id = Some("x".repeat(2000));
    }
    activity.observe(&event);
    let compact: serde_json::Value =
      serde_json::from_str(activity.presentation.latest_message.as_deref().unwrap()).unwrap();
    assert_eq!(compact["preview"].as_str().unwrap().chars().count(), 240);
    assert_eq!(compact["message_id"].as_str().unwrap().chars().count(), 256);
    assert_eq!(compact.as_object().unwrap().len(), 4);
    if let AgentEvent::Message(m) = &mut event {
      m.text = " \n ".into();
      m.phase = Phase::Finished;
    }
    activity.observe(&event);
    let compact: serde_json::Value =
      serde_json::from_str(activity.presentation.latest_message.as_deref().unwrap()).unwrap();
    assert!(compact["preview"].is_null());
    assert_eq!(compact["phase"], "finished");
  }

  fn text_message(provider: Provider, id: Option<&str>, phase: Phase, text: &str) -> AgentEvent {
    let mut event = message(Role::Assistant, MessageDelivery::Unspecified, phase);
    if let AgentEvent::Message(message) = &mut event {
      message.provider = provider;
      if matches!(provider, Provider::Codex | Provider::Dsh) && phase == Phase::Delta {
        message.text_update = tokn_session_core::TextUpdate::Append;
      }
      message.message_id = id.map(str::to_owned);
      message.text = text.to_owned();
    }
    event
  }

  fn latest(activity: &Activity) -> serde_json::Value {
    serde_json::from_str(activity.presentation.latest_message.as_deref().unwrap()).unwrap()
  }

  #[test]
  fn codex_fragment_deltas_extend_the_first_line_and_finished_snapshots_replace_it() {
    let mut activity = Activity::default();
    activity.observe(&text_message(Provider::Codex, Some("one"), Phase::Started, "\n First"));
    activity.observe(&text_message(Provider::Codex, Some("one"), Phase::Delta, "  line"));
    activity.observe(&text_message(
      Provider::Codex,
      Some("one"),
      Phase::Delta,
      ".\nSecond line",
    ));
    activity.observe(&text_message(
      Provider::Codex,
      Some("one"),
      Phase::Delta,
      " should stay out",
    ));
    assert_eq!(latest(&activity)["preview"], "First line.");
    assert_eq!(latest(&activity)["phase"], "delta");
    activity.observe(&text_message(Provider::Codex, Some("two"), Phase::Delta, "New message"));
    assert_eq!(latest(&activity)["preview"], "New message");
    activity.observe(&text_message(
      Provider::Codex,
      Some("two"),
      Phase::Finished,
      "Canonical final reply\nFull details",
    ));
    assert_eq!(latest(&activity)["preview"], "Canonical final reply");
    assert!(activity.streaming_first_line().is_none());
  }

  #[test]
  fn dsh_idless_deltas_accumulate_until_a_new_step_or_user_turn() {
    let mut activity = Activity::default();
    activity.observe(&lifecycle("turn", LifecycleScope::Turn, Phase::Started));
    activity.observe(&lifecycle("turn", LifecycleScope::Step, Phase::Started));
    for text in ["Still", " working", "..."] {
      activity.observe(&text_message(Provider::Dsh, None, Phase::Delta, text));
    }
    assert_eq!(latest(&activity)["preview"], "Still working...");
    activity.observe(&lifecycle("turn", LifecycleScope::Step, Phase::Started));
    activity.observe(&text_message(Provider::Dsh, None, Phase::Delta, "Next step"));
    assert_eq!(latest(&activity)["preview"], "Next step");
    activity.observe(&message(Role::User, MessageDelivery::Unspecified, Phase::Finished));
    activity.observe(&text_message(Provider::Dsh, None, Phase::Delta, "New turn"));
    assert_eq!(latest(&activity)["preview"], "New turn");
    activity.observe(&text_message(
      Provider::Dsh,
      Some("done"),
      Phase::Finished,
      "Finished snapshot",
    ));
    assert_eq!(latest(&activity)["preview"], "Finished snapshot");
    activity.observe(&text_message(Provider::Dsh, None, Phase::Delta, "Independent stream"));
    assert_eq!(latest(&activity)["preview"], "Independent stream");
  }

  #[test]
  fn mutable_snapshot_providers_replace_delta_and_updated_text_instead_of_appending() {
    for (provider, phase) in [
      (Provider::OpenCode, Phase::Delta),
      (Provider::ZCode, Phase::Delta),
      (Provider::WorkBuddy, Phase::Updated),
    ] {
      let mut activity = Activity::default();
      activity.observe(&text_message(provider, Some("same"), phase, "First"));
      activity.observe(&text_message(provider, Some("same"), phase, "First complete"));
      assert_eq!(latest(&activity)["preview"], "First complete");
      assert!(activity.streaming_first_line().is_none());
    }
  }

  #[test]
  fn compact_stream_never_retains_more_than_240_unicode_characters() {
    for provider in [Provider::Codex, Provider::Dsh] {
      let mut activity = Activity::default();
      activity.observe(&text_message(provider, None, Phase::Delta, "😀"));
      activity.observe(&text_message(provider, None, Phase::Delta, &"😀".repeat(1000)));
      assert_eq!(latest(&activity)["preview"].as_str().unwrap().chars().count(), 240);
      let stream = activity.streaming_first_line().unwrap();
      assert_eq!(stream.chars().count(), 240);
      activity.observe(&text_message(provider, None, Phase::Delta, "never retained"));
      assert_eq!(activity.streaming_first_line().unwrap().chars().count(), 240);
    }
  }

  #[test]
  fn only_completed_final_replies_count_and_running_preserves_the_count() {
    let mut activity = Activity::default();
    activity.observe(&message(Role::User, MessageDelivery::Unspecified, Phase::Finished));
    activity.observe(&message(Role::Assistant, MessageDelivery::Final, Phase::Delta));
    assert_eq!(activity.final_count, 0);
    activity.observe(&lifecycle("current", LifecycleScope::Turn, Phase::Started));
    activity.observe(&lifecycle("old", LifecycleScope::Turn, Phase::Finished));
    activity.observe(&lifecycle("current", LifecycleScope::Step, Phase::Finished));
    assert!(activity.running);
    activity.observe(&message(Role::Assistant, MessageDelivery::Final, Phase::Finished));
    assert_eq!(activity.final_count, 1);
    assert!(!activity.running);
    activity.observe(&message(Role::Assistant, MessageDelivery::Commentary, Phase::Finished));
    assert!(activity.running);
    assert_eq!(activity.final_count, 1);
    activity.observe(&lifecycle("current", LifecycleScope::Turn, Phase::Finished));
    assert!(!activity.running);
    let restored = ActivitySummary::parse(Some(&activity.marker())).unwrap();
    assert_eq!(restored.final_count, 1);
    assert!(!restored.running);
  }

  #[test]
  fn multiple_parts_of_one_final_message_count_once() {
    let mut activity = Activity::default();
    let mut event = message(Role::Assistant, MessageDelivery::Final, Phase::Finished);
    if let AgentEvent::Message(message) = &mut event {
      message.message_id = Some("one".into());
    }
    activity.observe(&event);
    activity.observe(&event);
    assert_eq!(activity.final_count, 1);
    if let AgentEvent::Message(message) = &mut event {
      message.message_id = Some("two".into());
    }
    activity.observe(&event);
    assert_eq!(activity.final_count, 2);
  }

  #[test]
  fn activity_totals_are_complete_current_and_read_only() {
    let activity = ActivitySummary::parse(Some("session-activity.v4.12.1.2.3")).unwrap();
    assert_eq!(activity.final_count, 12);
    assert!(activity.running);
    assert_eq!(activity.question_attention.required_count, 2);
    assert_eq!(activity.question_attention.available_count, 3);
    assert_eq!(activity.marker(), "session-activity.v4.12.1.2.3");
    for marker in [
      "session-activity.v3.12.1.2.3",
      "session-activity.v4.1.0.0",
      "session-activity.v4.1.0.0.0.0",
      "session-activity.v4.0.2.1.0",
    ] {
      assert!(ActivitySummary::parse(Some(marker)).is_none());
    }
  }

  #[test]
  fn old_backfill_cannot_evict_a_live_append_cursor() {
    let root = tempfile::tempdir().unwrap();
    let mut readers = ActivityReaders::default();
    let create = |id: &str, age: u64| {
      let source_path = root.path().join(format!("{id}.jsonl"));
      let mut file = std::fs::File::create(&source_path).unwrap();
      writeln!(file, "{}", json!({"type":"session_meta","payload":{"id":id}})).unwrap();
      file
        .set_modified(SystemTime::now() - std::time::Duration::from_secs(age))
        .unwrap();
      SessionLocator {
        version: 1,
        provider: Provider::Codex,
        session_id: id.into(),
        source_path,
      }
    };
    let live = create("live", 0);
    readers.read(&live).unwrap();
    for i in 0..MAX_ACTIVITY_READERS * 2 {
      let old = create(&format!("old-{i}"), 3600 + i as u64);
      readers.read(&old).unwrap();
    }
    assert_eq!(readers.entries.len(), MAX_ACTIVITY_READERS);
    let stats = |readers: &ActivityReaders| match &readers.entries[&live].reader {
      Reader::Codex(reader) => reader.stats(),
      _ => unreachable!(),
    };
    let before = stats(&readers);
    let mut file = std::fs::OpenOptions::new()
      .append(true)
      .open(&live.source_path)
      .unwrap();
    writeln!(
      file,
      "{}",
      json!({"type":"response_item","payload":{"type":"message","role":"assistant",
      "phase":"final_answer","content":[{"type":"output_text","text":"done"}]}})
    )
    .unwrap();
    assert_eq!(readers.read(&live).unwrap().final_count, 1);
    assert_eq!(stats(&readers).rows_parsed, before.rows_parsed + 1);
    let newer = create("newer", 0);
    readers.read(&newer).unwrap();
    assert!(readers.contains(&newer));
    assert!(readers.contains(&live));
    assert_eq!(readers.entries.len(), MAX_ACTIVITY_READERS);
  }

  #[test]
  fn codex_activity_reads_only_appended_complete_rows_and_rebuilds_after_corruption() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("session.jsonl");
    let header = json!({"type":"session_meta","payload":{"id":"session","cwd":"/tmp"}}).to_string() + "\n";
    std::fs::write(&path, &header).unwrap();
    let locator = SessionLocator {
      version: 1,
      provider: Provider::Codex,
      session_id: "session".into(),
      source_path: path.clone(),
    };
    let mut readers = ActivityReaders::default();
    assert_eq!(readers.read(&locator).unwrap().final_count, 0);
    let final_row = json!({"type":"response_item","payload":{"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"done"}]}}).to_string();
    let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
    write!(file, "{final_row}").unwrap();
    assert_eq!(readers.read(&locator).unwrap().final_count, 0);
    writeln!(file).unwrap();
    assert_eq!(readers.read(&locator).unwrap().final_count, 1);
    let stats = match &readers.entries[&locator].reader {
      Reader::Codex(reader) => reader.stats(),
      _ => unreachable!(),
    };
    assert_eq!(readers.read(&locator).unwrap().final_count, 1);
    let after = match &readers.entries[&locator].reader {
      Reader::Codex(reader) => reader.stats(),
      _ => unreachable!(),
    };
    assert_eq!(stats.rows_parsed, after.rows_parsed);
    let last_good = readers.read(&locator).unwrap();
    // A valid record before a later failure must not publish a partial count or
    // preview, and retrying the repaired source must not apply it twice.
    writeln!(file, "{final_row}\n{{broken").unwrap();
    assert!(readers.read(&locator).is_err());
    assert!(!readers.contains(&locator));
    assert_eq!(last_good.final_count, 1);
    std::fs::write(&path, format!("{header}{final_row}\n{final_row}\n")).unwrap();
    assert_eq!(readers.read(&locator).unwrap().final_count, 2);
    std::fs::write(&path, &header).unwrap();
    assert_eq!(readers.read(&locator).unwrap().final_count, 0);
  }

  #[test]
  fn codex_activity_keeps_full_counts_and_questions_beyond_a_record_budget() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("session.jsonl");
    let mut file = std::fs::File::create(&path).unwrap();
    writeln!(
      file,
      "{}",
      json!({"type":"session_meta","payload":{"id":"session","cwd":"/tmp"}})
    )
    .unwrap();
    for index in 0..20 {
      writeln!(
        file,
        "{}",
        json!({"type":"response_item","payload":{
          "type":"message","id":format!("final-{index}"),"role":"assistant","phase":"final_answer",
          "content":[{"type":"output_text","text":format!("Reply {index}")}]
        }})
      )
      .unwrap();
    }
    writeln!(
      file,
      "{}",
      json!({"type":"event_msg","payload":{
        "type":"task_started","turn_id":"current"
      }})
    )
    .unwrap();
    writeln!(
      file,
      "{}",
      json!({"type":"event_msg","payload":{
        "type":"request_user_input","call_id":"request","turn_id":"current",
        "questions":[{"id":"question","header":"Choice","question":"Which option?"}]
      }})
    )
    .unwrap();
    let record_budget = 512;
    assert!(file.metadata().unwrap().len() > record_budget as u64);
    let locator = SessionLocator {
      version: 1,
      provider: Provider::Codex,
      session_id: "session".into(),
      source_path: path.clone(),
    };
    let mut readers = ActivityReaders::default();
    readers.entries.insert(
      locator.clone(),
      Entry {
        reader: Reader::Codex(Box::new(tokn_session_codex::CodexHistoryProjectionReader::new(
          path,
          record_budget,
        ))),
        activity: Activity::default(),
        version: Vec::new(),
        used: Instant::now(),
      },
    );
    let activity = readers.read(&locator).unwrap();
    assert_eq!(activity.final_count, 20);
    assert!(activity.running);
    assert_eq!(activity.question_attention.required_count, 1);
    assert_eq!(latest(&activity)["preview"], "Reply 19");

    writeln!(
      file,
      "{}",
      json!({"type":"response_item","payload":{
        "type":"message","id":"last","role":"assistant","phase":"final_answer",
        "content":[{"type":"output_text","text":"Completed"}]
      }})
    )
    .unwrap();
    let activity = readers.read(&locator).unwrap();
    assert_eq!(activity.final_count, 21);
    assert!(!activity.running);
    assert_eq!(activity.question_attention.required_count, 0);
    assert_eq!(latest(&activity)["preview"], "Completed");
  }

  #[test]
  fn codex_activity_rejects_excess_retained_question_state_without_publishing_it() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("session.jsonl");
    let header = json!({"type":"session_meta","payload":{"id":"session"}}).to_string();
    let question = |id: &str| {
      json!({"type":"event_msg","payload":{
        "type":"request_user_input","call_id":id.repeat(40),
        "questions":[{"id":"q","header":"Choice","question":"Which option?"}]
      }})
      .to_string()
    };
    let original = format!("{header}\n{}\n", question("first"));
    std::fs::write(&path, &original).unwrap();
    let locator = SessionLocator {
      version: 1,
      provider: Provider::Codex,
      session_id: "session".into(),
      source_path: path.clone(),
    };
    let mut readers = ActivityReaders::default();
    let last_good = readers.read_with_question_budget(&locator, 1024).unwrap();
    assert_eq!(last_good.question_attention.required_count, 1);
    writeln!(
      std::fs::OpenOptions::new().append(true).open(&path).unwrap(),
      "{}",
      question("other")
    )
    .unwrap();
    assert!(
      readers
        .read_with_question_budget(&locator, 1024)
        .err()
        .unwrap()
        .contains("retained state budget")
    );
    assert!(!readers.contains(&locator));
    assert_eq!(last_good.question_attention.required_count, 1);
    std::fs::write(&path, original).unwrap();
    assert_eq!(
      readers
        .read_with_question_budget(&locator, 1024)
        .unwrap()
        .question_attention
        .required_count,
      1
    );
  }

  #[test]
  fn codex_activity_discards_streamed_records_when_the_owner_changes() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("session.jsonl");
    let header = json!({"type":"session_meta","payload":{"id":"original","cwd":"/tmp"}}).to_string();
    let reply = json!({"type":"response_item","payload":{
      "type":"message","role":"assistant","phase":"final_answer",
      "content":[{"type":"output_text","text":"done"}]
    }})
    .to_string();
    std::fs::write(&path, format!("{header}\n{reply}\n")).unwrap();
    let mut locator = SessionLocator {
      version: 1,
      provider: Provider::Codex,
      session_id: "original".into(),
      source_path: path.clone(),
    };
    let mut readers = ActivityReaders::default();
    assert_eq!(readers.read(&locator).unwrap().final_count, 1);
    std::fs::write(
      &path,
      format!("{}\n{reply}\n{reply}\n", header.replace("original", "replacement")),
    )
    .unwrap();
    assert_eq!(
      readers.read(&locator).err().as_deref(),
      Some("Session activity owner changed")
    );
    assert!(!readers.contains(&locator));
    locator.session_id = "replacement".into();
    assert_eq!(readers.read(&locator).unwrap().final_count, 2);
  }

  #[test]
  fn pi_activity_preserves_counts_on_append_and_resets_same_size_rewrites() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("session.jsonl");
    let header = json!({"type":"session","id":"session","version":3,"cwd":"/tmp","timestamp":"2026-09-25T00:00:00Z"})
      .to_string()
      + "\n";
    let reply =
      json!({"type":"message","id":"m1","message":{"role":"assistant","content":[{"type":"text","text":"done"}]}})
        .to_string()
        + "\n";
    std::fs::write(&path, format!("{header}{reply}")).unwrap();
    let locator = SessionLocator {
      version: 1,
      provider: Provider::Pi,
      session_id: "session".into(),
      source_path: path.clone(),
    };
    let mut readers = ActivityReaders::default();
    assert_eq!(readers.read(&locator).unwrap().final_count, 1);
    assert_eq!(readers.read(&locator).unwrap().final_count, 1);
    std::fs::write(&path, format!("{header}{}", reply.replace("done", "edit"))).unwrap();
    assert_eq!(readers.read(&locator).unwrap().final_count, 1);
    let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
    write!(file, "{}", reply.replace("m1", "m2")).unwrap();
    assert_eq!(readers.read(&locator).unwrap().final_count, 2);
    writeln!(file, "{}", json!({"type":"session_info","name":" Renamed "})).unwrap();
    assert_eq!(
      readers.read(&locator).unwrap().presentation.title.as_deref(),
      Some("Renamed")
    );
    writeln!(file, "{}", json!({"type":"session_info","name":"  "})).unwrap();
    assert_eq!(readers.read(&locator).unwrap().presentation.title, None);
  }
}
