//! Identity-only projection of Grok's native prompt queue.
use super::*;
use std::collections::BTreeSet;

const MAX_QUEUE_ENTRIES: usize = 512;

pub(super) fn supported(grok_shell: bool, version: Option<&str>) -> bool {
  grok_shell && version == Some(grok_acp::TESTED_QUEUE_VERSION)
}

pub(super) fn terminal_admission(
  session_id: &str,
  prompt_id: &str,
  result: &acp::PromptResult,
  metadata: Option<&grok_acp::PromptCompletionMetadata>,
) -> Result<InputDisposition, InteractionError> {
  if result.stop_reason != "cancelled"
    && metadata.is_some_and(|meta| {
      meta.session_id == session_id
        && meta.prompt_id == prompt_id
        && meta.completion_kind.as_deref() != Some(grok_acp::REMOVED_FROM_QUEUE)
    })
  {
    return Ok(InputDisposition::Accepted);
  }
  Err(InteractionError::uncertain(
    "Grok did not confirm admission for the exact queued prompt",
  ))
}

#[derive(Default)]
pub(super) struct NativeQueue {
  pub(super) running: Option<String>,
}

impl Session {
  pub(super) fn active_managed_prompt(&self) -> Option<&str> {
    match &self.queue {
      Some(queue) => queue.running.as_deref().filter(|id| self.prompts.contains_key(*id)),
      None => self.prompts.keys().next().map(String::as_str),
    }
  }

  fn apply_queue(&mut self, running: Option<String>, waiting: &BTreeSet<String>) {
    let Some(queue) = &mut self.queue else {
      return;
    };
    let stopping = self.state.status == ExecutionState::Stopping && queue.running == running && running.is_some();
    queue.running = running;
    for (id, prompt) in &mut self.prompts {
      let disposition = if queue.running.as_ref() == Some(id) {
        Some(InputDisposition::Started)
      } else if waiting.contains(id) {
        Some(InputDisposition::Queued)
      } else {
        None
      };
      if let Some(disposition) = disposition {
        prompt.observed = true;
        if prompt.delivery == DeliveryMode::Queue {
          prompt.admit(Ok(disposition));
        }
      }
    }
    self.state.pending_inputs = Some(waiting.len() as u64);
    self.project_queue_status(stopping);
  }

  pub(super) fn project_queue_status(&mut self, stopping: bool) {
    let Some(queue) = &self.queue else {
      return;
    };
    self.state.status = if stopping {
      ExecutionState::Stopping
    } else if queue.running.is_some()
      || self.state.pending_inputs.is_some_and(|count| count != 0)
      || !self.prompts.is_empty()
    {
      ExecutionState::Running
    } else {
      ExecutionState::Idle
    };
  }
}

impl Prompt {
  pub(super) fn admit(&self, outcome: Result<InputDisposition, InteractionError>) {
    self.admission.send_if_modified(|admitted| {
      if admitted.is_some() {
        false
      } else {
        *admitted = Some(outcome);
        true
      }
    });
  }
}

impl Inner {
  pub(super) fn observe_queue(&self, params: Value) -> Result<(), InteractionError> {
    if !self.descriptor.lock().unwrap().capabilities.supports(Operation::Queue) {
      return Ok(());
    }
    let snapshot: grok_acp::QueueChanged = decode(params, false)?;
    validate_id(&snapshot.session_id).map_err(|_| invalid_snapshot())?;
    if snapshot.entries.len() > MAX_QUEUE_ENTRIES {
      return Err(invalid_snapshot());
    }
    if let Some(running) = &snapshot.running_prompt_id {
      validate_id(running).map_err(|_| invalid_snapshot())?;
    }
    let mut waiting = BTreeSet::new();
    for entry in snapshot.entries {
      if validate_id(&entry.id).is_err()
        || snapshot.running_prompt_id.as_ref() == Some(&entry.id)
        || !waiting.insert(entry.id)
      {
        return Err(invalid_snapshot());
      }
    }
    let mut sessions = self.sessions.lock().unwrap();
    let Some(session) = sessions.get_mut(&snapshot.session_id) else {
      return Ok(());
    };
    session.apply_queue(snapshot.running_prompt_id, &waiting);
    drop(sessions);
    self.publish_state(&snapshot.session_id);
    Ok(())
  }
}

fn invalid_snapshot() -> InteractionError {
  InteractionError::unavailable("Grok returned an invalid prompt queue snapshot")
}
