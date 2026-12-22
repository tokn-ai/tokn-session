//! Resolve normalized display details and opt-in source inspection.
//! Only explicit inspection and full subscriptions read provider envelopes.
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DetailMode {
  Display,
  Inspect,
}

impl ViewerService {
  pub fn load_session_details(&self, request: SessionItemRequest) -> Result<EventDetail, String> {
    self.resolve_event_detail(request, DetailMode::Display)
  }

  pub fn inspect_session_event(&self, request: SessionItemRequest) -> Result<EventDetail, String> {
    self.resolve_event_detail(request, DetailMode::Inspect)
  }

  fn resolve_event_detail(&self, request: SessionItemRequest, mode: DetailMode) -> Result<EventDetail, String> {
    let locator = decode_session_key(&request.session_key)?;
    let loaded = self.load_for_item(&locator, &request.event_key)?;
    let identity = self.window_identity(&locator, &loaded)?;
    let local_key = identity.local_key(&request.event_key)?;
    let (detail, native_envelope) = self.load_event_detail_local(&locator, &mut loaded.inspect(), local_key, mode)?;
    Ok(identity.detail(detail, native_envelope))
  }

  pub(super) fn load_event_detail_local(
    &self,
    locator: &SessionLocator,
    inspection: &mut Inspection<'_>,
    event_key: String,
    mode: DetailMode,
  ) -> Result<(EventDetail, bool), String> {
    let loaded = inspection.display;
    if event_key.starts_with("trajectory.v1.") {
      let start_source_event_index = decode_trajectory_key(&event_key)?;
      let models = model_projection::ModelProjection::new(&loaded.events, loaded.reference.model_baseline.as_ref());
      let trajectory = trajectory_for_start_with_models(&loaded.events, start_source_event_index, &models)
        .ok_or_else(|| "trajectory key is outside the session".to_string())?;
      return self.timeline_entry_detail(locator, inspection, TimelineEntry::Trajectory { trajectory }, mode);
    }

    let source_event_index = decode_event_key(&event_key)?;
    if let Some(operation) = compaction::for_source(&loaded.events, source_event_index) {
      let mut detail = event_detail(
        encode_event_key(source_event_index),
        &AgentEvent::Compaction(operation.event),
        source_event_index,
        mode,
      )?;
      let mut native_envelope = false;
      if mode == DetailMode::Inspect
        && let Some(native) = self.relay_native_detail(locator, inspection, &operation.source_event_indices)?
      {
        detail.native = Some(native);
        native_envelope = true;
      }
      return Ok((detail, native_envelope));
    }
    let entry = base_timeline_entry_for_source(&loaded.events, source_event_index)
      .ok_or_else(|| "event key is outside the session".to_string())?;

    self.timeline_entry_detail(locator, inspection, entry, mode)
  }

  pub(super) fn timeline_entry_detail(
    &self,
    locator: &SessionLocator,
    inspection: &mut Inspection<'_>,
    entry: TimelineEntry,
    mode: DetailMode,
  ) -> Result<(EventDetail, bool), String> {
    let loaded = inspection.display;
    match entry {
      TimelineEntry::Event { source_event_index } => {
        let display = loaded.events.display_event(source_event_index);
        let event = inspection.detail_event(source_event_index, display)?;
        let mut detail = event_detail(encode_event_key(source_event_index), event, source_event_index, mode)?;
        if mode == DetailMode::Inspect && self.relay.covers(locator.provider) && event.allows_native_detail() {
          if let Some(range) = loaded.events.text_sources(source_event_index)
            && let Some(native) = self.relay_native_detail(locator, inspection, &range.collect::<Vec<_>>())?
          {
            detail.native = Some(native);
            return Ok((detail, true));
          }
          if let Some(native) = self.relay.native(locator, source_event_index, inspection)? {
            detail.native = Some(bounded_detail_value(native, "native")?);
          }
        }
        Ok((detail, false))
      }
      TimelineEntry::ToolOperation {
        source_event_index,
        operation,
      } => {
        let operation = inspection.detail_tool(&operation)?;
        let mut detail = tool_operation_detail(encode_event_key(source_event_index), &operation, &loaded.events, mode)?;
        if mode == DetailMode::Inspect
          && let Some(native) = self.relay_native_detail(locator, inspection, &operation.source_event_indices)?
        {
          detail.native = Some(native);
        }
        Ok((detail, true))
      }
      TimelineEntry::Trajectory { trajectory } => {
        let mut detail = trajectory_detail(
          encode_trajectory_key(trajectory.start_source_event_index),
          &trajectory,
          inspection,
          mode,
        )?;
        if mode == DetailMode::Inspect
          && let Some(native) = self.relay_native_detail(locator, inspection, &trajectory.sources)?
        {
          detail.native = Some(native);
        }
        Ok((detail, true))
      }
    }
  }

