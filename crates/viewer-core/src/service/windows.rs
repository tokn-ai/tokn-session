//! Retained history windows and their stable, generation-scoped identities.
//! Source positions stay absolute when earlier turns are added to a window.
use super::*;
use crate::model::SessionViewRequest;
use std::cell::OnceCell;
use tokn_session_index::IndexRevision;
pub(super) use tokn_session_service::cursor::WindowIdentity;
#[cfg(test)]
use tokn_session_service::cursor::decode_history_cursor;
use tokn_session_service::reading::WindowInfo;

#[cfg(test)]
mod display_tests;
mod folded;
use folded::FoldedWork;
use tokn_session_service::delivery::{DisplayImage, LinkRevision, ReadingWindow, WorkMember};

/// A visible summary already belongs to the page. Only entries folded into
/// work groups require another summary in the semantic order.
pub(crate) enum SemanticRow {
  Visible(usize),
  Inline(Box<TimelineItem>),
  Folded(FoldedWork),
}

#[cfg(test)]
impl SemanticRow {
  pub fn value(&self, page: &TimelineWindow) -> Value {
    match self {
      Self::Visible(i) => json!(page.events[*i]),
      Self::Inline(card) => json!(card),
      Self::Folded(step) => json!(step.summary()),
    }
  }
}

/// A write to the session itself often changes the index without changing
/// any links. Resolve the tree at most once, only on an index change or
/// when the new rows actually need targets.
struct Links<'a> {
  service: &'a ViewerService,
  locator: &'a SessionLocator,
  index: OnceCell<Option<IndexRevision>>,
  resolved: OnceCell<(Arc<ActivityTargets>, Option<LinkRevision>)>,
}

impl<'a> Links<'a> {
  fn new(service: &'a ViewerService, locator: &'a SessionLocator) -> Self {
    Self {
      service,
      locator,
      index: OnceCell::new(),
      resolved: OnceCell::new(),
    }
  }

  fn index(&self) -> Option<IndexRevision> {
    *self.index.get_or_init(|| {
      if self.service.relay.external_catalog_covers(self.locator.provider) {
        None
      } else {
        self.service.session_index.revision().ok()
      }
    })
  }

  fn resolve(&self) -> &(Arc<ActivityTargets>, Option<LinkRevision>) {
    self.resolved.get_or_init(|| {
      // Sample before the lookup so a racing write forces revalidation.
      let index = self.index();
      let Ok(targets) = self.service.read_delegation_targets(self.locator) else {
        return (Arc::default(), None);
      };
      let revision = index.map(|index| LinkRevision {
        index,
        signature: targets.signature(),
      });
      (Arc::new(targets), revision)
    })
  }

  fn verify(&self, previous: LinkRevision) -> Option<LinkRevision> {
    if self.index()? == previous.index {
      return Some(previous);
    }
    self
      .resolve()
      .1
      .filter(|current| current.signature == previous.signature)
  }
}

#[derive(Default)]
pub(crate) struct UpdatePayloads {
  pub reading: Option<ReadingWindow>,
  pub image: Option<DisplayImage>,
  pub revision: Option<tokn_session_engine::Revision>,
  pub suffix: Option<usize>,
  pub invalidated_keys: Option<Vec<String>>,
  pub source_revision: Option<String>,
  pub is_running: bool,
  pub details: Vec<EventDetail>,
  pub events: Vec<EventDetail>,
}

/// The committed tail supplies live status even while a reader is paging.
struct LiveWindow<'a> {
  locator: SessionLocator,
  tail: Arc<SessionWindow>,
  info: &'a crate::relay::WindowInfo,
  attention_revision: Option<String>,
}

struct RetainedWindow {
  locator: SessionLocator,
  loaded: Arc<SessionWindow>,
  identity: WindowIdentity,
  source_revision: Option<String>,
  start: usize,
  has_earlier: bool,
  attention_revision: Option<String>,
}

impl ViewerService {
  pub fn update_session_view(&self, request: SessionViewRequest) -> Result<(), String> {
    if request.view_id.is_empty() || request.view_id.len() > 128 {
      return Err("Invalid viewer identity".into());
    }
    if request.candidate_session_keys.len() > 128 {
      return Err("Too many background session candidates".into());
    }
    let selected = request
      .session_key
      .as_deref()
      .map(|key| {
        self.validate_session_key(key)?;
        decode_session_key(key)
      })
      .transpose()?;
    let mut candidates = Vec::new();
    for key in &request.candidate_session_keys {
      let locator = decode_session_key(key)?;
      // A sidebar page can race a delete/relocation. Discard stale candidates
      // instead of losing the lease on the currently selected conversation.
      if !candidates.contains(&locator) && self.validate_session_key(key).is_ok() {
        candidates.push(locator);
      }
    }
    self
      .relay
      .update_view(&request.view_id, request.revision, selected, candidates)
  }

  pub(crate) fn display_is_current(&self, key: &str, image: &DisplayImage, attention: Option<&str>) -> bool {
    let Ok(locator) = decode_session_key(key) else {
      return false;
    };
    self.relay.is_current_display(&locator, &image.source)
      && self.attention_revision_for_locator(&locator).as_deref() == attention
      && image
        .targets
        .is_none_or(|revision| Links::new(self, &locator).verify(revision).is_some())
  }

  pub(super) fn window_identity(
    &self,
    locator: &SessionLocator,
    loaded: &Arc<SessionWindow>,
  ) -> Result<WindowIdentity, String> {
    match self.relay.window_info(locator, loaded) {
      Some(info) => Ok(WindowIdentity::new(info.event_offset, Some(&info.generation))),
      None if self.relay.covers(locator.provider) => Err("Session unloaded; reload its history".into()),
      None => Ok(WindowIdentity::default()),
    }
  }

