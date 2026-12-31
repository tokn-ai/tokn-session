//! Bounded activity and attention for both live sessions and background indexing.
use crate::{QuestionAttention, Questions};
use sha2::{Digest, Sha256};
use tokn_session_core::{
  AgentEvent, LifecycleScope, MessageDelivery, MessageEvent, Phase, Provider, Role, ToolRecordKind,
};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SessionPresentation {
  pub title: Option<String>,
  pub preview: Option<String>,
  /// Compact latest-assistant JSON; JSON null clears a known message, while
  /// SQL NULL denotes an unknown projection. Limited to 4096 characters.
  pub latest_message: Option<String>,
}

/// Only the first nonempty display line survives streaming. Whitespace and
/// line boundaries can cross chunks; no complete message text is retained.
#[derive(Clone, Default)]
struct AssistantLine {
  text: String,
  chars: usize,
  pending_space: bool,
  complete: bool,
}

impl AssistantLine {
  fn append(&mut self, fragment: &str) {
    if self.complete {
      return;
    }
    for character in fragment.chars() {
      if character == '\n' {
        if !self.text.is_empty() {
          self.complete = true;
          break;
        }
        self.pending_space = false;
      } else if character.is_whitespace() {
        self.pending_space = !self.text.is_empty();
      } else {
        if self.pending_space && self.chars < 240 {
          self.text.push(' ');
          self.chars += 1;
        }
        self.pending_space = false;
        if self.chars < 240 {
          self.text.push(character);
          self.chars += 1;
        }
        if self.chars == 240 {
          self.complete = true;
          break;
        }
      }
    }
  }

  fn preview(&self) -> Option<&str> {
    (!self.text.is_empty()).then_some(self.text.as_str())
  }
}

#[derive(Clone, PartialEq, Eq)]
struct StreamIdentity {
  provider: Provider,
  session_id: Option<[u8; 32]>,
  message_id: Option<[u8; 32]>,
  parent_id: Option<[u8; 32]>,
}

impl From<&MessageEvent> for StreamIdentity {
  fn from(message: &MessageEvent) -> Self {
    // Background indexing must stay bounded even for unbounded provider IDs.
    let digest = |id: &Option<String>| id.as_ref().map(|value| Sha256::digest(value.as_bytes()).into());
    Self {
      provider: message.provider,
      session_id: digest(&message.session_id),
      message_id: digest(&message.message_id),
      parent_id: digest(&message.parent_id),
    }
  }
}

#[derive(Clone)]
struct AssistantStream {
  identity: StreamIdentity,
  delivery: MessageDelivery,
  line: AssistantLine,
}

#[derive(Clone)]
pub struct Activity {
  pub final_count: u64,
  pub running: bool,
  active_turn: Option<[u8; 32]>,
  last_final_id: Option<[u8; 32]>,
  assistant_stream: Option<AssistantStream>,
  pub presentation: SessionPresentation,
  questions: Questions,
  pub question_attention: QuestionAttention,
}

impl Default for Activity {
  fn default() -> Self {
    Self {
      final_count: 0,
      running: false,
      active_turn: None,
      last_final_id: None,
      assistant_stream: None,
      presentation: SessionPresentation {
        latest_message: Some("null".into()),
        ..Default::default()
      },
      questions: Default::default(),
      question_attention: Default::default(),
    }
  }
}

impl Activity {
  pub fn questions(&self) -> &Questions {
    &self.questions
  }

  pub fn has_active_turn(&self) -> bool {
    self.active_turn.is_some()
  }

  pub fn is_active_turn(&self, id: &str) -> bool {
    self.active_turn == Some(Sha256::digest(id.as_bytes()).into())
  }

  pub fn streaming_first_line(&self) -> Option<&str> {
    self.assistant_stream.as_ref().map(|stream| stream.line.text.as_str())
  }

  pub fn observe(&mut self, event: &AgentEvent) {
    self.observe_at(event, 0);
  }

  /// Streaming sources can derive a fallback from the first visible prompt.
  /// Callers with authoritative catalog fields use `observe` even when the
  /// provider explicitly clears a preview.
  pub fn observe_with_prompt_preview(&mut self, event: &AgentEvent) {
    if self.presentation.preview.is_none()
      && let AgentEvent::Message(message) = event
      && message.role == Role::User
      && !event.is_hidden()
    {
      self.presentation.preview = Some(message.text.chars().take(240).collect());
    }
    self.observe(event);
  }