  fn relay_native_detail(
    &self,
    locator: &SessionLocator,
    inspection: &mut Inspection<'_>,
    indices: &[usize],
  ) -> Result<Option<Value>, String> {
    if !self.relay.covers(locator.provider) {
      return Ok(None);
    }
    let mut records = Vec::new();
    let mut bytes: usize = 0;
    let mut truncated = indices.len() > MAX_TRAJECTORY_DETAIL_SOURCE_RECORDS;
    for &index in indices.iter().take(MAX_TRAJECTORY_DETAIL_SOURCE_RECORDS) {
      let Some(native) = self.relay.native(locator, index, inspection)? else {
        continue;
      };
      let record = bounded_detail_value_with_limit(
        json!({ "event_key": encode_event_key(index), "native": native }),
        "relay_native_record",
        MAX_TRAJECTORY_DETAIL_SOURCE_RECORD_BYTES,
      )?;
      bytes = bytes.saturating_add(serialized_value_size(&record, "relay native record")?);
      if bytes > trajectory_detail_record_budget() {
        truncated = true;
        break;
      }
      records.push(record);
    }
    if records.is_empty() {
      return Ok(None);
    }
    bounded_detail_value(
      json!({ "source_event_count": indices.len(), "source_records": records, "truncated": truncated }),
      "relay_native_records",
    )
    .map(Some)
  }
}

fn event_detail(
  event_key: String,
  event: &AgentEvent,
  source_event_index: usize,
  mode: DetailMode,
) -> Result<EventDetail, String> {
  let mut detail = source_event_detail(event_key, event, mode)?;
  if !detail.is_hidden && detail.event.get("redacted") != Some(&Value::Bool(true)) {
    detail.tool_output = tool_output_preview(event, source_event_index);
  }
  Ok(detail)
}

pub(super) fn source_event_detail(
  event_key: String,
  event: &AgentEvent,
  mode: DetailMode,
) -> Result<EventDetail, String> {
  let is_hidden = event.is_hidden();
  if is_hidden {
    return Ok(EventDetail {
      event_key,
      event: json!({
        "type": normalized_event_type(event),
        "provider": provider_for_event(event).as_str(),
        "redacted": true,
      }),
      content_revision: None,
      native: None,
      is_hidden: true,
      tool_output: None,
    });
  }
  if matches!(event, AgentEvent::Reasoning(reasoning) if reasoning.redacted == Some(true)) {
    return Ok(EventDetail {
      event_key,
      event: json!({
        "type": "reasoning",
        "provider": provider_for_event(event).as_str(),
        "redacted": true,
      }),
      content_revision: None,
      native: None,
      is_hidden: false,
      tool_output: None,
    });
  }

  let native = (mode == DetailMode::Inspect)
    .then(|| native_detail(event))
    .flatten()
    .map(|value| bounded_detail_value(value, "provider_native"))
    .transpose()?;
  let mut normalized =
    serde_json::to_value(event).map_err(|error| format!("failed to serialize normalized event: {error}"))?;
  let images = image_resources::summary_images(event);
  let has_images = images.as_ref().is_some_and(|images| !images.is_empty());
  if let Some(images) = &images {
    normalized["images"] = serde_json::to_value(images).map_err(|_| "Could not serialize image metadata")?;
  }
  remove_embedded_native(&mut normalized);
  let normalized = bounded_detail_value(normalized, "normalized_event")?;
  let content_revision = match event {
    AgentEvent::ToolCall(_) => image_resources::event_image_revision(event),
    AgentEvent::Message(message) if has_images => Some(image_resources::message_revision(message)),
    AgentEvent::Message(message) if message.text.chars().nth(MAX_MESSAGE_SUMMARY_CHARS).is_some() => {
      Some(image_resources::message_revision(message))
    }
    _ => None,
  };
  Ok(EventDetail {
    event_key,
    event: normalized,
    content_revision,
    native,
    is_hidden: false,
    tool_output: None,
  })
}

