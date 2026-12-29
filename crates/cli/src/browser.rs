mod composer;
mod reader;
use reader::Reading;

use std::collections::BTreeSet;
use std::io::{self, Stdout};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

use crossterm::event::{
  self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
};
use crossterm::execute;
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use tokn_session_core::Provider as Source;
use tokn_session_core::{SessionHeader, SessionHistoryStatus};
use tokn_session_engine::SessionState;
use tokn_session_render::{display_event, event_type, item_summary, render_event_pretty};
use tokn_session_service::local::LocalSession;
use tokn_session_service::reading::Viewport;
use tokn_session_source::catalog::SessionCatalog;

use crate::session_control::{self, ControlKind, ControlOptions};
use composer::{Composer, ComposerAction};

pub fn resume(
  source: Source,
  session_dir: Option<PathBuf>,
  selector: Option<String>,
  control: &ControlOptions,
) -> Result<(), String> {
  let runtime = crate::reading::runtime()?;
  if let Some(selector) = selector {
    let selection = LocalSession::resolve(source, session_dir, &selector)?;
    let mut reading = Reading::open(&runtime, selection)?;
    let mut terminal = BrowserTerminal::enter()?;
    let result = EventBrowser::new(&reading.window.view).run(&mut terminal.terminal, source, control, &mut reading);
    terminal.leave()?;
    return result;
  }
  let sessions = SessionCatalog::list_session_headers(source, session_dir.clone())?;
  let mut terminal = BrowserTerminal::enter()?;
  let result = SessionBrowser::new(sessions).run(&mut terminal.terminal, source, control, &runtime, session_dir);
  terminal.leave()?;
  result
}

struct BrowserTerminal {
  terminal: Terminal<CrosstermBackend<Stdout>>,
  restored: bool,
}

impl BrowserTerminal {
  fn enter() -> Result<Self, String> {
    enable_raw_mode().map_err(|err| format!("failed to enable raw mode: {err}"))?;
    let mut stdout = io::stdout();
    let terminal = execute!(stdout, EnterAlternateScreen)
      .and_then(|()| {
        if let Err(error) = execute!(stdout, EnableBracketedPaste)
          && error.kind() != io::ErrorKind::Unsupported
        {
          return Err(error);
        }
        Terminal::new(CrosstermBackend::new(stdout))
      })
      .map_err(|error| {
        let _ = execute!(io::stdout(), DisableBracketedPaste);
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
        let _ = disable_raw_mode();
        format!("failed to set up the session terminal: {error}")
      })?;
    Ok(Self {
      terminal,
      restored: false,
    })
  }

  fn leave(&mut self) -> Result<(), String> {
    if self.restored {
      return Ok(());
    }
    let paste = execute!(self.terminal.backend_mut(), DisableBracketedPaste).or_else(|error| {
      if error.kind() == io::ErrorKind::Unsupported {
        Ok(())
      } else {
        Err(error)
      }
    });
    let screen = execute!(self.terminal.backend_mut(), LeaveAlternateScreen);
    let raw_mode = disable_raw_mode();
    self.restored = true;
    paste
      .and(screen)
      .and(raw_mode)
      .map_err(|err| format!("failed to restore the session terminal: {err}"))
  }
}

impl Drop for BrowserTerminal {
  fn drop(&mut self) {
    let _ = self.leave();
  }
}

struct EventBrowser {
  session_id: String,
  rows: Vec<EventRow>,
  selected: usize,
  scroll: usize,
  expanded: BTreeSet<usize>,
}

struct SessionBrowser {
  sessions: Vec<SessionHeader>,
  selected: usize,
  scroll: usize,
}

enum SessionBrowserAction {
  Continue,
  Quit,
  Open(usize),
}

impl SessionBrowser {
  fn new(sessions: Vec<SessionHeader>) -> Self {
    Self {
      sessions,
      selected: 0,
      scroll: 0,
    }
  }

