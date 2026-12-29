//! A reader's position is independent of the shared live subscription.
//! Keep the two adjacent pages in the active projection. Evicting the last
//! view of a Codex page releases both its engine records and its journal.
use super::*;
use crate::{
  MAX_RETAINED_WINDOW_BYTES,
  journal::HISTORY_TURNS,
  window::{SessionWindow, SourcePage, WindowJournals, WindowSource, encoded_size},
};
use std::sync::Weak;
use tokn_session_codex::CodexSessionSource;
use tokn_session_engine::{Events, RecordBatch};

mod bookmarks;
pub(super) use bookmarks::Bookmarks;
use bookmarks::{Bookmark, Boundary};

pub use crate::WindowSeek as Seek;

pub struct PageSelection {
  pub pages: Vec<Arc<SourcePage>>,
  /// Start of the physical records, including any earlier dependencies.
  pub start: usize,
  /// Start of the selected turns. Navigation always uses this position.
  pub anchor: usize,
  pub has_earlier: bool,
  pub next: Option<usize>,
}

#[derive(Clone)]
pub struct Viewport {
  pub display: Arc<SessionWindow>,
  pub start: usize,
  pub anchor: usize,
  pub has_earlier: bool,
  pub next: Option<usize>,
}

impl codex_page::PageOutput for RecordBatch {
  fn reset(&mut self) {
    *self = RecordBatch::default();
  }

  fn append(&mut self, rows: Vec<SizedRecord>) -> Result<(), String> {
    for (mut row, _, _) in rows {
      WindowSource::trim_record(&mut row.record);
      append(self, row.record)?;
    }
    Ok(())
  }
}

impl SessionReader {
  /// Use the committed tail selected by the caller, even if a poll has
  /// already appended more rows. A replacement invalidates every seek point.
  pub fn viewport(
    &mut self,
    tail: &SessionWindow,
    generation: &str,
    tail_start: usize,
    seek: Seek,
  ) -> Result<Viewport, String> {
    let _stage = crate::timing::stage("read_viewport");
    let source = tail.source.as_ref().ok_or("Missing live history")?;
    let live = &source.pages[0];
    let base = self.snapshot.event_base;
    if generation != self.snapshot.generation || tail_start.checked_sub(live.offset) != Some(base) {
      return Err("History changed; refresh before paging".into());
    }
    let PageSelection {
      pages,
      start,
      anchor,
      has_earlier,
      next,
    } = self.select_pages(&live.history, Some(live), seek)?;
    let mut pending = Events::default().transaction();
    for page in &pages {
      pending = pending.append_batch(&page.records)?;
    }
    let events = pending.commit();
    let mut reference = tail.reference.clone();
    reference.model_baseline = pages[0].history.model_before(pages[0].offset);
    reference.message_count = events.message_count();
    let display = Arc::new(SessionWindow {
      state: tokn_session_engine::SessionState {
        reference,
        history_status: tail.history_status,
        events,
      },
      source: Some(Box::new(WindowJournals {
        pages,
        include_native: source.include_native,
        compact_codex: source.compact_codex,
        reader: Weak::new(),
      })),
    });
    Ok(Viewport {
      display,
      start,
      anchor,
      has_earlier,
      next,
    })
  }

  pub fn select_pages(
    &mut self,
    history: &History,
    live: Option<&Arc<SourcePage>>,
    seek: Seek,
  ) -> Result<PageSelection, String> {
    let generation = &self.snapshot.generation;
    let base = self.snapshot.event_base;
    self.paging.reset_if_changed(generation, base);

    let total = base.checked_add(history.events).ok_or("History position overflow")?;
    let mut pages = Vec::with_capacity(2);
    let (start, mut cursor, has_earlier) = match seek {
      Seek::Before(position) if position > total => return Err("Invalid history page".into()),
      Seek::At(position) if position >= total => return Err("Invalid history page".into()),
      Seek::Before(position) if position > base => {
        let start = base + history.page_before(position - base);
        (start, start, start > base || self.snapshot.has_earlier)
      }
      Seek::At(position) if position >= base => (position, position, position > base || self.snapshot.has_earlier),
      _ => {
        let (bookmark, page) = self.provider_page(seek)?;
        pages.push(page);
        (bookmark.start, bookmark.end, !bookmark.boundary.is_start())
      }
    };
    let mut split = (!pages.is_empty()).then_some(cursor);
    if cursor < base {
      let (bookmark, page) = self.provider_page(Seek::At(cursor))?;
      cursor = bookmark.end;
      pages.push(page);
    }
    let mut first = start;
    if pages.len() < 2 && cursor < total {
      let offset = cursor - base;
      let mut end = history.page_end(offset);
      if split.is_none() {
        split = Some(base + end);
        end = history.page_end(end);
      }
      let from = history.page_context(offset, end);
      first = first.min(base + from);
      if let Some(live) = live.filter(|page| from == page.offset && end == history.events) {
        pages.push(live.clone());
      } else {
        pages.push(self.journal_page(history, from, end)?);
      }
      cursor = base + end;
    }
    let count = pages.iter().map(|p| p.records.event_count()).sum::<usize>();
    if count == 0 || first.checked_add(count) != Some(cursor) {
      return Err("Invalid history page boundary".into());
    }
    check_size(pages.iter().map(|p| p.records.retained_bytes()).sum())?;
    Ok(PageSelection {
      pages,
      start: first,
      anchor: start,
      has_earlier,
      next: split.filter(|&mid| cursor < total && mid > start && mid < cursor),
    })
  }