pub(super) fn tool_operation_detail(
  event_key: String,
  operation: &ToolOperation,
  events: &Events,
  mode: DetailMode,
) -> Result<EventDetail, String> {
  let mut normalized = serde_json::to_value(operation)
    .map_err(|error| format!("failed to serialize normalized tool operation: {error}"))?;
  normalized["images"] = serde_json::to_value(image_resources::operation_images(operation))
    .map_err(|_| "Could not serialize tool image metadata")?;
  remove_embedded_native(&mut normalized);
  let normalized = bounded_detail_value(normalized, "normalized_tool_operation")?;
  let native = (mode == DetailMode::Inspect)
    .then(|| tool_operation_native_detail(operation, events))
    .flatten()
    .map(|value| bounded_detail_value(value, "provider_native"))
    .transpose()?;
  let tool_output = tool_operation_output_preview(operation);

  Ok(EventDetail {
    event_key,
    event: normalized,
    content_revision: image_resources::operation_image_revision(operation),
    native,
    is_hidden: false,
    tool_output,
  })
}

/// Builds one bounded inspector payload over all raw source records represented
/// by a synthetic trajectory. Source rows retain their own ordinary event keys
/// so this aggregate never becomes a second identity layer for those records.
fn trajectory_detail(
  event_key: String,
  trajectory: &Trajectory,
  inspection: &mut Inspection<'_>,
  mode: DetailMode,
) -> Result<EventDetail, String> {
  let events = &inspection.display.events;
  let source_event_indices = trajectory.sources.as_ref();
  let source_event_count = source_event_indices.len();
  let mut normalized_records = Vec::new();
  let mut native_records = Vec::new();
  let mut normalized_size_bytes: usize = 0;
  let mut native_size_bytes: usize = 0;
  let mut normalized_truncated = false;
  let mut native_truncated = false;

  for (position, source_event_index) in source_event_indices.iter().copied().enumerate() {
    if position >= MAX_TRAJECTORY_DETAIL_SOURCE_RECORDS {
      normalized_truncated = true;
      native_truncated = true;
      break;
    }
    let Some(event) = events.get(source_event_index) else {
      normalized_truncated = true;
      native_truncated = true;
      continue;
    };
    let event = inspection.detail_event(source_event_index, event)?;
    let detail = event_detail(encode_event_key(source_event_index), event, source_event_index, mode)?;
    let normalized_record = bounded_detail_value_with_limit(
      json!({
        "event_key": detail.event_key,
        "event": detail.event,
        "is_hidden": detail.is_hidden,
      }),
      "trajectory_normalized_source_record",
      MAX_TRAJECTORY_DETAIL_SOURCE_RECORD_BYTES,
    )?;
    let normalized_record_size = serialized_value_size(&normalized_record, "trajectory normalized source record")?;
    if normalized_size_bytes.saturating_add(normalized_record_size) <= trajectory_detail_record_budget() {
      normalized_size_bytes = normalized_size_bytes.saturating_add(normalized_record_size);
      normalized_records.push(normalized_record);
    } else {
      normalized_truncated = true;
    }

    if mode == DetailMode::Display {
      continue;
    }
    // Direct ToolCall details intentionally aggregate through a logical tool
    // operation and therefore omit native payloads. A trajectory inspector is
    // explicitly a source-record view, so retain that raw tool record here.
    let native = detail.native.or_else(|| match event {
      AgentEvent::ToolCall(event) => event.native.clone(),
      _ => None,
    });
    let Some(native) = native else {
      continue;
    };
    let native_record = bounded_detail_value_with_limit(
      json!({
        "event_key": encode_event_key(source_event_index),
        "native": native,
      }),
      "trajectory_native_source_record",
      MAX_TRAJECTORY_DETAIL_SOURCE_RECORD_BYTES,
    )?;
    let native_record_size = serialized_value_size(&native_record, "trajectory native source record")?;
    if native_size_bytes.saturating_add(native_record_size) <= trajectory_detail_record_budget() {
      native_size_bytes = native_size_bytes.saturating_add(native_record_size);
      native_records.push(native_record);
    } else {
      native_truncated = true;
    }
  }

  let card = serde_json::to_value(trajectory_card_summary(trajectory, events))
    .map_err(|error| format!("failed to serialize trajectory summary: {error}"))?;
  let normalized = bounded_detail_value(
    json!({
      "type": "trajectory",
      "anchor_event_key": encode_event_key(trajectory.start_source_event_index),
      "summary": card,
      "source_event_count": source_event_count,
      "source_records": normalized_records,
      "truncated": normalized_truncated,
    }),
    "trajectory_normalized_records",
  )?;
  let native = (mode == DetailMode::Inspect && (!native_records.is_empty() || native_truncated)).then(|| {
    bounded_detail_value(
      json!({
        "source_event_count": source_event_count,
        "source_records": native_records,
        "truncated": native_truncated,
      }),
      "trajectory_native_records",
    )
  });
  let native = native.transpose()?;

  Ok(EventDetail {
    event_key,
    event: normalized,
    content_revision: None,
    native,
    is_hidden: false,
    tool_output: None,
  })
}