  fn run(
    &mut self,
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    source: Source,
    control: &ControlOptions,
    runtime: &tokio::runtime::Runtime,
    root: Option<PathBuf>,
  ) -> Result<(), String> {
    loop {
      terminal
        .draw(|frame| self.draw(frame))
        .map_err(|err| format!("failed to draw session browser: {err}"))?;

      if !event::poll(Duration::from_millis(200)).map_err(|err| format!("failed to poll events: {err}"))? {
        continue;
      }

      let Event::Key(key) = event::read().map_err(|err| format!("failed to read event: {err}"))? else {
        continue;
      };
      match self.handle_key(key) {
        SessionBrowserAction::Continue => {}
        SessionBrowserAction::Quit => return Ok(()),
        SessionBrowserAction::Open(index) => {
          let selection = LocalSession::selected(source, root.clone(), self.sessions[index].clone())?;
          let mut reading = Reading::open(runtime, selection)?;
          EventBrowser::new(&reading.window.view).run(terminal, source, control, &mut reading)?;
        }
      }
    }
  }

  fn draw(&mut self, frame: &mut ratatui::Frame<'_>) {
    let area = frame.area();
    let chunks = Layout::vertical([Constraint::Length(2), Constraint::Min(1)]).split(area);
    let help = format!(
      "Sessions  {}/{}  j/k move  Enter open  q quit",
      self.selected.saturating_add(1),
      self.sessions.len()
    );
    frame.render_widget(
      Paragraph::new(help).block(Block::default().borders(Borders::BOTTOM)),
      chunks[0],
    );

    let height = chunks[1].height as usize;
    self.keep_selected_visible(height);
    frame.render_widget(Paragraph::new(self.visible_lines(height)), chunks[1]);
  }

  fn handle_key(&mut self, key: KeyEvent) -> SessionBrowserAction {
    match key.code {
      KeyCode::Char('q') | KeyCode::Esc => SessionBrowserAction::Quit,
      KeyCode::Enter => self
        .sessions
        .get(self.selected)
        .map(|_| SessionBrowserAction::Open(self.selected))
        .unwrap_or(SessionBrowserAction::Continue),
      KeyCode::Char('j') | KeyCode::Down => {
        self.select_next();
        SessionBrowserAction::Continue
      }
      KeyCode::Char('k') | KeyCode::Up => {
        self.select_previous();
        SessionBrowserAction::Continue
      }
      KeyCode::Char('g') | KeyCode::Home => {
        self.select_first();
        SessionBrowserAction::Continue
      }
      KeyCode::Char('G') | KeyCode::End => {
        self.select_last();
        SessionBrowserAction::Continue
      }
      KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
        self.page_down();
        SessionBrowserAction::Continue
      }
      KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
        self.page_up();
        SessionBrowserAction::Continue
      }
      _ => SessionBrowserAction::Continue,
    }
  }

  fn select_next(&mut self) {
    if self.selected + 1 < self.sessions.len() {
      self.selected += 1;
    }
  }

  fn select_previous(&mut self) {
    self.selected = self.selected.saturating_sub(1);
  }

  fn select_first(&mut self) {
    self.selected = 0;
  }

  fn select_last(&mut self) {
    if !self.sessions.is_empty() {
      self.selected = self.sessions.len() - 1;
    }
  }

  fn page_down(&mut self) {
    self.selected = (self.selected + 10).min(self.sessions.len().saturating_sub(1));
  }

  fn page_up(&mut self) {
    self.selected = self.selected.saturating_sub(10);
  }

  fn keep_selected_visible(&mut self, height: usize) {
    if height == 0 {
      return;
    }
    if self.selected < self.scroll {
      self.scroll = self.selected;
    }
    if self.selected >= self.scroll + height {
      self.scroll = self.selected.saturating_sub(height - 1);
    }
  }

  fn visible_lines(&self, height: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for index in self.scroll..self.sessions.len() {
      if lines.len() >= height {
        break;
      }
      let session = &self.sessions[index];
      let cursor = if index == self.selected { ">" } else { " " };
      let text = format!(
        "{cursor} {:04} {:<36} {:<25}  {}",
        index + 1,
        truncate(&session.id, 36),
        truncate(
          session
            .updated_at
            .as_deref()
            .or(session.timestamp.as_deref())
            .unwrap_or("-"),
          25
        ),
        session.cwd.as_deref().unwrap_or("-"),
      );
      if index == self.selected {
        lines.push(Line::from(Span::styled(
          text,
          Style::default().add_modifier(Modifier::REVERSED),
        )));
      } else {
        lines.push(Line::from(text));
      }
    }
    lines
  }
}

