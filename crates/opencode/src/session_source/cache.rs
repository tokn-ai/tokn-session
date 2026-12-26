//! Incremental normalization over consistent SQLite row snapshots. Timestamps
//! are not change tokens: compare raw rows before decoding so timestamp-free
//! edits and concurrent changes to different sessions cannot be missed.
use std::{collections::HashMap, sync::Arc};

use super::*;

mod compact;
pub use compact::{CompactRecord, CompactSessionRecords, OpenCodeCompactCache};

pub(super) struct SourceBudget {
  pub(super) bytes: usize,
  pub(super) limit: Option<usize>,
}
impl SourceBudget {
  fn add(&mut self, bytes: usize) -> Result<(), String> {
    self.bytes = self.bytes.saturating_add(bytes);
    if self.limit.is_some_and(|limit| self.bytes > limit) {
      return Err("OpenCode session exceeds the source cache size limit".into());
    }
    Ok(())
  }
}

#[derive(PartialEq, Eq)]
enum RawKind {
  Session,
  Message,
  V2Message(String),
  Entry(String),
}
#[derive(PartialEq, Eq)]
pub(super) struct RawRecord {
  pub(super) id: String,
  time: Option<i64>,
  data: String,
  kind: RawKind,
  parts: Vec<RawPart>,
}
#[derive(PartialEq, Eq)]
pub(super) struct RawPart {
  id: String,
  sequence: Option<i64>,
  time: Option<i64>,
  pub(super) data: String,
  pub(super) kind: Option<String>,
}
pub(super) enum DecodedRecord {
  Session(OpenCodeSessionRow),
  Message(OpenCodeMessageRow),
  Entry(OpenCodeSessionEntryRow),
  V2Message(v2::MessageData),
}
impl RawRecord {
  fn source_id(&self) -> &str {
    self.id.split_once(':').unwrap().1
  }
  pub(super) fn decode(&self, session: &OpenCodeSessionRow) -> Result<DecodedRecord, String> {
    Ok(match &self.kind {
      RawKind::Session => DecodedRecord::Session(session.clone()),
      RawKind::Message => DecodedRecord::Message(OpenCodeMessageRow {
        id: self.source_id().into(),
        time_created: self.time,
        data: serde_json::from_str(&self.data).map_err(|e| format!("invalid message `{}`: {e}", self.source_id()))?,
        parts: self
          .parts
          .iter()
          .map(|part| {
            Ok(OpenCodePartRow {
              id: part.id.clone(),
              time_created: part.time,
              data: serde_json::from_str(&part.data).map_err(|e| format!("invalid part `{}`: {e}", part.id))?,
            })
          })
          .collect::<Result<_, String>>()?,
      }),
      RawKind::V2Message(kind) => {
        DecodedRecord::V2Message(decode_v2_message(self.source_id(), kind, &self.data, &self.parts)?)
      }
      RawKind::Entry(kind) => DecodedRecord::Entry(OpenCodeSessionEntryRow {
        id: self.source_id().into(),
        native_type: kind.clone(),
        time_created: self.time,
        data: serde_json::from_str(&self.data).unwrap_or_else(|_| Value::String(self.data.clone())),
      }),
    })
  }
}

impl DecodedRecord {
  fn preview(&self, provider: Provider) -> Option<String> {
    if let Self::V2Message(message) = self {
      return match message.item() {
        v2::MessageItem::User(user) => non_blank(&user.text).map(str::to_owned),
        _ => None,
      };
    }
    let Self::Message(message) = self else {
      return None;
    };
    if !visible_user_message(&message.data, provider) {
      return None;
    }
    message
      .parts
      .iter()
      .find_map(|part| part_preview(&part.data).map(str::to_owned))
  }
}