fn trajectory_detail_record_budget() -> usize {
  // Leave room for aggregate framing and a final bounded-detail fallback.
  MAX_DETAIL_VALUE_BYTES.saturating_sub(8 * 1024)
}

pub(super) fn serialized_value_size(value: &Value, representation: &'static str) -> Result<usize, String> {
  encoded_size(value).map_err(|error| format!("failed to size {representation}: {error}"))
}

fn tool_operation_native_detail(operation: &ToolOperation, events: &Events) -> Option<Value> {
  let records = operation
    .source_event_indices
    .iter()
    .filter_map(|&source_event_index| {
      let AgentEvent::ToolCall(event) = events.get(source_event_index)? else {
        return None;
      };
      event.native.as_ref().map(|native| {
        json!({
          "event_key": encode_event_key(source_event_index),
          "record_kind": serialized_label(event.record_kind),
          "timestamp": event.timestamp,
          "native": native,
        })
      })
    })
    .collect::<Vec<_>>();
  (!records.is_empty()).then(|| json!({ "source_records": records }))
}

fn tool_operation_output_preview(operation: &ToolOperation) -> Option<ToolOutputPreview> {
  let output = image_resources::display_tool_output(
    operation.output.as_ref().filter(|value| !value.is_null())?,
    operation.tool_name.as_deref(),
    operation.images.iter().map(|entry| &entry.image),
  );
  let sections = project_output(&output, 0);
  let source_event_index = *operation.source_event_indices.first()?;
  (!sections.is_empty()).then(|| bound_tool_output(sections, source_event_index))
}