impl EventBrowser {
  fn new(view: &Viewport) -> Self {
    let mut browser = Self {
      session_id: view.display.reference.id.clone(),
      rows: Vec::new(),
      selected: 0,
      scroll: 0,
      expanded: BTreeSet::new(),
    };
    browser.replace_rows(view, None);
    browser
  }

  fn replace_rows(&mut self, view: &Viewport, target: Option<usize>) {
    self.rows = view
      .display
      .events
      .items()
      .filter_map(|item| {
        let position = view.start + item.position;
        (position >= view.anchor).then(|| EventRow {
          position,
          kind: event_type(item.event()),
          summary: item_summary(&item),
          detail: String::new(),
        })
      })
      .collect();
    let last = self.rows.len().saturating_sub(1);
    self.selected = target
      .map(|p| self.rows.partition_point(|row| row.position < p).min(last))
      .unwrap_or(last);
    self.scroll = self.scroll.min(self.selected);
    self.expanded.clear();
  }

  fn update(&mut self, reading: &mut Reading<'_>) -> Result<(), String> {
    let selected = self
      .rows
      .get(self.selected)
      .filter(|_| self.selected + 1 < self.rows.len())
      .map(|row| row.position);
    let Some(update) = reading.update(selected) else {
      return Ok(());
    };
    if update? {
      self.replace_rows(&reading.window.view, None);
      return Ok(());
    }
    let expanded = self
      .expanded
      .iter()
      .filter_map(|&i| self.rows.get(i).map(|row| row.position))
      .collect::<BTreeSet<_>>();
    self.replace_rows(&reading.window.view, selected);
    for index in 0..self.rows.len() {
      if expanded.contains(&self.rows[index].position) {
        self.load_detail(&reading.window.view, index)?;
        self.expanded.insert(index);
      }
    }
    Ok(())
  }

  fn load_detail(&mut self, view: &Viewport, index: usize) -> Result<(), String> {
    let Some(row) = self.rows.get_mut(index) else {
      return Ok(());
    };
    let local = row.position - view.start;
    let events = &view.display.events;
    let item = events
      .items_from(local)
      .next()
      .filter(|item| item.position == local)
      .ok_or("This item has changed")?;
    let mut inspect = view.display.inspect();
    let mut detail = String::new();
    if let Some(tool) = item.tool {
      for &position in &tool.source_event_indices {
        detail.push_str(&render_event_pretty(inspect.detail_event(position, &events[position])?));
      }
    } else if let Some(compaction) = item.compaction {
      detail = display_event(&tokn_session_core::AgentEvent::Compaction(compaction.event.clone())).detail;
    } else {
      detail = display_event(inspect.detail_event(item.anchor, item.event())?).detail;
    }
    row.detail = detail;
    Ok(())
  }