  /// Read an immutable window for a baseline or a change to an existing subscription.
  pub(crate) fn project_timeline(
    &self,
    session_key: &str,
    cursor: Option<&str>,
    include_all: bool,
    previous: Option<&crate::updates::ProjectionCursor>,
  ) -> Result<(TimelineWindow, Vec<SemanticRow>, UpdatePayloads), String> {
    let locator = decode_session_key(session_key)?;
    // Pin attention before reading. A concurrent refresh remains unread.
    let attention_revision = self.attention_revision_for_locator(&locator);
    let loaded = if self.relay.covers(locator.provider) {
      self.relay.advance(&locator)?
    } else {
      self.load_verified(&locator)?
    };
    let info = self.relay.window_info(&locator, &loaded);
    let cursor = WindowInfo::resume(info.as_ref(), cursor)?;
    if let (Some(cursor), Some(info)) = (cursor, &info) {
      return self.read_viewport(
        LiveWindow {
          locator,
          tail: loaded,
          info,
          attention_revision,
        },
        cursor,
        include_all,
        previous,
      );
    }
    let (start, has_earlier) = match info.as_ref() {
      Some(info) => (0, info.has_earlier),
      #[cfg(test)]
      None => {
        let start = match cursor {
          Some(cursor) => turn_start(&loaded.events, decode_history_cursor(cursor, None)?),
          None => turn_start(&loaded.events, loaded.events.len()),
        };
        let start = loaded
          .events
          .activity()
          .questions()
          .first_index()
          .map_or(start, |q| q.min(start));
        (start, start > 0)
      }
      #[cfg(not(test))]
      None => return Err("Session unloaded. Reopen its history".into()),
    };
    let identity = self.window_identity(&locator, &loaded)?;
    self.project_window(
      RetainedWindow {
        locator,
        loaded,
        identity,
        source_revision: info.map(|info| format!("{}:{}", info.generation, info.revision)),
        start,
        has_earlier,
        attention_revision,
      },
      include_all,
      previous.filter(|cursor| cursor.reading.is_none()),
    )
  }

  fn read_viewport(
    &self,
    live: LiveWindow<'_>,
    cursor: &str,
    include_all: bool,
    previous: Option<&crate::updates::ProjectionCursor>,
  ) -> Result<(TimelineWindow, Vec<SemanticRow>, UpdatePayloads), String> {
    let LiveWindow {
      locator,
      tail,
      info,
      attention_revision,
    } = live;
    let (reading, pinned) = info.read(
      locator.provider,
      cursor,
      previous.and_then(|p| p.reading.as_ref()),
      |seek| {
        let view = self.relay.viewport(&locator, &tail, info, seek)?;
        self.relay.remember_window(
          &locator,
          &view.display,
          crate::relay::WindowInfo {
            event_offset: view.start,
            has_earlier: view.has_earlier,
            ..info.clone()
          },
        )?;
        Ok(view)
      },
    )?;
    let view = &reading.view;
    let identity = WindowIdentity::new(view.start, Some(&info.generation));
    let active = WindowIdentity::new(info.event_offset, Some(&info.generation));
    let (mut page, semantic, mut payloads) = self.project_window(
      RetainedWindow {
        locator,
        loaded: view.display.clone(),
        identity: identity.clone(),
        source_revision: Some(format!("{}:{}", info.generation, info.revision)),
        start: 0,
        has_earlier: view.has_earlier,
        attention_revision,
      },
      include_all,
      previous.filter(|_| pinned),
    )?;
    // A previous turn may have had open questions, work or a different
    // model. Session-wide indicators always follow the committed tail.
    page.previous_cursor = reading.previous_cursor();
    page.next_cursor = reading.next_cursor(&info.generation);
    page.outstanding_questions = outstanding_questions(&tail.events, &active);
    page.current_model =
      model_projection::ModelProjection::new(&tail.events, tail.reference.model_baseline.as_ref()).state;
    payloads.is_running = tail.events.activity().running;
    if let Some(image) = &mut payloads.image {
      image.source = Arc::downgrade(&tail);
    }
    if pinned {
      payloads.invalidated_keys = Some(Vec::new());
    }
    payloads.reading = Some(reading);
    Ok((page, semantic, payloads))
  }

  #[cfg(test)]
  pub(crate) fn project_test_window(
    &self,
    events: Events,
    revision: usize,
    include_all: bool,
    previous: Option<&crate::updates::ProjectionCursor>,
  ) -> Result<(TimelineWindow, Vec<SemanticRow>, UpdatePayloads), String> {
    let mut loaded = SessionWindow::new(super::tests::loaded_session(vec![]).into(), None);
    loaded.state.events = events;
    self.project_window(
      RetainedWindow {
        locator: decode_session_key(&super::tests::key_for("fixture"))?,
        loaded: Arc::new(loaded),
        identity: WindowIdentity::new(0x3000, Some("test")),
        source_revision: Some(format!("test:{revision}")),
        start: 0,
        has_earlier: true,
        attention_revision: None,
      },
      include_all,
      previous,
    )
  }