fn read_message_rows(
  connection: &Connection,
  capabilities: OpenCodeCapabilities,
  session_id: &str,
  flavor: SessionDatabaseFlavor,
  budget: &mut SourceBudget,
) -> Result<Vec<RawRecord>, String> {
  let branch = ActiveBranch::load(connection, capabilities, flavor, session_id)?;
  let mut messages = Vec::new();
  let mut indices = HashMap::new();
  let mut statement = connection
    .prepare(&format!(
      "select id, time_created, data from message where session_id = ?1 order by {}",
      flavor.message_order(capabilities)
    ))
    .map_err(|e| e.to_string())?;
  let rows = statement
    .query_map([session_id], |row| {
      Ok((
        row.get::<_, String>(0)?,
        row.get::<_, Option<i64>>(1)?,
        row.get::<_, String>(2)?,
      ))
    })
    .map_err(|e| e.to_string())?;
  for row in rows {
    let (id, time, data) = row.map_err(|e| e.to_string())?;
    if branch.as_ref().is_some_and(|branch| branch.position(&id).is_none()) {
      continue;
    }
    budget.add(id.len().saturating_add(data.len()))?;
    indices.insert(id.clone(), messages.len());
    messages.push(RawRecord {
      id: format!("message:{id}"),
      time,
      data,
      parts: Vec::new(),
      kind: RawKind::Message,
    });
  }
  // A global ORDER BY forces SQLite to spool every tool payload into a
  // temporary B-tree on each edit. Only the order within a message matters.
  let sequence = if flavor.uses_part_sequence(capabilities) {
    "part.sequence"
  } else {
    "null"
  };
  let mut statement = connection
    .prepare(&format!(
      "select part.id, part.message_id, part.time_created, part.data, {sequence}
       from part join message
         on message.id = part.message_id and message.session_id = part.session_id
       where part.session_id = ?1"
    ))
    .map_err(|e| e.to_string())?;
  let rows = statement
    .query_map([session_id], |row| {
      Ok((
        row.get::<_, String>(0)?,
        row.get::<_, String>(1)?,
        row.get::<_, Option<i64>>(2)?,
        row.get::<_, String>(3)?,
        row.get::<_, Option<i64>>(4)?,
      ))
    })
    .map_err(|e| e.to_string())?;
  for row in rows {
    let (id, message_id, time, data, sequence) = row.map_err(|e| e.to_string())?;
    let index = indices.get(&message_id);
    if branch.is_none() || index.is_some() {
      budget.add(id.len().saturating_add(message_id.len()).saturating_add(data.len()))?;
    }
    if let Some(&index) = index {
      messages[index].parts.push(RawPart {
        id,
        sequence,
        time,
        data,
        kind: None,
      });
    }
  }
  for message in &mut messages {
    // Match SessionDatabaseFlavor::part_order, including missing sequences
    // last and missing timestamps first. Moving a String never copies its data.
    message.parts.sort_unstable_by(|a, b| {
      (a.sequence.is_none(), a.sequence, a.time, &a.id).cmp(&(b.sequence.is_none(), b.sequence, b.time, &b.id))
    });
  }
  if let Some(branch) = branch {
    messages.sort_unstable_by_key(|message| branch.position(message.source_id()));
  }
  Ok(messages)
}

fn read_snapshot_rows(
  source: &OpenCodeSessionSource,
  path: &Path,
  session_id: &str,
  max_source_bytes: Option<usize>,
) -> Result<(OpenCodeSessionRow, Vec<RawRecord>, bool), String> {
  let mut database = connect_database(&path)?;
  let transaction = database
    .transaction()
    .map_err(|e| format!("failed to start session snapshot: {e}"))?;
  let capabilities = OpenCodeCapabilities::detect(&transaction)?;
  read_session_rows(source, transaction, capabilities, session_id, max_source_bytes)
}