  fn navigate(&mut self, reading: &mut Reading<'_>, key: KeyEvent) -> Result<bool, String> {
    let up = matches!(key.code, KeyCode::Up | KeyCode::Char('k') | KeyCode::PageUp)
      || (key.code == KeyCode::Char('u') && key.modifiers.contains(KeyModifiers::CONTROL));
    let down = matches!(key.code, KeyCode::Down | KeyCode::Char('j') | KeyCode::PageDown)
      || (key.code == KeyCode::Char('d') && key.modifiers.contains(KeyModifiers::CONTROL));
    if matches!(key.code, KeyCode::End | KeyCode::Char('G')) {
      reading.jump()?;
      self.replace_rows(&reading.window.view, None);
    } else if up && self.selected == 0 && reading.window.view.has_earlier {
      let edge = reading.window.view.anchor;
      reading.earlier()?;
      self.replace_rows(&reading.window.view, Some(edge));
      self.selected = self.rows.partition_point(|row| row.position < edge).saturating_sub(1);
    } else if down && self.selected + 1 >= self.rows.len() && !reading.live() {
      let target = self.rows.last().map(|row| row.position.saturating_add(1));
      reading.later()?;
      self.replace_rows(&reading.window.view, target);
    } else {
      if matches!(key.code, KeyCode::Char('l' | 'z' | ' ') | KeyCode::Enter)
        && self.rows.get(self.selected).is_some_and(|row| row.detail.is_empty())
      {
        self.load_detail(&reading.window.view, self.selected)?;
      }
      return Ok(self.handle_key(key));
    }
    Ok(false)
  }