  pub fn observe_at(&mut self, event: &AgentEvent, position: usize) {
    // A goal snapshot is independent of an identified message in the
    // same session. Other intervening records still end an open fragment.
    let previous = self.assistant_stream.take();
    if event.is_hidden() {
      return;
    }
    let response_cancelled = event.is_response_cancelled();
    if let AgentEvent::Message(message) = event
      && message.role == Role::Assistant
    {
      self.observe_assistant(message, previous);
    } else if let AgentEvent::GoalUpdated(goal) = event
      && let Some(session) = &goal.session_id
    {
      let id: [u8; 32] = Sha256::digest(session.as_bytes()).into();
      self.assistant_stream = previous.filter(|stream| {
        stream.identity.message_id.is_some()
          && stream.identity.provider == goal.provider
          && stream.identity.session_id == Some(id)
      });
    }
    self.questions.observe(event, position);
    self.question_attention = self.questions.summary();
    match event {
      AgentEvent::Lifecycle(l) if matches!(l.scope, LifecycleScope::Turn) => {
        let identity: [u8; 32] = Sha256::digest(l.turn_id.as_bytes()).into();
        if l.phase == Phase::Started {
          // Some providers reuse item IDs in different turns. Only suppress
          // repeated parts of the same answer within its turn.
          if self.active_turn != Some(identity) {
            self.last_final_id = None;
          }
          self.active_turn = Some(identity);
          self.running = true;
        } else if l.phase == Phase::Finished && self.active_turn.is_none_or(|id| id == identity) {
          self.running = false;
          self.active_turn = None;
          self.assistant_stream = None;
        }
      }
      AgentEvent::Message(m) if event.is_final_reply() => {
        let identity: Option<[u8; 32]> = m.message_id.as_ref().map(|id| Sha256::digest(id.as_bytes()).into());
        if identity.is_none() || identity != self.last_final_id {
          self.final_count = self.final_count.saturating_add(1);
        }
        self.last_final_id = identity;
        self.running = false;
        self.active_turn = None;
      }
      // Providers without turn lifecycle records can still expose active work.
      AgentEvent::ToolCall(t) if matches!(t.record_kind, ToolRecordKind::Invocation | ToolRecordKind::Progress) => {
        self.running = true
      }
      AgentEvent::Reasoning(_) => self.running = true,
      _ if response_cancelled => {
        self.running = false;
        self.active_turn = None;
      }
      AgentEvent::Error(_) => {
        self.running = false;
        self.active_turn = None;
      }
      AgentEvent::Message(m)
        if m.role == Role::Assistant && m.delivery == MessageDelivery::Final && m.phase != Phase::Finished =>
      {
        self.running = true
      }
      AgentEvent::Message(m) if m.role == Role::Assistant && m.delivery == MessageDelivery::Commentary => {
        self.running = true
      }
      _ => {}
    }
  }

  fn observe_assistant(&mut self, message: &MessageEvent, previous: Option<AssistantStream>) {
    let append = message.text_update == tokn_session_core::TextUpdate::Append;
    let open = crate::items::opens_stream(message.phase, message.text_update);
    let identity = (message.images.is_empty() && (open || append)).then(|| StreamIdentity::from(message));
    let mut delivery = message.delivery;
    let mut line = AssistantLine::default();
    if append
      && let Some(previous) = previous
      && Some(&previous.identity) == identity.as_ref()
    {
      line = previous.line;
      if delivery == MessageDelivery::Unspecified {
        delivery = previous.delivery;
      }
    }
    line.append(&message.text);
    self.presentation.latest_message = Some(
      serde_json::json!({
        "message_id": message.message_id.as_ref().map(|id| id.chars().take(256).collect::<String>()),
        "delivery": delivery,
        "phase": message.phase,
        "preview": line.preview(),
      })
      .to_string(),
    );
    if open && let Some(identity) = identity {
      self.assistant_stream = Some(AssistantStream {
        identity,
        delivery,
        line,
      });
    }
  }

  pub fn marker(&self) -> String {
    ActivitySummary {
      final_count: self.final_count,
      running: self.running,
      question_attention: self.question_attention,
    }
    .marker()
  }
}

/// Persisted session totals are a read model. They lack stream identity and
/// outstanding request state, so they cannot resume an activity fold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActivitySummary {
  pub final_count: u64,
  pub running: bool,
  pub question_attention: QuestionAttention,
}

impl ActivitySummary {
  const PREFIX: &'static str = "session-activity.v4.";

  pub fn marker(self) -> String {
    format!(
      "{}{}.{}.{}.{}",
      Self::PREFIX,
      self.final_count,
      u8::from(self.running),
      self.question_attention.required_count,
      self.question_attention.available_count
    )
  }

  pub fn parse(marker: Option<&str>) -> Option<Self> {
    let mut values = marker?.strip_prefix(Self::PREFIX)?.split('.');
    let summary = Self {
      final_count: values.next()?.parse().ok()?,
      running: match values.next()? {
        "0" => false,
        "1" => true,
        _ => return None,
      },
      question_attention: QuestionAttention {
        required_count: values.next()?.parse().ok()?,
        available_count: values.next()?.parse().ok()?,
      },
    };
    values.next().is_none().then_some(summary)
  }
}