  fn project_window(
    &self,
    window: RetainedWindow,
    include_all: bool,
    previous: Option<&crate::updates::ProjectionCursor>,
  ) -> Result<(TimelineWindow, Vec<SemanticRow>, UpdatePayloads), String> {
    let _stage = tokn_session_source::timing::stage("project_window");
    let RetainedWindow {
      locator,
      loaded,
      identity,
      source_revision,
      start,
      has_earlier,
      attention_revision,
    } = window;
    let models = model_projection::ModelProjection::new(&loaded.events, loaded.reference.model_baseline.as_ref());
    let previous = previous.filter(|_| source_revision.is_some());
    let previous_image = previous.and_then(|cursor| cursor.image.as_ref());
    let previous_targets = previous_image.and_then(|image| image.targets);
    let links = Links::new(self, &locator);
    let verified = previous_targets.and_then(|revision| links.verify(revision));
    let links_current = previous_image.is_some() && (previous_targets.is_none() || verified.is_some());
    let suffix = previous.and_then(|cursor| {
      if cursor.reading.is_some() && links_current && cursor.revision == loaded.events.revision() {
        return Some(loaded.events.len());
      }
      let start = if let Some((revision, first)) = &cursor.group_change {
        // An interest change is relative to a specific acknowledged image.
        // Fall back to a full projection if an append or backfill raced it.
        if !links_current || Some(revision) != source_revision.as_ref() || cursor.revision != loaded.events.revision() {
          return None;
        }
        let position = first.checked_sub(identity.event_offset)?;
        if position >= loaded.events.len() {
          return None;
        }
        loaded.events.replay_before(position)?
      } else {
        loaded.events.replay_start(&cursor.revision, links_current)?
      };
      let absolute = identity.event_offset.checked_add(start)?;
      (absolute > cursor.pinned_after?).then_some(start)
    });
    let projection_start = suffix.unwrap_or_default();
    let goals = goal_projection::GoalProjection::from_position(&loaded.events, projection_start);
    let base = base_timeline_from(&loaded.events, projection_start);
    let timeline = fold_timeline(&loaded.events, &models, &goals, &base);
    let entries: Vec<_> = timeline.iter().filter(|entry| entry.anchor() >= start).collect();
    let has_targets = entries
      .iter()
      .any(|entry| timeline_entry_has_targeted_agent_activity(entry, &loaded.events));
    let empty = Arc::default();
    let (targets, target_revision) = if has_targets {
      let (targets, revision) = links.resolve();
      (targets, *revision)
    } else {
      (&empty, verified.filter(|_| suffix.is_some()))
    };
    let summarize = |entry: &TimelineEntry| {
      let summary = timeline_entry_event_summary(entry, &loaded.events, targets);
      let mut summary = identity.summary(models.summary(goals.summary(entry, summary)));
      // A fresh Codex host can start at a later byte after an append.
      // A reading bookmark must survive that change of event coordinates.
      if locator.provider == ViewerProvider::Codex
        && let Some(slot) = codex_slot(&loaded.events, entry.anchor())
      {
        summary.slot_key = Some(slot);
      }
      summary
    };
    let events = entries.iter().map(|entry| summarize(entry)).collect::<Vec<_>>();
    // Intermediate assistant messages and individual tool operations remain
    // semantic objects even when the current UI folds them into a trajectory.
    let semantic = {
      let work = Arc::new(folded::WorkWindow {
        loaded: loaded.clone(),
        targets: targets.clone(),
        identity: identity.clone(),
      });
      let visible: HashMap<_, _> = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| !matches!(entry, TimelineEntry::Trajectory { .. }))
        .map(|(row, entry)| (entry.anchor(), row))
        .collect();
      base
        .iter()
        .filter(|entry| entry.anchor() >= start)
        .map(|entry| match visible.get(&entry.anchor()) {
          Some(&row) => SemanticRow::Visible(row),
          None => {
            if !include_all
              && !models.is_change(entry.anchor())
              && let Some(step) = work.defer(entry)
            {
              SemanticRow::Folded(step)
            } else {
              SemanticRow::Inline(Box::new(summarize(entry)))
            }
          }
        })
        .collect()
    };
    // Session state follows normalized source chronology, independently of
    // retained history, visible work groups, and subscription detail levels.
    let activity = loaded.events.activity();
    let invalidated_keys = previous
      .and_then(|cursor| loaded.events.changes_from(&cursor.revision))
      .map(|changes| {
        let mut keys: Vec<_> = changes.affected.iter().map(|&i| identity.event_key(i)).collect();
        // Inspector envelopes include their observations, even when the visible
        // card has exactly the same summary or only a native field changed.
        if !changes.affected.is_empty() {
          for entry in &entries {
            if let TimelineEntry::Trajectory { trajectory } = entry
              && changes
                .affected
                .iter()
                .any(|i| trajectory.sources.binary_search(i).is_ok())
            {
              keys.push(identity.key(&encode_trajectory_key(trajectory.start_source_event_index)));
            }
          }
        }
        keys
      });
    let mut payloads = UpdatePayloads {
      // External target inventories and full details have no comparable
      // local revision. Keep their regular refresh path.
      image: ((!has_targets || target_revision.is_some()) && !include_all && source_revision.is_some()).then(|| {
        DisplayImage {
          source: Arc::downgrade(&loaded),
          targets: target_revision,
        }
      }),
      revision: Some(loaded.events.revision()),
      suffix: suffix.map(|start| identity.event_offset + start),
      invalidated_keys,
      source_revision,
      is_running: activity.running,
      ..Default::default()
    };
    if include_all {
      let mut inspection = loaded.inspect_all();
      // Source rows stay individual even when tools/compaction/work are folded.
      // Keep the same generation and absolute positions as display identities.
      let first = start.max(projection_start);
      for index in first..loaded.events.len() {
        let event = &loaded.events[index];
        let event = inspection.detail_event(index, event)?;
        let mut detail = source_event_detail(encode_event_key(index), event, DetailMode::Inspect)?;
        if event.allows_native_detail()
          && let Some(native) = self.relay.native(&locator, index, &mut inspection)?
        {
          detail.native = Some(bounded_detail_value(native, "native")?);
        }
        payloads.events.push(identity.detail(detail, false));
      }
      for entry in base.into_iter().filter(|entry| entry.anchor() >= start) {
        // All has already bounded, redacted and translated the original.
        // Only assembled items and previews need another detail projection.
        if let TimelineEntry::Event {
          source_event_index: index,
        } = &entry
          && *index >= first
          && !matches!(
            loaded.events[*index],
            AgentEvent::ToolCall(_) | AgentEvent::Compaction(_)
          )
          && loaded.events.text_sources(*index).is_none()
        {
          payloads.details.push(payloads.events[*index - first].clone());
          continue;
        }
        let (detail, envelope) = if let TimelineEntry::Event { source_event_index } = &entry
          && matches!(loaded.events[*source_event_index], AgentEvent::Compaction(_))
        {
          self.load_event_detail_local(
            &locator,
            &mut inspection,
            encode_event_key(*source_event_index),
            DetailMode::Inspect,
          )?
        } else {
          self.timeline_entry_detail(&locator, &mut inspection, entry, DetailMode::Inspect)?
        };
        payloads.details.push(identity.detail(detail, envelope));
      }
      for entry in entries {
        if let TimelineEntry::Trajectory { .. } = entry {
          let (detail, envelope) =
            self.timeline_entry_detail(&locator, &mut inspection, entry.clone(), DetailMode::Inspect)?;
          payloads.details.push(identity.detail(detail, envelope));
        }
      }
    }
    Ok((
      TimelineWindow {
        current_model: models.state,
        total_events: events.len(),
        events,
        next_cursor: None,
        previous_cursor: has_earlier.then(|| identity.history_cursor(start)),
        history_status: loaded.history_status,
        follow_error: self.page_follow_error(&locator),
        attention_revision,
        outstanding_questions: outstanding_questions(&loaded.events, &identity),
      },
      semantic,
      payloads,
    ))
  }
}

#[cfg(test)]
impl ViewerService {
  pub(super) fn test_timeline(&self, session_key: String) -> Result<TimelineWindow, String> {
    self
      .project_timeline(&session_key, None, false, None)
      .map(|(timeline, _, _)| timeline)
  }

  pub(super) fn test_work_members(&self, session_key: String, group: String) -> Result<Vec<TimelineItem>, String> {
    let (timeline, semantic, _) = self.project_timeline(&session_key, None, false, None)?;
    let keys = timeline
      .events
      .iter()
      .find(|row| row.event_key == group)
      .and_then(|row| row.child_keys.as_deref())
      .ok_or("Unknown work group")?;
    let mut members: HashMap<_, _> = semantic
      .into_iter()
      .filter_map(|row| {
        let summary = match row {
          SemanticRow::Visible(_) => return None,
          SemanticRow::Inline(summary) => *summary,
          SemanticRow::Folded(step) => step.summary(),
        };
        Some((summary.event_key.clone(), summary))
      })
      .collect();
    keys
      .iter()
      .map(|key| members.remove(key).ok_or_else(|| "Missing group member".into()))
      .collect()
  }
}