  fn run(
    &mut self,
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    source: Source,
    control: &ControlOptions,
    reading: &mut Reading<'_>,
  ) -> Result<(), String> {
    let mut composer: Option<Composer> = None;
    let mut pending: Option<(Receiver<Result<String, String>>, Composer)> = None;
    let mut status = String::new();
    loop {
      if let Err(error) = self.update(reading) {
        status = error
      }
      let reply = match pending.as_ref().map(|(receiver, _)| receiver.try_recv()) {
        Some(Ok(reply)) => Some(reply),
        Some(Err(TryRecvError::Disconnected)) => Some(Err("Could not confirm the session action".into())),
        _ => None,
      };
      if let Some(reply) = reply
        && let Some((_, draft)) = pending.take()
      {
        status = match reply {
          Ok(message) => match reading.refresh() {
            Ok(()) => message,
            Err(error) => format!("{message}. Could not refresh history: {error}"),
          },
          Err(error) => {
            composer = Some(draft);
            error
          }
        };
      }
      terminal
        .draw(|frame| {
          if let Some(composer) = &composer {
            composer.draw(frame, &status);
          } else {
            self.draw(frame, source, &status, reading.live());
          }
        })
        .map_err(|err| format!("failed to draw browser: {err}"))?;

      if !event::poll(Duration::from_millis(200)).map_err(|err| format!("failed to poll events: {err}"))? {
        continue;
      }

      let event = event::read().map_err(|err| format!("failed to read event: {err}"))?;
      if let Some(draft) = &mut composer {
        match draft.handle(event) {
          ComposerAction::Continue => {}
          ComposerAction::Cancel => {
            composer = None;
            status.clear();
          }
          ComposerAction::Submit => {
            let (target, text) = draft.submission();
            if let Err(error) = session_control::validate_text(&text) {
              status = error;
              continue;
            }
            let reference = reading.tail.display.reference.clone();
            let control = control.clone();
            let (sender, receiver) = mpsc::channel();
            match std::thread::Builder::new().spawn(move || {
              let _ = sender.send(session_control::submit(source, &reference, &control, target, text));
            }) {
              Ok(_) => {
                pending = composer.take().map(|draft| (receiver, draft));
                status = "Waiting for the native runtime…".into();
              }
              Err(error) => status = format!("Could not send the session action: {error}"),
            }
          }
        }
        continue;
      }
      let Event::Key(key) = event else { continue };
      if key.kind == KeyEventKind::Release {
        continue;
      }
      if pending.is_some() && key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
        return Err("Interrupted while waiting for the agent. Check the session before retrying.".into());
      }
      if pending.is_some() && matches!(key.code, KeyCode::Char('q' | 's' | 'e' | 'r') | KeyCode::Esc) {
        continue;
      }
      let kind = match key.code {
        KeyCode::Char('s') => ControlKind::Steer,
        KeyCode::Char('e') => ControlKind::Edit,
        KeyCode::Char('r') => {
          status = match reading.refresh() {
            Ok(()) => {
              self.replace_rows(&reading.window.view, None);
              String::new()
            }
            Err(error) => error,
          };
          continue;
        }
        _ => {
          match self.navigate(reading, key) {
            Ok(true) => return Ok(()),
            Ok(false) => status.clear(),
            Err(error) => status = error,
          }
          continue;
        }
      };
      let prepared = kind
        .ensure_supported(source)
        .and_then(|()| kind.prepare(&reading.control_state()?));
      match prepared {
        Ok((target, text)) => {
          composer = Some(Composer::new(kind, target, text));
          status.clear();
        }
        Err(error) => status = error,
      }
    }
  }

  fn draw(&mut self, frame: &mut ratatui::Frame<'_>, source: Source, status: &str, live: bool) {
    let area = frame.area();
    let chunks = Layout::vertical([Constraint::Length(2), Constraint::Min(1), Constraint::Length(1)]).split(area);
    let help = format!(
      "Session {}  {}  {}/{}  j/k move  G latest  Enter toggle  z solo  C collapse all  q quit",
      self.session_id,
      if live { "latest" } else { "history" },
      self.selected.saturating_add(1),
      self.rows.len()
    );
    frame.render_widget(
      Paragraph::new(help).block(Block::default().borders(Borders::BOTTOM)),
      chunks[0],
    );

    let height = chunks[1].height as usize;
    self.keep_selected_visible(height);
    let lines = self.visible_lines(height);
    frame.render_widget(Paragraph::new(lines), chunks[1]);
    let controls = if status.is_empty() {
      match source {
        Source::Codex => "s steer  r refresh",
        Source::ZCode => "e edit last message  r refresh",
        _ => "r refresh",
      }
      .into()
    } else {
      composer::display_text(status)
    };
    frame.render_widget(Paragraph::new(controls), chunks[2]);
  }

  fn handle_key(&mut self, key: KeyEvent) -> bool {
    match key.code {
      KeyCode::Char('q') | KeyCode::Esc => return true,
      KeyCode::Char('j') | KeyCode::Down => self.select_next(),
      KeyCode::Char('k') | KeyCode::Up => self.select_previous(),
      KeyCode::Char('g') | KeyCode::Home => self.select_first(),
      KeyCode::Char('G') | KeyCode::End => self.select_last(),
      KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => self.page_down(),
      KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => self.page_up(),
      KeyCode::PageUp => self.page_up(),
      KeyCode::PageDown => self.page_down(),
      KeyCode::Char('h') => self.collapse_selected(),
      KeyCode::Char('l') => self.expand_selected(),
      KeyCode::Char('z') => self.solo_selected(),
      KeyCode::Char('C') => self.expanded.clear(),
      KeyCode::Enter | KeyCode::Char(' ') => self.toggle_selected(),
      _ => {}
    }
    false
  }

  fn select_next(&mut self) {
    if self.selected + 1 < self.rows.len() {
      self.selected += 1;
    }
  }

  fn select_previous(&mut self) {
    self.selected = self.selected.saturating_sub(1);
  }

  fn select_first(&mut self) {
    self.selected = 0;
  }

  fn select_last(&mut self) {
    if !self.rows.is_empty() {
      self.selected = self.rows.len() - 1;
    }
  }

  fn page_down(&mut self) {
    self.selected = (self.selected + 10).min(self.rows.len().saturating_sub(1));
  }

  fn page_up(&mut self) {
    self.selected = self.selected.saturating_sub(10);
  }

  fn collapse_selected(&mut self) {
    self.expanded.remove(&self.selected);
  }

  fn expand_selected(&mut self) {
    self.expanded.insert(self.selected);
  }

  fn toggle_selected(&mut self) {
    if !self.expanded.remove(&self.selected) {
      self.expanded.insert(self.selected);
    }
  }

  fn solo_selected(&mut self) {
    self.expanded.clear();
    self.expanded.insert(self.selected);
  }

  fn keep_selected_visible(&mut self, height: usize) {
    if height == 0 {
      return;
    }
    if self.selected < self.scroll {
      self.scroll = self.selected;
    }
    while self.selected_header_offset() >= height && self.scroll < self.selected {
      self.scroll += 1;
    }
  }

  fn selected_header_offset(&self) -> usize {
    (self.scroll..self.selected).map(|index| self.row_height(index)).sum()
  }

  fn row_height(&self, index: usize) -> usize {
    let detail_lines = if self.expanded.contains(&index) {
      self.rows[index].detail_line_count()
    } else {
      0
    };
    1 + detail_lines
  }

  fn visible_lines(&self, height: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for index in self.scroll..self.rows.len() {
      if lines.len() >= height {
        break;
      }
      let row = &self.rows[index];
      let selected = index == self.selected;
      let expanded = self.expanded.contains(&index);
      lines.push(row.header_line(index, selected, expanded));
      if expanded {
        for detail in row.detail_lines() {
          if lines.len() >= height {
            break;
          }
          lines.push(detail);
        }
      }
    }
    lines
  }
}