fn read_session_rows(
  source: &OpenCodeSessionSource,
  transaction: rusqlite::Transaction<'_>,
  capabilities: OpenCodeCapabilities,
  session_id: &str,
  max_source_bytes: Option<usize>,
) -> Result<(OpenCodeSessionRow, Vec<RawRecord>, bool), String> {
  let session = load_session_row(&transaction, capabilities, session_id, source.flavor)?
    .ok_or_else(|| format!("no {} session found for `{session_id}`", source.flavor.name()))?;
  let mut budget = SourceBudget {
    bytes: 0,
    limit: max_source_bytes,
  };
  let session_json = serde_json::to_string(&session).map_err(|e| e.to_string())?;
  budget.add(session_json.len())?;
  let mut raw = vec![RawRecord {
    id: format!("session:{session_id}"),
    time: session.time_created,
    data: session_json,
    kind: RawKind::Session,
    parts: Vec::new(),
  }];
  let v2 = source.v2_history(&transaction, capabilities, session_id)?;
  let mut timeline = if v2 {
    read_v2_message_rows(&transaction, capabilities, session_id, &mut budget)?
  } else {
    read_message_rows(&transaction, capabilities, session_id, source.flavor, &mut budget)?
  };
  if matches!(source.flavor, SessionDatabaseFlavor::ZCode) && capabilities.has_session_entry {
    let mut statement = transaction
      .prepare(
        "select id, type, time_created, data from session_entry where session_id = ?1 order by time_created, rowid",
      )
      .map_err(|e| e.to_string())?;
    let rows = statement
      .query_map([session_id], |row| {
        Ok((
          row.get::<_, String>(0)?,
          row.get::<_, String>(1)?,
          row.get::<_, Option<i64>>(2)?,
          row.get::<_, String>(3)?,
        ))
      })
      .map_err(|e| e.to_string())?;
    let mut entries = Vec::new();
    for row in rows {
      let (id, kind, time, data) = row.map_err(|e| e.to_string())?;
      budget.add(id.len().saturating_add(kind.len()).saturating_add(data.len()))?;
      entries.push(RawRecord {
        id: format!("entry:{id}"),
        kind: RawKind::Entry(kind),
        time,
        data,
        parts: Vec::new(),
      });
    }
    timeline = merge_zcode_entries(timeline, entries, |row| row.time);
  }
  if !v2 && !matches!(source.flavor, SessionDatabaseFlavor::ZCode) {
    timeline.sort_by(|a, b| a.time.cmp(&b.time).then_with(|| a.source_id().cmp(b.source_id())));
  }
  raw.extend(timeline);
  let current_models = source.flavor.current_zcode_models(&transaction)?;
  transaction
    .commit()
    .map_err(|e| format!("failed to finish session snapshot: {e}"))?;
  Ok((session, raw, current_models))
}

pub(super) fn read_v2_message_rows(
  connection: &Connection,
  capabilities: OpenCodeCapabilities,
  session_id: &str,
  budget: &mut SourceBudget,
) -> Result<Vec<RawRecord>, String> {
  let mut statement = connection
    .prepare("select id, type, time_created, data from session_message where session_id = ?1 order by seq")
    .map_err(|error| error.to_string())?;
  let rows = statement
    .query_map([session_id], |row| {
      Ok((
        row.get::<_, String>(0)?,
        row.get::<_, String>(1)?,
        row.get::<_, Option<i64>>(2)?,
        row.get::<_, String>(3)?,
      ))
    })
    .map_err(|error| error.to_string())?;
  let mut result = Vec::new();
  for row in rows {
    let (id, kind, time, data) = row.map_err(|error| error.to_string())?;
    budget.add(id.len().saturating_add(kind.len()).saturating_add(data.len()))?;
    result.push(RawRecord {
      id: format!("v2:{id}"),
      time,
      data,
      kind: RawKind::V2Message(kind),
      parts: Vec::new(),
    });
  }
  if capabilities.has_session_part {
    let indices: HashMap<_, _> = result
      .iter()
      .enumerate()
      .map(|(index, row)| (row.source_id().to_owned(), index))
      .collect();
    let mut statement = connection
      .prepare(
        "select p.message_id,p.ordinal,p.type,p.time_created,p.data
         from session_part p join session_message m on m.id=p.message_id and m.session_id=p.session_id
         where p.session_id=?1 and m.type='assistant'",
      )
      .map_err(|error| error.to_string())?;
    let rows = statement
      .query_map([session_id], |row| {
        Ok((
          row.get::<_, String>(0)?,
          row.get::<_, i64>(1)?,
          row.get::<_, String>(2)?,
          row.get::<_, Option<i64>>(3)?,
          row.get::<_, String>(4)?,
        ))
      })
      .map_err(|error| error.to_string())?;
    for row in rows {
      let (message, ordinal, kind, time, data) = row.map_err(|error| error.to_string())?;
      if ordinal < 0 {
        return Err("Invalid negative OpenCode session part ordinal".into());
      }
      budget.add(message.len().saturating_add(kind.len()).saturating_add(data.len()))?;
      if let Some(&index) = indices.get(&message) {
        result[index].parts.push(RawPart {
          id: ordinal.to_string(),
          sequence: Some(ordinal),
          time,
          data,
          kind: Some(kind),
        });
      }
    }
    for message in &mut result {
      message.parts.sort_by_key(|part| part.sequence);
    }
  }
  Ok(result)
}
