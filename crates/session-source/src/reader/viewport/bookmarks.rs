//! An anonymous temporary database maps both edges of a visited provider
//! page. Bound its page cache independently of the number of seeks. Only
//! active windows own journals, and no transcript fields enter this index.
use super::{Seek, SourcePage};
use rusqlite::{Connection, OptionalExtension, params};
use std::{
  collections::HashMap,
  sync::{Arc, Weak},
};
use tokn_session_codex::CodexHistoryBoundary;

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub(super) enum Boundary {
  File(CodexHistoryBoundary),
  Native(Option<String>, Option<[u8; 32]>),
}

impl Boundary {
  pub(super) fn is_start(&self) -> bool {
    match self {
      Self::File(position) => position.is_start(),
      Self::Native(cursor, _) => cursor.is_none(),
    }
  }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Bookmark {
  pub start: usize,
  pub end: usize,
  pub boundary: Boundary,
}

#[derive(Default)]
pub(in crate::reader) struct Bookmarks {
  generation: String,
  base: usize,
  index: Option<Connection>,
  active: HashMap<usize, Weak<SourcePage>>,
}

impl Bookmarks {
  pub(super) fn reset_if_changed(&mut self, generation: &str, base: usize) {
    if self.generation != generation || self.base != base {
      *self = Self {
        generation: generation.to_owned(),
        base,
        ..Default::default()
      };
    }
  }

  pub(super) fn find(&self, seek: Seek) -> Result<Option<Bookmark>, String> {
    let Some(db) = &self.index else { return Ok(None) };
    let (query, key) = match seek {
      Seek::At(start) => (
        "SELECT first_event, end_event, boundary FROM pages WHERE first_event = ?",
        start,
      ),
      Seek::Before(end) => (
        "SELECT first_event, end_event, boundary FROM pages WHERE end_event = ?",
        end,
      ),
    };
    let row = db
      .query_row(query, [sql_position(key)?], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, Vec<u8>>(2)?))
      })
      .optional()
      .map_err(|e| e.to_string())?;
    row
      .map(|(start, end, bytes)| {
        let boundary = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        let start = usize::try_from(start).map_err(|_| "Invalid history page start")?;
        let end = usize::try_from(end).map_err(|_| "Invalid history page end")?;
        Ok(Bookmark { start, end, boundary })
      })
      .transpose()
  }

  pub(super) fn insert(&mut self, bookmark: &Bookmark) -> Result<(), String> {
    if self.index.is_none() {
      let db = Connection::open("").map_err(|e| e.to_string())?;
      db.execute_batch(
        "PRAGMA cache_size = -64;
         CREATE TABLE pages (
           first_event INTEGER PRIMARY KEY,
           end_event INTEGER NOT NULL UNIQUE,
           boundary BLOB NOT NULL
         );",
      )
      .map_err(|e| e.to_string())?;
      self.index = Some(db);
    }
    let bytes = serde_json::to_vec(&bookmark.boundary).map_err(|e| e.to_string())?;
    self
      .index
      .as_ref()
      .expect("initialized bookmark index")
      .execute(
        "INSERT INTO pages (first_event, end_event, boundary) VALUES (?, ?, ?)",
        params![sql_position(bookmark.start)?, sql_position(bookmark.end)?, bytes],
      )
      .map_err(|e| e.to_string())?;
    Ok(())
  }

  pub(super) fn active(&self, start: usize) -> Option<Arc<SourcePage>> {
    self.active.get(&start)?.upgrade()
  }

  pub(super) fn remember(&mut self, start: usize, page: &Arc<SourcePage>) {
    self.active.retain(|_, reference| reference.strong_count() > 0);
    self.active.insert(start, Arc::downgrade(page));
  }
}

fn sql_position(position: usize) -> Result<i64, String> {
  i64::try_from(position).map_err(|_| "History position overflow".to_owned())
}