#[derive(PartialEq)]
struct EventRow {
  position: usize,
  kind: &'static str,
  summary: String,
  detail: String,
}

impl EventRow {
  fn header_line(&self, index: usize, selected: bool, expanded: bool) -> Line<'static> {
    let cursor = if selected { ">" } else { " " };
    let fold = if expanded { "-" } else { "+" };
    let text = format!("{cursor} {:04} {fold} {:<9} {}", index + 1, self.kind, self.summary);
    if selected {
      Line::from(Span::styled(text, Style::default().add_modifier(Modifier::REVERSED)))
    } else {
      Line::from(text)
    }
  }

  fn detail_lines(&self) -> Vec<Line<'static>> {
    self
      .detail
      .trim_matches('\n')
      .lines()
      .map(|line| Line::from(format!("      {line}")))
      .collect()
  }

  fn detail_line_count(&self) -> usize {
    self.detail.trim_matches('\n').lines().count()
  }
}

fn ensure_browsable_history(session: &SessionState) -> Result<(), String> {
  if session.history_status == SessionHistoryStatus::SubagentBodyUnavailable {
    return Err(format!(
      "subagent session `{}` body is unavailable because no trigger-turn boundary was recorded",
      session.reference.id
    ));
  }
  Ok(())
}

fn truncate(value: &str, max: usize) -> String {
  let mut output = String::new();
  for character in value.chars().take(max) {
    output.push(character);
  }
  output
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::path::PathBuf;
  use tokn_session_core::SessionRef;

  #[test]
  fn terminal_reader_pages_both_ways_and_keeps_following_while_detached() {
    use std::{fs::File, io::Write, time::Instant};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let mut file = File::create(&path).unwrap();
    writeln!(
      file,
      r#"{{"type":"session","id":"sample","cwd":".","timestamp":"2026-01-01"}}"#
    )
    .unwrap();
    let prompt = |f: &mut File, index| {
      writeln!(
        f,
        r#"{{"type":"message","id":"m{index}","message":{{"role":"user","content":"prompt {index}"}}}}"#
      )
      .unwrap()
    };
    for n in 0..16 {
      prompt(&mut file, n);
    }
    let runtime = crate::reading::runtime().unwrap();
    let selection = LocalSession::resolve(Source::Pi, Some(dir.path().into()), "sample").unwrap();
    let mut reading = Reading::open(&runtime, selection).unwrap();
    let mut browser = EventBrowser::new(&reading.window.view);
    let at = |browser: &EventBrowser| browser.rows[browser.selected].summary.clone();
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    assert!(at(&browser).contains("prompt 15"));
    for expected in (0..15).rev() {
      browser.navigate(&mut reading, key(KeyCode::Up)).unwrap();
      assert!(at(&browser).contains(&format!("prompt {expected}")), "{}", at(&browser));
    }
    assert!(!reading.live());
    let pinned = reading.window.view.display.clone();
    prompt(&mut file, 16);
    let deadline = Instant::now() + Duration::from_secs(6);
    while !reading
      .tail
      .display
      .events
      .iter()
      .any(|e| matches!(e,tokn_session_core::AgentEvent::Message(m) if m.text=="prompt 16"))
    {
      assert!(Instant::now() < deadline, "tail did not advance");
      browser.update(&mut reading).unwrap();
      std::thread::sleep(Duration::from_millis(10));
    }
    assert!(std::sync::Arc::ptr_eq(&pinned, &reading.window.view.display));
    for expected in 1..=16 {
      browser.navigate(&mut reading, key(KeyCode::Down)).unwrap();
      assert!(at(&browser).contains(&format!("prompt {expected}")), "{}", at(&browser));
    }
    browser.navigate(&mut reading, key(KeyCode::End)).unwrap();
    assert!(reading.live());
    assert!(at(&browser).contains("prompt 16"));

    // A burst can evict the selected row from the live tail before the
    // terminal has a chance to draw the next frame.
    browser.navigate(&mut reading, key(KeyCode::Up)).unwrap();
    browser.navigate(&mut reading, key(KeyCode::Enter)).unwrap();
    assert!(browser.expanded.contains(&browser.selected));
    assert!(at(&browser).contains("prompt 15"));
    for n in 17..=27 {
      prompt(&mut file, n);
    }
    let deadline = Instant::now() + Duration::from_secs(6);
    while !reading
      .tail
      .display
      .events
      .iter()
      .any(|e| matches!(e,tokn_session_core::AgentEvent::Message(m) if m.text=="prompt 27"))
    {
      assert!(Instant::now() < deadline, "tail did not advance");
      browser.update(&mut reading).unwrap();
      std::thread::sleep(Duration::from_millis(10));
    }
    assert!(at(&browser).contains("prompt 15"));
    assert!(browser.expanded.contains(&browser.selected));
    for expected in 16..=27 {
      browser.navigate(&mut reading, key(KeyCode::Down)).unwrap();
      assert!(at(&browser).contains(&format!("prompt {expected}")), "{}", at(&browser));
    }
  }

  #[test]
  fn keep_selected_visible_accounts_for_expanded_rows() {
    let mut browser = EventBrowser {
      session_id: "session".to_string(),
      rows: vec![
        test_row("row 1", "one\ntwo\nthree\nfour\nfive"),
        test_row("row 2", ""),
        test_row("row 3", ""),
      ],
      selected: 2,
      scroll: 0,
      expanded: BTreeSet::from([0]),
    };

    browser.keep_selected_visible(3);

    assert_eq!(browser.scroll, 1);
    assert!(browser.selected_header_offset() < 3);
  }

  #[test]
  fn unavailable_subagent_history_is_not_browsed_as_an_empty_session() {
    let session = SessionState {
      reference: SessionRef {
        model_baseline: None,
        id: "child".to_string(),
        parent_session_id: Some("parent".to_string()),
        agent_path: None,
        agent_nickname: None,
        agent_role: None,
        title: None,
        preview: None,
        path: PathBuf::from("child.jsonl"),
        cwd: None,
        timestamp: None,
        message_count: 0,
      },
      events: Default::default(),
      history_status: SessionHistoryStatus::SubagentBodyUnavailable,
    };

    assert_eq!(
      ensure_browsable_history(&session).expect_err("unavailable body should be rejected"),
      "subagent session `child` body is unavailable because no trigger-turn boundary was recorded"
    );
  }

  fn test_row(summary: &str, detail: &str) -> EventRow {
    EventRow {
      position: 0,
      kind: "test",
      summary: summary.to_string(),
      detail: detail.to_string(),
    }
  }
}
