//! History cursors and item addresses use absolute positions scoped to the
//! source generation. The same address works in any overlapping window.
use crate::protocol::WindowSeek;
use tokn_session_source::identity::{hex_decode, hex_encode};

pub fn encode_event_key(index: usize) -> String {
  format!("event.v1.{index:x}")
}

pub fn decode_event_key(key: &str) -> Result<usize, String> {
  decode_cursor(key, "event.v1.")
}

/// A synthetic trajectory identity is intentionally distinct from the stable
/// source-event identity. Its numeric payload is the first source position of
/// the collapsed run, which remains stable when more work is appended.
pub fn encode_trajectory_key(start: usize) -> String {
  format!("trajectory.v1.{start:x}")
}

pub fn decode_trajectory_key(key: &str) -> Result<usize, String> {
  decode_cursor(key, "trajectory.v1.")
}

pub fn decode_cursor(cursor: &str, prefix: &str) -> Result<usize, String> {
  let encoded = cursor
    .strip_prefix(prefix)
    .filter(|value| !value.is_empty())
    .ok_or_else(|| "invalid pagination cursor".to_string())?;
  usize::from_str_radix(encoded, 16).map_err(|_| "invalid pagination cursor".to_string())
}

pub fn history_seek(cursor: &str, generation: &str) -> Result<WindowSeek, String> {
  match cursor.strip_prefix("at.").or_else(|| cursor.strip_prefix("next.")) {
    Some(cursor) => Ok(WindowSeek::At(decode_history_cursor(cursor, Some(generation))?)),
    None => Ok(WindowSeek::Before(decode_history_cursor(cursor, Some(generation))?)),
  }
}
pub fn history_cursor_at(position: usize, generation: Option<&str>) -> String {
  WindowIdentity::new(position, generation).history_cursor(0)
}

pub fn parse_history_cursor(cursor: &str) -> Result<(Vec<u8>, usize), String> {
  let (encoded, start) = cursor
    .strip_prefix("history.v1.")
    .and_then(|value| value.split_once('.'))
    .ok_or("Invalid history cursor")?;
  let position = usize::from_str_radix(start, 16).map_err(|_| "Invalid history position".to_owned())?;
  Ok((hex_decode(encoded)?, position))
}

pub fn decode_history_cursor(cursor: &str, generation: Option<&str>) -> Result<usize, String> {
  let (encoded, start) = parse_history_cursor(cursor)?;
  if encoded != generation.unwrap_or("").as_bytes() {
    return Err("History changed; refresh before loading earlier turns".into());
  }
  Ok(start)
}

#[derive(Clone, Default)]
pub struct WindowIdentity {
  pub event_offset: usize,
  generation_hex: Option<String>,
}

impl WindowIdentity {
  pub fn new(event_offset: usize, generation: Option<&str>) -> Self {
    Self {
      event_offset,
      generation_hex: generation.map(|id| hex_encode(id.as_bytes())),
    }
  }

  pub fn history_cursor(&self, start: usize) -> String {
    format!(
      "history.v1.{}.{:x}",
      self.generation_hex.as_deref().unwrap_or(""),
      self.event_offset + start
    )
  }

  pub fn at_cursor(&self, start: usize) -> String {
    format!("at.{}", self.history_cursor(start))
  }

  pub fn event_key(&self, index: usize) -> String {
    let position = self.event_offset.checked_add(index).expect("valid source position");
    match &self.generation_hex {
      Some(generation) => format!("window.v1.{generation}.event.v1.{position:x}"),
      None => encode_event_key(position),
    }
  }

  fn unscoped<'a>(&self, key: &'a str) -> Result<&'a str, String> {
    if let Some(rest) = key.strip_prefix("window.v1.") {
      let (generation, key) = rest.split_once('.').ok_or("Invalid window identity")?;
      if !self
        .generation_hex
        .as_ref()
        .is_some_and(|expected| expected.eq_ignore_ascii_case(generation))
      {
        return Err("History changed; reload the session before opening this item".into());
      }
      Ok(key)
    } else if self.generation_hex.is_some() {
      Err("Missing history generation".into())
    } else {
      Ok(key)
    }
  }

  /// Only locally generated identities enter this function.
  pub fn key(&self, key: &str) -> String {
    if key.starts_with("event.v1.") {
      return self.event_key(decode_event_key(key).expect("valid source position"));
    }
    let key = translate_key(key, |index| index.checked_add(self.event_offset)).expect("valid source position");
    match &self.generation_hex {
      Some(generation) => format!("window.v1.{generation}.{key}"),
      None => key,
    }
  }

  pub fn local_key(&self, key: &str) -> Result<String, String> {
    translate_key(self.unscoped(key)?, |index| index.checked_sub(self.event_offset))
  }

  pub fn slot_key(&self, key: &str) -> Option<String> {
    self.generation_hex.as_ref()?;
    Some(translate_key(key, |index| index.checked_add(self.event_offset)).expect("valid source position"))
  }
}
fn translate_key(key: &str, position: impl Fn(usize) -> Option<usize>) -> Result<String, String> {
  let translate = |value| position(value).ok_or_else(|| "Item is outside the retained history".to_string());
  if key.starts_with("event.v1.") {
    Ok(encode_event_key(translate(decode_event_key(key)?)?))
  } else if key.starts_with("trajectory.v1.") {
    Ok(encode_trajectory_key(translate(decode_trajectory_key(key)?)?))
  } else {
    Err("Invalid history item identity".into())
  }
}
