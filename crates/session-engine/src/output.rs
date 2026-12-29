//! One bounded, transient observation window. A prompt change replaces
//! its preview. This fold can never append to the persisted transcript.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use tokn_session_core::OutputDelta;

pub const MAX_BYTES: usize = 64 * 1024;
pub const MAX_PARTS: usize = 64;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct SessionLiveOutput {
  /// Host request identity for this observation window, not native causality.
  pub prompt_id: String,
  pub parts: Vec<SessionLiveOutputPart>,
  pub truncated: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SessionLiveOutputPart {
  pub kind: SessionLiveOutputKind,
  pub text: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub status: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionLiveOutputKind {
  Text,
  Reasoning,
  Tool,
}

#[derive(Default)]
pub struct LiveOutput {
  output: SessionLiveOutput,
  tools: BTreeMap<String, usize>,
  bytes: usize,
}

impl LiveOutput {
  pub fn preview(&self) -> Option<&SessionLiveOutput> {
    (!self.output.parts.is_empty()).then_some(&self.output)
  }

  pub fn observe(&mut self, prompt_id: &str, delta: OutputDelta<'_>) {
    if self.output.prompt_id != prompt_id {
      *self = Self::default();
      self.output.prompt_id = prompt_id.into();
    }
    match delta {
      OutputDelta::Text(text) => self.append(SessionLiveOutputKind::Text, text),
      OutputDelta::Reasoning(text) => self.append(SessionLiveOutputKind::Reasoning, text),
      OutputDelta::Tool { id, title, status } => {
        let part = if let Some(&index) = self.tools.get(id) {
          &mut self.output.parts[index]
        } else {
          if self.output.parts.len() >= MAX_PARTS {
            self.output.truncated = true;
            return;
          }
          let index = self.output.parts.len();
          self.tools.insert(id.into(), index);
          self.output.parts.push(SessionLiveOutputPart {
            kind: SessionLiveOutputKind::Tool,
            text: "Tool call".into(),
            status: None,
          });
          &mut self.output.parts[index]
        };
        if let Some(title) = title {
          part.text = bounded_text(title, 256);
        }
        if let Some(status) = status {
          part.status = Some(status.into());
        }
      }
    }
  }

  fn append(&mut self, kind: SessionLiveOutputKind, fragment: &str) {
    if self.output.parts.last().is_none_or(|part| part.kind != kind) {
      if self.output.parts.len() >= MAX_PARTS {
        self.output.truncated = true;
        return;
      }
      self.output.parts.push(SessionLiveOutputPart {
        kind,
        text: String::new(),
        status: None,
      });
    }
    let text = bounded_text(fragment, MAX_BYTES.saturating_sub(self.bytes));
    self.output.truncated |= text.len() < fragment.len();
    self.bytes += text.len();
    self.output.parts.last_mut().unwrap().text.push_str(&text);
  }
}

fn bounded_text(value: &str, budget: usize) -> String {
  let mut result = String::new();
  for character in value
    .chars()
    .filter(|character| !character.is_control() || matches!(character, '\n' | '\r' | '\t'))
  {
    if result.len() + character.len_utf8() > budget {
      break;
    }
    result.push(character);
  }
  result
}