fn codex_slot(events: &Events, index: usize) -> Option<String> {
  let record = events.record_for_event(index)?;
  let (segment, offset) = record.record_id.strip_prefix("segment:")?.split_once(':')?;
  let segment = segment.parse::<usize>().ok()?;
  let offset = offset.parse::<u64>().ok()?;
  let item = index.checked_sub(record.range.start)?;
  Some(format!("codex.v1.{segment:x}.{offset:x}.{item:x}"))
}

#[cfg(test)]
fn turn_start(events: &Events, before: usize) -> usize {
  events
    .prompt_positions()
    .rev()
    .filter(|&index| index < before)
    .nth(2)
    .unwrap_or(0)
}

pub(super) trait ProjectItem {
  fn summary(&self, summary: TimelineItem) -> TimelineItem;
  fn detail(&self, detail: EventDetail, native_envelope: bool) -> EventDetail;
  fn source_position(&self, value: &mut Value);
  fn envelope_keys(&self, value: &mut Value);
}

impl ProjectItem for WindowIdentity {
  fn summary(&self, mut summary: TimelineItem) -> TimelineItem {
    summary.slot_key = self.slot_key(&summary.event_key);
    if let Some(keys) = &mut summary.child_keys {
      for key in keys {
        *key = self.key(key);
      }
    }
    if let Some(images) = &mut summary.images {
      for image in images {
        if let Some(key) = &mut image.source_event_key {
          *key = self.key(key);
        }
      }
    }
    summary.event_key = self.key(&summary.event_key);
    summary
  }

  fn detail(&self, mut detail: EventDetail, native_envelope: bool) -> EventDetail {
    detail.event_key = self.key(&detail.event_key);
    if let Some(output) = &mut detail.tool_output {
      output.source_event_key = self.key(&output.source_event_key);
    }
    if let Some(images) = detail.event.get_mut("images").and_then(Value::as_array_mut) {
      for image in images {
        if let Some(key) = image.get_mut("source_event_key")
          && let Some(text) = key.as_str()
        {
          *key = Value::String(self.key(text));
        }
      }
    }
    // Translate only viewer-owned envelopes; provider payloads can contain
    // identically named fields with unrelated meanings and remain untouched.
    if detail.event.get("type").and_then(Value::as_str) == Some("trajectory") {
      self.envelope_keys(&mut detail.event);
    }
    if let Some(indices) = detail
      .event
      .get_mut("source_event_indices")
      .and_then(Value::as_array_mut)
    {
      for value in indices {
        if let Some(index) = value.as_u64() {
          *value = json!(index.saturating_add(self.event_offset as u64));
        }
      }
    }
    if let Some(keys) = detail.event.get_mut("source_event_keys").and_then(Value::as_array_mut) {
      for key in keys {
        self.source_position(key);
      }
    }
    if let Some(id) = detail.event.get_mut("id")
      && id.get("kind").and_then(Value::as_str) == Some("uncorrelated")
    {
      self.source_position(id);
    }
    if native_envelope && let Some(native) = &mut detail.native {
      self.envelope_keys(native);
    }
    detail
  }

  fn source_position(&self, value: &mut Value) {
    if let Some(index) = value.get_mut("source_event_index")
      && let Some(position) = index.as_u64()
    {
      *index = json!(position.saturating_add(self.event_offset as u64));
    }
  }