  fn provider_page(&mut self, seek: Seek) -> Result<(Bookmark, Arc<SourcePage>), String> {
    let known = self.paging.find(seek)?;
    if let Some(bookmark) = &known
      && let Some(page) = self.paging.active(bookmark.start)
    {
      return Ok((bookmark.clone(), page));
    }
    let end = match (seek, &known) {
      (_, Some(bookmark)) => bookmark.end,
      (Seek::Before(end), None) => end,
      _ => return Err("Unknown history page".into()),
    };
    // Never interpret an untrusted position as a provider byte offset.
    let before = if end == self.snapshot.event_base {
      match &self.input {
        Input::ManagedCodex(live) => Boundary::Native(live.earlier.clone(), None),
        Input::Codex(reader) => Boundary::File(reader.window_boundary().ok_or("Missing history boundary")?),
        _ => return Err("No earlier provider page".into()),
      }
    } else {
      self.paging.find(Seek::At(end))?.ok_or("Unknown history page")?.boundary
    };
    if before.is_start() {
      return Err("Already at the beginning of history".into());
    }
    let (boundary, page) = match before {
      Boundary::Native(Some(cursor), _) => {
        let Input::ManagedCodex(live) = &self.input else {
          return Err("Codex owner changed".into());
        };
        let (history, next, digest) = live.previous(&self.snapshot, &cursor, self.cancel.as_ref())?;
        let page = self.journal_page(&history, 0, history.events)?;
        (Boundary::Native(next, Some(digest)), page)
      }
      Boundary::File(position) => self.file_page(position)?,
      Boundary::Native(None, _) => unreachable!(),
    };
    let start = end
      .checked_sub(page.history.events)
      .filter(|&n| n < end)
      .ok_or("Invalid Codex page length")?;
    let bookmark = Bookmark { start, end, boundary };
    match known {
      Some(previous) if previous != bookmark => return Err("History changed while reopening an earlier page".into()),
      Some(_) => {}
      None => self.paging.insert(&bookmark)?,
    }
    self.paging.remember(start, &page);
    Ok((bookmark, page))
  }

  fn file_page(
    &mut self,
    before: tokn_session_codex::CodexHistoryBoundary,
  ) -> Result<(Boundary, Arc<SourcePage>), String> {
    let Input::Codex(reader) = &mut self.input else {
      return Err("Codex history source changed".into());
    };
    let source = CodexSessionSource::new(Some(self.root.clone()));
    let mut prompts = HISTORY_TURNS;
    // A steer can add another prompt without starting another execution.
    let mut turns = 1usize;
    let (boundary, page) = loop {
      check_cancelled(self.cancel.as_ref())?;
      let mut page = WindowPage::new(&self.snapshot, self.cancel.as_ref(), RecordBatch::default());
      let boundary = reader.read_before_into(&source, before, prompts, turns, &mut page)?;
      let staged = page.staged()?;
      let missing = HISTORY_TURNS.saturating_sub(staged.retained_turns(0));
      if missing == 0 || boundary.is_start() || (boundary.page_limited() && staged.events > 0) {
        break (boundary, page);
      }
      prompts = prompts.saturating_add(missing);
      turns = turns.saturating_mul(2);
    };
    let (history, records) = page.commit()?;
    let page = Arc::new(SourcePage {
      history,
      offset: 0,
      records,
    });
    Ok((Boundary::File(boundary), page))
  }

  fn journal_page(&self, history: &History, offset: usize, end: usize) -> Result<Arc<SourcePage>, String> {
    let mut position = history.record_at_event(offset);
    let until = history.record_at_event(end);
    let mut records = RecordBatch::default();
    while position < until {
      check_cancelled(self.cancel.as_ref())?;
      let rows = history.read_batch_until(position, until)?;
      position += rows.len();
      for (mut row, _, _) in rows {
        row.record.redact_native();
        if self.snapshot.entry.provider == Provider::Codex {
          WindowSource::trim_record(&mut row.record);
        }
        append(&mut records, row.record)?;
      }
    }
    Ok(Arc::new(SourcePage {
      history: history.clone(),
      offset,
      records,
    }))
  }
}

fn append(records: &mut RecordBatch, row: NormalizedRecord) -> Result<(), String> {
  let bytes = encoded_size(&row).map_err(|e| e.to_string())?;
  records.push(row, bytes)?;
  check_size(records.retained_bytes())
}

fn check_size(bytes: usize) -> Result<(), String> {
  if bytes > MAX_RETAINED_WINDOW_BYTES {
    return Err("History window exceeds the retained payload budget".into());
  }
  Ok(())
}
