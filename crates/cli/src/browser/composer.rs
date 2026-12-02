use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{
  Frame,
  layout::{Constraint, Layout},
  style::{Modifier, Style},
  text::{Line, Span},
  widgets::{Block, Borders, Paragraph},
};
use uuid::Uuid;

use crate::session_control::{ControlKind, ControlTarget};

pub(super) struct Composer {
  kind: ControlKind,
  target: ControlTarget,
  text: String,
  cursor: usize,
  request_id: Option<Uuid>,
}

pub(super) enum ComposerAction {
  Continue,
  Submit,
  Cancel,
}

impl Composer {
  pub(super) fn new(kind: ControlKind, target: ControlTarget, text: String) -> Self {
    let cursor = text.len();
    Self {
      kind,
      target,
      text,
      cursor,
      request_id: None,
    }
  }

  pub(super) fn handle(&mut self, event: Event) -> ComposerAction {
    match event {
      Event::Key(key) if key.kind != KeyEventKind::Release => self.key(key),
      Event::Paste(text) => {
        let text: String = text
          .replace("\r\n", "\n")
          .replace('\r', "\n")
          .chars()
          .filter(|character| matches!(character, '\n' | '\t') || !character.is_control())
          .collect();
        if !text.is_empty() {
          self.text.insert_str(self.cursor, &text);
          self.cursor += text.len();
          self.request_id = None;
        }
        ComposerAction::Continue
      }
      _ => ComposerAction::Continue,
    }
  }

  fn key(&mut self, key: KeyEvent) -> ComposerAction {
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('s') {
      return ComposerAction::Submit;
    }
    match key.code {
      KeyCode::Esc => return ComposerAction::Cancel,
      KeyCode::Char(character) if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
        self.insert(character);
      }
      KeyCode::Enter => self.insert('\n'),
      KeyCode::Left => self.cursor = self.previous_column(),
      KeyCode::Right => self.cursor = self.next_column(),
      KeyCode::Home => self.cursor = self.text[..self.cursor].rfind('\n').map_or(0, |position| position + 1),
      KeyCode::End => {
        self.cursor += self.text[self.cursor..]
          .find('\n')
          .unwrap_or(self.text.len() - self.cursor)
      }
      KeyCode::Backspace => {
        let previous = self.previous_column();
        if previous < self.cursor {
          self.text.replace_range(previous..self.cursor, "");
          self.cursor = previous;
          self.request_id = None;
        }
      }
      KeyCode::Delete => {
        let next = self.next_column();
        if next > self.cursor {
          self.text.replace_range(self.cursor..next, "");
          self.request_id = None;
        }
      }
      _ => {}
    }
    ComposerAction::Continue
  }

  fn insert(&mut self, character: char) {
    self.text.insert(self.cursor, character);
    self.cursor += character.len_utf8();
    self.request_id = None;
  }

  fn previous_column(&self) -> usize {
    self.text[..self.cursor]
      .char_indices()
      .next_back()
      .map_or(0, |(offset, _)| offset)
  }

  fn next_column(&self) -> usize {
    self.cursor + self.text[self.cursor..].chars().next().map_or(0, char::len_utf8)
  }

  pub(super) fn submission(&mut self) -> (Uuid, ControlTarget, String) {
    let request_id = *self.request_id.get_or_insert_with(Uuid::new_v4);
    (request_id, self.target.clone(), self.text.clone())
  }

  pub(super) fn draw(&self, frame: &mut Frame<'_>, status: &str) {
    let area = Layout::vertical([Constraint::Length(2), Constraint::Min(1), Constraint::Length(1)]).split(frame.area());
    frame.render_widget(
      Paragraph::new(format!(
        "{}  Ctrl+S submit  Enter newline  Esc cancel",
        self.kind.label()
      ))
      .block(Block::default().borders(Borders::BOTTOM)),
      area[0],
    );
    let before = &self.text[..self.cursor];
    let after = &self.text[self.cursor..];
    let (previous, current_start) = before
      .rsplit_once('\n')
      .map_or((None, before), |(previous, current)| (Some(previous), current));
    let (current_end, following) = after
      .split_once('\n')
      .map_or((after, None), |(current, following)| (current, Some(following)));
    let current_start = Span::raw(display_text(current_start));
    let column = current_start.width();
    let next_character_bytes = current_end.chars().next().map_or(0, char::len_utf8);
    let (under_cursor, rest) = current_end.split_at(next_character_bytes);
    let current = Line::from(vec![
      current_start,
      Span::styled(
        if under_cursor.is_empty() {
          " ".to_owned()
        } else {
          display_text(under_cursor)
        },
        Style::default().add_modifier(Modifier::REVERSED),
      ),
      Span::raw(display_text(rest)),
    ]);
    let mut lines = Vec::new();
    if let Some(previous) = previous {
      lines.extend(previous.split('\n').map(|line| Line::raw(display_text(line))));
    }
    let row = lines.len();
    lines.push(current);
    if let Some(following) = following {
      lines.extend(following.split('\n').map(|line| Line::raw(display_text(line))));
    }
    let visible_rows = usize::from(area[1].height.saturating_sub(1));
    let visible_columns = usize::from(area[1].width.saturating_sub(2));
    let scroll_to =
      |position: usize, visible: usize| u16::try_from(position.saturating_sub(visible)).unwrap_or(u16::MAX);
    frame.render_widget(
      Paragraph::new(lines).scroll((scroll_to(row, visible_rows), scroll_to(column, visible_columns))),
      area[1],
    );
    frame.render_widget(Paragraph::new(display_text(status)), area[2]);
  }
}

pub(super) fn display_text(text: &str) -> String {
  text
    .chars()
    .map(|character| if character.is_control() { ' ' } else { character })
    .collect()
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn editor_changes_multiline_unicode_without_changing_the_fence() {
    let mut composer = Composer::new(
      ControlKind::Edit,
      ControlTarget::LastMessage("initial-user".into()),
      "original\né".into(),
    );
    assert!(matches!(
      composer.handle(Event::Key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE))),
      ComposerAction::Continue
    ));
    assert!(matches!(
      composer.handle(Event::Paste("🌱\r\nline".into())),
      ComposerAction::Continue
    ));
    assert!(matches!(
      composer.handle(Event::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL))),
      ComposerAction::Submit
    ));
    let (request_id, target, text) = composer.submission();
    assert_eq!(text, "original\n🌱\nline");
    assert!(matches!(target, ControlTarget::LastMessage(id) if id == "initial-user"));
    assert_eq!(composer.submission().0, request_id);
    composer.handle(Event::Key(KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE)));
    assert_ne!(composer.submission().0, request_id);
    assert!(matches!(
      composer.handle(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))),
      ComposerAction::Cancel
    ));
  }
}