  fn envelope_keys(&self, value: &mut Value) {
    if let Some(key) = value.get_mut("anchor_event_key")
      && let Some(text) = key.as_str()
    {
      *key = Value::String(self.key(text));
    }
    if let Some(records) = value.get_mut("source_records").and_then(Value::as_array_mut) {
      for record in records {
        if let Some(key) = record.get_mut("event_key")
          && let Some(text) = key.as_str()
        {
          *key = Value::String(self.key(text));
        }
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::relay::{RelayMode, RelaySettings};
  use std::{io::Write, time::Duration};
  use tokn_session_source::{FeedConfig, ProviderRoot};

  #[test]
  fn image_resource_source_keys_keep_generation_and_absolute_offsets() {
    let events: Vec<AgentEvent> = serde_json::from_value(json!([{
      "type":"tool_call", "provider":"codex", "tool_kind":"unknown", "phase":"finished", "output":"output",
      "images":[{"image_id":"image.v1.0", "mime_type":"image/png", "name":null,
        "source":{"type":"base64", "data":"YQ=="}}]
    }]))
    .unwrap();
    let operations = assemble_tool_operations(&events);
    let identity = WindowIdentity::new(12, Some("image-window"));
    let summary = identity.summary(tool_operation_event_summary(0, &operations[0]));
    let source_key = summary.images.unwrap()[0].source_event_key.clone().unwrap();
    assert_eq!(source_key, identity.key(&encode_event_key(0)));
    assert_eq!(identity.local_key(&source_key).unwrap(), encode_event_key(0));
    let detail = identity.detail(
      tool_operation_detail(
        encode_event_key(0),
        &operations[0],
        &project(&events),
        DetailMode::Inspect,
      )
      .unwrap(),
      true,
    );
    assert_eq!(detail.event["images"][0]["source_event_key"], source_key);
    let other = WindowIdentity::new(12, Some("different"));
    assert!(other.local_key(&source_key).is_err());
    let mut shifted = operations[0].clone();
    shifted.images[0].source_event_index += 20;
    assert_eq!(
      image_resources::operation_image_revision(&shifted),
      image_resources::operation_image_revision(&operations[0])
    );
  }

  #[test]
  fn update_payload_running_follows_source_events_without_turn_lifecycle_records() {
    use crate::service::tests::{key_for, loaded_session, message_event_with_role, service_with_session};
    for completed in [false, true] {
      let mut events = vec![message_event_with_role(
        "working",
        Role::Assistant,
        MessageDelivery::Commentary,
      )];
      if completed {
        events.push(message_event_with_role("done", Role::Assistant, MessageDelivery::Final));
      }
      let service = service_with_session(loaded_session(events));
      let (page, _, payloads) = service
        .project_timeline(&key_for("fixture"), None, false, None)
        .unwrap();
      assert_eq!(payloads.is_running, !completed);
      assert!(
        page
          .events
          .iter()
          .all(|event| event.trajectory.as_ref().is_none_or(|group| group.status != "working"))
      );
    }
  }

  fn proof(
    update: &tokn_session_service::delivery::SessionUpdate,
  ) -> Option<tokn_session_service::delivery::SessionResume> {
    Some(tokn_session_service::delivery::SessionResume {
      subscription_id: update.subscription_id.clone(),
      generation: update.generation.clone(),
      revision: update.revision.clone(),
      state_hash: update.state_hash.clone(),
    })
  }

  async fn window(service: &ViewerService, key: &str, cursor: Option<String>) -> TimelineWindow {
    let service = service.clone();
    let session_key = key.to_owned();
    tokio::task::spawn_blocking(move || {
      service
        .project_timeline(&session_key, cursor.as_deref(), false, None)
        .map(|(timeline, _, _)| timeline)
    })
    .await
    .unwrap()
    .unwrap()
  }

  #[tokio::test]
  async fn all_delivery_keeps_source_fragments_and_eager_details_without_resending_unchanged_records() {
    use tokn_session_service::delivery::{OpenSessionRequest, UpdateLevel};
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("all.jsonl");
    std::fs::write(&path, include_str!("../../tests/fixtures/pi/basic_session.jsonl")).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("tcp://{}", listener.local_addr().unwrap());
    let mut config = FeedConfig::new(vec![ProviderRoot::new(Provider::Pi, root.path().into())]);
    config.include_native = true;
    config.poll_interval = Duration::from_millis(10);
    let server = tokio::spawn(tokn_session_service::server::serve_listener(listener, config));
    let service = ViewerService::new(Arc::new(NativeRepository::default()));
    let mut changes = service.relay.changes.subscribe();
    service
      .relay
      .configure(RelaySettings {
        mode: RelayMode::External,
        endpoint,
        ..Default::default()
      })
      .unwrap();
    tokio::time::timeout(Duration::from_secs(4), async {
      while !service.relay.has_catalog() {
        changes.recv().await.unwrap();
      }
    })
    .await
    .unwrap();
    let key = encode_session_key(&SessionLocator {
      version: 1,
      provider: ViewerProvider::Pi,
      session_id: "pi-session".into(),
      source_path: path.clone(),
    })
    .unwrap();
    let request = OpenSessionRequest {
      subscription_id: "all-test".into(),
      session_key: key,
      level: UpdateLevel::All,
      resume: None,
      scope: None,
      history_cursor: None,
    };
    let load = |request| {
      let service = service.clone();
      async move {
        tokio::task::spawn_blocking(move || service.open_session(request))
          .await
          .unwrap()
          .unwrap()
      }
    };
    let live_request = OpenSessionRequest {
      subscription_id: "live-only-test".into(),
      level: UpdateLevel::Steps,
      ..request.clone()
    };
    let backward = load(live_request).await;
    assert!(backward.snapshot);
    assert_eq!(backward.state["scope"]["history"], "recent_turns");
    assert!(
      backward
        .items
        .iter()
        .filter(|item| item["summary"]["type"] == "activity_group")
        .all(|group| group["summary"]["child_keys"]
          .as_array()
          .unwrap()
          .iter()
          .all(|child| !backward.items.iter().any(|item| item["item_id"] == *child))),
      "default backward delivery keeps inner groups collapsed"
    );
    let descriptor = backward
      .items
      .iter()
      .find(|item| item["summary"]["type"] == "activity_group")
      .unwrap();
    let group_key = descriptor["item_id"].as_str().unwrap().to_owned();
    let mut scope: tokn_session_service::delivery::UpdateScope =
      serde_json::from_value(backward.state["scope"].clone()).unwrap();
    scope.group_keys.push(group_key);
    let details_request = OpenSessionRequest {
      subscription_id: "live-only-test".into(),
      level: UpdateLevel::Steps,
      resume: proof(&backward),
      scope: Some(scope),
      ..request.clone()
    };
    let group = load(details_request).await;
    assert!(!group.snapshot);
    let membership: std::collections::HashSet<_> = backward
      .items
      .iter()
      .chain(&group.items)
      .filter_map(|item| item["item_id"].as_str())
      .collect();
    assert!(
      descriptor["summary"]["child_keys"]
        .as_array()
        .unwrap()
        .iter()
        .all(|key| membership.contains(key.as_str().unwrap()))
    );
    let mut request = request;
    request.scope = Some(tokn_session_service::delivery::UpdateScope {
      history: tokn_session_service::delivery::HistoryScope::Retained,
      ..Default::default()
    });
    let first = load(request.clone()).await;
    let records: Vec<_> = first.items.iter().filter(|item| item["kind"] == "event").collect();
    let source_types: Vec<_> = records
      .iter()
      .map(|item| item["event"]["event"]["type"].as_str().unwrap())
      .collect();
    assert!(source_types.contains(&"tool_call"));
    assert!(
      records
        .iter()
        .any(|item| item["event"]["event"]["record_kind"] == "invocation")
    );
    assert!(
      records
        .iter()
        .any(|item| item["event"]["event"]["record_kind"] == "result")
    );
    assert!(source_types.contains(&"session_started"));
    assert!(source_types.contains(&"provider_changed"));
    assert!(source_types.contains(&"unknown"));
    assert_eq!(first.event_order.as_ref().unwrap().len(), records.len());
    assert!(
      first.items.iter().any(
        |item| item["kind"] == "detail" && item["detail"]["tool_output"]["sections"][0]["text"] == "project readme"
      )
    );
    assert!(
      first
        .items
        .iter()
        .any(|item| item["kind"] == "detail" && item["detail"]["event"]["type"] == "trajectory")
    );
    let tool_key = first
      .items
      .iter()
      .find(|item| item["summary"]["type"] == "tool_call")
      .unwrap()["item_id"]
      .as_str()
      .unwrap()
      .to_owned();
    let tool_service = service.clone();
    let tool_request = SessionItemRequest {
      session_key: request.session_key.clone(),
      event_key: tool_key,
    };
    let inspect_request = tool_request.clone();
    let tool = tokio::task::spawn_blocking(move || tool_service.load_session_details(tool_request))
      .await
      .unwrap()
      .unwrap();
    assert!(tool.native.is_none());
    let inspect_service = service.clone();
    let inspect = tokio::task::spawn_blocking(move || inspect_service.inspect_session_event(inspect_request))
      .await
      .unwrap()
      .unwrap();
    assert!(
      inspect.native.is_some(),
      "inspection alone exposes opted-in native records"
    );
    let groups: Vec<_> = first
      .groups
      .iter()
      .filter(|group| group["summary"]["type"] == "trajectory")
      .collect();
    assert!(!groups.is_empty());
    for group in groups {
      let keys = group["summary"]["child_keys"].as_array().unwrap();
      assert!(!keys.is_empty());
      for key in keys {
        let id = key.as_str().unwrap();
        assert!(id.strip_prefix("activity:").unwrap_or(id).starts_with("window.v1."));
        assert!(
          first
            .items
            .iter()
            .any(|item| item["item_id"] == *key && item["summary"].is_object())
        );
      }
    }
    let unchanged = load(OpenSessionRequest {
      resume: proof(&first),
      ..request.clone()
    })
    .await;
    assert!(unchanged.items.is_empty());
    assert!(unchanged.event_order.is_none());
    assert_eq!(unchanged.revision, first.revision);
    let steps = load(OpenSessionRequest {
      subscription_id: "steps-test".into(),
      level: UpdateLevel::Steps,
      ..request.clone()
    })
    .await;
    assert!(
      steps
        .items
        .iter()
        .all(|item| item["kind"] != "event" && item["kind"] != "detail")
    );
    let appended = json!({"type":"message", "id":"appended", "parentId":"future-1", "message":{"role":"user", "content":"new prompt"}});
    std::fs::OpenOptions::new()
      .append(true)
      .open(&path)
      .unwrap()
      .write_all(format!("{appended}\n").as_bytes())
      .unwrap();
    let next = tokio::time::timeout(Duration::from_secs(4), async {
      loop {
        let update = load(OpenSessionRequest {
          resume: proof(&first),
          ..request.clone()
        })
        .await;
        if update
          .items
          .iter()
          .any(|item| item["kind"] == "event" && item["event"]["event"]["text"] == "new prompt")
        {
          break update;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
      }
    })
    .await
    .unwrap();
    assert!(!next.snapshot);
    assert_eq!(next.items.iter().filter(|item| item["kind"] == "event").count(), 1);
    let edit = next.order_edits.unwrap().event_order.unwrap();
    assert_eq!(
      (edit.start, edit.delete_count, edit.insert.len()),
      (records.len(), 0, 1)
    );
    service
      .relay
      .configure(RelaySettings {
        mode: RelayMode::Automatic,
        ..Default::default()
      })
      .unwrap();
    server.abort();
  }

  #[tokio::test]
  async fn shared_windows_redact_follow_diagnostics() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("shared-session.jsonl");
    let header = json!({"type":"session", "id":"shared", "timestamp":"2026-01-01", "cwd":"/tmp"});
    let message = json!({"type":"message", "id":"one", "message":{"role":"user", "content":"hello"}});
    std::fs::write(&path, format!("{header}\n{message}\n")).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("tcp://{}", listener.local_addr().unwrap());
    let mut config = FeedConfig::new(vec![ProviderRoot::new(Provider::Pi, root.path().into())]);
    config.poll_interval = Duration::from_millis(20);
    let server = tokio::spawn(tokn_session_service::server::serve_listener(listener, config));
    let service = ViewerService::new(Arc::new(NativeRepository::default()));
    let mut changes = service.relay.changes.subscribe();
    service
      .relay
      .configure(RelaySettings {
        mode: RelayMode::External,
        endpoint,
        ..Default::default()
      })
      .unwrap();
    tokio::time::timeout(Duration::from_secs(4), async {
      while !service.relay.has_catalog() {
        changes.recv().await.unwrap();
      }
    })
    .await
    .unwrap();
    let locator = SessionLocator {
      version: 1,
      provider: ViewerProvider::Pi,
      session_id: "shared".into(),
      source_path: path.clone(),
    };
    let key = encode_session_key(&locator).unwrap();
    let shared = service.scoped_to_sessions(&[key.clone()]).unwrap();
    let initial = window(&shared, &key, None).await;
    assert!(initial.follow_error.is_none());
    let open = |service: ViewerService, id: &str, resume: Option<tokn_session_service::delivery::SessionResume>| {
      let request = tokn_session_service::delivery::OpenSessionRequest {
        subscription_id: id.into(),
        session_key: key.clone(),
        level: Default::default(),
        history_cursor: None,
        scope: None,
        resume,
      };
      tokio::task::spawn_blocking(move || service.open_session(request))
    };
    let guest = open(shared.clone(), "guest-view", None).await.unwrap().unwrap();
    assert!(
      open(service.clone(), "guest-view", proof(&guest))
        .await
        .unwrap()
        .is_err()
    );
    service
      .release_session(tokn_session_service::delivery::SessionReleaseRequest {
        subscription_id: "guest-view".into(),
        session_key: key.clone(),
      })
      .unwrap();
    assert!(
      service
        .renew_session_subscriptions(&["guest-view".into()])
        .unwrap()
        .renewed_ids
        .is_empty()
    );
    assert_eq!(
      shared
        .renew_session_subscriptions(&["guest-view".into()])
        .unwrap()
        .renewed_ids,
      ["guest-view"]
    );
    let owner = open(service.clone(), "owner-view", None).await.unwrap().unwrap();
    service
      .release_session(tokn_session_service::delivery::SessionReleaseRequest {
        subscription_id: "owner-view".into(),
        session_key: key.clone(),
      })
      .unwrap();
    let foreign_resume = open(shared.clone(), "other-guest-view", proof(&owner))
      .await
      .unwrap()
      .unwrap();
    assert!(foreign_resume.snapshot);
    assert_ne!(foreign_resume.generation, owner.generation);
    let restored = open(service.clone(), "owner-reopened", proof(&owner))
      .await
      .unwrap()
      .unwrap();
    assert!(!restored.snapshot);

    std::fs::OpenOptions::new()
      .append(true)
      .open(&path)
      .unwrap()
      .write_all(&[0xff, b'\n'])
      .unwrap();
    tokio::time::timeout(Duration::from_secs(4), async {
      loop {
        let change = changes.recv().await.unwrap();
        if change.session_key.as_deref() == Some(key.as_str()) && service.relay.follow_error(&locator).is_some() {
          break;
        }
      }
    })
    .await
    .unwrap();
    let owner = window(&service, &key, None).await;
    assert!(owner.follow_error.unwrap().contains(path.to_str().unwrap()));

    let retained = window(&shared, &key, None).await;
    assert_eq!(
      retained.follow_error.as_deref(),
      Some("Live updates are temporarily unavailable; retrying.")
    );
    assert_eq!(
      retained.events.len(),
      initial.events.len(),
      "last-good history remains visible"
    );
    let publisher = service.clone();
    let changed_key = key.clone();
    let updates = tokio::task::spawn_blocking(move || publisher.publish_session_updates(Some(&changed_key)))
      .await
      .unwrap();
    let owner = updates.iter().find(|u| u.subscription_id == "owner-reopened").unwrap();
    assert!(
      owner.state["follow_error"]
        .as_str()
        .unwrap()
        .contains(path.to_str().unwrap())
    );
    for id in ["guest-view", "other-guest-view"] {
      let guest = updates.iter().find(|u| u.subscription_id == id).unwrap();
      assert_eq!(
        guest.state["follow_error"],
        "Live updates are temporarily unavailable; retrying."
      );
      assert!(!serde_json::to_string(guest).unwrap().contains(path.to_str().unwrap()));
    }
    assert_eq!(retained.events.len(), initial.events.len());
    server.abort();
  }

  #[tokio::test]
  async fn retained_history_survives_prepend_append_and_reopen_with_correct_details() {
    use tokn_session_service::delivery::{OpenSessionRequest, SessionReleaseRequest, SessionResume, SessionUpdate};
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("window.jsonl");
    let header = json!({"type":"session", "id":"window", "timestamp":"2026-01-01", "cwd":"/tmp"}).to_string() + "\n";
    let message = |id: usize| {
      json!({"type":"message", "id":format!("user-{id}"),
      "message":{"role":"user", "content":format!("prompt {id}")}})
      .to_string()
        + "\n"
    };
    std::fs::write(&path, format!("{header}{}", (0..8).map(message).collect::<String>())).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("tcp://{}", listener.local_addr().unwrap());
    let mut config = FeedConfig::new(vec![ProviderRoot::new(Provider::Pi, root.path().into())]);
    config.include_native = true;
    config.poll_interval = Duration::from_millis(10);
    let server = tokio::spawn(tokn_session_service::server::serve_listener(listener, config));
    let service = ViewerService::new(Arc::new(NativeRepository::default()));
    let mut changes = service.relay.changes.subscribe();
    service
      .relay
      .configure(RelaySettings {
        mode: RelayMode::External,
        endpoint,
        include_native: true,
      })
      .unwrap();
    tokio::time::timeout(Duration::from_secs(4), async {
      while !service.relay.has_catalog() {
        changes.recv().await.unwrap();
      }
    })
    .await
    .unwrap();
    let key = encode_session_key(&SessionLocator {
      version: 1,
      provider: ViewerProvider::Pi,
      session_id: "window".into(),
      source_path: path.clone(),
    })
    .unwrap();
    service
      .update_session_view(SessionViewRequest {
        view_id: "window-test".into(),
        revision: 1,
        session_key: Some(key.clone()),
        candidate_session_keys: vec![],
      })
      .unwrap();
    let initial = window(&service, &key, None).await;
    assert_eq!(
      initial
        .events
        .iter()
        .map(|event| event.summary.as_str())
        .collect::<Vec<_>>(),
      ["prompt 5", "prompt 6", "prompt 7"]
    );
    let stable = initial.events.last().unwrap().event_key.clone();
    let scoped_request = tokn_session_service::delivery::OpenSessionRequest {
      subscription_id: "scoped-history-test".into(),
      session_key: key.clone(),
      level: tokn_session_service::delivery::UpdateLevel::Steps,
      resume: None,
      scope: Some(tokn_session_service::delivery::UpdateScope {
        history: tokn_session_service::delivery::HistoryScope::RecentTurns,
        ..Default::default()
      }),
      history_cursor: None,
    };
    let open = |request: OpenSessionRequest, resume: Option<SessionResume>| {
      let service = service.clone();
      async move {
        tokio::task::spawn_blocking(move || service.open_session(OpenSessionRequest { resume, ..request }))
          .await
          .unwrap()
          .unwrap()
      }
    };
    let first = open(scoped_request.clone(), None).await;
    assert!(first.snapshot);
    assert_eq!(first.items.len(), 3, "opening projects three recent turns");
    assert!(
      service.all_displays_current(&key),
      "a duplicate wake can reuse this display"
    );
    let earlier_request = OpenSessionRequest {
      scope: Some(tokn_session_service::delivery::UpdateScope {
        history: tokn_session_service::delivery::HistoryScope::Retained,
        ..Default::default()
      }),
      ..scoped_request
    };
    let history = open(
      OpenSessionRequest {
        history_cursor: initial.previous_cursor.clone(),
        ..earlier_request.clone()
      },
      proof(&first),
    )
    .await;
    assert!(!history.snapshot);
    assert_eq!(history.items.len(), 3, "only the three additional turns cross the wire");
    assert!(
      service.all_displays_current(&key),
      "the expanded image is already published"
    );
    let edit = history.order_edits.as_ref().unwrap().item_order.as_ref().unwrap();
    assert_eq!((edit.start, edit.delete_count, edit.insert.len()), (0, 0, 3));
    service
      .release_session(SessionReleaseRequest {
        subscription_id: history.subscription_id.clone(),
        session_key: key.clone(),
      })
      .unwrap();
    let resumed_request = OpenSessionRequest {
      subscription_id: "new-view".into(),
      scope: Some(serde_json::from_value(history.state["scope"].clone()).unwrap()),
      ..earlier_request
    };
    let mut wrong_hash = proof(&history).unwrap();
    wrong_hash.state_hash = "0".repeat(64);
    let miss = open(
      OpenSessionRequest {
        subscription_id: "wrong-hash".into(),
        ..resumed_request.clone()
      },
      Some(wrong_hash),
    )
    .await;
    assert!(miss.snapshot && miss.base_state_hash.is_none());
    let warm = open(resumed_request.clone(), proof(&history)).await;
    assert_eq!(warm.generation, history.generation);
    assert_eq!(warm.revision, history.revision);
    assert_eq!(warm.state_hash, history.state_hash);
    assert_eq!(warm.base_state_hash.as_ref(), Some(&history.state_hash));
    assert!(!warm.snapshot && warm.items.is_empty() && warm.item_order.is_none());
    assert_eq!(warm.state["total_events"], 6);
    let full_request = OpenSessionRequest {
      subscription_id: "uncached".into(),
      ..resumed_request.clone()
    };
    let full = open(full_request.clone(), None).await;
    assert_eq!(full.items.len(), 6);
    let wire_bytes = |update: &SessionUpdate| serde_json::to_vec(update).unwrap().len();
    assert!(wire_bytes(&warm) < wire_bytes(&full));
    service
      .release_session(SessionReleaseRequest {
        subscription_id: warm.subscription_id.clone(),
        session_key: key.clone(),
      })
      .unwrap();
    let earlier = window(&service, &key, initial.previous_cursor).await;
    assert_eq!(earlier.events.len(), 6);
    assert_eq!(earlier.events.last().unwrap().event_key, stable);
    let detail = service
      .inspect_session_event(SessionItemRequest {
        session_key: key.clone(),
        event_key: stable.clone(),
      })
      .unwrap();
    assert_eq!(detail.event["text"], "prompt 7");
    assert_eq!(detail.event_key, stable);
    assert_eq!(detail.native.unwrap()["id"], "user-7");
    service
      .update_session_view(SessionViewRequest {
        view_id: "window-test".into(),
        revision: 2,
        session_key: None,
        candidate_session_keys: vec![],
      })
      .unwrap();
    let reopened = window(&service, &key, None).await;
    assert_eq!(
      reopened.events.len(),
      3,
      "a fresh subscription follows the latest window"
    );
    std::fs::OpenOptions::new()
      .append(true)
      .open(&path)
      .unwrap()
      .write_all(message(8).as_bytes())
      .unwrap();
    tokio::time::timeout(Duration::from_secs(4), async {
      loop {
        let page = window(&service, &key, None).await;
        if page.events.last().is_some_and(|item| item.summary == "prompt 8") {
          assert_eq!(page.events[page.events.len() - 2].event_key, stable);
          break;
        }
        changes.recv().await.unwrap();
      }
    })
    .await
    .unwrap();
    let changed = open(resumed_request.clone(), proof(&warm)).await;
    assert_eq!(changed.base_revision.as_deref(), Some(warm.revision.as_str()));
    assert!(!changed.snapshot);
    assert!(changed.items.is_empty(), "the new prompt is beyond the pinned window");
    assert_eq!(changed.state["total_events"], 6);
    assert!(changed.state["next_cursor"].is_string());
    let full_after_append = open(full_request, None).await;
    assert_eq!(full_after_append.items.len(), 6);
    assert!(wire_bytes(&changed) < wire_bytes(&full_after_append));
    let newer = open(
      OpenSessionRequest {
        history_cursor: Some(changed.state["next_cursor"].as_str().unwrap().to_owned()),
        ..resumed_request.clone()
      },
      proof(&changed),
    )
    .await;
    assert!(!newer.snapshot);
    assert_eq!(newer.items.len(), 1, "only the new prompt crosses the wire");
    assert_eq!(newer.items[0]["summary"]["summary"], "prompt 8");
    assert_eq!(newer.removed_items.len(), 3);
    assert_eq!(newer.state["total_events"], 4);
    assert!(newer.state["next_cursor"].is_null());
    service
      .release_session(SessionReleaseRequest {
        subscription_id: changed.subscription_id.clone(),
        session_key: key.clone(),
      })
      .unwrap();
    std::fs::write(&path, format!("{header}{}", message(99))).unwrap();
    tokio::time::timeout(Duration::from_secs(4), async {
      loop {
        let page = window(&service, &key, None).await;
        if page.events.iter().any(|event| event.summary == "prompt 99") {
          break;
        }
        changes.recv().await.unwrap();
      }
    })
    .await
    .unwrap();
    assert!(
      !service.all_displays_current(&key),
      "a replacement must reach every subscriber"
    );
    // A reader can change generation before the runtime observes an explicit
    // reset hint. Its ordinary follow update still requires a new baseline.
    let publisher = service.clone();
    let changed_key = key.clone();
    let updates = tokio::task::spawn_blocking(move || publisher.publish_session_updates(Some(&changed_key)))
      .await
      .unwrap();
    let refreshed = updates
      .iter()
      .find(|update| update.subscription_id == full_after_append.subscription_id)
      .unwrap();
    assert!(refreshed.snapshot);
    assert!(service.all_displays_current(&key));
    assert_ne!(refreshed.generation, full_after_append.generation);
    let replacement = open(resumed_request, proof(&changed)).await;
    assert!(replacement.snapshot);
    assert_ne!(replacement.generation, changed.generation);
    let prompts: Vec<_> = replacement
      .items
      .iter()
      .filter(|item| item["kind"] == "user_message")
      .map(|item| item["summary"]["summary"].as_str().unwrap())
      .collect();
    assert_eq!(prompts, ["prompt 99"]);
    assert!(
      service
        .inspect_session_event(SessionItemRequest {
          session_key: key,
          event_key: stable
        })
        .is_err(),
      "source replacement cannot reuse stale detail identities"
    );
    service
      .relay
      .configure(RelaySettings {
        mode: RelayMode::Automatic,
        ..RelaySettings::default()
      })
      .unwrap();
    server.abort();
  }

  #[test]
  fn prepending_history_preserves_event_and_trajectory_identity() {
    let first = WindowIdentity::new(100, Some("same"));
    let earlier = WindowIdentity::new(40, Some("same"));
    for (one, two) in [("event.v1.5", "event.v1.41"), ("trajectory.v1.5", "trajectory.v1.41")] {
      let key = first.key(one);
      assert_eq!(key, earlier.key(two));
      assert_eq!(earlier.local_key(&key).unwrap(), two);
    }
  }

  #[test]
  fn stale_generation_cannot_open_reused_source_position_or_page_history() {
    let old = WindowIdentity::new(0, Some("old"));
    let fresh = WindowIdentity::new(0, Some("fresh"));
    assert!(fresh.local_key(&old.key("event.v1.2")).is_err());
    assert!(decode_history_cursor(&old.history_cursor(12), Some("fresh")).is_err());
    assert_eq!(
      decode_history_cursor(&fresh.history_cursor(12), Some("fresh")).unwrap(),
      12
    );
  }

  #[test]
  fn inspector_translates_all_operation_positions_but_never_provider_native_keys() {
    let identity = WindowIdentity::new(100, Some("same"));
    let native = json!({"source_event_count":1, "source_records":[{"event_key":"provider-key"}]});
    let detail = EventDetail {
      event_key: "event.v1.2".into(),
      event: json!({"type":"unknown"}),
      content_revision: None,
      native: Some(native.clone()),
      is_hidden: false,
      tool_output: None,
    };
    assert_eq!(
      identity.detail(detail, false).native,
      Some(native),
      "native payload is not a viewer envelope"
    );
    let detail = identity.detail(
      EventDetail {
        event_key: "event.v1.2".into(),
        event: json!({"id":{"kind":"uncorrelated", "source_event_index":2},
        "source_event_indices":[2,3], "source_event_keys":[{"source_event_index":2},{"source_event_index":3}]}),
        content_revision: None,
        native: Some(json!({"source_records":[{"event_key":"event.v1.2", "native":{"event_key":"provider-key"}}]})),
        is_hidden: false,
        tool_output: None,
      },
      true,
    );
    assert_eq!(detail.event["id"]["source_event_index"], 102);
    assert_eq!(detail.event["source_event_indices"], json!([102, 103]));
    assert_eq!(detail.event["source_event_keys"][1]["source_event_index"], 103);
    let native = detail.native.unwrap();
    assert_eq!(native["source_records"][0]["event_key"], identity.key("event.v1.2"));
    assert_eq!(native["source_records"][0]["native"]["event_key"], "provider-key");
  }
}
